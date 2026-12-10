//! Drawing: output pane, status bar, input line and help popup.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Mode};
use crate::scrollback::{Attr, wrap};

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [output, status, input] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    app.out_width = output.width as usize;
    app.out_height = output.height as usize;

    draw_output(frame, app, output);
    draw_status(frame, app, status);
    draw_input(frame, app, input);
    if app.show_help {
        draw_help(frame, frame.area());
    }
}

fn draw_output(frame: &mut Frame, app: &App, area: Rect) {
    let width = app.content_width();
    let prefix = app.prefix_width();
    let rows = app.sb.visible(app.anchor, width, area.height as usize);
    let stamp_style = Style::new().fg(Color::DarkGray);

    let lines: Vec<Line> = rows
        .iter()
        .map(|r| {
            let line = app.sb.get(r.line).expect("visible line exists");
            let mut spans = Vec::new();
            if prefix > 0 {
                // The empty line waiting for input has no meaningful time.
                let waiting = line.cells.is_empty() && r.line == app.sb.last_id();
                if r.first && !waiting {
                    spans.push(Span::styled(
                        line.time.format("[%H:%M:%S%.3f] ").to_string(),
                        stamp_style,
                    ));
                } else {
                    spans.push(Span::raw(" ".repeat(prefix)));
                }
            }
            // Group runs of cells with the same attributes into spans.
            let cells = &line.cells[r.start..r.end];
            let mut run = String::new();
            let mut attr = cells.first().map_or(Attr::PLAIN, |c| c.attr);
            for c in cells {
                if c.attr != attr {
                    spans.push(Span::styled(std::mem::take(&mut run), attr.style()));
                    attr = c.attr;
                }
                run.push(c.ch);
            }
            if !run.is_empty() {
                spans.push(Span::styled(run, attr.style()));
            }
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);

    // In character mode the cursor sits where the device's cursor is.
    if app.mode == Mode::Char
        && app.anchor.is_none()
        && app.prompt.is_none()
        && !app.show_help
        && let Some(pos) = device_cursor(app, area, rows.len())
    {
        frame.set_cursor_position(pos);
    }
}

/// Screen position of the active line's cursor, when the view follows the
/// end of the buffer.
fn device_cursor(app: &App, area: Rect, shown_rows: usize) -> Option<Position> {
    let width = app.content_width();
    let line = app.sb.get(app.sb.last_id())?;
    let col = app.sb.cursor_col();
    let rows = wrap(&line.cells, width);
    // Find the row that contains the cursor and the column within it.
    let (mut row, mut x) = (rows.len() - 1, 0);
    if col >= line.cells.len() {
        let (start, end) = rows[rows.len() - 1];
        let used: usize = line.cells[start..end]
            .iter()
            .map(|c| c.ch.to_string().width())
            .sum();
        x = used + (col - line.cells.len());
    } else {
        for (i, &(start, end)) in rows.iter().enumerate() {
            if col >= start && col < end {
                row = i;
                x = line.cells[start..col]
                    .iter()
                    .map(|c| c.ch.to_string().width())
                    .sum();
                break;
            }
        }
    }
    let x = x.min(width.saturating_sub(1)) + app.prefix_width();
    let from_bottom = rows.len() - 1 - row;
    if from_bottom >= shown_rows {
        return None;
    }
    let y = area.y as usize + shown_rows - 1 - from_bottom;
    Some(Position::new(area.x + x as u16, y as u16))
}

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let base = Style::new().bg(Color::Blue).fg(Color::White);
    let key = base.add_modifier(Modifier::BOLD);
    let sep = Span::styled(" │ ", base);

    let mut left: Vec<Span> = vec![Span::styled(" slickom", key), sep.clone()];
    if let Some(err) = &app.disconnected {
        left.push(Span::styled(
            format!(" DISCONNECTED ({err}) - retrying "),
            Style::new()
                .bg(Color::Red)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        left.push(Span::styled(app.settings.lock().unwrap().to_string(), base));
    }
    left.push(sep.clone());
    left.push(Span::styled(
        match app.mode {
            Mode::Line => "LINE",
            Mode::Char => "CHAR",
        },
        key,
    ));
    left.push(Span::styled(format!(" Enter={}", app.eol.label()), base));
    if app.echo {
        left.push(Span::styled(" echo", base));
    }
    if app.timestamps {
        left.push(Span::styled(" time", base));
    }
    if let Some(cap) = &app.capture {
        left.push(sep.clone());
        left.push(Span::styled(
            format!(
                "LOG {}",
                cap.path.file_name().map_or_else(
                    || cap.path.display().to_string(),
                    |n| n.to_string_lossy().into_owned()
                )
            ),
            Style::new().bg(Color::Magenta).fg(Color::White),
        ));
    }

    let right: Vec<Span> = if app.prefix {
        vec![Span::styled(
            " Ctrl-A: command key? (Z = help) ",
            Style::new().bg(Color::Yellow).fg(Color::Black),
        )]
    } else if let Some(msg) = app.flash_text() {
        vec![Span::styled(
            format!(" {msg} "),
            Style::new().bg(Color::Yellow).fg(Color::Black),
        )]
    } else if app.anchor.is_some() {
        vec![
            Span::styled(
                format!(" ↑ SCROLLBACK +{} - PgDn / Esc ", app.lines_below()),
                Style::new().bg(Color::Yellow).fg(Color::Black),
            ),
            Span::styled(" Ctrl-A Z help ", base),
        ]
    } else {
        let full = format!("rx {} tx {} │ Ctrl-A Z help ", app.rx_bytes, app.tx_bytes);
        let left_w: usize = left.iter().map(|s| s.content.width()).sum();
        if left_w + full.width() < area.width as usize {
            vec![Span::styled(full, base)]
        } else {
            vec![Span::styled("Ctrl-A Z help ", base)]
        }
    };

    frame.render_widget(Block::new().style(base), area);
    let right_w: usize = right.iter().map(|s| s.content.width()).sum();
    let right_w = right_w.min(area.width as usize) as u16;
    let [l, r] = Layout::horizontal([Constraint::Min(0), Constraint::Length(right_w)]).areas(area);
    frame.render_widget(Paragraph::new(Line::from(left)), l);
    frame.render_widget(Paragraph::new(Line::from(right)), r);
}

fn draw_input(frame: &mut Frame, app: &mut App, area: Rect) {
    let (label, label_style, editor) = match app.prompt.as_mut() {
        Some(p) => (
            format!("{}: ", p.label),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            Some(&mut p.editor),
        ),
        None if app.mode == Mode::Line => (
            "> ".to_string(),
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
            Some(&mut app.input),
        ),
        None => ("".to_string(), Style::new(), None),
    };
    let Some(editor) = editor else {
        let hint = "CHAR mode: keys go straight to the device. Ctrl-A M returns to line mode.";
        frame.render_widget(
            Paragraph::new(Span::styled(hint, Style::new().fg(Color::DarkGray))),
            area,
        );
        return;
    };
    let label_w = label.width() as u16;
    let avail = area.width.saturating_sub(label_w).max(1) as usize;
    let (text, cursor) = editor.view(avail);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(label, label_style),
            Span::raw(text),
        ])),
        area,
    );
    if !app.show_help {
        frame.set_cursor_position(Position::new(area.x + label_w + cursor as u16, area.y));
    }
    if app.prompt.is_none() && app.mode == Mode::Line {
        draw_completion(frame, app, area, label_w);
    }
}

