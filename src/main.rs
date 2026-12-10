//! slickom - a minicom-like serial terminal.
//!
//! Differences from minicom:
//! * Received text is kept as logical lines and wrapped when drawn, so
//!   resizing the terminal never loses or garbles history.
//! * Typing happens in a dedicated input line at the bottom that the serial
//!   stream can never overwrite.

mod app;
mod complete;
mod editor;
mod scrollback;
mod serial;
mod ui;

use std::io::stdout;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;

use app::{App, AppEvent, BackspaceKey, Eol, Options, TabMode};
use serial::{FlowArg, ParityArg, PortSettings};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "A minicom-like serial terminal with a resize-safe scrollback and a dedicated input line"
)]
struct Cli {
    /// Serial device, e.g. /dev/ttyUSB0 or /dev/cu.usbserial-1410.
    /// If omitted, the only USB serial port is used.
    device: Option<String>,

    /// Serial device (minicom style).
    #[arg(short = 'D', long = "device", conflicts_with = "device")]
    device_flag: Option<String>,

    /// Baud rate.
    #[arg(short, long, default_value_t = 115200)]
    baud: u32,

    /// Data bits.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(5..=8))]
    data_bits: u8,

    /// Parity.
    #[arg(long, value_enum, default_value_t = ParityArg::None)]
    parity: ParityArg,

    /// Stop bits.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    stop_bits: u8,

    /// Flow control.
    #[arg(long, value_enum, default_value_t = FlowArg::None)]
    flow: FlowArg,

    /// What Enter sends.
    #[arg(long, value_enum, default_value_t = Eol::Cr)]
    eol: Eol,

    /// What Backspace sends in character mode (also used to erase the
    /// device's line after a Tab completion).
    #[arg(long, value_enum, default_value_t = BackspaceKey::Bs)]
    backspace: BackspaceKey,

    /// Show what you send in the output (local echo).
    #[arg(short, long)]
    echo: bool,

    /// Show a timestamp in front of every line.
    #[arg(short, long)]
    timestamps: bool,

    /// Start in character mode (every key goes straight to the device).
    #[arg(short = 'c', long)]
    char_mode: bool,

    /// Capture received lines to this file (appends).
    #[arg(short = 'C', long, value_name = "FILE")]
    capture: Option<PathBuf>,

    /// Number of lines kept in the scrollback.
    #[arg(long, default_value_t = 100_000)]
    scrollback: usize,

    /// Do not capture the mouse. The wheel then no longer scrolls the
    /// output, but the terminal's own text selection works without holding
    /// Shift (or Option).
    #[arg(long)]
    no_mouse: bool,

    /// What Tab does in line mode: `device` asks the device to complete the
    /// partial command (falling back to words seen earlier), `words` uses
    /// only words seen earlier, `send` sends the text + TAB unchanged.
    #[arg(long, value_enum, default_value_t = TabMode::Device)]
    tab: TabMode,

    /// File with extra words for Tab completion (whitespace separated, for
    /// example a list of commands).
    #[arg(short = 'w', long, value_name = "FILE")]
    words: Option<PathBuf>,

    /// List serial ports and exit.
    #[arg(short, long)]
    list: bool,
}

/// Report mouse buttons and the wheel (xterm mode 1000) in SGR encoding
/// (1006). Not motion tracking, which would redraw on every mouse move.
const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1000l";

fn main() {
    if let Err(e) = run() {
        eprintln!("slickom: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    if cli.list {
        let ports = serial::list_ports();
        if ports.is_empty() {
            println!("No serial ports found.");
        }
        for p in ports {
            println!("{:<32} {}", p.port_name, serial::describe(&p));
        }
        return Ok(());
    }

    let path = match cli.device.clone().or(cli.device_flag.clone()) {
        Some(p) => p,
        None => serial::auto_select().map_err(anyhow::Error::msg)?,
    };
    let settings = PortSettings {
        path,
        baud: cli.baud,
        data_bits: cli.data_bits,
        parity: cli.parity,
        stop_bits: cli.stop_bits,
        flow: cli.flow,
    };
    let port = serial::open(&settings).with_context(|| format!("cannot open {}", settings.path))?;
    let mut writer = port
        .try_clone()
        .context("cannot clone the serial port handle")?;
    writer.set_timeout(Duration::from_secs(2))?;
    let _ = writer.write_data_terminal_ready(true);
    let _ = writer.write_request_to_send(true);

    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        bail!("stdout is not a terminal");
    }

    let settings = Arc::new(Mutex::new(settings));
    let (tx, rx) = mpsc::channel();
    serial::spawn_reader(port, settings.clone(), tx.clone());
    thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(AppEvent::Term(ev)).is_err() {
                break;
            }
        }
    });

    let words = match &cli.words {
        Some(p) => std::fs::read_to_string(p)
            .with_context(|| format!("cannot read word list {}", p.display()))?
            .split_whitespace()
            .map(String::from)
            .collect(),
        None => Vec::new(),
    };
    let opts = Options {
        tab: cli.tab,
        words,
        eol: cli.eol,
        backspace: cli.backspace,
        echo: cli.echo,
        timestamps: cli.timestamps,
        char_mode: cli.char_mode,
        mouse: !cli.no_mouse,
        scrollback: cli.scrollback,
        capture: cli.capture,
    };
    let mut app = App::new(&opts, settings, writer);

    let mut terminal = ratatui::try_init().context("cannot set up the terminal")?;
    let _ = execute!(stdout(), EnableBracketedPaste);
    let mut mouse_on = false;
    let result = (|| -> Result<()> {
        loop {
            if app.mouse != mouse_on {
                mouse_on = app.mouse;
                if mouse_on {
                    execute!(stdout(), Print(MOUSE_ON))?;
                } else {
                    execute!(stdout(), Print(MOUSE_OFF))?;
                }
            }
            terminal.draw(|f| ui::draw(f, &mut app))?;

            // Wait for something to happen, then take everything that is
            // queued (bounded, so a flood of data cannot starve drawing).
            // A pending Tab completion query needs waking up on time.
            let wait = app
                .deadline()
                .map_or(Duration::from_millis(500), |d| {
                    d.saturating_duration_since(Instant::now())
                })
                .min(Duration::from_millis(500));
            match rx.recv_timeout(wait) {
                Ok(ev) => app.handle(ev),
                Err(RecvTimeoutError::Timeout) => {
                    app.tick();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(15) {
                match rx.try_recv() {
                    Ok(ev) => app.handle(ev),
                    Err(_) => break,
                }
            }
            app.tick();
            if app.quit {
                break;
            }
        }
        Ok(())
    })();

    let _ = execute!(stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    result
}
