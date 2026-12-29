//! State of the app and what each key does. Drawing is in `ui`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, SystemTime};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::archive;
use crate::config::{self, Config};
use crate::input::Input;
use crate::listing::{self, Entry, Kind, printable, size_text};
use crate::ops::{self, Answer, Item, Job, Message, Report, Task, Transfer};
use crate::viewer::Viewer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Rename,
    NewFolder,
    CopyTo,
    MoveTo,
    Command,
    Search,
    Extract,
    Mark,
    Unmark,
}

#[derive(Debug)]
pub enum Dialog {
    Help,
    Quit,
    Bookmarks {
        folders: Vec<String>,
        cursor: usize,
    },
    Message {
        title: String,
        text: String,
    },
    Input {
        purpose: Purpose,
        title: String,
        input: Input,
        error: Option<String>,
    },
    Remove {
        items: Vec<Item>,
        forever: bool,
    },
    Mode(ModeDialog),
    Conflict {
        path: PathBuf,
        /// Size and date of the existing file and of the new one.
        details: [String; 2],
        reply: Sender<Answer>,
    },
    /// Jumps to a name while it is typed. Shown in the status line.
    Find {
        input: Input,
        /// Esc goes back here.
        start: usize,
    },
}

#[derive(Debug)]
pub struct ModeDialog {
    pub paths: Vec<PathBuf>,
    pub mode: u32,
    /// Bit under the cursor: row (owner, group, others, special) and column.
    pub row: u32,
    pub column: u32,
    /// Octal digits typed so far.
    pub typed: String,
}

impl ModeDialog {
    pub fn bit(row: u32, column: u32) -> u32 {
        let shift = if row == 3 { 9 } else { 6 - 3 * row };
        (4 >> column) << shift
    }
}

/// A program that takes over the terminal.
#[derive(Debug)]
pub struct External {
    pub command: Command,
    /// Leave its output on screen until Enter.
    pub pause: bool,
}

#[derive(Debug)]
pub enum Action {
    Quit,
    Run(Box<External>),
    /// To the clipboard of the system.
    CopyText(Vec<u8>),
}

#[derive(Debug)]
pub struct App {
    pub folder: PathBuf,
    pub entries: Vec<Entry>,
    pub cursor: usize,
    /// First entry on screen.
    pub offset: usize,
    /// Rows for entries, set while drawing.
    pub height: usize,
    pub marks: HashSet<OsString>,
    /// Changes with the keys; the file only holds the start values.
    pub config: Config,
    pub clipboard: Option<(Transfer, Vec<PathBuf>)>,
    pub dialog: Option<Dialog>,
    pub viewer: Option<(String, Viewer)>,
    pub job: Option<Job>,
    pub status: String,
    history: Vec<String>,
    history_at: usize,
    /// To notice changes made by other programs.
    folder_time: Option<SystemTime>,
    notices: (Sender<String>, Receiver<String>),
}

impl App {
    pub fn new(folder: PathBuf, config: Config) -> io::Result<Self> {
        let mut app = Self {
            folder: PathBuf::new(),
            entries: Vec::new(),
            cursor: 0,
            offset: 0,
            height: 20,
            marks: HashSet::new(),
            config,
            clipboard: None,
            dialog: None,
            viewer: None,
            job: None,
            status: String::new(),
            history: Vec::new(),
            history_at: 0,
            folder_time: None,
            notices: channel(),
        };
        app.enter(folder, None)?;
        Ok(app)
    }

    pub fn message(&mut self, title: &str, text: impl Into<String>) {
        self.dialog = Some(Dialog::Message {
            title: title.into(),
            text: text.into(),
        });
    }