/// The completion list, opening upwards from the input line, under the word
/// being completed.
fn draw_completion(frame: &mut Frame, app: &mut App, input: Rect, label_w: u16) {
    let x_word = input.x
        + label_w
        + app
            .input
            .column_of(app.completion.as_ref().map_or(0, |c| c.start)) as u16;
    let source = app.completion_source;
    let Some(c) = app.completion.as_mut() else {
        return;
    };
    // Room above the status bar.
    let room = input.y.saturating_sub(1);
    if room < 3 || c.items.is_empty() {
        return;
    }
    let rows = c.items.len().min(10).min(room as usize - 2);
    if c.selected < c.offset {
        c.offset = c.selected;
    } else if c.selected >= c.offset + rows {
        c.offset = c.selected + 1 - rows;
    }
    let typed: usize = app.input.text_before_cursor().chars().skip(c.start).count();
    let item_w = c.items.iter().map(|i| i.width()).max().unwrap_or(0);
    let title = format!(" {}/{} {source} ", c.selected + 1, c.items.len());
    let hint = " ↑↓ Enter Esc ";
    let w = (item_w + 4)
        .max(title.width() + 2)
        .max(hint.width() + 2)
        .min(frame.area().width as usize) as u16;
    let h = rows as u16 + 2;
    let x = x_word
        .saturating_sub(2)
        .min(frame.area().width.saturating_sub(w));
    let rect = Rect::new(x, input.y - 1 - h, w, h);

    let lines: Vec<Line> = c
        .items
        .iter()
        .enumerate()
        .skip(c.offset)
        .take(rows)
        .map(|(i, item)| {
            let selected = i == c.selected;
            let base = if selected {
                Style::new().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::new()
            };
            // The part already typed is bold.
            let split = item
                .char_indices()
                .nth(typed)
                .map_or(item.len(), |(b, _)| b);
            Line::from(vec![
                Span::styled(" ", base),
                Span::styled(item[..split].to_string(), base.add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(
                        "{:<pad$} ",
                        &item[split..],
                        pad = item_w - item[..split].width()
                    ),
                    base,
                ),
            ])
        })
        .collect();
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(title)
        .title_bottom(hint)
        .style(Style::new().bg(Color::Black).fg(Color::White));
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

const HELP_COMMANDS: &[(&str, &str)] = &[
    ("Ctrl-A, then:", ""),
    ("X / Q", "exit"),
    ("Z", "this help"),
    ("M", "LINE / CHAR mode"),
    ("E", "local echo on / off"),
    ("T", "Enter sends CR / LF / CRLF"),
    ("N", "timestamps on / off"),
    ("C", "clear scrollback"),
    ("L", "capture to file on / off"),
    ("P", "change baud rate"),
    ("S", "send hex bytes"),
    ("F", "send break"),
    ("D / R", "toggle DTR / RTS"),
    ("O", "mouse capture on / off"),
    ("A", "send a literal Ctrl-A"),
];

const HELP_KEYS: &[(&str, &str)] = &[
    ("Scrolling", ""),
    ("Wheel, PgUp/PgDn", "scroll output"),
    ("Shift-Up / Down", "one row"),
    ("Shift-Home / End", "top / bottom"),
    ("Esc", "clear input / bottom"),
    ("", ""),
    ("LINE mode", ""),
    ("Enter", "send line + ending"),
    ("Up / Down", "input history"),
    ("Tab", "complete; ↑↓ pick"),
    ("Ctrl-U K W E", "edit the line"),
    ("other Ctrl keys", "sent at once"),
];

fn help_column(entries: &[(&str, &str)]) -> (Vec<Line<'static>>, usize) {
    let key_w = entries
        .iter()
        .filter(|(_, d)| !d.is_empty())
        .map(|(k, _)| k.width())
        .max()
        .unwrap_or(0);
    let lines: Vec<Line> = entries
        .iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::from(Span::styled(
                    k.to_string(),
                    Style::new().add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!(" {k:<key_w$}  "), Style::new().fg(Color::Yellow)),
                    Span::raw(d.to_string()),
                ])
            }
        })
        .collect();
    let width = lines.iter().map(|l| l.width()).max().unwrap_or(0);
    (lines, width)
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let (left, lw) = help_column(HELP_COMMANDS);
    let (right, rw) = help_column(HELP_KEYS);
    let gap = 3;
    let side_by_side = (lw + gap + rw + 4) as u16 <= area.width;
    let (w, h) = if side_by_side {
        (lw + gap + rw + 4, left.len().max(right.len()) + 2)
    } else {
        (lw.max(rw) + 4, left.len() + right.len() + 3)
    };
    let (w, h) = ((w as u16).min(area.width), (h as u16).min(area.height));
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" slickom help - any key closes ")
        .style(Style::new().bg(Color::Black).fg(Color::White));
    let inner = block.inner(rect).inner(Margin::new(1, 0));
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    if side_by_side {
        let [l, _, r] = Layout::horizontal([
            Constraint::Length(lw as u16),
            Constraint::Length(gap as u16),
            Constraint::Min(0),
        ])
        .areas(inner);
        frame.render_widget(Paragraph::new(left), l);
        frame.render_widget(Paragraph::new(right), r);
    } else {
        let mut lines = left;
        lines.push(Line::default());
        lines.extend(right);
        frame.render_widget(Paragraph::new(lines), inner);
    }
}
