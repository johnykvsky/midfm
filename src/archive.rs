//! Extracting an archive into a folder of its own, with the tools of the system.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::config::in_path;
use crate::ops::{rename_new, temp_path};

const TAR: &[&str] = &["bsdtar", "tar"];
const ZIP: &[&str] = &["bsdtar", "unzip", "7z", "7zz"];
const SEVEN: &[&str] = &["bsdtar", "7z", "7zz"];
const RAR: &[&str] = &["bsdtar", "unrar", "7z", "7zz"];

/// Longer endings first, so that `.tar.gz` goes away as a whole.
const TYPES: &[(&str, &[&str])] = &[
    (".tar.gz", TAR),
    (".tar.bz2", TAR),
    (".tar.xz", TAR),
    (".tar.zst", TAR),
    (".tgz", TAR),
    (".tbz2", TAR),
    (".tbz", TAR),
    (".txz", TAR),
    (".tzst", TAR),
    (".tar", TAR),
    (".zip", ZIP),
    (".7z", SEVEN),
    (".rar", RAR),
];

/// The name without its ending, and the tools that can open it.
fn recognise(name: &OsStr) -> Option<(OsString, &'static [&'static str])> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    TYPES.iter().find_map(|(ending, tools)| {
        let stem = bytes.len().checked_sub(ending.len()).filter(|&n| n > 0)?;
        bytes[stem..]
            .eq_ignore_ascii_case(ending.as_bytes())
            .then(|| (OsStr::from_bytes(&bytes[..stem]).to_owned(), *tools))
    })
}

/// The archive's name without its ending. `None` if it is not an archive.
pub fn stem(name: &OsStr) -> Option<OsString> {
    recognise(name).map(|(stem, _)| stem)
}

/// Creates the folder `target`. It appears only when everything is extracted.
pub fn extract(archive: &Path, target: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let (stem, tools) = archive
        .file_name()
        .and_then(recognise)
        .ok_or_else(|| io::Error::other("not an archive that can be extracted"))?;
    let mut failure = format!("install one of: {}", tools.join(", "));
    for tool in tools.iter().filter(|t| in_path(t)) {
        let stage = temp_path(target)?;
        fs::create_dir(&stage)?;
        let result =
            run(tool, archive, &stage, cancel).and_then(|()| finish(&stage, target, &stem));
        if result.is_ok() {
            return Ok(());
        }
        unlock(&stage);
        let cleanup = fs::remove_dir_all(&stage);
        if let Err(e) = result {
            failure = format!("{tool}: {e}");
        }
        if let Err(e) = cleanup {
            failure.push_str(&format!("\nLeft behind: {} ({e})", stage.display()));
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }
    Err(io::Error::other(failure))
}

/// An archive `app.zip` that only holds a folder `app` gives `app`, not `app/app`.
fn finish(stage: &Path, target: &Path, stem: &OsStr) -> io::Result<()> {
    let inner = stage.join(stem);
    let names = fs::read_dir(stage)?
        .take(2)
        .collect::<io::Result<Vec<_>>>()?;
    if names.len() == 1 && fs::symlink_metadata(&inner).is_ok_and(|m| m.is_dir()) {
        // Moving a folder to another one needs write access to it, and an archive
        // can hold read-only folders.
        let mode = fs::symlink_metadata(&inner)?.permissions();
        for folder in [stage, &inner] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
        }
        rename_new(&inner, target)?;
        fs::set_permissions(target, mode)?;
        // Empty now; a leftover would only be an empty hidden folder.
        let _ = fs::remove_dir(stage);
    } else {
        rename_new(stage, target)?;
    }
    Ok(())
}

/// Makes read-only folders writable, so that they can be deleted. What does not
/// work shows up when deleting.
fn unlock(folder: &Path) {
    let _ = fs::set_permissions(folder, fs::Permissions::from_mode(0o700));
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        // Not true for links.
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            unlock(&entry.path());
        }
    }
}

