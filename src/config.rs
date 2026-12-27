//! Settings from `~/.config/midrust/config.toml`.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::listing::SortBy;
use crate::theme::{Colors, Theme, ThemeName};

/// So that the list always fits on the screen.
pub const MAX_BOOKMARKS: usize = 6;

/// The file for the first start: all settings with their default values.
const TEMPLATE: &str = r##"# Settings of midrust. They are read when it starts.
# A line that is missing means the default value.

# Show names that start with a dot. Ctrl+H switches it.
show_hidden = false

# Command for F4, may have arguments: "code -w".
# Empty: $VISUAL, $EDITOR, then nano or vi.
editor = ""

# Command for Enter on a file. Empty: the default app of the system.
opener = ""

# Order at the start: "name", "size", "date" or "extension".
sort_by = "extension"

# false: A to Z, largest first, newest first. true: the opposite.
sort_reverse = false

# Folders above files.
folders_first = true

# Extensions in a column of their own.
extension_column = false

# Space and Insert also move the cursor to the next line.
mark_moves_down = false

# Start in the folder where you quit the last time.
remember_folder = true

# Up to 6 folders for Ctrl+D. ~ is the home folder.
bookmarks = [
  "~",
  "~/Downloads",
]

# "terminal": the colours of your terminal.
# For dark terminals: "mariana", "catppuccin", "gruvbox". For light ones: "light".
# The background is always that of the terminal.
theme = "terminal"

# Changes single colours of the theme: "#ffcc66", or a name such as "yellow".
# Has to stay at the end of the file. Remove the # in front of a line to use it.
[colors]
# folder = "blue"
# link = "cyan"
# program = "green"
# special = "magenta"
# marked = "yellow"
# error = "red"
# warning = "yellow"
# border = "cyan"
# hint = "darkgray"
# bar = "cyan"
# bar_text = "black"
"##;

// Unknown names are an error, so that a typo is reported and not ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Show names that start with a dot.
    pub show_hidden: bool,
    /// Command for F4. Empty: `$VISUAL`, `$EDITOR`, then nano or vi.
    pub editor: String,
    /// Command for Enter on a file. Empty: the system default.
    pub opener: String,
    pub sort_by: SortBy,
    pub sort_reverse: bool,
    pub folders_first: bool,
    /// Extensions in a column of their own, not at the end of the name.
    pub extension_column: bool,
    /// Space and Insert also move the cursor to the next line.
    pub mark_moves_down: bool,
    /// Start where the app was closed the last time.
    pub remember_folder: bool,
    /// Folders for Ctrl+D. `~` is the home folder.
    pub bookmarks: Vec<String>,
    pub theme: ThemeName,
    /// Changes to the theme.
    pub colors: Colors,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            show_hidden: false,
            editor: String::new(),
            opener: String::new(),
            sort_by: SortBy::Extension,
            sort_reverse: false,
            folders_first: true,
            extension_column: false,
            mark_moves_down: false,
            remember_folder: true,
            bookmarks: vec!["~".into(), "~/Downloads".into()],
            theme: ThemeName::Terminal,
            colors: Colors::default(),
        }
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The same place on Linux and macOS.
pub fn path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".config")))
        .map(|p| p.join("midrust/config.toml"))
}

/// Not in the settings: that file belongs to the user.
pub fn last_folder_path() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".local/state")))
        .map(|p| p.join("midrust/last-folder"))
}

pub fn load_last_folder(file: &Path) -> Option<PathBuf> {
    // Missing before the first quit.
    let folder = PathBuf::from(OsString::from_vec(fs::read(file).ok()?));
    folder.is_absolute().then_some(folder)
}

pub fn save_last_folder(file: &Path, folder: &Path) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(file, folder.as_os_str().as_bytes())
}

/// Reads the settings, and creates the file when there is none. A broken file
/// is left alone: the defaults apply and the message says what is wrong.
pub fn load(path: &Path) -> (Config, Option<String>) {
    let problem = |what: &str, e: &dyn std::fmt::Display| {
        Some(format!(
            "{what} {}:\n{e}\n\nDefault settings are used.",
            path.display()
        ))
    };
    match fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(mut config) => {
                let count = config.bookmarks.len();
                config.bookmarks.truncate(MAX_BOOKMARKS);
                let warning = (count > MAX_BOOKMARKS).then(|| {
                    format!(
                        "{} has {count} bookmarks. Only the first {MAX_BOOKMARKS} are used.",
                        path.display()
                    )
                });
                (config, warning)
            }
            Err(e) => (Config::default(), problem("Mistake in", &e)),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let error = create(path).err();
            (
                Config::default(),
                error.and_then(|e| problem("Cannot create", &e)),
            )
        }
        Err(e) => (Config::default(), problem("Cannot read", &e)),
    }
}

fn create(path: &Path) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(TEMPLATE.as_bytes())
}

impl Config {
    /// May contain arguments, such as `code -w`.
    pub fn editor_command(&self) -> OsString {
        if !self.editor.trim().is_empty() {
            return self.editor.clone().into();
        }
        for name in ["VISUAL", "EDITOR"] {
            if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
                return value;
            }
        }
        if in_path("nano") { "nano" } else { "vi" }.into()
    }

    pub fn theme(&self) -> Theme {
        Theme::new(self.theme, &self.colors)
    }

    pub fn opener_command(&self) -> &str {
        if !self.opener.trim().is_empty() {
            &self.opener
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        }
    }
}

pub fn in_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_a_file_that_loads_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("midrust/config.toml");
        assert_eq!(load(&file), (Config::default(), None));
        assert!(fs::read_to_string(&file).unwrap().contains("show_hidden"));
        assert_eq!(load(&file), (Config::default(), None));
    }

    #[test]
    fn the_template_has_every_setting_with_its_default() {
        let template: toml::Table = toml::from_str(TEMPLATE).unwrap();
        let defaults = toml::Table::try_from(Config::default()).unwrap();
        assert_eq!(template, defaults);
    }

    #[test]
    fn the_colors_in_the_template_are_the_default_ones() {
        let used = TEMPLATE.split_once("[colors]").unwrap().1.replace("# ", "");
        let colors: Colors = toml::from_str(&used).unwrap();
        let theme = Theme::new(ThemeName::Terminal, &Colors::default());
        assert_eq!(Theme::new(ThemeName::Terminal, &colors), theme);
        // The other way round: none is missing.
        assert_eq!(Theme::new(ThemeName::Light, &colors), theme);
    }

    #[test]
    fn missing_settings_get_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(
            &file,
            "# mine\nshow_hidden = true # yes\neditor = \"code -w\"\n",
        )
        .unwrap();
        let (config, error) = load(&file);
        assert_eq!(error, None);
        assert!(config.show_hidden && config.folders_first);
        assert_eq!(config.editor_command(), "code -w");
    }

    #[test]
    fn at_most_six_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        fs::write(&file, "bookmarks = ['1','2','3','4','5','6','7']").unwrap();
        let (config, warning) = load(&file);
        assert_eq!(config.bookmarks, ["1", "2", "3", "4", "5", "6"]);
        assert!(warning.unwrap().contains("7 bookmarks"));
        fs::write(&file, "").unwrap();
        assert_eq!(load(&file).0.bookmarks, ["~", "~/Downloads"]);
    }

    #[test]
    fn a_broken_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        for text in ["\noops", "\nshow_hiden = true"] {
            fs::write(&file, text).unwrap();
            let (config, error) = load(&file);
            assert_eq!(config, Config::default());
            assert!(error.unwrap().contains("line 2"), "says where");
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }
}
