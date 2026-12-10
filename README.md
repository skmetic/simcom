# slickom

[![CI](https://github.com/skmetic/slickom/actions/workflows/ci.yml/badge.svg)](https://github.com/skmetic/slickom/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A minicom-like serial terminal for macOS and Linux, written in Rust.

It changes two things about how minicom works:

1. **Resizing keeps all text.** Received data is stored as whole lines and
   wrapped to the window width each time the screen is drawn. Making the window
   narrower or wider re-flows the history; nothing is cut off or lost.
2. **Typing has its own line.** You type in an input field at the bottom of the
   screen. Data from the device scrolls above it and can never overwrite what
   you are typing. Enter sends the line.

Tab completes commands in the input field. If several commands match, a list
opens; pick one with Up and Down and press Enter or Tab.

When you need minicom's behaviour (every key sent at once, for example for a
shell with tab completion or for a menu), switch to character mode with
`Ctrl-A M`.

## Install

Download a binary from the
[releases page](https://github.com/skmetic/slickom/releases): a static Linux
binary for x86_64 or aarch64, or a macOS binary for Apple silicon and Intel.
Unpack it and put `slickom` somewhere on your `PATH`.

On macOS, a downloaded binary may be blocked by Gatekeeper because it is not
signed. Allow it with `xattr -d com.apple.quarantine slickom`.

Or build it yourself:

```sh
cargo build --release
./target/release/slickom --help
```

The build needs only a Rust toolchain. On Linux it does not need libudev.

## Usage

```sh
slickom /dev/ttyUSB0                 # Linux, 115200 8N1
slickom /dev/cu.usbserial-1410 -b 9600
slickom -D /dev/ttyACM0 --parity even --stop-bits 2
slickom                              # uses the only USB serial port, if there is exactly one
slickom --list                       # list serial ports
slickom /dev/ttyUSB0 -t -C boot.log  # timestamps, capture to boot.log
```

On macOS use the `/dev/cu.*` device, not `/dev/tty.*`. The `tty.*` device
waits for a carrier-detect signal.

On Linux your user needs access to the device, usually by being in the
`dialout` group (Debian, Ubuntu) or the `uucp` group (Arch).

| Option | Default | Meaning |
| --- | --- | --- |
| `-b, --baud` | 115200 | baud rate |
| `--data-bits` | 8 | 5 to 8 |
| `--parity` | none | none, odd, even |
| `--stop-bits` | 1 | 1 or 2 |
| `--flow` | none | none, software (XON/XOFF), hardware (RTS/CTS) |
| `--eol` | cr | what Enter sends: cr, lf, crlf |
| `--backspace` | bs | what Backspace sends in character mode: bs (0x08) or del (0x7f). Also used to erase the device's line after Tab completion. |
| `--tab` | device | what Tab does: `device`, `words` or `send` (see [Tab completion](#tab-completion)) |
| `-w, --words FILE` | | extra words for Tab completion, for example a list of commands |
| `-e, --echo` | off | show what you send (local echo) |
| `-t, --timestamps` | off | timestamp in front of every line |
| `-c, --char-mode` | off | start in character mode |
| `-C, --capture FILE` | | append received lines to FILE |
| `--scrollback` | 100000 | lines kept in memory |
| `--no-mouse` | | do not capture the mouse (see [Text selection](#other-behaviour)) |

## Keys

Commands start with `Ctrl-A`, as in minicom. `Ctrl-A Z` shows them all.

| Keys | Action |
| --- | --- |
| `Ctrl-A X` or `Ctrl-A Q` | exit |
| `Ctrl-A Z` | help |
| `Ctrl-A M` | switch between line mode and character mode |
| `Ctrl-A E` | local echo on or off |
| `Ctrl-A T` | Enter sends CR, LF or CRLF (cycles) |
| `Ctrl-A N` | timestamps on or off |
| `Ctrl-A C` | clear the scrollback |
| `Ctrl-A L` | start or stop capture to a file |
| `Ctrl-A P` | change the baud rate |
| `Ctrl-A S` | send hex bytes, for example `01 02 ff` or `0x0d,0x0a` |
| `Ctrl-A F` | send a break |
| `Ctrl-A D` / `Ctrl-A R` | turn DTR / RTS on or off |
| `Ctrl-A O` | mouse capture on or off |
| `Ctrl-A A` | send a literal Ctrl-A |
| mouse wheel | scroll the output (or move through the completion list) |
| `PgUp` / `PgDn` | scroll one page back or forward |
| `Shift-Up` / `Shift-Down` | scroll one row |
| `Shift-Home` / `Shift-End` | go to the top or bottom of the scrollback |
| `Esc` | clear the input line; if it is empty, go to the bottom |

While you are scrolled back, new data does not move the view. The status bar
shows how many lines are below. `PgDn`, `Esc` or `Enter` return to the bottom.

In line mode:

| Keys | Action |
| --- | --- |
| `Enter` | send the line and the line ending |
| `Up` / `Down` | input history |
| `Tab` | complete the word before the cursor (see below) |
| `Ctrl-U`, `Ctrl-K`, `Ctrl-W`, `Ctrl-E` | delete to start, delete to end, delete word, go to end |
| `Ctrl-Left` / `Ctrl-Right` | move by word |
| other `Ctrl` keys | sent to the device at once (`Ctrl-C`, `Ctrl-D`, `Ctrl-Z`...) |

Pasted text with several lines is sent line by line.

## Tab completion

Press Tab after the start of a command. With one match, the input field is
completed. With several, a list opens above the input field:

| Keys | Action |
| --- | --- |
| `Up` / `Down` | choose an entry |
| `Enter` or `Tab` | put the chosen entry into the input field |
| `Esc` | close the list |
| typing | narrows the list |

Choosing an entry only fills the input field. Press Enter again to send it.

Where the matches come from depends on `--tab`:

- **`device`** (the default) asks the device. slickom sends the partial
  command and a TAB, reads the answer, then sends backspaces to erase the
  partial command from the device's line, so the device is back where it was.
  The exchange does not appear in the output. If the device lists matches
  only on a second TAB (as Joan devices and bash do when several commands
  share a longer prefix), slickom sends the second TAB itself. If the device
  shows help text instead (Joan does this after a space, for example
  `uptime ` + Tab), the help is shown in the output. If the device offers
  nothing, slickom falls back to the words below.
- **`words`** completes from words seen in the device's output, from lines
  you sent, and from the `--words` file. Nothing is sent to the device.
- **`send`** sends the typed text and a TAB to the device and clears the
  input field, like a plain terminal.

The device mode was written for the serial console of Joan devices, which
completes command names, ignoring case. Erasing needs Backspace to send 0x08,
the default. It also handles consoles that list
matches several per line (like bash and many embedded shells).

## Other behaviour

- **Reconnect.** If the device disappears (a USB adapter is unplugged, for
  example), slickom shows `DISCONNECTED` and opens the device again when it
  returns. A line that could not be sent stays in the input field.
- **Terminal output.** slickom shows colours (SGR) and handles the in-line
  editing sequences that shells send: carriage return, backspace, erase line,
  delete and insert characters. It ignores cursor movement to other lines and
  screen clearing, so the history is kept. This means full-screen programs
  such as `vi` or `top` do not display correctly.
- **Capture files** contain the text of each finished line, without escape
  sequences. With timestamps on, each line starts with its timestamp.
- **Virtual serial ports** (pseudo terminals from QEMU `-serial pty` or
  `socat`) work. On macOS these do not support setting a baud rate, so the
  baud rate is ignored for them.
- **Mouse and text selection.** slickom captures the mouse so that the wheel
  scrolls the output. The Up and Down keys stay with the input history. While
  the mouse is captured, hold Shift to select text with your terminal (Option
  in iTerm2). In Terminal.app, View > Allow Mouse Reporting (Cmd-R) switches
  capture off and on. To leave the mouse to the terminal, start slickom with
  `--no-mouse` or press `Ctrl-A O`; the wheel then no longer scrolls the
  output (most terminals turn it into Up/Down keys, which browse the input
  history), so use PgUp and PgDn.

## Source layout

| File | Contents |
| --- | --- |
| `src/main.rs` | command-line options, terminal setup, event loop |
| `src/app.rs` | application state, key handling, commands, capture |
| `src/scrollback.rs` | line buffer, escape-sequence parser, wrapping and scroll positions |
| `src/editor.rs` | the input line editor and its history |
| `src/complete.rs` | Tab completion: word list, parsing the device's answer, the completion list |
| `tests/e2e.rs` | end-to-end tests in a pseudo terminal |
| `src/serial.rs` | opening ports, the reader thread with reconnect, port listing |
| `src/ui.rs` | drawing the output, status bar, input line and help |

## Development

```sh
cargo fmt --all --check                          # formatting
cargo clippy --all-targets --locked -- -D warnings  # lints
cargo test --locked                              # all tests
```

`cargo test` runs the unit tests and the end-to-end tests in `tests/e2e.rs`.
The end-to-end tests start the real `slickom` in a pseudo terminal, connect it
to a fake serial device, and check the screen and the bytes the device
receives. One fake device behaves like the Joan console, to test Tab
completion. They need macOS or Linux.

GitHub Actions runs the formatting check and Clippy, and the tests on Linux
and macOS, for every push to `main` and every pull request
([`ci.yml`](.github/workflows/ci.yml)). Dependabot opens monthly pull requests
for outdated crates and actions.

### Releasing

1. Set `version` in `Cargo.toml` (for example `0.2.0`), commit and push.
2. Tag the commit and push the tag:
   ```sh
   git tag v0.2.0
   git push origin v0.2.0
   ```

[`release.yml`](.github/workflows/release.yml) then checks that the tag
matches `Cargo.toml`, builds the Linux (x86_64, aarch64) and macOS binaries,
and publishes a GitHub release with them and their SHA-256 checksums. To try
the build without publishing, run the Release workflow by hand from the
Actions tab (`gh workflow run release.yml`); the files are attached to the run.

## License

MIT. See [LICENSE](LICENSE).
