//! Serial port settings, opening, and the background reader thread.

use std::fmt;
use std::io::{ErrorKind, Read};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::ValueEnum;
use serialport::{DataBits, FlowControl, Parity, SerialPort, SerialPortType, StopBits};

use crate::app::AppEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ParityArg {
    #[value(alias = "n")]
    None,
    #[value(alias = "o")]
    Odd,
    #[value(alias = "e")]
    Even,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FlowArg {
    None,
    /// XON/XOFF
    #[value(alias = "xonxoff")]
    Software,
    /// RTS/CTS
    #[value(alias = "rtscts")]
    Hardware,
}

#[derive(Clone, Debug)]
pub struct PortSettings {
    pub path: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: ParityArg,
    pub stop_bits: u8,
    pub flow: FlowArg,
}

impl fmt::Display for PortSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = match self.parity {
            ParityArg::None => 'N',
            ParityArg::Odd => 'O',
            ParityArg::Even => 'E',
        };
        write!(
            f,
            "{} {} {}{}{}",
            self.path, self.baud, self.data_bits, p, self.stop_bits
        )?;
        match self.flow {
            FlowArg::None => Ok(()),
            FlowArg::Software => write!(f, " XON/XOFF"),
            FlowArg::Hardware => write!(f, " RTS/CTS"),
        }
    }
}

pub fn open(s: &PortSettings) -> serialport::Result<Box<dyn SerialPort>> {
    let data_bits = match s.data_bits {
        5 => DataBits::Five,
        6 => DataBits::Six,
        7 => DataBits::Seven,
        _ => DataBits::Eight,
    };
    let parity = match s.parity {
        ParityArg::None => Parity::None,
        ParityArg::Odd => Parity::Odd,
        ParityArg::Even => Parity::Even,
    };
    let stop_bits = if s.stop_bits == 2 {
        StopBits::Two
    } else {
        StopBits::One
    };
    let flow = match s.flow {
        FlowArg::None => FlowControl::None,
        FlowArg::Software => FlowControl::Software,
        FlowArg::Hardware => FlowControl::Hardware,
    };
    let result = serialport::new(&s.path, s.baud)
        .data_bits(data_bits)
        .parity(parity)
        .stop_bits(stop_bits)
        .flow_control(flow)
        .timeout(Duration::from_millis(100))
        .open();
    match result {
        #[cfg(unix)]
        Err(e) if is_enotty(&e) => open_virtual(&s.path).map_err(|_| e),
        r => r,
    }
}

/// Opening fails with ENOTTY when the baud-rate ioctl is not supported, which
/// is the case for pseudo terminals on macOS (QEMU `-serial pty`, socat...).
#[cfg(unix)]
fn is_enotty(e: &serialport::Error) -> bool {
    let d = e.description.to_lowercase();
    d.contains("typewriter") || d.contains("inappropriate ioctl")
}

/// Open a virtual tty in raw mode without touching the line speed.
#[cfg(unix)]
fn open_virtual(path: &str) -> std::io::Result<Box<dyn SerialPort>> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;

    let cpath = CString::new(path).map_err(std::io::Error::other)?;
    // SAFETY: plain libc calls on a file descriptor we own; on any error the
    // descriptor is closed before returning.
    unsafe {
        let fd = libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        libc::cfmakeraw(&mut t);
        t.c_cflag |= libc::CREAD | libc::CLOCAL;
        if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        let mut port = serialport::TTYPort::from_raw_fd(fd);
        port.set_timeout(Duration::from_millis(100))?;
        Ok(Box::new(port))
    }
}

/// Read the port in a background thread, sending data to the app. When the
/// device goes away (USB unplugged...), keep trying to reopen it with the
/// current settings and hand the app a fresh writer handle on success.
pub fn spawn_reader(
    mut port: Box<dyn SerialPort>,
    settings: Arc<Mutex<PortSettings>>,
    tx: Sender<AppEvent>,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let err = loop {
                match port.read(&mut buf) {
                    Ok(0) => break "end of file".to_string(),
                    Ok(n) => {
                        if tx.send(AppEvent::Data(buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::TimedOut | ErrorKind::Interrupted | ErrorKind::WouldBlock
                        ) => {}
                    Err(e) => break e.to_string(),
                }
            };
            drop(port);
            if tx.send(AppEvent::Disconnected(err)).is_err() {
                return;
            }
            port = loop {
                thread::sleep(Duration::from_millis(500));
                let s = settings.lock().unwrap().clone();
                if let Ok(p) = open(&s) {
                    match p.try_clone() {
                        Ok(writer) => {
                            if tx.send(AppEvent::Connected(writer)).is_err() {
                                return;
                            }
                            break p;
                        }
                        Err(_) => continue,
                    }
                }
            };
        }
    });
}

/// Ports worth offering to the user: on macOS only the `cu.*` call-out
/// devices (the `tty.*` twins block until carrier detect).
pub fn list_ports() -> Vec<serialport::SerialPortInfo> {
    let mut ports = serialport::available_ports().unwrap_or_default();
    if cfg!(target_os = "macos") {
        ports.retain(|p| !p.port_name.starts_with("/dev/tty."));
    }
    ports.sort_by(|a, b| a.port_name.cmp(&b.port_name));
    ports
}

pub fn describe(p: &serialport::SerialPortInfo) -> String {
    match &p.port_type {
        SerialPortType::UsbPort(u) => {
            let mut s = format!("USB {:04x}:{:04x}", u.vid, u.pid);
            for part in [&u.manufacturer, &u.product, &u.serial_number]
                .into_iter()
                .flatten()
            {
                s.push(' ');
                s.push_str(part);
            }
            s
        }
        SerialPortType::PciPort => "PCI".into(),
        SerialPortType::BluetoothPort => "Bluetooth".into(),
        SerialPortType::Unknown => "".into(),
    }
}

/// Pick a device when none was given: the only USB serial port, if there is
/// exactly one.
pub fn auto_select() -> Result<String, String> {
    let ports = list_ports();
    let usb: Vec<_> = ports
        .iter()
        .filter(|p| matches!(p.port_type, SerialPortType::UsbPort(_)))
        .collect();
    if usb.len() == 1 {
        return Ok(usb[0].port_name.clone());
    }
    let mut msg = if usb.is_empty() {
        "no device given and no USB serial port found.".to_string()
    } else {
        "no device given and more than one USB serial port found.".to_string()
    };
    if ports.is_empty() {
        msg.push_str("\nNo serial ports detected.");
    } else {
        msg.push_str("\nAvailable ports:");
        for p in &ports {
            msg.push_str(&format!("\n  {:<32} {}", p.port_name, describe(p)));
        }
    }
    msg.push_str("\nUsage: slickom <DEVICE> [-b BAUD]");
    Err(msg)
}
