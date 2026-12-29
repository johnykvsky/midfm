//! Everything that changes files. Long work runs on its own thread as a `Job`.

use std::collections::HashMap;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, DirBuilder, File, FileTimes, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, unlinkat};
use rustix::io::Errno;

use crate::listing::file_id;
use crate::{archive, trash};

/// Progress and cancelling work in steps of this size.
const CHUNK: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Copy,
    Move,
}

/// A file as the user saw it, to not delete something that took its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub id: (u64, u64),
}

#[derive(Debug)]
pub enum Task {
    /// Source and full destination of each item.
    Transfer(Transfer, Vec<(PathBuf, PathBuf)>),
    Trash(Vec<Item>),
    Delete(Vec<Item>),
    /// Archive and the new folder for its contents.
    Extract(PathBuf, PathBuf),
}

impl Task {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Transfer(Transfer::Copy, _) => "Copying",
            Self::Transfer(Transfer::Move, _) => "Moving",
            Self::Trash(_) => "Moving to trash",
            Self::Delete(_) => "Deleting",
            Self::Extract(..) => "Extracting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Overwrite,
    OverwriteAll,
    Skip,
    SkipAll,
    Cancel,
}

#[derive(Debug, Default)]
pub struct Report {
    pub done: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// Chosen items that failed, were skipped or not reached.
    pub unfinished: Vec<PathBuf>,
    /// Put the cursor here.
    pub select: Option<OsString>,
}

#[derive(Debug)]
pub enum Message {
    /// The destination exists. The job waits for the answer.
    Conflict {
        from: PathBuf,
        to: PathBuf,
        reply: Sender<Answer>,
    },
    Done(Report),
}

#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicU64,
    /// Zero if unknown.
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    pub current: Mutex<String>,
    finished: AtomicBool,
}

/// The job to stop when a signal ends the app.
static RUNNING: Mutex<Option<Arc<Progress>>> = Mutex::new(None);

pub fn stop_running() {
    let running = RUNNING.lock().ok().and_then(|mut job| job.take());
    if let Some(progress) = running {
        progress.stop();
    }
}