    /// The entry that keys act on. Never `..`: nothing may delete, move or
    /// change the folder above.
    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.cursor).filter(|e| !e.is_parent())
    }

    fn on_parent(&self) -> bool {
        self.entries.get(self.cursor).is_some_and(Entry::is_parent)
    }

    /// Everything but `..`.
    fn real_entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| !e.is_parent())
    }

    fn path_of(&self, entry: &Entry) -> PathBuf {
        self.folder.join(&entry.name)
    }

    /// The marked entries, or the one under the cursor.
    fn chosen(&self) -> Vec<&Entry> {
        if self.marks.is_empty() {
            return self.current().into_iter().collect();
        }
        let marked = |e: &&Entry| self.marks.contains(&e.name);
        self.real_entries().filter(marked).collect()
    }

    fn chosen_paths(&self) -> Vec<PathBuf> {
        self.chosen().iter().map(|e| self.path_of(e)).collect()
    }

    // ---- The list ----

    /// Changes nothing if the folder cannot be read.
    fn enter(&mut self, folder: PathBuf, select: Option<&OsStr>) -> io::Result<()> {
        // Before reading: a change in between is then noticed later.
        let time = fs::metadata(&folder)?.modified().ok();
        self.entries = listing::read_folder(&folder, self.config.show_hidden)?;
        if folder.parent().is_some() {
            self.entries.push(Entry::parent());
        }
        self.folder_time = time;
        if self.folder != folder {
            self.folder = folder;
            self.marks.clear();
            self.offset = 0;
        }
        let names: HashSet<&OsString> = self.entries.iter().map(|e| &e.name).collect();
        // Never act on something that is not in the list.
        self.marks.retain(|name| names.contains(name));
        // Not on `..`, or Enter twice would lead in and out again.
        let first = usize::from(self.entries.len() > 1 && self.folder.parent().is_some());
        self.cursor = first;
        self.sort(select);
        Ok(())
    }

    fn sort(&mut self, select: Option<&OsStr>) {
        let c = &self.config;
        listing::sort(
            &mut self.entries,
            c.sort_by,
            c.sort_reverse,
            c.folders_first,
        );
        if let Some(i) = select.and_then(|s| self.entries.iter().position(|e| e.name == s)) {
            self.cursor = i;
        }
    }

    pub fn reload(&mut self, select: Option<&OsStr>) {
        let old = self.cursor;
        let current = self.current().map(|e| e.name.clone());
        let wanted = select.or(current.as_deref()).map(OsStr::to_owned);
        let start = self.folder.clone();
        let mut folder = start.clone();
        loop {
            match self.enter(folder.clone(), wanted.as_deref()) {
                Ok(()) => break,
                Err(e) => {
                    self.status = format!("{}: {e}", folder.display());
                    // It may have been deleted: show what is left.
                    if !folder.pop() {
                        self.entries.clear();
                        return;
                    }
                }
            }
        }
        let found = wanted.is_some() && self.current().map(|e| &e.name) == wanted.as_ref();
        if !found && start == self.folder {
            self.cursor = old.min(self.entries.len().saturating_sub(1));
        }
    }

    fn open_folder(&mut self, folder: PathBuf, select: Option<&OsStr>) {
        if let Err(e) = self.enter(folder.clone(), select) {
            self.status = format!("{}: {e}", folder.display());
        }
    }

    /// Opens its folder with the cursor on the file.
    fn show_file(&mut self, path: &Path) {
        if let Some(folder) = path.parent() {
            self.open_folder(folder.to_path_buf(), path.file_name());
        }
    }

    fn go_up(&mut self) {
        if let Some(parent) = self.folder.parent().map(Path::to_path_buf) {
            let from = self.folder.file_name().map(OsStr::to_owned);
            self.open_folder(parent, from.as_deref());
        }
    }

    fn move_cursor(&mut self, by: isize) {
        let last = self.entries.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(by).min(last);
    }

    /// Keeps the cursor on screen. Called before drawing.
    pub fn scroll(&mut self, height: usize) {
        self.height = height.max(1);
        self.offset = self
            .offset
            .min(self.entries.len().saturating_sub(self.height))
            .min(self.cursor)
            .max((self.cursor + 1).saturating_sub(self.height));
    }

    // ---- Keys ----

    pub fn key(&mut self, key: KeyEvent) -> Option<Action> {
        if self.dialog.is_some() {
            return self.dialog_key(key);
        }
        if let Some(job) = &self.job {
            if key.code == KeyCode::Esc {
                job.progress.cancel.store(true, Ordering::Relaxed);
            }
            return None;
        }
        self.status.clear();
        if self.viewer.is_some() {
            if let Err(e) = self.viewer_key(key) {
                self.viewer = None;
                self.message("Cannot read the file", e.to_string());
            }
            return None;
        }
        self.list_key(key)
    }

    pub fn paste(&mut self, text: &str) {
        match &mut self.dialog {
            Some(Dialog::Input { input, .. }) => input.insert(text),
            Some(Dialog::Find { input, .. }) => {
                input.insert(text);
                let text = input.text();
                self.find(&text);
            }
            _ => {}
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Option<Action> {
        let page = self.height.saturating_sub(1).max(1).cast_signed();
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => self.take(Transfer::Copy),
                KeyCode::Char('x') => self.take(Transfer::Move),
                KeyCode::Char('v') => self.put(),
                KeyCode::Char('a') => self.mark_all(),
                KeyCode::Char('o') => return Some(self.shell()),
                KeyCode::Char('h') => {
                    self.config.show_hidden = !self.config.show_hidden;
                    self.reload(None);
                }
                KeyCode::Char('u') => self.ask_extract(),
                KeyCode::Char('d') => self.ask_bookmark(),
                _ => {}
            }
            return None;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up if shift => self.mark_and_move(-1),
            KeyCode::Down if shift => self.mark_and_move(1),
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-page),
            KeyCode::PageDown => self.move_cursor(page),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.move_cursor(isize::MAX),
            KeyCode::Left | KeyCode::Backspace => self.go_up(),
            KeyCode::Right | KeyCode::Enter if self.on_parent() => self.go_up(),
            KeyCode::Right | KeyCode::Enter => {
                if let Some(entry) = self.current() {
                    let path = self.path_of(entry);
                    if entry.is_folder() {
                        self.open_folder(path, None);
                    } else if key.code == KeyCode::Enter {
                        self.open_with_default(&path);
                    }
                }
            }
            KeyCode::Char(' ') | KeyCode::Insert => {
                self.flip_mark();
                if self.config.mark_moves_down {
                    self.move_cursor(1);
                }
            }
            KeyCode::Esc => self.marks.clear(),
            KeyCode::F(1) | KeyCode::Char('?') => self.dialog = Some(Dialog::Help),
            KeyCode::F(2) | KeyCode::Char('r') => self.ask_rename(),
            KeyCode::F(3) | KeyCode::Char('v') => self.view(),
            KeyCode::F(4) | KeyCode::Char('e') => return self.edit(),
            KeyCode::F(5) | KeyCode::Char('C') => self.ask_destination(Purpose::CopyTo),
            KeyCode::F(6) | KeyCode::Char('M') => self.ask_destination(Purpose::MoveTo),
            KeyCode::F(7) | KeyCode::Char('n') => {
                self.ask(Purpose::NewFolder, "New folder", Input::default());
            }
            // Older terminals send F20 for Shift+F8.
            KeyCode::F(20) | KeyCode::Char('D') => self.ask_remove(true),
            KeyCode::F(8) | KeyCode::Delete => self.ask_remove(shift),
            KeyCode::Char('d') => self.ask_remove(false),
            KeyCode::F(9) | KeyCode::Char('m') => self.ask_mode(),
            KeyCode::F(10) | KeyCode::Char('q') => self.dialog = Some(Dialog::Quit),
            KeyCode::Char('c') => return self.copy_path(),
            KeyCode::Char('y') => self.take(Transfer::Copy),
            KeyCode::Char('x') => self.take(Transfer::Move),
            KeyCode::Char('p') => self.put(),
            KeyCode::Char('s') => {
                self.config.sort_by = self.config.sort_by.next();
                self.sort_again();
            }
            KeyCode::Char('S') => {
                self.config.sort_reverse = !self.config.sort_reverse;
                self.sort_again();
            }
            KeyCode::Char('R') => self.reload(None),
            KeyCode::Char(',') => {
                if let Some(path) = config::path() {
                    self.show_file(&path);
                }
            }
            KeyCode::Char('~') => {
                if let Some(home) = config::home() {
                    self.open_folder(home, None);
                }
            }
            KeyCode::Char('/') => {
                self.dialog = Some(Dialog::Find {
                    input: Input::default(),
                    start: self.cursor,
                });
            }
            KeyCode::Char('*') => {
                let all = self.real_entries().map(|e| e.name.clone());
                self.marks = all.filter(|n| !self.marks.contains(n)).collect();
            }
            KeyCode::Char('+') => {
                self.ask(Purpose::Mark, "Mark, for example *.jpg", Input::new("*"));
            }
            KeyCode::Char('-') => {
                self.ask(
                    Purpose::Unmark,
                    "Unmark, for example *.jpg",
                    Input::new("*"),
                );
            }
            KeyCode::Char(':') => {
                self.history_at = self.history.len();
                self.ask(Purpose::Command, "Run a command here", Input::default());
            }
            KeyCode::Char('!') => return Some(self.shell()),
            _ => {}
        }
        None
    }

    fn sort_again(&mut self) {
        let current = self.current().map(|e| e.name.clone());
        self.sort(current.as_deref());
    }

    /// Prefers names that start with the text.
    fn find(&mut self, text: &str) {
        let text = text.to_lowercase();
        if text.is_empty() {
            return;
        }
        let position = |test: &dyn Fn(&Entry) -> bool| {
            self.entries.iter().position(|e| !e.is_parent() && test(e))
        };
        let found =
            position(&|e| e.starts_with(&text)).or_else(|| position(&|e| e.contains(&text)));
        match found {
            Some(i) => self.cursor = i,
            None => self.status = "not found".into(),
        }
    }

    /// The next or previous name with the text, starting again at the end.
    fn find_next(&mut self, text: &str, forward: bool) {
        let text = text.to_lowercase();
        let count = self.entries.len();
        for step in 1..=count {
            let step = if forward { step } else { count - step };
            let i = (self.cursor + step) % count;
            if !self.entries[i].is_parent() && self.entries[i].contains(&text) {
                self.cursor = i;
                return;
            }
        }
    }

    fn mark_matching(&mut self, pattern: &str, mark: bool) -> Result<(), String> {
        let matching = self.real_entries().filter(|e| e.matches(pattern));
        let names: Vec<OsString> = matching.map(|e| e.name.clone()).collect();
        if names.is_empty() {
            return Err("no name matches (* is any text, ? one character)".into());
        }
        for name in names {
            if mark {
                self.marks.insert(name);
            } else {
                self.marks.remove(&name);
            }
        }
        Ok(())
    }

    fn flip_mark(&mut self) {
        if let Some(name) = self.current().map(|e| e.name.clone())
            && !self.marks.remove(&name)
        {
            self.marks.insert(name);
        }
    }

    /// At the end of the list the cursor stays, and each press flips the last one.
    fn mark_and_move(&mut self, by: isize) {
        self.flip_mark();
        self.move_cursor(by);
    }

    fn mark_all(&mut self) {
        if self.marks.len() == self.real_entries().count() {
            self.marks.clear();
        } else {
            self.marks = self.real_entries().map(|e| e.name.clone()).collect();
        }
    }

    // ---- Dialogs ----

    fn ask(&mut self, purpose: Purpose, title: &str, input: Input) {
        self.dialog = Some(Dialog::Input {
            purpose,
            title: title.into(),
            input,
            error: None,
        });
    }

    fn ask_bookmark(&mut self) {
        let folders = self.config.bookmarks.clone();
        if folders.is_empty() {
            self.status = "No bookmarks: add them to \"bookmarks\" in the settings".into();
        } else {
            self.dialog = Some(Dialog::Bookmarks { folders, cursor: 0 });
        }
    }

    fn ask_rename(&mut self) {
        let Some(entry) = self.current() else { return };
        match entry.name.to_str() {
            Some(name) => {
                let input = Input::for_rename(name);
                let title = format!("Rename {}", printable(name));
                self.ask(Purpose::Rename, &title, input);
            }
            // Shown with replacement characters, which must not be saved.
            None => self.ask(
                Purpose::Rename,
                "New name (the old one is not valid text)",
                Input::default(),
            ),
        }
    }

    fn ask_destination(&mut self, purpose: Purpose) {
        let chosen = self.chosen();
        let what = match chosen.as_slice() {
            [] => return,
            [one] => printable(&one.name.to_string_lossy()),
            many => format!("{} items", many.len()),
        };
        let verb = if purpose == Purpose::CopyTo {
            "Copy"
        } else {
            "Move"
        };
        let mut start = self.folder.to_string_lossy().into_owned();
        if !start.ends_with('/') {
            start.push('/');
        }
        let title = format!("{verb} {what} to (Tab completes)");
        self.ask(purpose, &title, Input::new(&start));
    }

    fn ask_remove(&mut self, forever: bool) {
        let items: Vec<Item> = self
            .chosen()
            .iter()
            .map(|e| Item {
                path: self.path_of(e),
                id: e.id,
            })
            .collect();
        if !items.is_empty() {
            self.dialog = Some(Dialog::Remove { items, forever });
        }
    }

    fn ask_mode(&mut self) {
        let paths = self.chosen_paths();
        let Some(first) = paths.first() else { return };
        // Of the target, because that is what will change.
        match fs::metadata(first) {
            Ok(meta) => {
                self.dialog = Some(Dialog::Mode(ModeDialog {
                    mode: meta.mode() & 0o7777,
                    paths,
                    row: 0,
                    column: 0,
                    typed: String::new(),
                }));
            }
            Err(e) => self.status = format!("{}: {e}", first.display()),
        }
    }

    fn dialog_key(&mut self, key: KeyEvent) -> Option<Action> {
        let close = matches!(key.code, KeyCode::Esc | KeyCode::F(10));
        match self.dialog.take()? {
            // Any other key keeps them open: it was probably meant for the list.
            dialog @ (Dialog::Help | Dialog::Message { .. }) => {
                let done = matches!(
                    key.code,
                    KeyCode::Enter | KeyCode::Char('q' | ' ' | '?') | KeyCode::F(1)
                );
                if !close && !done {
                    self.dialog = Some(dialog);
                }
            }
            Dialog::Bookmarks {
                folders,
                mut cursor,
            } => {
                let last = folders.len().saturating_sub(1);
                match key.code {
                    KeyCode::Up => cursor = cursor.saturating_sub(1),
                    KeyCode::Down => cursor = (cursor + 1).min(last),
                    KeyCode::Home => cursor = 0,
                    KeyCode::End => cursor = last,
                    KeyCode::Enter => {
                        if let Some(folder) = folders.get(cursor) {
                            self.open_folder(self.resolve(folder), None);
                        }
                        return None;
                    }
                    _ if close => return None,
                    _ => {}
                }
                self.dialog = Some(Dialog::Bookmarks { folders, cursor });
            }
            Dialog::Quit => match key.code {
                KeyCode::Enter | KeyCode::Char('y') => return Some(Action::Quit),
                KeyCode::Char('n') => {}
                _ if close => {}
                _ => self.dialog = Some(Dialog::Quit),
            },
            Dialog::Input {
                purpose,
                title,
                mut input,
                ..
            } => {
                if close {
                    return None;
                }
                if key.code == KeyCode::Enter {
                    let text = input.text();
                    match self.submit(purpose, &text) {
                        Ok(action) => return action,
                        Err(e) => {
                            self.dialog = Some(Dialog::Input {
                                purpose,
                                title,
                                input,
                                error: Some(e),
                            });
                            return None;
                        }
                    }
                }
                match (key.code, purpose) {
                    (KeyCode::Tab, Purpose::CopyTo | Purpose::MoveTo) => {
                        input.complete_folder(|typed| self.resolve(typed));
                    }
                    (KeyCode::Up, Purpose::Command) => {
                        self.history_at = self.history_at.saturating_sub(1);
                        if let Some(old) = self.history.get(self.history_at) {
                            input = Input::new(old);
                        }
                    }
                    (KeyCode::Down, Purpose::Command) => {
                        self.history_at = (self.history_at + 1).min(self.history.len());
                        let next = self.history.get(self.history_at);
                        input = Input::new(next.map_or("", String::as_str));
                    }
                    _ => input.key(key),
                }
                self.dialog = Some(Dialog::Input {
                    purpose,
                    title,
                    input,
                    error: None,
                });
            }
            Dialog::Find { mut input, start } => {
                self.status.clear();
                match key.code {
                    KeyCode::Enter => return None,
                    _ if close => {
                        self.cursor = start.min(self.entries.len().saturating_sub(1));
                        return None;
                    }
                    KeyCode::Down | KeyCode::Tab => self.find_next(&input.text(), true),
                    KeyCode::Up | KeyCode::BackTab => self.find_next(&input.text(), false),
                    _ => {
                        input.key(key);
                        self.find(&input.text());
                    }
                }
                self.dialog = Some(Dialog::Find { input, start });
            }
            Dialog::Remove { items, forever } => {
                // Enter is too easy for something that cannot be undone.
                let yes =
                    key.code == KeyCode::Char('y') || (key.code == KeyCode::Enter && !forever);
                if yes {
                    self.start(if forever {
                        Task::Delete(items)
                    } else {
                        Task::Trash(items)
                    });
                } else if !close && key.code != KeyCode::Char('n') {
                    self.dialog = Some(Dialog::Remove { items, forever });
                }
            }
            Dialog::Mode(mut dialog) => {
                if close {
                    return None;
                }
                match key.code {
                    KeyCode::Enter => {
                        self.set_modes(&dialog);
                        return None;
                    }
                    KeyCode::Up => dialog.row = dialog.row.saturating_sub(1),
                    KeyCode::Down => dialog.row = (dialog.row + 1).min(3),
                    KeyCode::Left => dialog.column = dialog.column.saturating_sub(1),
                    KeyCode::Right => dialog.column = (dialog.column + 1).min(2),
                    KeyCode::Char(' ') => {
                        dialog.mode ^= ModeDialog::bit(dialog.row, dialog.column);
                        dialog.typed.clear();
                    }
                    KeyCode::Char(c @ '0'..='7') => {
                        if dialog.typed.len() == 4 {
                            dialog.typed.clear();
                        }
                        dialog.typed.push(c);
                        dialog.mode = u32::from_str_radix(&dialog.typed, 8).unwrap_or(dialog.mode);
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Mode(dialog));
            }
            Dialog::Conflict {
                path,
                details,
                reply,
            } => {
                let answer = match key.code {
                    KeyCode::Char('o') => Answer::Overwrite,
                    KeyCode::Char('a') => Answer::OverwriteAll,
                    KeyCode::Char('s') => Answer::Skip,
                    KeyCode::Char('k') => Answer::SkipAll,
                    _ if close => Answer::Cancel,
                    _ => {
                        self.dialog = Some(Dialog::Conflict {
                            path,
                            details,
                            reply,
                        });
                        return None;
                    }
                };
                // If the job is gone, `tick` reports it.
                let _ = reply.send(answer);
            }
        }
        None
    }

    /// An error keeps the dialog open.
    fn submit(&mut self, purpose: Purpose, text: &str) -> Result<Option<Action>, String> {
        match purpose {
            Purpose::Rename => {
                let Some(entry) = self.current() else {
                    return Ok(None);
                };
                if entry.name != text {
                    let from = self.path_of(entry);
                    let to = self.folder.join(plain_name(text)?);
                    ops::rename_entry(&from, &to).map_err(name_error)?;
                    self.reload(Some(OsStr::new(text)));
                }
            }
            Purpose::NewFolder => {
                let path = self.folder.join(plain_name(text)?);
                fs::create_dir(path).map_err(name_error)?;
                self.reload(Some(OsStr::new(text)));
            }
            Purpose::CopyTo => self.transfer_to(Transfer::Copy, text)?,
            Purpose::MoveTo => self.transfer_to(Transfer::Move, text)?,
            Purpose::Extract => {
                let Some(entry) = self.current() else {
                    return Ok(None);
                };
                let from = self.path_of(entry);
                let to = self.folder.join(plain_name(text)?);
                if fs::symlink_metadata(&to).is_ok() {
                    return Err("this name already exists".into());
                }
                self.start(Task::Extract(from, to));
            }
            Purpose::Mark => self.mark_matching(text, true)?,
            Purpose::Unmark => self.mark_matching(text, false)?,
            Purpose::Command => return self.run_command(text),
            Purpose::Search => {
                if let Some((_, viewer)) = &mut self.viewer {
                    viewer.start_search(text, true);
                }
            }
        }
        Ok(None)
    }

    // ---- What the keys do ----

    fn take(&mut self, kind: Transfer) {
        let paths = self.chosen_paths();
        if paths.is_empty() {
            return;
        }
        let verb = if kind == Transfer::Copy {
            "copy"
        } else {
            "move"
        };
        self.status = format!(
            "{} ready to {verb}: go to the target folder and press p or Ctrl+V",
            count(paths.len())
        );
        self.clipboard = Some((kind, paths));
        self.marks.clear();
    }

    /// Full paths, one per line. On `..` or in an empty folder: this folder.
    fn copy_path(&mut self) -> Option<Action> {
        let mut paths = self.chosen_paths();
        if paths.is_empty() {
            paths.push(self.folder.clone());
        }
        let bytes: Vec<&[u8]> = paths.iter().map(|p| p.as_os_str().as_bytes()).collect();
        self.status = match paths.as_slice() {
            [one] => format!("Path copied: {}", one.display()),
            many => format!("{} paths copied", many.len()),
        };
        Some(Action::CopyText(bytes.join(&b'\n')))
    }

    fn put(&mut self) {
        let Some((kind, paths)) = self.clipboard.clone() else {
            self.status = "Nothing to paste: press y to copy or x to cut first".into();
            return;
        };
        match self.transfer_into(kind, &paths, &self.folder.clone()) {
            // What was moved is no longer at the old place.
            Ok(()) if kind == Transfer::Move => self.clipboard = None,
            Ok(()) => {}
            Err(e) => self.status = e,
        }
    }

    fn transfer_to(&mut self, kind: Transfer, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("type a destination".into());
        }
        let paths = self.chosen_paths();
        let to = self.resolve(text);
        if to.is_dir() {
            return self.transfer_into(kind, &paths, &to);
        }
        let parent_exists = to.parent().is_some_and(Path::is_dir);
        match <[PathBuf; 1]>::try_from(paths) {
            Ok([from]) if parent_exists && !text.ends_with('/') => {
                self.start(Task::Transfer(kind, vec![(from, to)]));
                Ok(())
            }
            _ => Err("this folder does not exist".into()),
        }
    }

    fn transfer_into(
        &mut self,
        kind: Transfer,
        paths: &[PathBuf],
        folder: &Path,
    ) -> Result<(), String> {
        let id = |p: &Path| fs::metadata(p).ok().map(|m| listing::file_id(&m));
        let target = id(folder);
        let mut items = Vec::new();
        for from in paths {
            let name = from.file_name().ok_or("this has no name")?;
            let mut to = folder.join(name);
            if target.is_some() && from.parent().and_then(id) == target {
                if kind == Transfer::Move {
                    return Err("already in this folder".into());
                }
                to = ops::free_name(&to).map_err(|e| e.to_string())?;
            }
            items.push((from.clone(), to));
        }
        self.start(Task::Transfer(kind, items));
        Ok(())
    }

    fn ask_extract(&mut self) {
        let Some(entry) = self.current() else { return };
        let stem = archive::stem(&entry.name).filter(|_| entry.kind == Kind::File);
        let Some(stem) = stem else {
            self.status = "Not an archive (zip, 7z, rar, tar, tar.gz, tar.xz, ...)".into();
            return;
        };
        let title = format!(
            "Extract {} to folder",
            printable(&entry.name.to_string_lossy())
        );
        // A free name, so that Enter alone always works.
        match ops::free_name(&self.folder.join(stem)) {
            Ok(folder) => {
                let name = folder.file_name().unwrap_or_default().to_string_lossy();
                self.ask(Purpose::Extract, &title, Input::new(&name));
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    fn set_modes(&mut self, dialog: &ModeDialog) {
        let mut errors = Vec::new();
        for path in &dialog.paths {
            if let Err(e) = ops::set_mode(path, dialog.mode) {
                errors.push(format!("{}: {e}", path.display()));
            }
        }
        self.reload(None);
        if errors.is_empty() {
            self.status = format!(
                "Permissions {:03o} set on {}",
                dialog.mode,
                count(dialog.paths.len())
            );
        } else {
            self.show_errors("Permissions not changed", &errors);
        }
    }

    fn view(&mut self) {
        let Some(entry) = self.current() else { return };
        if entry.is_folder() {
            self.status = "This is a folder: Enter opens it".into();
            return;
        }
        let name = printable(&entry.name.to_string_lossy());
        match Viewer::open(&self.path_of(entry)) {
            Ok(viewer) => self.viewer = Some((name, viewer)),
            Err(e) => self.status = format!("{name}: {e}"),
        }
    }

    fn edit(&mut self) -> Option<Action> {
        let entry = self.current()?;
        if entry.kind != Kind::File {
            self.status = "Only files can be edited".into();
            return None;
        }
        // Through the shell, because the setting may contain arguments.
        let mut script = self.config.editor_command();
        script.push(" \"$@\"");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .arg("sh")
            .arg(self.path_of(entry))
            .current_dir(&self.folder);
        Some(Action::Run(Box::new(External {
            command,
            pause: false,
        })))
    }

    fn open_with_default(&mut self, path: &Path) {
        let opener = self.config.opener_command().to_owned();
        let spawned = Command::new("sh")
            .args(["-c", &format!("{opener} \"$@\""), "sh"])
            .arg(path)
            .current_dir(&self.folder)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Ctrl+C or closing the terminal should not end it.
            .process_group(0)
            .spawn();
        let name = printable(&path.file_name().unwrap_or_default().to_string_lossy());
        match spawned {
            Ok(mut child) => {
                self.status = format!("Opening {name}");
                let notices = self.notices.0.clone();
                std::thread::spawn(move || {
                    if let Ok(status) = child.wait()
                        && !status.success()
                    {
                        // Only fails if the app is closed already.
                        let _ = notices.send(format!("{opener} could not open {name} ({status})"));
                    }
                });
            }
            Err(e) => self.status = format!("{opener}: {e}"),
        }
    }

    fn shell(&self) -> Action {
        let mut command = Command::new(user_shell());
        command.current_dir(&self.folder);
        Action::Run(Box::new(External {
            command,
            pause: false,
        }))
    }

    fn run_command(&mut self, text: &str) -> Result<Option<Action>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        if text == "cd" || text.starts_with("cd ") {
            let to = match text[2..].trim() {
                "" => self.resolve("~"),
                // As typed first: quotes and backslashes can be in names too.
                to => Some(self.resolve(to))
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(|| self.resolve(&unquoted(to))),
            };
            self.enter(to, None).map_err(|e| e.to_string())?;
            self.remember(text);
            return Ok(None);
        }
        self.remember(text);
        let mut command = Command::new(command_shell(user_shell()));
        command
            .arg("-c")
            .arg(text)
            .arg("midrust")
            .args(self.chosen().iter().map(|e| argument(&e.name)))
            .current_dir(&self.folder);
        if let Some(entry) = self.current() {
            command.env("f", argument(&entry.name));
        }
        Ok(Some(Action::Run(Box::new(External {
            command,
            pause: true,
        }))))
    }

    fn remember(&mut self, text: &str) {
        if self.history.last().is_none_or(|last| last != text) {
            self.history.push(text.to_owned());
        }
    }

    /// Typed paths: `~`, relative and with `..`.
    fn resolve(&self, text: &str) -> PathBuf {
        let path = match (text.strip_prefix('~'), config::home()) {
            (Some(""), Some(home)) => home,
            (Some(rest), Some(home)) if rest.starts_with('/') => {
                home.join(rest.trim_start_matches('/'))
            }
            _ => self.folder.join(text),
        };
        if path.components().any(|c| c == Component::ParentDir) {
            // Only the system knows what `..` means after a link.
            fs::canonicalize(&path).unwrap_or(path)
        } else {
            // Without a slash at the end.
            path.components().collect()
        }
    }

    fn viewer_key(&mut self, key: KeyEvent) -> io::Result<()> {
        let Some((_, viewer)) = &mut self.viewer else {
            return Ok(());
        };
        if viewer.is_searching() {
            if key.code == KeyCode::Esc {
                viewer.cancel_search();
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Esc | KeyCode::F(3 | 10) | KeyCode::Char('q' | 'v') => self.viewer = None,
            KeyCode::Up => viewer.up(1)?,
            KeyCode::Down | KeyCode::Enter => viewer.down(1)?,
            KeyCode::PageUp => viewer.up(viewer.page())?,
            KeyCode::PageDown | KeyCode::Char(' ') => viewer.down(viewer.page())?,
            KeyCode::Home | KeyCode::Char('g') => viewer.home(),
            KeyCode::End | KeyCode::Char('G') => viewer.end()?,
            KeyCode::Left => viewer.sideways(-8),
            KeyCode::Right => viewer.sideways(8),
            KeyCode::F(2) | KeyCode::Char('w') => viewer.toggle_wrap()?,
            KeyCode::F(4) | KeyCode::Char('h') => viewer.toggle_hex()?,
            KeyCode::F(7) | KeyCode::Char('/') => {
                self.ask(Purpose::Search, "Search", Input::default());
            }
            KeyCode::Char('n') => viewer.start_search("", true),
            KeyCode::Char('N') => viewer.start_search("", false),
            _ => {}
        }
        Ok(())
    }

    // ---- Work in the background ----

    fn start(&mut self, task: Task) {
        match Job::start(task) {
            Ok(job) => self.job = Some(job),
            Err(e) => self.message("Cannot start", e.to_string()),
        }
    }

    /// How long to wait for a key before calling `tick`.
    pub fn patience(&self) -> Duration {
        if self.viewer.as_ref().is_some_and(|(_, v)| v.is_searching()) {
            Duration::ZERO
        } else if self.job.is_some() {
            Duration::from_millis(50)
        } else {
            Duration::from_secs(2)
        }
    }

    pub fn tick(&mut self) {
        if let Ok(notice) = self.notices.1.try_recv() {
            self.status = notice;
        }
        if let Some((_, viewer)) = &mut self.viewer {
            match viewer.search_step() {
                Ok(Some(false)) => self.status = "Not found".into(),
                Ok(_) => {}
                Err(e) => {
                    self.viewer = None;
                    self.message("Cannot read the file", e.to_string());
                }
            }
            return;
        }
        let Some(job) = &self.job else {
            // An open dialog refers to the entry under the cursor.
            if self.dialog.is_none() {
                let time = fs::metadata(&self.folder).and_then(|m| m.modified()).ok();
                if time != self.folder_time {
                    self.reload(None);
                }
            }
            return;
        };
        match job.messages.try_recv() {
            Ok(Message::Conflict { from, to, reply }) => {
                self.dialog = Some(Dialog::Conflict {
                    details: compare(&to, &from),
                    path: to,
                    reply,
                });
            }
            Ok(Message::Done(report)) => {
                let cancelled = job.progress.cancel.load(Ordering::Relaxed);
                let title = job.title;
                self.finish(title, cancelled, &report);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.job = None;
                self.reload(None);
                self.message("Internal error", "The operation stopped unexpectedly.");
            }
        }
    }

    /// Before the app ends for any reason.
    pub fn stop(&mut self) {
        if let Some(job) = self.job.take() {
            job.progress.stop();
        }
    }

    fn finish(&mut self, title: &str, cancelled: bool, report: &Report) {
        self.job = None;
        // What is left stays marked, to try again.
        let left: HashSet<&PathBuf> = report.unfinished.iter().collect();
        self.marks
            .retain(|name| left.contains(&self.folder.join(name)));
        self.reload(report.select.as_deref());
        self.status = format!("{title}: {} done", count(report.done));
        if report.skipped > 0 {
            self.status
                .push_str(&format!(", {} skipped", count(report.skipped)));
        }
        if cancelled {
            self.status.push_str(", cancelled");
        }
        if !report.errors.is_empty() {
            self.show_errors(&format!("{title}: not everything worked"), &report.errors);
        }
    }

    fn show_errors(&mut self, title: &str, errors: &[String]) {
        const SHOWN: usize = 8;
        let mut text = errors[..errors.len().min(SHOWN)].join("\n");
        if errors.len() > SHOWN {
            text.push_str(&format!("\n... and {} more", errors.len() - SHOWN));
        }
        self.message(title, text);
    }

    /// The line below the list.
    pub fn summary(&self) -> String {
        if !self.status.is_empty() {
            return printable(&self.status);
        }
        if !self.marks.is_empty() {
            let chosen = self.chosen();
            let files = chosen.iter().filter(|e| !e.is_folder());
            let size: u64 = files.map(|e| e.size).sum();
            return format!("{} marked, {}", count(self.marks.len()), size_text(size));
        }
        match self.current() {
            Some(Entry {
                link: Some(to),
                name,
                ..
            }) => printable(&format!("{} -> {}", name.display(), to.display())),
            Some(entry) if entry.kind == Kind::Unreadable => {
                let name = entry.name.to_string_lossy();
                format!("{}: cannot be read", printable(&name))
            }
            Some(entry) => printable(&entry.name.to_string_lossy()),
            None if self.real_entries().next().is_some() => "Folder above".into(),
            None => "This folder is empty".into(),
        }
    }
}

/// Size and date of both files, and which one is newer.
fn compare(old: &Path, new: &Path) -> [String; 2] {
    let read = |path| fs::symlink_metadata(path).ok();
    let (old, new) = (read(old), read(new));
    let time = |m: &Option<fs::Metadata>| m.as_ref().and_then(|m| m.modified().ok());
    let (old_time, new_time) = (time(&old), time(&new));
    let text = |meta: &Option<fs::Metadata>, newer: bool| match meta {
        Some(meta) => format!(
            "{:>9}  {}{}",
            size_text(meta.len()),
            listing::date_text(meta.modified().ok()),
            if newer { "  newer" } else { "" }
        ),
        None => "unknown".into(),
    };
    [
        text(&old, old_time > new_time),
        text(&new, new_time > old_time),
    ]
}

fn count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "item" } else { "items" })
}

