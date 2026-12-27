//! What is in a folder, in which order, and how it is written on screen.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::Deserialize;
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    Name,
    Size,
    Date,
    Extension,
}

impl SortBy {
    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Size,
            Self::Size => Self::Date,
            Self::Date => Self::Extension,
            Self::Extension => Self::Name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The `..` line that leads to the folder above.
    Parent,
    Folder,
    File,
    /// Device, socket or pipe.
    Special,
    BrokenLink,
    /// Only the name is known, for example of a network drive that is gone.
    Unreadable,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: OsString,
    /// Of the target, if this is a link.
    pub kind: Kind,
    pub link: Option<PathBuf>,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// Permissions and type, as in `st_mode`.
    pub mode: u32,
    /// Which file this was when it was listed.
    pub id: (u64, u64),
    lower: String,
}

impl Entry {
    fn read(path: &Path, name: OsString) -> io::Result<Self> {
        let own = fs::symlink_metadata(path)?;
        let link = own
            .is_symlink()
            .then(|| fs::read_link(path).unwrap_or_default());
        let target = if link.is_some() {
            fs::metadata(path).ok()
        } else {
            Some(own.clone())
        };
        let kind = match &target {
            None => Kind::BrokenLink,
            Some(m) if m.is_dir() => Kind::Folder,
            Some(m) if m.is_file() => Kind::File,
            Some(_) => Kind::Special,
        };
        let shown = target.as_ref().unwrap_or(&own);
        Ok(Self {
            lower: name.to_string_lossy().to_lowercase(),
            name,
            kind,
            link,
            size: shown.len(),
            modified: shown.modified().ok(),
            mode: own.mode(),
            id: file_id(&own),
        })
    }

    pub fn parent() -> Self {
        Self::only_name("..".into(), Kind::Parent)
    }

    fn only_name(name: OsString, kind: Kind) -> Self {
        Self {
            lower: name.to_string_lossy().to_lowercase(),
            name,
            kind,
            link: None,
            size: 0,
            modified: None,
            mode: 0,
            id: (0, 0),
        }
    }

    /// Upper and lower case are the same. `text` has to be in lower case.
    pub fn contains(&self, text: &str) -> bool {
        self.lower.contains(text)
    }

    pub fn starts_with(&self, text: &str) -> bool {
        self.lower.starts_with(text)
    }

    /// With `*` and `?`, for example `*.jpg`. Case does not matter.
    pub fn matches(&self, pattern: &str) -> bool {
        let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
        let name: Vec<char> = self.lower.chars().collect();
        glob(&pattern, &name)
    }

    pub fn is_parent(&self) -> bool {
        self.kind == Kind::Parent
    }

    pub fn is_folder(&self) -> bool {
        self.kind == Kind::Folder
    }

    pub fn is_executable(&self) -> bool {
        self.kind == Kind::File && self.link.is_none() && self.mode & 0o111 != 0
    }

    /// The `2` of a folder `app-1.2` is not an extension.
    fn extension(&self) -> &str {
        if self.is_folder() {
            return "";
        }
        split_extension(&self.lower).map_or("", |(_, extension)| extension)
    }
}

fn glob(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    // After the last `*`, and where it stopped matching.
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                p += 1;
                star = Some((p, n));
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => {
                // Let the last `*` take one character more.
                let Some((after, end)) = star else {
                    return false;
                };
                star = Some((after, end + 1));
                (p, n) = (after, end + 1);
            }
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// `.bashrc` is a name without an extension.
pub fn split_extension(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty())
}