impl Progress {
    /// Cancels and waits a moment, so that the job can tidy up.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(3);
        while !self.finished.load(Ordering::Acquire) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[derive(Debug)]
pub struct Job {
    pub title: &'static str,
    pub progress: Arc<Progress>,
    pub messages: Receiver<Message>,
}

impl Job {
    pub fn start(task: Task) -> io::Result<Self> {
        let title = task.title();
        let progress = Arc::new(Progress::default());
        let (sender, messages) = channel();
        let mut worker = Worker {
            progress: Arc::clone(&progress),
            sender,
            for_all: None,
            linked: HashMap::new(),
            network: false,
            report: Report::default(),
        };
        std::thread::Builder::new()
            .name("job".into())
            .spawn(move || {
                worker.run(task);
                worker.progress.finished.store(true, Ordering::Release);
                // Nobody listens any more if the app was closed.
                let _ = worker.sender.send(Message::Done(worker.report));
            })?;
        if let Ok(mut running) = RUNNING.lock() {
            *running = Some(Arc::clone(&progress));
        }
        Ok(Self {
            title,
            progress,
            messages,
        })
    }
}

struct Worker {
    progress: Arc<Progress>,
    sender: Sender<Message>,
    /// "All" was chosen: overwrite or not.
    for_all: Option<bool>,
    /// Copies of files with several hard links, by the id of the source.
    linked: HashMap<(u64, u64), Linked>,
    /// The destination is a network drive.
    network: bool,
    report: Report,
}

struct Linked {
    copy: PathBuf,
    copy_id: (u64, u64),
    /// Of the source. After a move its id can belong to a new file.
    len: u64,
    modified: Option<SystemTime>,
}

impl Worker {
    fn run(&mut self, task: Task) {
        match task {
            Task::Transfer(kind, items) => self.transfer_all(kind, &items),
            Task::Trash(items) => {
                self.remove_all(&items, |_, path| trash::put(path).map(|()| true))
            }
            Task::Delete(items) => self.remove_all(&items, Self::delete),
            Task::Extract(path, folder) => {
                self.show(&path);
                match archive::extract(&path, &folder, &self.progress.cancel) {
                    Ok(()) => {
                        self.report.done = 1;
                        self.report.select = folder.file_name().map(OsStr::to_owned);
                    }
                    Err(e) => self.fail(&path, &e),
                }
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.progress.cancel.load(Ordering::Relaxed)
    }

    fn advance(&self, bytes: u64) {
        self.progress.done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn show(&self, path: &Path) {
        if let Ok(mut current) = self.progress.current.lock() {
            *current = path.display().to_string();
        }
    }

    fn fail(&mut self, path: &Path, error: &io::Error) {
        if !self.cancelled() {
            self.report
                .errors
                .push(format!("{}: {error}", path.display()));
        }
    }

    /// `remove` returns false if something is left, which it has reported itself.
    fn remove_all(&mut self, items: &[Item], remove: fn(&mut Self, &Path) -> io::Result<bool>) {
        for item in items {
            if self.cancelled() {
                self.report.unfinished.push(item.path.clone());
                continue;
            }
            self.show(&item.path);
            let result = fs::symlink_metadata(&item.path).and_then(|meta| {
                if file_id(&meta) != item.id {
                    return Err(io::Error::other("has been replaced meanwhile, not deleted"));
                }
                remove(self, &item.path)
            });
            match result {
                Ok(true) => self.report.done += 1,
                Ok(false) => self.report.unfinished.push(item.path.clone()),
                Err(e) => {
                    self.fail(&item.path, &e);
                    self.report.unfinished.push(item.path.clone());
                }
            }
        }
    }

    fn delete(&mut self, path: &Path) -> io::Result<bool> {
        if fs::symlink_metadata(path)?.is_dir() {
            self.delete_folder(CWD, path.as_os_str(), path)
        } else {
            fs::remove_file(path)?;
            Ok(true)
        }
    }

    /// Goes on after a failure, and can be cancelled between two files. Works
    /// relative to open folders: nobody can put a link in the way that leads
    /// out of the tree.
    fn delete_folder(
        &mut self,
        parent: BorrowedFd<'_>,
        name: &OsStr,
        path: &Path,
    ) -> io::Result<bool> {
        self.show(path);
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let folder = match openat(parent, name, flags, Mode::empty()) {
            // Even a folder that cannot be read can be removed if it is empty.
            Err(Errno::ACCESS) => {
                unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|_| Errno::ACCESS)?;
                return Ok(true);
            }
            result => result?,
        };
        // All names first: deleting while reading can skip some.
        let mut children = Vec::new();
        for child in Dir::read_from(&folder)? {
            let child = child?;
            if ![c".", c".."].contains(&child.file_name()) {
                children.push((child.file_name().to_owned(), child.file_type()));
            }
        }
        let mut complete = true;
        for (name, kind) in children {
            if self.cancelled() {
                return Ok(false);
            }
            complete &= self.delete_child(folder.as_fd(), &name, kind, path);
        }
        if complete {
            unlinkat(parent, name, AtFlags::REMOVEDIR)?;
        }
        Ok(complete)
    }

    fn delete_child(
        &mut self,
        folder: BorrowedFd<'_>,
        name: &CStr,
        kind: FileType,
        parent: &Path,
    ) -> bool {
        let name = OsStr::from_bytes(name.to_bytes());
        let remove_file = || unlinkat(folder, name, AtFlags::empty());
        let result = match kind {
            FileType::Directory => self.delete_folder(folder, name, &parent.join(name)),
            // Some filesystems do not tell the type.
            FileType::Unknown => match remove_file() {
                Err(Errno::ISDIR | Errno::PERM) => {
                    self.delete_folder(folder, name, &parent.join(name))
                }
                result => result.map(|()| true).map_err(io::Error::from),
            },
            _ => remove_file().map(|()| true).map_err(io::Error::from),
        };
        match result {
            Ok(complete) => complete,
            // Somebody else was faster.
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Err(e) => {
                self.fail(&parent.join(name), &e);
                false
            }
        }
    }

    fn transfer_all(&mut self, kind: Transfer, items: &[(PathBuf, PathBuf)]) {
        // A move on the same disk only renames: nothing to measure.
        let slow = |(from, to): &&(PathBuf, PathBuf)| {
            kind == Transfer::Copy || device(from) != to.parent().and_then(device)
        };
        let total = items
            .iter()
            .filter(slow)
            .map(|(from, _)| self.measure(from));
        let total = total.sum();
        self.progress.total.store(total, Ordering::Relaxed);
        for (from, to) in items {
            if !self.cancelled() && self.transfer_item(kind, from, to) {
                self.report.done += 1;
                self.report.select = to.file_name().map(OsStr::to_owned);
            } else {
                self.report.unfinished.push(from.clone());
            }
        }
    }

    fn transfer_item(&mut self, kind: Transfer, from: &Path, to: &Path) -> bool {
        if let Err(e) = check_not_inside(from, to) {
            self.fail(from, &e);
            return false;
        }
        self.network = to.parent().is_some_and(is_network);
        self.transfer(kind, from, to)
    }

    fn measure(&self, path: &Path) -> u64 {
        // Problems show up again, with a message, during the real work.
        let Ok(meta) = fs::symlink_metadata(path) else {
            return 0;
        };
        if self.cancelled() || !meta.is_dir() {
            return meta.len();
        }
        let children = fs::read_dir(path).into_iter().flatten().flatten();
        children.map(|c| self.measure(&c.path())).sum()
    }

    /// True if everything arrived. Only then may a move delete the source.
    fn transfer(&mut self, kind: Transfer, from: &Path, to: &Path) -> bool {
        if self.cancelled() {
            return false;
        }
        self.show(from);
        match self.try_transfer(kind, from, to) {
            Ok(complete) => complete,
            Err(e) => {
                self.fail(from, &e);
                false
            }
        }
    }

    fn try_transfer(&mut self, kind: Transfer, from: &Path, to: &Path) -> io::Result<bool> {
        let meta = fs::symlink_metadata(from)?;
        if kind == Transfer::Move {
            match rename_entry(from, to) {
                Ok(()) => return Ok(true),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::CrossesDevices | ErrorKind::AlreadyExists
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        if meta.is_dir() {
            return self.transfer_folder(kind, from, to, &meta);
        }
        let replace = match fs::symlink_metadata(to) {
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(e),
            Ok(old) if old.is_dir() => {
                return Err(io::Error::other("a folder with this name exists"));
            }
            Ok(old) if file_id(&old) == file_id(&meta) => {
                return Err(io::Error::other("source and destination are the same file"));
            }
            Ok(_) => {
                if !self.may_overwrite(from, to) {
                    self.report.skipped += 1;
                    self.advance(meta.len());
                    return Ok(false);
                }
                true
            }
        };
        if kind == Transfer::Move && replace {
            match fs::rename(from, to) {
                Ok(()) => return Ok(true),
                Err(e) if e.kind() == ErrorKind::CrossesDevices => {}
                Err(e) => return Err(e),
            }
        }
        // Under a temporary name first: no half files, and an old file stays
        // until the new one is complete.
        let temp = temp_path(to)?;
        let result = if meta.is_symlink() {
            fs::read_link(from)
                .and_then(|target| symlink(target, &temp))
                .map(|()| keep_link_date(&temp, &meta))
        } else if self.link_again(&meta, &temp) {
            self.advance(meta.len());
            Ok(())
        } else if meta.is_file() {
            self.copy_file(kind, from, &temp)
        } else {
            return Err(io::Error::other("special file, not copied"));
        };
        let result = result.and_then(|()| {
            if replace {
                fs::rename(&temp, to)?;
                // Renaming does nothing if both are links to the same file.
                match fs::remove_file(&temp) {
                    Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                }
            } else {
                rename_new(&temp, to)
            }
        });
        if let Err(e) = result {
            // Not there if creating it was what failed.
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
        if meta.is_file() && meta.nlink() > 1 {
            self.remember_link(&meta, to);
        }
        if kind == Transfer::Move {
            fs::remove_file(from)?;
        }
        Ok(true)
    }

    fn remember_link(&mut self, meta: &fs::Metadata, copy: &Path) {
        if let Ok(copied) = fs::symlink_metadata(copy) {
            let linked = Linked {
                copy: copy.to_path_buf(),
                copy_id: file_id(&copied),
                len: meta.len(),
                modified: meta.modified().ok(),
            };
            self.linked.insert(file_id(meta), linked);
        }
    }

    /// Links to the copy if another name of this file was copied before.
    /// False if there is none, or the disk has no hard links.
    fn link_again(&self, meta: &fs::Metadata, temp: &Path) -> bool {
        let Some(linked) = self.linked.get(&file_id(meta)) else {
            return false;
        };
        let same = |m: fs::Metadata| file_id(&m) == linked.copy_id;
        linked.len == meta.len()
            && linked.modified == meta.modified().ok()
            && fs::symlink_metadata(&linked.copy).is_ok_and(same)
            && fs::hard_link(&linked.copy, temp).is_ok()
    }

    fn transfer_folder(
        &mut self,
        kind: Transfer,
        from: &Path,
        to: &Path,
        meta: &fs::Metadata,
    ) -> io::Result<bool> {
        // Never more open than the source, not even while the copy is made.
        let mode = meta.mode() & 0o777 | 0o700;
        let created = match DirBuilder::new().mode(mode).create(to) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let old = fs::symlink_metadata(to)?;
                if !old.is_dir() {
                    return Err(io::Error::other("a file with this name exists"));
                }
                if file_id(&old) == file_id(meta) {
                    return Err(io::Error::other(
                        "source and destination are the same folder",
                    ));
                }
                false
            }
            Err(e) => return Err(e),
        };
        let children = fs::read_dir(from)?.collect::<io::Result<Vec<_>>>()?;
        let mut complete = true;
        for child in children {
            let name = child.file_name();
            complete &= self.transfer(kind, &from.join(&name), &to.join(&name));
        }
        // Last, because the source may be read-only.
        if created {
            keep_attributes(&File::open(to)?, meta);
        }
        if complete && kind == Transfer::Move {
            fs::remove_dir(from)?;
        }
        Ok(complete)
    }

    fn copy_file(&self, kind: Transfer, from: &Path, temp: &Path) -> io::Result<()> {
        let source = File::open(from)?;
        let mut target = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temp)?;
        loop {
            if self.cancelled() {
                return Err(io::Error::other("cancelled"));
            }
            // Lets the kernel copy directly, where it can.
            let copied = io::copy(&mut (&source).take(CHUNK), &mut target)?;
            self.advance(copied);
            if copied == 0 {
                break;
            }
        }
        keep_attributes(&target, &source.metadata()?);
        // The source of a move is deleted next: the copy has to be on the disk.
        // A network drive may notice only when closing the file that it is full,
        // and Rust does not report errors from closing.
        if kind == Transfer::Move || self.network {
            target.sync_all()?;
        }
        Ok(())
    }

    fn may_overwrite(&mut self, from: &Path, to: &Path) -> bool {
        if let Some(answer) = self.for_all {
            return answer;
        }
        let (reply, answer) = channel();
        let question = Message::Conflict {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            reply,
        };
        let answer_or_cancel = || {
            self.sender.send(question).ok()?;
            loop {
                match answer.recv_timeout(Duration::from_millis(100)) {
                    Ok(answer) => return Some(answer),
                    Err(RecvTimeoutError::Timeout) if !self.cancelled() => {}
                    Err(_) => return None,
                }
            }
        };
        let answer = answer_or_cancel().unwrap_or(Answer::Cancel);
        match answer {
            Answer::Overwrite => true,
            Answer::Skip => false,
            Answer::OverwriteAll | Answer::SkipAll => {
                let overwrite = answer == Answer::OverwriteAll;
                self.for_all = Some(overwrite);
                overwrite
            }
            Answer::Cancel => {
                self.progress.cancel.store(true, Ordering::Relaxed);
                false
            }
        }
    }
}

/// Date and permissions. USB sticks and network drives often cannot store them;
/// that is no reason to call a complete copy failed.
fn keep_attributes(file: &File, meta: &fs::Metadata) {
    if let Ok(modified) = meta.modified() {
        let _ = file.set_times(FileTimes::new().set_modified(modified));
    }
    // Without setuid and setgid, like `cp`. But a new folder in a shared one may
    // have got setgid from there, and keeps it.
    let inherited = if meta.is_dir() {
        file.metadata().map_or(0, |m| m.mode() & 0o2000)
    } else {
        0
    };
    let _ = file.set_permissions(Permissions::from_mode(meta.mode() & 0o777 | inherited));
}

/// Not every filesystem can store it, as with `keep_attributes`.
fn keep_link_date(link: &Path, meta: &fs::Metadata) {
    use rustix::fs::{Timespec, Timestamps, UTIME_OMIT, utimensat};
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        last_modification: Timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec() as _,
        },
    };
    let _ = utimensat(CWD, link, &times, AtFlags::SYMLINK_NOFOLLOW);
}

#[cfg(target_os = "linux")]
fn is_network(folder: &Path) -> bool {
    const NFS: u32 = 0x6969;
    const SMB: u32 = 0xFF53_4D42;
    const SMB2: u32 = 0xFE53_4D42;
    rustix::fs::statfs(folder).is_ok_and(|fs| [NFS, SMB, SMB2].contains(&(fs.f_type as u32)))
}

#[cfg(not(target_os = "linux"))]
fn is_network(_: &Path) -> bool {
    false
}

fn device(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path).ok().map(|m| m.dev())
}

