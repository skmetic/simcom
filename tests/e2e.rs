//! End-to-end tests: run the real `slickom` binary in a pseudo terminal,
//! connected to a fake serial device (another pseudo terminal), and check
//! what appears on its screen and what reaches the device.
#![cfg(unix)]

use std::ffi::CStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A pseudo terminal pair.
struct Pty {
    master: File,
    slave: File,
    path: String,
}

fn openpty() -> Pty {
    let (mut m, mut s) = (0, 0);
    // SAFETY: openpty fills in two new descriptors, which we take ownership of.
    unsafe {
        let r = libc::openpty(
            &mut m,
            &mut s,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(r, 0, "openpty failed");
        // ttyname_r, not ttyname: the tests run in parallel threads and
        // ttyname returns a shared static buffer.
        let mut name = [0 as libc::c_char; 256];
        let r = libc::ttyname_r(s, name.as_mut_ptr(), name.len());
        assert_eq!(r, 0, "ttyname_r failed");
        let path = CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned();
        Pty {
            master: File::from_raw_fd(m),
            slave: File::from_raw_fd(s),
            path,
        }
    }
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).expect("non-zero size")
}

fn set_winsize(f: &File, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ reads a winsize struct from the pointer.
    unsafe { libc::ioctl(f.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
}

/// Poll `cond` until it holds, or fail with `what` and some context.
fn wait_for(what: &str, mut cond: impl FnMut() -> bool, context: impl Fn() -> String) {
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        if cond() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {what}\n{}", context());
}

/// The fake serial device. Records what slickom sends; `respond` decides
/// what the device answers.
struct Device {
    master: Arc<Mutex<File>>,
    _slave: File,
    path: String,
    received: Arc<Mutex<Vec<u8>>>,
}

impl Device {
    fn new(respond: impl FnMut(&[u8]) -> Vec<u8> + Send + 'static) -> Self {
        let pty = openpty();
        let master = Arc::new(Mutex::new(pty.master.try_clone().unwrap()));
        let received = Arc::new(Mutex::new(Vec::new()));
        let (mut reader, writer, rec) = (pty.master, master.clone(), received.clone());
        let mut respond = respond;
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                rec.lock().unwrap().extend_from_slice(&buf[..n]);
                let reply = respond(&buf[..n]);
                if !reply.is_empty() {
                    let _ = writer.lock().unwrap().write_all(&reply);
                }
            }
        });
        Device {
            master,
            _slave: pty.slave,
            path: pty.path,
            received,
        }
    }

    /// A device that never answers.
    fn silent() -> Self {
        Self::new(|_| Vec::new())
    }

    fn send(&self, data: &[u8]) {
        self.master.lock().unwrap().write_all(data).unwrap();
    }

    fn received(&self) -> Vec<u8> {
        self.received.lock().unwrap().clone()
    }
}

/// slickom running in its own terminal.
struct Slickom {
    child: Child,
    term: File,
    screen: Arc<Mutex<vt100::Parser>>,
}

