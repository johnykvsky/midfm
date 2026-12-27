//! Drawing.

use std::sync::atomic::Ordering;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Dialog, ModeDialog, Purpose};
use crate::input::Input;
use crate::listing::{
    Entry, Kind, SortBy, date_text, fit, mode_text, printable, size_text, split_extension,
};
use crate::ops::{Job, Transfer};
use crate::theme::Theme;
use crate::viewer::{Row, Viewer};

const HELP_TITLE: &str = concat!("midrust ", env!("CARGO_PKG_VERSION"), " - help");
const HELP: &str = "\
Up Down PgUp PgDn Home End   move
Right, Enter                 open folder; Enter opens files
Left, Backspace              folder above
Ctrl+D                       bookmarks
Space, Insert, Shift+Up/Down mark; Ctrl+A all, Esc none
+  -  *                      mark, unmark by pattern; invert
/                            find a name here
c   path to the clipboard    ,   settings folder

F2  r   rename               F3  v   view
F4  e   edit                 F5  C   copy to a path
F6  M   move to a path       F7  n   new folder
F8  d   move to trash        Shift+F8  D   delete forever
F9  m   permissions          F10 q   quit

y  Ctrl+C  copy              x  Ctrl+X  cut
p  Ctrl+V  paste             Ctrl+U  extract archive
Ctrl+H  hidden files         s  sort by   S  reverse
:  run a command ($f is the current file, \"$@\" the marked)
!  Ctrl+O  shell here        ~  home      R  reload

Viewer: / search, n N next and previous, w wrap, h hex";

const LIST_KEYS: [&str; 10] = [
    "Help", "Rename", "View", "Edit", "Copy", "Move", "Folder", "Delete", "Rights", "Quit",
];
const VIEWER_KEYS: [&str; 10] = [
    "", "Wrap", "Close", "Hex", "", "", "Search", "", "", "Close",
];

/// Longer "extensions" are more likely a part of the name.
const EXTENSION: usize = 8;

pub fn draw(frame: &mut Frame, app: &mut App) {
    if frame.area().width < 20 || frame.area().height < 6 {
        frame.render_widget(Paragraph::new("Window too small"), frame.area());
        return;
    }
    let theme = &app.config.theme();
    let [header, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let mut failure = None;
    if let Some((name, viewer)) = &mut app.viewer {
        if let Err(e) = draw_viewer(frame, theme, header, body, name, viewer) {
            failure = Some(e.to_string());
        }
        draw_keys(frame, theme, keys, &VIEWER_KEYS);
    } else {
        draw_header(frame, theme, header, app);
        draw_list(frame, theme, body, app);
        draw_keys(frame, theme, keys, &LIST_KEYS);
    }
    if let Some(e) = failure {
        app.viewer = None;
        app.message("Cannot read the file", e);
    }

    let text = match &app.viewer {
        Some((_, viewer)) if viewer.is_searching() => "Searching... Esc stops".into(),
        Some(_) => app.status.clone(),
        None => app.summary(),
    };
    if let Some(Dialog::Find { input, .. }) = &app.dialog {
        draw_find(frame, theme, status, input, &app.status);
    } else {
        frame.render_widget(fit(&text, status.width.into()), status);
    }

    if let Some(dialog) = &app.dialog {
        draw_dialog(frame, theme, dialog);
    } else if let Some(job) = &app.job {
        draw_job(frame, theme, job);
    }
}

fn draw_find(frame: &mut Frame, theme: &Theme, area: Rect, input: &Input, problem: &str) {
    const LABEL: &str = "Find: ";
    let note = if problem.is_empty() {
        "Down Up  next, previous    Enter  done    Esc  back"
    } else {
        problem
    };
    let line = Line::from(vec![
        Span::raw(LABEL).bold(),
        Span::raw(printable(&input.text())),
        Span::raw("    "),
        Span::raw(note).fg(theme.hint),
    ]);
    frame.render_widget(line, area);
    let cursor = (LABEL.len() + input.before_cursor().width()) as u16;
    let x = area.x + cursor.min(area.width.saturating_sub(1));
    frame.set_cursor_position(Position::new(x, area.y));
}

fn draw_header(frame: &mut Frame, theme: &Theme, area: Rect, app: &App) {
    let mut right = String::new();
    if let Some((kind, paths)) = &app.clipboard {
        let what = if *kind == Transfer::Copy {
            "copy"
        } else {
            "cut"
        };
        right.push_str(&format!(" [{what}: {}]", paths.len()));
    }
    if app.config.show_hidden {
        right.push_str(" [hidden]");
    }
    let width = usize::from(area.width).saturating_sub(right.width() + 1);
    let path = printable(&app.folder.to_string_lossy());
    let line = Line::from(vec![
        Span::raw(" "),
        Span::raw(fit_left(&path, width)).bold(),
        Span::raw(right),
    ]);
    frame.render_widget(Paragraph::new(line).style(theme.strip()), area);
}

/// Like `fit`, but keeps the end, which says more in a path.
fn fit_left(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut start = text.len();
    for (i, _) in text.char_indices().rev() {
        if text[i..].width() + 1 > width {
            break;
        }
        start = i;
    }
    format!("…{}", &text[start..])
}

fn draw_list(frame: &mut Frame, theme: &Theme, area: Rect, app: &mut App) {
    let [titles, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    app.scroll(list.height.into());

    let width = usize::from(area.width);
    // The columns that matter least go first when there is little space.
    let show_date = width >= 45;
    let show_mode = width >= 60;
    let show_extension = app.config.extension_column && width >= 60;
    let columns = |name: String, extension: &str, size: &str, date: &str, mode: &str| {
        let taken = 11
            + if show_extension { EXTENSION + 1 } else { 0 }
            + if show_date { 18 } else { 0 }
            + if show_mode { 12 } else { 0 };
        let room = width.saturating_sub(taken);
        let name = fit(&name, room);
        let pad = room.saturating_sub(name.width());
        let mut text = format!("{name}{:pad$}", "");
        if show_extension {
            let pad = EXTENSION.saturating_sub(extension.width());
            text.push_str(&format!(" {extension}{:pad$}", ""));
        }
        text.push_str(&format!(" {size:>9}"));
        if show_date {
            text.push_str(&format!("  {date:16}"));
        }
        if show_mode {
            text.push_str(&format!("  {mode:10}"));
        }
        text
    };

    let by = app.config.sort_by;
    let arrow = if app.config.sort_reverse {
        "↑"
    } else {
        "↓"
    };
    let title = |text: &str, sorts: SortBy| {
        let extension = by == SortBy::Extension && sorts == SortBy::Name && !show_extension;
        if extension {
            format!("{text} (by extension {arrow})")
        } else if by == sorts {
            format!("{text} {arrow}")
        } else {
            text.to_owned()
        }
    };
    let text = columns(
        format!("  {}", title("Name", SortBy::Name)),
        &title("Ext", SortBy::Extension),
        &title("Size", SortBy::Size),
        &title("Modified", SortBy::Date),
        "Rights",
    );
    frame.render_widget(Paragraph::new(text).fg(theme.hint), titles);

    let shown = app.entries.iter().enumerate().skip(app.offset);
    let lines: Vec<Line> = shown
        .take(list.height.into())
        .map(|(i, entry)| {
            if entry.is_parent() {
                let mut style = entry_style(theme, entry);
                if i == app.cursor {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                return Line::styled(columns("  ..".into(), "", "", "", ""), style);
            }
            let marked = app.marks.contains(&entry.name);
            let mark = if marked { '*' } else { ' ' };
            let name = printable(&entry.name.to_string_lossy());
            let slash = if entry.is_folder() { "/" } else { "" };
            let unreadable = entry.kind == Kind::Unreadable;
            let size = if entry.is_folder() || unreadable {
                String::new()
            } else {
                size_text(entry.size)
            };
            let split = split_extension(&name).filter(|(_, extension)| {
                show_extension && !entry.is_folder() && extension.width() <= EXTENSION
            });
            let (name, extension) = split.unwrap_or((&name, ""));
            let text = columns(
                format!("{mark} {name}{slash}"),
                extension,
                &size,
                &date_text(entry.modified),
                &if unreadable {
                    "?".into()
                } else {
                    mode_text(entry.mode)
                },
            );
            let mut style = entry_style(theme, entry);
            if marked {
                style = theme.marked();
            }
            if i == app.cursor {
                style = style.add_modifier(Modifier::REVERSED);
            }
            Line::styled(text, style)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), list);
}

fn entry_style(theme: &Theme, entry: &Entry) -> Style {
    let style = Style::new();
    match entry.kind {
        Kind::BrokenLink | Kind::Unreadable => style.fg(theme.error),
        Kind::Folder | Kind::Parent => style.fg(theme.folder).bold(),
        Kind::Special => style.fg(theme.special),
        Kind::File if entry.link.is_some() => style.fg(theme.link),
        Kind::File if entry.is_executable() => style.fg(theme.program),
        Kind::File => style,
    }
}

fn draw_keys(frame: &mut Frame, theme: &Theme, area: Rect, labels: &[&str; 10]) {
    let cells = Layout::horizontal([Constraint::Ratio(1, 10); 10]).split(area);
    for (i, (label, cell)) in labels.iter().zip(cells.iter()).enumerate() {
        let number = format!("{}", i + 1);
        let room = usize::from(cell.width).saturating_sub(number.len() + 1);
        let label: String = label.chars().take(room).collect();
        let line = Line::from(vec![
            Span::raw(number).bold(),
            Span::styled(format!("{label:room$}"), theme.strip()),
        ]);
        frame.render_widget(line, *cell);
    }
}

fn draw_viewer(
    frame: &mut Frame,
    theme: &Theme,
    header: Rect,
    body: Rect,
    name: &str,
    viewer: &mut Viewer,
) -> std::io::Result<()> {
    viewer.update(body.width.into(), body.height.into())?;
    let rows = viewer.visible()?;
    let how = match (viewer.hex, viewer.wrap) {
        (true, _) => "hex",
        (false, true) => "wrap",
        (false, false) => "no wrap",
    };
    let right = format!(
        "  {how}  {}  {}% ",
        size_text(viewer.len),
        viewer.percent(&rows)
    );
    let width = usize::from(header.width).saturating_sub(right.width() + 1);
    let name = fit(name, width);
    let pad = width.saturating_sub(name.width());
    let title = format!(" {name}{:pad$}{right}", "");
    frame.render_widget(Paragraph::new(title).style(theme.strip()), header);

    let lines: Vec<Line> = rows.iter().map(|r| viewer_line(theme, r, viewer)).collect();
    frame.render_widget(Paragraph::new(lines), body);
    Ok(())
}

fn viewer_line(theme: &Theme, row: &Row, viewer: &Viewer) -> Line<'static> {
    let found = viewer.found.map_or(0..0, |(at, len)| at..at + len);
    let mut spans: Vec<Span> = Vec::new();
    let mut text = String::new();
    let mut lit = false;
    let mut column = 0;
    let mut flush = |text: &mut String, lit: bool| {
        if !text.is_empty() {
            let style = if lit { theme.found() } else { Style::new() };
            spans.push(Span::styled(std::mem::take(text), style));
        }
    };
    for glyph in &row.glyphs {
        let at = column;
        column += glyph.width;
        if at < viewer.left {
            continue;
        }
        if found.contains(&glyph.at) != lit {
            flush(&mut text, lit);
            lit = !lit;
        }
        text.push(glyph.char);
    }
    flush(&mut text, lit);
    Line::from(spans)
}

/// A box in the middle. Returns the space inside.
fn window(frame: &mut Frame, title: &str, width: u16, height: u16, color: Color) -> Rect {
    let area = frame.area();
    let area = area.centered(
        Constraint::Length((width + 4).min(area.width)),
        Constraint::Length((height + 2).min(area.height)),
    );
    let title = fit(title, usize::from(area.width).saturating_sub(4));
    let block = Block::bordered()
        .title(format!(" {title} "))
        .border_style(Style::new().fg(color))
        .padding(ratatui::widgets::Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inner
}

fn draw_text(frame: &mut Frame, title: &str, text: &str, color: Color) {
    let longest = text.lines().map(UnicodeWidthStr::width).max().unwrap_or(0);
    let width = longest.max(title.width() + 2).clamp(30, 76);
    let room = width
        .min(usize::from(frame.area().width).saturating_sub(4))
        .max(1);
    // Long words can need more rows than this division says.
    let rows = |l: &str| l.width().div_ceil(room).max(1) + usize::from(l.width() > room);
    let height: usize = text.lines().map(rows).sum();
    let inner = window(frame, title, width as u16, height as u16, color);
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
}

fn draw_dialog(frame: &mut Frame, theme: &Theme, dialog: &Dialog) {
    match dialog {
        // In the status line.
        Dialog::Find { .. } => {}
        Dialog::Help => draw_text(frame, HELP_TITLE, HELP, theme.border),
        Dialog::Bookmarks { folders, cursor } => draw_bookmarks(frame, theme, folders, *cursor),
        Dialog::Quit => draw_text(
            frame,
            "Quit midrust?",
            "Enter  quit    Esc  cancel",
            theme.warning,
        ),
        Dialog::Message { title, text } => {
            let text: Vec<String> = text.lines().map(printable).collect();
            let text = format!("{}\n\nEnter  close", text.join("\n"));
            draw_text(frame, title, &text, theme.error);
        }
        Dialog::Input {
            purpose,
            title,
            input,
            error,
        } => draw_input(frame, theme, *purpose, title, input, error.as_deref()),
        Dialog::Remove { items, forever } => {
            const SHOWN: usize = 8;
            let mut text = String::new();
            for item in items.iter().take(SHOWN) {
                let name = item.path.file_name().unwrap_or_default();
                text.push_str(&fit(&printable(&name.to_string_lossy()), 70));
                text.push('\n');
            }
            if items.len() > SHOWN {
                text.push_str(&format!("... and {} more\n", items.len() - SHOWN));
            }
            if *forever {
                text.push_str("\nThis cannot be undone.\n\ny  delete    Esc  cancel");
                draw_text(frame, "Delete forever?", &text, theme.error);
            } else {
                text.push_str("\nEnter  move to trash    Esc  cancel");
                draw_text(frame, "Move to trash?", &text, theme.warning);
            }
        }
        Dialog::Mode(mode) => draw_mode(frame, theme, mode),
        Dialog::Conflict { path, details, .. } => {
            let [old, new] = details;
            let path = printable(&path.to_string_lossy());
            let text = format!(
                "{path}\n\nexisting  {old}\nnew       {new}\n\no  overwrite    a  overwrite all\ns  skip         k  skip all\nEsc  cancel"
            );
            draw_text(frame, "Already exists", &text, theme.warning);
        }
    }
}

fn draw_bookmarks(frame: &mut Frame, theme: &Theme, folders: &[String], cursor: usize) {
    let height = folders.len() as u16 + 2;
    let inner = window(frame, "Bookmarks", 60, height, theme.border);
    let width = usize::from(inner.width);
    let mut lines: Vec<Line> = Vec::new();
    for (i, folder) in folders.iter().enumerate() {
        let text = fit_left(&printable(folder), width);
        let pad = width.saturating_sub(text.width());
        let line = Line::raw(format!("{text}{:pad$}", ""));
        lines.push(if i == cursor { line.reversed() } else { line });
    }
    lines.push(Line::default());
    lines.push(Line::raw("Enter  go there    Esc  cancel").fg(theme.hint));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_input(
    frame: &mut Frame,
    theme: &Theme,
    purpose: Purpose,
    title: &str,
    input: &Input,
    error: Option<&str>,
) {
    let inner = window(frame, title, 70, 2, theme.border);
    let [field, note] = Layout::vertical([Constraint::Length(1); 2]).areas(inner);
    let cursor = input.before_cursor().width() as u16;
    // Scrolls so that the cursor stays visible.
    let hidden = (cursor + 1).saturating_sub(field.width);
    let text = printable(&input.text());
    frame.render_widget(Paragraph::new(text).scroll((0, hidden)), field);
    frame.set_cursor_position(Position::new(field.x + cursor - hidden, field.y));
    let hint = match (error, purpose) {
        (Some(e), _) => Span::raw(printable(e)).fg(theme.error),
        (None, Purpose::Command) => {
            Span::raw("Up: earlier commands, cd changes folder").fg(theme.hint)
        }
        (None, _) => Span::raw("Enter  OK    Esc  cancel").fg(theme.hint),
    };
    frame.render_widget(hint, note);
}

fn draw_mode(frame: &mut Frame, theme: &Theme, dialog: &ModeDialog) {
    let title = match dialog.paths.as_slice() {
        [one] => {
            let name = one.file_name().unwrap_or_default().to_string_lossy();
            format!("Permissions: {}", printable(&name))
        }
        many => format!("The same permissions for all {} items", many.len()),
    };
    const ROWS: [(&str, [&str; 3]); 4] = [
        ("Owner", ["read", "write", "execute"]),
        ("Group", ["read", "write", "execute"]),
        ("Others", ["read", "write", "execute"]),
        ("Special", ["setuid", "setgid", "sticky"]),
    ];
    let mut lines = Vec::new();
    for (row, (who, names)) in (0..).zip(ROWS) {
        let mut spans = vec![Span::raw(format!("{who:9}"))];
        for (column, name) in (0..).zip(names) {
            let on = dialog.mode & ModeDialog::bit(row, column) != 0;
            let cell = Span::raw(format!("[{}] {name:8}", if on { 'x' } else { ' ' }));
            let here = (row, column) == (dialog.row, dialog.column);
            spans.push(if here { cell.reversed() } else { cell });
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    let text = &mode_text(dialog.mode)[1..];
    lines.push(Line::from(vec![
        Span::raw(format!("{:04o}", dialog.mode)).bold(),
        Span::raw(format!("  {text}")),
    ]));
    lines.push(
        Line::raw("Space  change    0-7  type a number    Enter  set    Esc  cancel")
            .fg(theme.hint),
    );
    let inner = window(frame, &title, 66, lines.len() as u16, theme.border);
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_job(frame: &mut Frame, theme: &Theme, job: &Job) {
    let inner = window(frame, job.title, 60, 3, theme.border);
    let done = job.progress.done.load(Ordering::Relaxed);
    let total = job.progress.total.load(Ordering::Relaxed);
    let current = job.progress.current.lock().map(|c| c.clone());
    let current = printable(&current.unwrap_or_default());
    let width = usize::from(inner.width);
    let bar = if total > 0 {
        let share = (done as f64 / total as f64).min(1.0);
        let text = format!(" {:3.0}%  {}", share * 100.0, size_text(total));
        let room = width.saturating_sub(text.width());
        let full = (room as f64 * share) as usize;
        format!("{}{}{text}", "█".repeat(full), "░".repeat(room - full))
    } else {
        "Working...".into()
    };
    let hint = if job.progress.cancel.load(Ordering::Relaxed) {
        "Stopping..."
    } else {
        "Esc  cancel"
    };
    let lines = vec![
        Line::raw(fit_left(&current, width)),
        Line::raw(bar),
        Line::raw(hint).fg(theme.hint),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}
