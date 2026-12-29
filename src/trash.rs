//! Moving to the trash, so that desktop file managers can restore it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::ops::rename_new;

/// Free names to try before giving up.
const ATTEMPTS: u32 = 10_000;

/// `~/.Trash`. The system's "Put Back" does not know these files.
#[cfg(target_os = "macos")]
pub fn put(path: &Path) -> io::Result<()> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let trash = crate::config::home()
        .ok_or_else(|| io::Error::other("HOME is not set"))?
        .join(".Trash");
    for n in 1..ATTEMPTS {
        match rename_new(path, &trash.join(numbered(name, n))) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                return Err(io::Error::other(
                    "no trash on this disk, use Shift+F8 to delete permanently",
                ));
            }
            result => return result,
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// The freedesktop.org trash: the one in the home folder, or one at the top of
/// another disk. Nothing is ever copied between disks.
#[cfg(not(target_os = "macos"))]
pub fn put(path: &Path) -> io::Result<()> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| crate::config::home().map(|h| h.join(".local/share")))
        .ok_or_else(|| io::Error::other("HOME is not set"))?
        .join("Trash");
    put_with_home(path, &home)
}

#[cfg(not(target_os = "macos"))]
fn put_with_home(path: &Path, home: &Path) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = fs::canonicalize(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let device = fs::metadata(&folder)?.dev();
    private(home)?;
    let (trash, recorded) = if fs::metadata(home)?.dev() == device {
        (home.to_path_buf(), folder.join(name))
    } else {
        let top = folder
            .ancestors()
            .take_while(|p| fs::metadata(p).is_ok_and(|m| m.dev() == device))
            .last()
            .unwrap_or(&folder)
            .to_path_buf();
        let trash = trash_on_disk(&top, rustix::process::getuid().as_raw())?;
        let relative = folder.strip_prefix(&top).unwrap_or(&folder).join(name);
        (trash, relative)
    };
    let (files, infos) = (trash.join("files"), trash.join("info"));
    private(&files)?;
    private(&infos)?;

    let text = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        encoded(&recorded),
        jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S")
    );
    for n in 1..ATTEMPTS {
        let free = numbered(name, n);
        let mut info_name = free.clone();
        info_name.push(".trashinfo");
        let info = infos.join(info_name);
        // Creating the info file reserves the name.
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = file
            .write_all(text.as_bytes())
            .and_then(|()| rename_new(path, &files.join(&free)));
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                // Without its file the note is useless.
                let _ = fs::remove_file(&info);
                match e.kind() {
                    io::ErrorKind::AlreadyExists => {}
                    // The same disk can be mounted twice, for example in
                    // containers. Renaming does not work between the two.
                    io::ErrorKind::CrossesDevices => return Err(no_trash(&e)),
                    _ => return Err(e),
                }
            }
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[cfg(not(target_os = "macos"))]
fn no_trash(reason: &io::Error) -> io::Error {
    io::Error::other(format!(
        "no trash on this disk ({reason}), use Shift+F8 to delete permanently"
    ))
}

#[cfg(not(target_os = "macos"))]
fn private(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// `.Trash/<uid>` if the administrator prepared `.Trash`, or else `.Trash-<uid>`.
#[cfg(not(target_os = "macos"))]
fn trash_on_disk(top: &Path, uid: u32) -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // On a shared disk somebody else could have prepared this folder.
    let own = |dir: PathBuf| {
        private(&dir).map_err(|e| no_trash(&e))?;
        let meta = fs::symlink_metadata(&dir)?;
        if meta.is_dir() && meta.uid() == uid {
            Ok(dir)
        } else {
            Err(io::Error::other(format!(
                "{} is not your own folder",
                dir.display()
            )))
        }
    };
    let shared = top.join(".Trash");
    // Without the sticky bit others could replace what is in it.
    let usable = fs::symlink_metadata(&shared).is_ok_and(|m| m.is_dir() && m.mode() & 0o1000 != 0);
    if usable && let Ok(dir) = own(shared.join(uid.to_string())) {
        return Ok(dir);
    }
    own(top.join(format!(".Trash-{uid}")))
}

fn numbered(name: &std::ffi::OsStr, n: u32) -> std::ffi::OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = name.as_bytes().to_vec();
    // 255 is the limit, and a number and ".trashinfo" are added. The full name
    // is in the info file, so restoring brings it back.
    if bytes.len() > 235 {
        bytes.truncate(235);
        // Not in the middle of a character.
        while bytes.len() > 230 && name.as_bytes()[bytes.len()] & 0xC0 == 0x80 {
            bytes.pop();
        }
    }
    let mut result = std::ffi::OsString::from_vec(bytes);
    if n > 1 {
        result.push(format!(".{n}"));
    }
    result
}

#[cfg(not(target_os = "macos"))]
fn encoded(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut text = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            text.push(char::from(b));
        } else {
            text.push_str(&format!("%{b:02X}"));
        }
    }
    text
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn same_name_twice_keeps_both() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let trash = root.join("Trash");
        let file = root.join("my żart.txt");
        for text in ["one", "two"] {
            fs::write(&file, text).unwrap();
            put_with_home(&file, &trash).unwrap();
            assert!(!file.exists());
        }
        let read = |p: &str| fs::read_to_string(trash.join(p)).unwrap();
        assert_eq!(read("files/my żart.txt"), "one");
        assert_eq!(read("files/my żart.txt.2"), "two");
        let info = read("info/my żart.txt.trashinfo");
        assert!(info.starts_with("[Trash Info]\nPath=/"));
        assert!(info.contains("/my%20%C5%BCart.txt\nDeletionDate=2"));
    }

    #[test]
    fn longest_names_fit() {
        let dir = tempfile::tempdir().unwrap();
        let trash = dir.path().join("Trash");
        let name = format!("x{}", "ż".repeat(127));
        for _ in 0..2 {
            let file = dir.path().join(&name);
            fs::write(&file, "").unwrap();
            put_with_home(&file, &trash).unwrap();
            assert!(!file.exists());
        }
        for file in fs::read_dir(trash.join("info")).unwrap() {
            let file = file.unwrap();
            assert!(file.file_name().into_string().is_ok(), "no half characters");
            let text = fs::read_to_string(file.path()).unwrap();
            assert!(text.contains(&"%C5%BC".repeat(127)), "the full name");
        }
    }

    #[test]
    fn uses_a_prepared_trash_only_if_it_is_safe() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        let uid = rustix::process::getuid().as_raw();
        let own = top.join(format!(".Trash-{uid}"));
        let shared = top.join(".Trash");
        let mode = |mode| fs::set_permissions(&shared, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(trash_on_disk(top, uid).unwrap(), own);
        fs::create_dir(&shared).unwrap();
        mode(0o777);
        assert_eq!(trash_on_disk(top, uid).unwrap(), own, "not sticky");
        mode(0o1777);
        assert_eq!(
            trash_on_disk(top, uid).unwrap(),
            shared.join(uid.to_string())
        );
        fs::rename(&shared, top.join("elsewhere")).unwrap();
        symlink("elsewhere", &shared).unwrap();
        assert_eq!(trash_on_disk(top, uid).unwrap(), own, "a link");
        assert!(trash_on_disk(top, uid + 1).is_err(), "of somebody else");
    }

    #[test]
    fn failure_leaves_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let trash = dir.path().join("Trash");
        assert!(put_with_home(&dir.path().join("missing"), &trash).is_err());
        assert_eq!(fs::read_dir(trash.join("info")).unwrap().count(), 0);
    }
}