impl Slickom {
    fn start(device: &Device, args: &[&str]) -> Self {
        let (rows, cols) = (20, 80);
        let pty = openpty();
        set_winsize(&pty.master, rows, cols);
        let tty = |f: &File| Stdio::from(f.try_clone().unwrap());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_slickom"));
        cmd.arg(&device.path)
            .args(args)
            .env("TERM", "xterm-256color")
            .stdin(tty(&pty.slave))
            .stdout(tty(&pty.slave))
            .stderr(tty(&pty.slave));
        // SAFETY: only async-signal-safe calls between fork and exec. They
        // make the pty the child's controlling terminal.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = cmd.spawn().expect("start slickom");
        drop(pty.slave);

        let screen = Arc::new(Mutex::new(vt100::Parser::new(nz(rows), nz(cols), 0)));
        let (mut reader, parser) = (pty.master.try_clone().unwrap(), screen.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                parser.lock().unwrap().process(&buf[..n]);
            }
        });
        let s = Slickom {
            child,
            term: pty.master,
            screen,
        };
        s.wait_screen("the status bar", |rows| {
            rows.iter().any(|r| r.contains("Ctrl-A Z help"))
        });
        s
    }

    fn rows(&self) -> Vec<String> {
        let p = self.screen.lock().unwrap();
        let (_, cols) = p.screen().size();
        p.screen()
            .rows(0, cols.get())
            .map(|r| r.trim_end().to_string())
            .collect()
    }

    fn dump(&self) -> String {
        let rows = self.rows();
        let mut out = String::from("screen:\n");
        for (i, r) in rows.iter().enumerate() {
            out.push_str(&format!("{i:2}|{r}\n"));
        }
        out
    }

    fn wait_screen(&self, what: &str, mut cond: impl FnMut(&[String]) -> bool) {
        wait_for(what, || cond(&self.rows()), || self.dump());
    }

    fn wait_text(&self, text: &str) {
        self.wait_screen(&format!("{text:?} on screen"), |rows| {
            rows.iter().any(|r| r.contains(text))
        });
    }

    /// The input line (the last row).
    fn input(&self) -> String {
        self.rows().last().cloned().unwrap_or_default()
    }

    fn wait_input(&self, expected: &str) {
        self.wait_screen(&format!("input line {expected:?}"), |rows| {
            rows.last().is_some_and(|r| r == expected)
        });
    }

    fn keys(&mut self, bytes: &[u8]) {
        self.term.write_all(bytes).unwrap();
        // Let slickom read the keys before the next ones arrive.
        thread::sleep(Duration::from_millis(60));
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        self.screen
            .lock()
            .unwrap()
            .screen_mut()
            .set_size(nz(rows), nz(cols));
        set_winsize(&self.term, rows, cols);
        // SAFETY: sending a signal to our own child process.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGWINCH) };
    }

    fn quit(mut self) {
        self.keys(b"\x01x");
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "slickom exited with {status}");
                return;
            }
            assert!(start.elapsed() < TIMEOUT, "slickom did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Slickom {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_received(dev: &Device, what: &str, cond: impl Fn(&[u8]) -> bool) {
    wait_for(
        what,
        || cond(&dev.received()),
        || {
            format!(
                "device received: {:?}",
                String::from_utf8_lossy(&dev.received())
            )
        },
    );
}

#[test]
fn typed_text_is_not_overwritten_and_enter_sends_it() {
    let dev = Device::silent();
    let mut sim = Slickom::start(&dev, &[]);
    dev.send(b"boot ok\r\nlogin: ");
    sim.wait_text("login:");
    sim.keys(b"roo");
    dev.send(b"\r\n[  12.345] kernel: noisy message\r\nlogin: ");
    sim.wait_text("noisy message");
    assert_eq!(sim.input(), "> roo");
    sim.keys(b"t\r");
    wait_received(&dev, "root + CR", |r| r.ends_with(b"root\r"));
    sim.wait_input(">");
    sim.quit();
}

#[test]
fn resizing_rewraps_without_losing_text() {
    let dev = Device::silent();
    let mut sim = Slickom::start(&dev, &[]);
    let long: String = (0..12).map(|i| format!("{}_________", i % 10)).collect();
    dev.send(format!("{long}\r\nshort line\r\n").as_bytes());
    sim.wait_text("short line");

    sim.resize(20, 40);
    let (a, b, c) = (&long[..40], &long[40..80], &long[80..]);
    sim.wait_screen("long line wrapped at 40 columns", |rows| {
        rows.windows(3).any(|w| w[0] == a && w[1] == b && w[2] == c)
    });

    sim.resize(20, 120);
    sim.wait_screen("long line on one row again", |rows| {
        rows.iter().any(|r| r == &long)
    });
    sim.wait_text("short line");
    sim.quit();
}

#[test]
fn scrolled_back_view_stays_put_while_data_arrives() {
    let dev = Device::silent();
    let mut sim = Slickom::start(&dev, &[]);
    for i in 1..=60 {
        dev.send(format!("line {i:03}\r\n").as_bytes());
    }
    sim.wait_text("line 060");
    sim.keys(b"\x1b[5~\x1b[5~"); // PageUp twice
    sim.wait_text("SCROLLBACK");
    let before = sim.rows()[..10].to_vec();
    let status = |rows: &[String]| rows[rows.len() - 2].clone();
    let status_before = status(&sim.rows());
    for i in 61..=80 {
        dev.send(format!("line {i:03}\r\n").as_bytes());
    }
    // The status bar counts the new lines; the view does not move.
    sim.wait_screen("new lines counted", |rows| {
        let s = status(rows);
        s != status_before && s.contains("SCROLLBACK")
    });
    assert_eq!(sim.rows()[..10], before[..]);
    sim.keys(b"\x1b"); // Esc: back to the bottom
    sim.wait_text("line 080");
    sim.quit();
}