fn plain_name(text: &str) -> Result<&str, String> {
    match text {
        "" => Err("type a name".into()),
        "." | ".." => Err("this name is reserved".into()),
        _ if text.contains('/') => Err("a name cannot contain /".into()),
        _ => Ok(text),
    }
}

fn name_error(e: io::Error) -> String {
    if e.kind() == io::ErrorKind::AlreadyExists {
        "this name already exists".into()
    } else {
        e.to_string()
    }
}

/// A name such as `-rf` must not become an option of a command.
fn argument(name: &OsStr) -> OsString {
    let mut argument = OsString::new();
    if name.as_bytes().starts_with(b"-") {
        argument.push("./");
    }
    argument.push(name);
    argument
}

/// `my\ folder`, `"my folder"` and `'my folder'` without what the shell removes.
fn unquoted(text: &str) -> String {
    for quote in ['"', '\''] {
        let inner = text.strip_prefix(quote).and_then(|t| t.strip_suffix(quote));
        if let Some(inner) = inner {
            return inner.to_owned();
        }
    }
    let mut result = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        result.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    result
}

/// `"$@"` does not work in fish, csh and others: `sh` runs the commands there.
fn command_shell(shell: OsString) -> OsString {
    const LIKE_SH: [&str; 9] = [
        "sh", "bash", "zsh", "dash", "ash", "ksh", "mksh", "yash", "busybox",
    ];
    let name = Path::new(&shell).file_name();
    if name.is_some_and(|name| LIKE_SH.iter().any(|known| name == *known)) {
        shell
    } else {
        "sh".into()
    }
}

fn user_shell() -> OsString {
    std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sh".into())
}

#[cfg(test)]
mod tests;
