//! One line of editable text.

use std::fs;
use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Default)]
pub struct Input {
    chars: Vec<char>,
    cursor: usize,
}

impl Input {
    pub fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
        }
    }

    /// The cursor starts before the extension, which rarely changes.
    pub fn for_rename(name: &str) -> Self {
        let mut input = Self::new(name);
        if let Some(dot) = input
            .chars
            .iter()
            .rposition(|&c| c == '.')
            .filter(|&d| d > 0)
        {
            input.cursor = dot;
        }
        input
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn before_cursor(&self) -> String {
        self.chars[..self.cursor].iter().collect()
    }

    pub fn insert(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            self.chars.insert(self.cursor, c);
            self.cursor += 1;
        }
    }

    /// One character as seen on screen: an accent can be a `char` of its own.
    fn left(&mut self) {
        while self.cursor > 0 {
            self.cursor -= 1;
            if self.chars[self.cursor].width() != Some(0) {
                break;
            }
        }
    }

    fn right(&mut self) {
        let rest = self.chars.iter().skip(self.cursor + 1);
        let accents = rest.take_while(|c| c.width() == Some(0)).count();
        self.cursor = (self.cursor + 1 + accents).min(self.chars.len());
    }

    pub fn key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.chars.len(),
            KeyCode::Char('u') if ctrl => {
                self.chars.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('w') if ctrl => {
                let end = self.cursor;
                while self.cursor > 0 && self.chars[self.cursor - 1] == ' ' {
                    self.cursor -= 1;
                }
                while self.cursor > 0 && !matches!(self.chars[self.cursor - 1], ' ' | '/') {
                    self.cursor -= 1;
                }
                if self.cursor == end {
                    self.cursor = end.saturating_sub(1);
                }
                self.chars.drain(self.cursor..end);
            }
            KeyCode::Char(c) if !ctrl => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => {
                let end = self.cursor;
                self.left();
                self.chars.drain(self.cursor..end);
            }
            KeyCode::Delete => {
                let start = self.cursor;
                self.right();
                self.chars.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.chars.len(),
            _ => {}
        }
    }

    /// Completes the folder name before the cursor as far as it is unambiguous.
    /// `resolve` turns the typed folder into a real one.
    pub fn complete_folder(&mut self, resolve: impl Fn(&str) -> std::path::PathBuf) {
        let typed = self.before_cursor();
        let (folder, start) = match typed.rfind('/') {
            Some(slash) => typed.split_at(slash + 1),
            None => ("", typed.as_str()),
        };
        let matches = folders(&resolve(folder), start);
        let Some(first) = matches.first() else {
            return;
        };
        let common = matches.iter().fold(first.as_str(), |common, name| {
            let same = common.chars().zip(name.chars()).take_while(|(a, b)| a == b);
            &common[..same.map(|(a, _)| a.len_utf8()).sum()]
        });
        let mut rest = common[start.len()..].to_owned();
        if matches.len() == 1 {
            rest.push('/');
        }
        self.insert(&rest);
    }
}

fn folders(folder: &Path, start: &str) -> Vec<String> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(start) && (!n.starts_with('.') || start.starts_with('.')))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(input: &mut Input, code: KeyCode) {
        input.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn edits_in_the_middle() {
        let mut input = Input::for_rename("żaba.txt");
        press(&mut input, KeyCode::Backspace);
        press(&mut input, KeyCode::Char('ę'));
        assert_eq!(input.text(), "żabę.txt");
        assert_eq!(input.before_cursor(), "żabę");
        press(&mut input, KeyCode::Home);
        press(&mut input, KeyCode::Delete);
        assert_eq!(input.text(), "abę.txt");
        assert_eq!(Input::for_rename(".bashrc").before_cursor(), ".bashrc");
    }

    #[test]
    fn letters_with_separate_accents_are_one() {
        let mut input = Input::new("ne\u{301}e\u{301}");
        press(&mut input, KeyCode::Left);
        assert_eq!(input.before_cursor(), "ne\u{301}");
        press(&mut input, KeyCode::Backspace);
        assert_eq!(input.text(), "ne\u{301}");
        press(&mut input, KeyCode::Delete);
        assert_eq!(input.text(), "n");
        press(&mut input, KeyCode::Delete);
        press(&mut input, KeyCode::Right);
        assert_eq!(input.before_cursor(), "n");
        press(&mut input, KeyCode::Home);
        press(&mut input, KeyCode::Backspace);
        assert_eq!(input.text(), "n");
    }

    #[test]
    fn completes_folders() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["music-new", "music-old", "photos", ".hidden"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("photos.txt"), "").unwrap();
        let complete = |text: &str| {
            let mut input = Input::new(text);
            input.complete_folder(|typed| dir.path().join(typed));
            input.text()
        };
        assert_eq!(complete("mu"), "music-");
        assert_eq!(complete("ph"), "photos/");
        assert_eq!(complete("x"), "x");
        assert_eq!(complete("photos/../ph"), "photos/../photos/");
    }
}