#[test]
fn character_mode_sends_keys_directly() {
    let dev = Device::silent();
    let mut sim = Slickom::start(&dev, &[]);
    sim.keys(b"\x01m");
    sim.wait_text("CHAR mode");
    sim.keys(b"ls\x1b[A\x03");
    wait_received(&dev, "keys sent as typed", |r| r.ends_with(b"ls\x1b[A\x03"));
    sim.quit();
}

#[test]
fn capture_file_gets_received_lines() {
    let dev = Device::silent();
    let dir = std::env::temp_dir().join(format!("slickom-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("capture.log");
    let _ = std::fs::remove_file(&path);
    let sim = Slickom::start(&dev, &["-C", path.to_str().unwrap()]);
    dev.send(b"\x1b[32mgreen\x1b[0m text\r\nsecond\r\n");
    sim.wait_text("second");
    wait_for(
        "capture file content",
        || std::fs::read_to_string(&path).is_ok_and(|s| s == "green text\nsecond\n"),
        || format!("{:?}", std::fs::read_to_string(&path)),
    );
    sim.quit();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A console that behaves like the one on Joan devices: echoes input, ends
/// lines with "\r\r\n", completes command names on TAB (first TAB extends to
/// the common prefix, the next lists the matches), shows help after a space,
/// erases with 0x08, and runs the line on CR.
fn joan_console(line: Arc<Mutex<String>>) -> impl FnMut(&[u8]) -> Vec<u8> + Send + 'static {
    const CMDS: &[(&str, &str)] = &[
        ("net_info", "net_info: Show network information"),
        ("net_scan", "net_scan: Scan for networks"),
        ("net_status", "net_status: Show connection state"),
        ("reboot", "reboot: Reboot the device"),
        ("reset_settings", "reset_settings: Reset settings"),
        ("uptime", "uptime: Display system uptime"),
    ];
    move |input: &[u8]| {
        let mut buf = line.lock().unwrap();
        let mut out = Vec::new();
        for &b in input {
            match b {
                b'\t' if buf.is_empty() => {}
                b'\t' if buf.contains(' ') => {
                    if let Some((_, help)) =
                        CMDS.iter().find(|(c, _)| buf.to_lowercase().starts_with(c))
                    {
                        out.extend_from_slice(format!("\r\r\n{help}\r\r\n> {buf}").as_bytes());
                    }
                }
                b'\t' => {
                    let lower = buf.to_lowercase();
                    let m: Vec<&str> = CMDS
                        .iter()
                        .map(|(c, _)| *c)
                        .filter(|c| c.starts_with(&lower))
                        .collect();
                    if m.is_empty() {
                        continue;
                    }
                    let common = m.iter().fold(m[0].to_string(), |acc, c| {
                        acc.chars()
                            .zip(c.chars())
                            .take_while(|(a, b)| a == b)
                            .map(|(a, _)| a)
                            .collect()
                    });
                    let extra = common[buf.len()..].to_string();
                    if m.len() == 1 {
                        buf.push_str(&extra);
                        buf.push(' ');
                        out.extend_from_slice(format!("{extra} ").as_bytes());
                    } else if !extra.is_empty() {
                        buf.push_str(&extra);
                        out.extend_from_slice(extra.as_bytes());
                    } else {
                        for c in &m {
                            out.extend_from_slice(format!("\r\r\n{c}").as_bytes());
                        }
                        out.extend_from_slice(format!("\r\r\n> {buf}").as_bytes());
                    }
                }
                0x08 => {
                    if buf.pop().is_some() {
                        out.extend_from_slice(b"\x08 ");
                    }
                    out.push(0x08);
                }
                b'\r' => {
                    // The line exactly as received, to catch stray spaces.
                    let cmd = buf.clone();
                    out.extend_from_slice(b"\r\n");
                    if !cmd.trim().is_empty() {
                        out.extend_from_slice(format!("ran '{cmd}'\r\n").as_bytes());
                    }
                    out.extend_from_slice(b"> ");
                    buf.clear();
                }
                b => {
                    buf.push(b as char);
                    out.push(b);
                }
            }
        }
        out
    }
}

#[test]
fn tab_completion_asks_the_device() {
    let line = Arc::new(Mutex::new(String::new()));
    let dev = Device::new(joan_console(line.clone()));
    let mut sim = Slickom::start(&dev, &[]);
    let device_line_empty = |sim: &Slickom| {
        wait_for(
            "device line erased",
            || line.lock().unwrap().is_empty(),
            || sim.dump(),
        );
    };
    dev.send(b"> ");
    sim.wait_text(">");

    // One match: completed in the input field.
    sim.keys(b"up\t");
    sim.wait_input("> uptime");
    device_line_empty(&sim);
    // No space is added after the command.
    sim.keys(b"\r");
    sim.wait_text("ran 'uptime'");

    // Several matches: the list opens; pick one with Down and Enter.
    sim.keys(b"\x15net\t");
    sim.wait_text("net_status");
    sim.wait_input("> net_");
    sim.keys(b"\x1b[B\x1b[B\r");
    sim.wait_input("> net_status");
    device_line_empty(&sim);
    sim.keys(b"\r");
    sim.wait_text("ran 'net_status'");

    // Typing narrows the list; Enter takes the only one left.
    sim.keys(b"re\t");
    sim.wait_text("reset_settings");
    sim.keys(b"s\r");
    sim.wait_input("> reset_settings");
    device_line_empty(&sim);

    // After a space the device shows the command's help.
    sim.keys(b"\x15uptime \t");
    sim.wait_text("uptime: Display system uptime");
    device_line_empty(&sim);

    // Enter right after Tab waits until the device line is clean.
    sim.keys(b"\x15");
    sim.term.write_all(b"up\t\r").unwrap();
    sim.wait_text("ran 'up'");
    assert!(!String::from_utf8_lossy(&dev.received()).contains("upup"));
    sim.quit();
}

/// SGR mouse report for a wheel step at column 10, row 5.
const WHEEL_UP: &[u8] = b"\x1b[<64;10;5M";
const WHEEL_DOWN: &[u8] = b"\x1b[<65;10;5M";

#[test]
fn mouse_wheel_scrolls_output_not_history() {
    use vt100::{MouseProtocolEncoding, MouseProtocolMode};
    let dev = Device::silent();
    let mut sim = Slickom::start(&dev, &[]);
    let mouse_mode = |sim: &Slickom| {
        let p = sim.screen.lock().unwrap();
        (
            p.screen().mouse_protocol_mode(),
            p.screen().mouse_protocol_encoding(),
        )
    };
    // slickom asks the terminal to report the wheel (not every mouse move).
    wait_for(
        "mouse reporting on",
        || mouse_mode(&sim) == (MouseProtocolMode::PressRelease, MouseProtocolEncoding::Sgr),
        || format!("{:?}", mouse_mode(&sim)),
    );

    // Something in the input history, and more output than fits.
    sim.keys(b"first command\r");
    wait_received(&dev, "the command", |r| r.ends_with(b"first command\r"));
    for i in 1..=60 {
        dev.send(format!("line {i:03}\r\n").as_bytes());
    }
    sim.wait_text("line 060");

    // The wheel scrolls the output back; the input line stays empty.
    sim.keys(WHEEL_UP);
    sim.keys(WHEEL_UP);
    sim.wait_text("SCROLLBACK");
    assert_eq!(sim.input(), ">", "the wheel must not recall input history");
    assert!(!sim.rows().iter().any(|r| r.contains("line 060")));

    // And forward again, back to following new output.
    sim.keys(WHEEL_DOWN);
    sim.keys(WHEEL_DOWN);
    sim.wait_screen("back at the bottom", |rows| {
        rows.iter().any(|r| r.contains("line 060"))
            && !rows.iter().any(|r| r.contains("SCROLLBACK"))
    });

    // The Up key still browses the history.
    sim.keys(b"\x1b[A");
    sim.wait_input("> first command");

    // Ctrl-A O hands the mouse back to the terminal.
    sim.keys(b"\x1b\x01o");
    wait_for(
        "mouse reporting off",
        || mouse_mode(&sim).0 == MouseProtocolMode::None,
        || format!("{:?}", mouse_mode(&sim)),
    );
    sim.quit();
}

#[test]
fn no_mouse_option_leaves_the_mouse_to_the_terminal() {
    let dev = Device::silent();
    let sim = Slickom::start(&dev, &["--no-mouse"]);
    let mode = sim.screen.lock().unwrap().screen().mouse_protocol_mode();
    assert_eq!(mode, vt100::MouseProtocolMode::None);
    sim.quit();
}