fn run(tool: &str, archive: &Path, to: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let mut command = Command::new(tool);
    // The made-up password stops the tools from asking for one: nobody could
    // see the question. An archive without a password ignores it.
    match tool {
        "bsdtar" => {
            command.args(["--passphrase", "-", "-xf"]).arg(archive);
            command.arg("-C").arg(to);
        }
        "tar" => {
            command.arg("-xf").arg(archive).arg("-C").arg(to);
        }
        "unzip" => {
            command.args(["-q", "-P", "-"]).arg(archive);
            command.arg("-d").arg(to);
        }
        "unrar" => {
            command.args(["x", "-idq", "-p-", "--"]).arg(archive);
            command.current_dir(to);
        }
        _ => {
            let mut out = OsString::from("-o");
            out.push(to);
            command.args(["x", "-y", "-p-"]).arg(out);
            command.arg("--").arg(archive);
        }
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read on the side: a full pipe would stop the tool.
    let reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut start = Vec::new();
            let _ = pipe.by_ref().take(2000).read_to_end(&mut start);
            let _ = io::copy(&mut pipe, &mut io::sink());
            start
        })
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.load(Ordering::Relaxed) {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::other("cancelled"));
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    if status.success() {
        return Ok(());
    }
    let said = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    let said = String::from_utf8_lossy(&said);
    let said: Vec<&str> = said
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(4)
        .collect();
    Err(io::Error::other(if said.is_empty() {
        status.to_string()
    } else {
        said.join("\n")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tar(dir: &Path, archive: &str, what: &str) -> PathBuf {
        let path = dir.join(archive);
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&path)
            .arg("-C")
            .arg(dir)
            .arg(what)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    #[test]
    fn recognises_names() {
        let stem = |n: &str| recognise(OsStr::new(n)).map(|(s, _)| s.into_string().unwrap());
        assert_eq!(stem("app-1.2.tar.gz").as_deref(), Some("app-1.2"));
        assert_eq!(stem("Photos.ZIP").as_deref(), Some("Photos"));
        assert_eq!(stem(".zip"), None);
        assert_eq!(stem("notes.txt"), None);
    }

    #[test]
    fn extracts_into_a_folder_and_never_over_another() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("note.txt"), "hello").unwrap();
        let archive = tar(root, "stuff.tar.gz", "note.txt");
        let no = AtomicBool::new(false);
        extract(&archive, &root.join("mine"), &no).unwrap();
        let text = || fs::read_to_string(root.join("mine/note.txt")).unwrap();
        assert_eq!(text(), "hello");
        fs::write(root.join("mine/note.txt"), "edited").unwrap();
        assert!(extract(&archive, &root.join("mine"), &no).is_err());
        assert_eq!(text(), "edited");
        assert_eq!(fs::read_dir(root).unwrap().count(), 3, "no leftovers");
    }

    #[test]
    fn no_folder_in_a_folder_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("app")).unwrap();
        fs::write(root.join("app/run"), "x").unwrap();
        let archive = tar(root, "app.tgz", "app");
        fs::remove_dir_all(root.join("app")).unwrap();
        extract(&archive, &root.join("app"), &AtomicBool::new(false)).unwrap();
        assert!(root.join("app/run").is_file());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2, "no leftovers");
    }

    #[test]
    fn read_only_folders_in_an_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mode = |name: &str, mode| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(root.join(name), mode).unwrap();
        };
        fs::create_dir_all(root.join("app/sub")).unwrap();
        fs::write(root.join("app/sub/run"), "x").unwrap();
        mode("app/sub", 0o555);
        mode("app", 0o555);
        let archive = tar(root, "app.tgz", "app");
        let whole = fs::read(&archive).unwrap();
        unlock(&root.join("app"));
        fs::remove_dir_all(root.join("app")).unwrap();

        let no = AtomicBool::new(false);
        extract(&archive, &root.join("app"), &no).unwrap();
        assert!(root.join("app/sub/run").is_file());
        let meta = fs::metadata(root.join("app")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o555);
        unlock(&root.join("app"));

        // The name is taken: everything has to be removed again.
        assert!(extract(&archive, &root.join("app"), &no).is_err());
        fs::write(&archive, &whole[..whole.len() - 8]).unwrap();
        assert!(extract(&archive, &root.join("new"), &no).is_err());
        assert_eq!(fs::read_dir(root).unwrap().count(), 2, "no leftovers");
    }

    #[test]
    fn a_broken_archive_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("bad.tar.gz");
        fs::write(&archive, "this is not an archive").unwrap();
        assert!(extract(&archive, &dir.path().join("bad"), &AtomicBool::new(false)).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