pub fn file_id(meta: &Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

pub fn read_folder(folder: &Path, hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(folder)? {
        let name = item?.file_name();
        if !hidden && name.as_bytes().starts_with(b".") {
            continue;
        }
        match Entry::read(&folder.join(&name), name.clone()) {
            Ok(entry) => entries.push(entry),
            // Deleted by someone else since the name was read.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // One bad entry must not hide all the others.
            Err(_) => entries.push(Entry::only_name(name, Kind::Unreadable)),
        }
    }
    Ok(entries)
}

/// Sizes and dates start with the largest and newest. Folders have no useful
/// size, so among them the name decides.
pub fn sort(entries: &mut [Entry], by: SortBy, reverse: bool, folders_first: bool) {
    entries.sort_by(|a, b| {
        let groups = if folders_first {
            b.is_folder().cmp(&a.is_folder())
        } else {
            Ordering::Equal
        };
        let main = match by {
            SortBy::Name => Ordering::Equal,
            SortBy::Size if a.is_folder() && b.is_folder() => Ordering::Equal,
            SortBy::Size => b.size.cmp(&a.size),
            SortBy::Date => b.modified.cmp(&a.modified),
            SortBy::Extension => a.extension().cmp(b.extension()),
        };
        let order = main
            .then_with(|| a.lower.cmp(&b.lower))
            .then_with(|| a.name.cmp(&b.name));
        b.is_parent()
            .cmp(&a.is_parent())
            .then(groups)
            .then(if reverse { order.reverse() } else { order })
    });
}

pub fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    const UNITS: [&str; 6] = ["K", "M", "G", "T", "P", "E"];
    // 1023.95 would be written as 1024.0.
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Empty for an unknown time, and for damaged ones beyond the year 9999.
pub fn date_text(time: Option<SystemTime>) -> String {
    time.and_then(|t| Timestamp::try_from(t).ok())
        .map(|t| {
            t.to_zoned_datetime(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

/// Like `ls -l`: `drwxr-xr-x`.
pub fn mode_text(mode: u32) -> String {
    let mut text = String::with_capacity(10);
    text.push(match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        0o020_000 => 'c',
        0o060_000 => 'b',
        0o010_000 => 'p',
        0o140_000 => 's',
        _ => '-',
    });
    for (shift, special, set, unset) in [
        (6, 0o4000, 's', 'S'),
        (3, 0o2000, 's', 'S'),
        (0, 0o1000, 't', 'T'),
    ] {
        let bits = mode >> shift;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(match (bits & 1 != 0, mode & special != 0) {
            (true, true) => set,
            (false, true) => unset,
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    text
}

/// Names may contain line breaks and terminal commands: show them as `?`.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.width().is_none() { '?' } else { c })
        .collect()
}

/// Cuts to `width` columns, with `…` where something is missing.
pub fn fit(text: &str, width: usize) -> String {
    let total: usize = text.chars().filter_map(UnicodeWidthChar::width).sum();
    if total <= width {
        return text.to_owned();
    }
    let mut result = String::new();
    let mut used = 0;
    for c in text.chars() {
        used += c.width().unwrap_or(0);
        if used + 1 > width {
            break;
        }
        result.push(c);
    }
    if width > 0 {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.to_str().unwrap()).collect()
    }

    #[test]
    fn impossible_dates_are_empty() {
        use std::time::Duration;
        assert_eq!(date_text(None), "");
        let far = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(i64::MAX as u64));
        assert!(far.is_some());
        assert_eq!(date_text(far), "");
        assert_eq!(date_text(Some(SystemTime::UNIX_EPOCH)).len(), 16);
    }

    #[test]
    fn lists_hides_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("zoo")).unwrap();
        for (name, size) in [("b.txt", 5), ("A.zip", 1), (".secret", 9), ("c.md", 3)] {
            fs::write(dir.path().join(name), vec![b'x'; size]).unwrap();
        }
        let mut list = read_folder(dir.path(), false).unwrap();
        sort(&mut list, SortBy::Name, false, true);
        assert_eq!(names(&list), ["zoo", "A.zip", "b.txt", "c.md"]);
        sort(&mut list, SortBy::Name, true, true);
        assert_eq!(names(&list), ["zoo", "c.md", "b.txt", "A.zip"]);
        sort(&mut list, SortBy::Size, false, true);
        assert_eq!(names(&list), ["zoo", "b.txt", "c.md", "A.zip"]);
        sort(&mut list, SortBy::Extension, false, true);
        assert_eq!(names(&list), ["zoo", "c.md", "b.txt", "A.zip"]);
        sort(&mut list, SortBy::Name, false, false);
        assert_eq!(names(&list), ["A.zip", "b.txt", "c.md", "zoo"]);
        assert_eq!(read_folder(dir.path(), true).unwrap().len(), 5);
    }

    #[test]
    fn extensions() {
        assert_eq!(split_extension("a.tar.gz"), Some(("a.tar", "gz")));
        assert_eq!(split_extension(".bashrc"), None);
        assert_eq!(split_extension("README"), None);

        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("b")).unwrap();
        fs::create_dir(dir.path().join("a.z")).unwrap();
        for name in ["1.zip", "2.TXT", "3.txt", "4"] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let mut list = read_folder(dir.path(), false).unwrap();
        sort(&mut list, SortBy::Extension, false, true);
        assert_eq!(names(&list), ["a.z", "b", "4", "2.TXT", "3.txt", "1.zip"]);
    }

    #[test]
    fn patterns() {
        let test =
            |pattern: &str, name: &str| Entry::only_name(name.into(), Kind::File).matches(pattern);
        assert!(test("*.jpg", "Photo.JPG") && test("*", "x") && test("a*b*c", "aXbXbc"));
        assert!(test("?.txt", "ż.txt") && test("**", "x") && test("x", "X"));
        assert!(!test("*.jpg", "a.jpeg") && !test("?", "ab") && !test("jpg", "a.jpg"));
        assert!(!test("", "x") && !test("a*b", "ac"));
        // Would take ages if every `*` tried every length.
        assert!(!test(&"*a".repeat(30), &"b".repeat(250)));
    }

    #[test]
    fn unreadable_entries_do_not_hide_the_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "").unwrap();
        // Names can be read, but nothing else.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o444)).unwrap();
        let list = read_folder(dir.path(), false);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let list = list.unwrap();
        assert_eq!(names(&list), ["a"]);
        // Nothing is unreadable for root.
        if !rustix::process::getuid().is_root() {
            assert_eq!(list[0].kind, Kind::Unreadable);
        }
    }

    #[test]
    fn links_show_their_target() {
        let dir = tempfile::tempdir().unwrap();
        symlink("/", dir.path().join("root")).unwrap();
        symlink("nowhere", dir.path().join("broken")).unwrap();
        let mut list = read_folder(dir.path(), false).unwrap();
        sort(&mut list, SortBy::Name, false, false);
        assert_eq!(list[0].kind, Kind::BrokenLink);
        assert_eq!(list[1].kind, Kind::Folder);
        assert!(mode_text(list[1].mode).starts_with('l'));
    }

    #[test]
    fn texts() {
        assert_eq!(size_text(1023), "1023 B");
        assert_eq!(size_text(1536), "1.5 K");
        assert_eq!(size_text(1024 * 1024 - 1), "1.0 M");
        assert_eq!(mode_text(0o040_755), "drwxr-xr-x");
        assert_eq!(mode_text(0o104_644), "-rwSr--r--");
        assert_eq!(mode_text(0o041_777), "drwxrwxrwt");
        assert_eq!(printable("a\x1b[2J\nb"), "a?[2J?b");
        assert_eq!(fit("żółty", 5), "żółty");
        assert_eq!(fit("żółty", 4), "żół…");
        assert_eq!(fit("日本語", 4), "日…");
    }
}