fn check_not_inside(from: &Path, to: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(from)?.is_dir() {
        return Ok(());
    }
    let from = fs::canonicalize(from)?;
    let parent = fs::canonicalize(to.parent().ok_or(ErrorKind::InvalidInput)?)?;
    if parent.starts_with(&from) {
        return Err(io::Error::other("cannot put a folder into itself"));
    }
    Ok(())
}

/// Renames, but never over something that exists.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // Some filesystems do not know the flag.
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            fs::rename(from, to)
        }
        result => Ok(result?),
    }
}

/// Like `rename_new`, but `photo.JPG` can become `photo.jpg` on disks where both
/// are the same name, such as USB sticks.
pub fn rename_entry(from: &Path, to: &Path) -> io::Result<()> {
    match rename_new(from, to) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && same_entry(from, to) => {
            // Directly, some systems report success and change nothing.
            let temp = temp_path(to)?;
            rename_new(from, &temp)?;
            rename_new(&temp, to).inspect_err(|_| {
                // Back to the old name; the first error is the one to show.
                let _ = rename_new(&temp, from);
            })
        }
        result => result,
    }
}

/// Two names of one entry. Two hard links are also the same file, but then the
/// folder lists both.
fn same_entry(from: &Path, to: &Path) -> bool {
    let id = |path| fs::symlink_metadata(path).ok().map(|m| file_id(&m));
    if from.parent() != to.parent() || from == to || id(from) != id(to) {
        return false;
    }
    let (Some(folder), Some(name)) = (to.parent(), to.file_name()) else {
        return false;
    };
    // If in doubt, do not touch it.
    fs::read_dir(folder)
        .and_then(|mut list| list.try_fold(false, |found, e| Ok(found || e?.file_name() == name)))
        .is_ok_and(|listed| !listed)
}

/// A hidden name next to `path`, for work in progress.
pub fn temp_path(path: &Path) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // Not based on the name, which may already have the maximum length.
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(".midrust-{}-{n}.tmp", std::process::id());
    path.file_name().ok_or(ErrorKind::InvalidInput)?;
    Ok(path.with_file_name(name))
}

/// `path` itself, or `name (2).txt` and so on if it is taken.
pub fn free_name(path: &Path) -> io::Result<PathBuf> {
    // The end of a folder name like `app-1.2` is not an extension.
    let (stem, extension) = if path.is_dir() {
        (path.file_name(), None)
    } else {
        (path.file_stem(), path.extension())
    };
    let stem = stem.ok_or(ErrorKind::InvalidInput)?;
    for n in 1..10_000 {
        let candidate = if n == 1 {
            path.to_path_buf()
        } else {
            let mut name = stem.to_os_string();
            name.push(format!(" ({n})"));
            if let Some(extension) = extension {
                name.push(".");
                name.push(extension);
            }
            path.with_file_name(name)
        };
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(candidate),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// Follows links, like `chmod`.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a job to the end and gives the same answer to every question.
    fn run(task: Task, answer: Answer) -> Report {
        let job = Job::start(task).unwrap();
        loop {
            match job.messages.recv().unwrap() {
                Message::Conflict { reply, .. } => reply.send(answer).unwrap(),
                Message::Done(report) => return report,
            }
        }
    }

    fn transfer(kind: Transfer, from: &Path, to: &Path, answer: Answer) -> Report {
        let items = vec![(from.to_path_buf(), to.to_path_buf())];
        run(Task::Transfer(kind, items), answer)
    }

    fn read(path: impl AsRef<Path>) -> String {
        fs::read_to_string(path).unwrap()
    }

    /// `src` with a file, a read-only script, a link and a subfolder.
    fn tree(root: &Path) -> PathBuf {
        let src = root.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a"), "new a").unwrap();
        fs::write(src.join("sub/b"), "new b").unwrap();
        fs::set_permissions(src.join("sub/b"), Permissions::from_mode(0o555)).unwrap();
        symlink("missing", src.join("link")).unwrap();
        src
    }

    fn check_tree(at: &Path) {
        assert_eq!(read(at.join("a")), "new a");
        assert_eq!(read(at.join("sub/b")), "new b");
        assert_eq!(
            fs::metadata(at.join("sub/b")).unwrap().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::read_link(at.join("link")).unwrap(),
            Path::new("missing")
        );
    }

    #[test]
    fn copies_a_tree() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let report = transfer(
            Transfer::Copy,
            &src,
            &dir.path().join("dst"),
            Answer::Cancel,
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        check_tree(&src);
        check_tree(&dir.path().join("dst"));
        let time = |p: &Path| fs::metadata(p.join("a")).unwrap().modified().unwrap();
        assert_eq!(time(&src), time(&dir.path().join("dst")));
    }

    #[test]
    fn moves_and_merges() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("a"), "old a").unwrap();
        fs::write(dst.join("other"), "stays").unwrap();
        let report = transfer(Transfer::Move, &src, &dst, Answer::Overwrite);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        check_tree(&dst);
        assert_eq!(read(dst.join("other")), "stays");
        assert!(!src.exists());
    }

    /// /dev/shm is a disk of its own on Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn moves_to_another_disk() {
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        assert_ne!(device(dir.path()), device(other.path()));
        let src = tree(dir.path());
        let dst = other.path().join("dst");
        let report = transfer(Transfer::Move, &src, &dst, Answer::Cancel);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        check_tree(&dst);
        assert!(!src.exists());
    }

    #[test]
    fn a_skipped_file_survives_on_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("a"), "old a").unwrap();
        let report = transfer(Transfer::Move, &src, &dst, Answer::Skip);
        assert_eq!((report.done, report.skipped), (0, 1));
        assert_eq!(read(src.join("a")), "new a");
        assert_eq!(read(dst.join("a")), "old a");
        assert_eq!(read(dst.join("sub/b")), "new b");
    }

    #[test]
    fn refuses_what_would_destroy_data() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        for kind in [Transfer::Copy, Transfer::Move] {
            // Into itself, onto itself, file over folder, folder over file.
            for (from, to) in [
                (src.clone(), src.join("sub/src")),
                (src.join("a"), src.join("a")),
                (src.join("a"), src.join("sub")),
                (src.join("sub"), src.join("a")),
            ] {
                let report = transfer(kind, &from, &to, Answer::Overwrite);
                assert_eq!(report.errors.len(), 1, "{kind:?} {from:?} {to:?}");
                check_tree(&src);
            }
        }
    }

    #[test]
    fn overwriting_a_link_leaves_its_target_alone() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        fs::write(at("new"), "new").unwrap();
        fs::write(at("precious"), "precious").unwrap();
        symlink("precious", at("link")).unwrap();
        transfer(Transfer::Copy, &at("new"), &at("link"), Answer::Overwrite);
        assert_eq!(read(at("precious")), "precious");
        assert_eq!(read(at("link")), "new");
    }

    #[test]
    fn deletes_only_what_was_seen() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let kept = dir.path().join("kept");
        fs::create_dir(&kept).unwrap();
        fs::write(kept.join("file"), "x").unwrap();
        symlink(&kept, src.join("sub/to-kept")).unwrap();
        let id = file_id(&fs::symlink_metadata(&src).unwrap());
        let wrong = Item {
            path: src.clone(),
            id: (id.0, id.1 + 1),
        };
        assert_eq!(
            run(Task::Delete(vec![wrong]), Answer::Cancel).errors.len(),
            1
        );
        assert!(src.exists());
        let right = Item {
            path: src.clone(),
            id,
        };
        assert_eq!(run(Task::Delete(vec![right]), Answer::Cancel).done, 1);
        assert!(!src.exists());
        assert!(kept.join("file").exists(), "links are not followed");
    }

    #[test]
    fn deleting_names_what_failed_and_does_the_rest() {
        if rustix::process::getuid().is_root() {
            return; // Nothing is forbidden for root.
        }
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let mode = |name: &str, mode| {
            fs::set_permissions(src.join(name), Permissions::from_mode(mode)).unwrap();
        };
        fs::create_dir(src.join("closed-but-empty")).unwrap();
        mode("closed-but-empty", 0);
        mode("sub", 0o555);
        let item = Item {
            path: src.clone(),
            id: file_id(&fs::symlink_metadata(&src).unwrap()),
        };
        let report = run(Task::Delete(vec![item]), Answer::Cancel);
        mode("sub", 0o755);
        assert_eq!(report.done, 0);
        assert_eq!(report.unfinished, std::slice::from_ref(&src));
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert!(report.errors[0].contains("src/sub/b: "));
        let left: Vec<_> = fs::read_dir(&src).unwrap().collect();
        assert_eq!(left.len(), 1, "only the folder with the problem");
    }

    #[test]
    fn deleting_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let progress = Arc::new(Progress::default());
        progress.cancel.store(true, Ordering::Relaxed);
        let mut worker = Worker {
            progress,
            sender: channel().0,
            for_all: None,
            linked: HashMap::new(),
            network: false,
            report: Report::default(),
        };
        // As if cancelled right after the first look at the folder.
        assert!(!worker.delete(&src).unwrap());
        assert!(worker.report.errors.is_empty());
        check_tree(&src);
    }

    #[test]
    fn keeps_hard_links_and_dates_of_links() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        fs::hard_link(src.join("a"), src.join("sub/a2")).unwrap();
        let old = fs::metadata("/").unwrap();
        keep_link_date(&src.join("link"), &old);
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("a"), "old a").unwrap();
        // The second time every file exists already.
        for _ in 0..2 {
            let report = transfer(Transfer::Copy, &src, &dst, Answer::Overwrite);
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            check_tree(&dst);
            let meta = |n: &str| fs::symlink_metadata(dst.join(n)).unwrap();
            assert_eq!(file_id(&meta("a")), file_id(&meta("sub/a2")));
            assert_ne!(
                file_id(&meta("a")),
                file_id(&fs::metadata(src.join("a")).unwrap())
            );
            assert_eq!(meta("link").mtime(), old.mtime());
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 3, "no leftovers");
        }
    }

    #[test]
    fn a_new_folder_is_never_more_open_than_its_source() {
        if rustix::process::getuid().is_root() {
            return; // Can read every folder.
        }
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&src).unwrap();
        // Cannot be listed, so the copy stops right after creating the folder.
        fs::set_permissions(&src, Permissions::from_mode(0o300)).unwrap();
        let report = transfer(Transfer::Copy, &src, &dst, Answer::Cancel);
        assert_eq!((report.errors.len(), report.unfinished), (1, vec![src]));
        assert_eq!(fs::metadata(&dst).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn a_new_folder_keeps_the_group_rule_of_a_shared_one() {
        let dir = tempfile::tempdir().unwrap();
        let src = tree(dir.path());
        let shared = dir.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, Permissions::from_mode(0o2775)).unwrap();
        fs::create_dir(shared.join("new")).unwrap();
        transfer(Transfer::Copy, &src, &shared.join("dst"), Answer::Cancel);
        let setgid = |n: &str| fs::metadata(shared.join(n)).unwrap().mode() & 0o2000;
        assert_eq!(setgid("dst"), setgid("new"));
    }

    /// Only interesting with TMPDIR on a disk that ignores case.
    #[test]
    fn changes_only_the_case_of_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        fs::write(at("foo"), "x").unwrap();
        fs::create_dir(at("bar")).unwrap();
        rename_entry(&at("foo"), &at("FOO")).unwrap();
        let report = transfer(Transfer::Move, &at("bar"), &at("Bar"), Answer::Cancel);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let list = fs::read_dir(dir.path()).unwrap();
        let mut names: Vec<_> = list.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["Bar", "FOO"]);
        // The same file, but two names: renaming would lose one.
        fs::hard_link(at("FOO"), at("other")).unwrap();
        assert!(rename_entry(&at("FOO"), &at("other")).is_err());
        assert!(at("FOO").exists() && at("other").exists());
    }

    #[test]
    fn free_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        assert_eq!(free_name(&file).unwrap(), file);
        fs::write(&file, "").unwrap();
        assert_eq!(free_name(&file).unwrap(), dir.path().join("a (2).txt"));
        let folder = dir.path().join("app-1.2");
        fs::create_dir(&folder).unwrap();
        assert_eq!(free_name(&folder).unwrap(), dir.path().join("app-1.2 (2)"));
        assert!(rename_new(&file, &file.with_file_name("b")).is_ok());
        fs::write(&file, "").unwrap();
        assert!(rename_new(&file, &file.with_file_name("b")).is_err());
    }
}
