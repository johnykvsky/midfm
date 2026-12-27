//! The file viewer. It reads only the part on screen, so size does not matter.
//! A position is always the byte offset of a row's first character.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::Path;

use unicode_width::UnicodeWidthChar;

/// Longer lines are treated as several lines.
const LINE_MAX: u64 = 64 * 1024;
/// Searched in one step, between two looks at the keyboard.
const SEARCH_STEP: u64 = 8 * 1024 * 1024;
const TAB: usize = 8;
const HEX_ROW: u64 = 16;

#[derive(Debug)]
enum Source {
    File(File),
    /// Files in /proc claim to be empty: they are read at once.
    Memory(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyph {
    /// Offset of the byte it comes from.
    pub at: u64,
    pub char: char,
    pub width: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub start: u64,
    /// Where the next row starts.
    pub end: u64,
    pub glyphs: Vec<Glyph>,
}

/// Each character of the search text in lower and upper case, as bytes.
type Pattern = Vec<[Vec<u8>; 2]>;

#[derive(Debug)]
struct Search {
    pattern: Pattern,
    forward: bool,
    /// Forward: search from here. Backward: search before this.
    next: u64,
}

#[derive(Debug)]
pub struct Viewer {
    source: Source,
    pub len: u64,
    pub top: u64,
    /// Columns scrolled to the right, without wrapping.
    pub left: usize,
    pub wrap: bool,
    pub hex: bool,
    width: usize,
    height: usize,
    search: Option<Search>,
    last_text: String,
    /// Offset and length of the match.
    pub found: Option<(u64, u64)>,
}

impl Viewer {
    pub fn open(path: &Path) -> io::Result<Self> {
        // Opening a pipe would wait forever.
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let file = File::open(path)?;
        let mut len = file.metadata()?.len();
        let source = if len == 0 {
            let mut data = Vec::new();
            (&file).take(4 * 1024 * 1024).read_to_end(&mut data)?;
            len = data.len() as u64;
            Source::Memory(data)
        } else {
            Source::File(file)
        };
        let mut viewer = Self {
            source,
            len,
            top: 0,
            left: 0,
            wrap: true,
            hex: false,
            width: 80,
            height: 24,
            search: None,
            last_text: String::new(),
            found: None,
        };
        viewer.hex = viewer.read(0, 8192)?.contains(&0);
        Ok(viewer)
    }

    /// Up to `count` bytes, fewer only at the end of the file.
    fn read(&self, at: u64, count: u64) -> io::Result<Vec<u8>> {
        let count = count.min(self.len.saturating_sub(at)) as usize;
        match &self.source {
            Source::Memory(data) => Ok(data[at.min(self.len) as usize..][..count].to_vec()),
            Source::File(file) => {
                let mut data = vec![0; count];
                let mut filled = 0;
                while filled < count {
                    match file.read_at(&mut data[filled..], at + filled as u64) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                data.truncate(filled);
                Ok(data)
            }
        }
    }

    /// Called before drawing: the window or a growing log may have changed.
    pub fn update(&mut self, width: usize, height: usize) -> io::Result<()> {
        if let Source::File(file) = &self.source {
            self.len = file.metadata()?.len();
        }
        self.top = self.top.min(self.len);
        if self.width != width.max(1) {
            self.width = width.max(1);
            if self.wrap && !self.hex && self.top > 0 {
                self.top = self.row_start(self.top)?;
            }
        }
        self.height = height.max(1);
        Ok(())
    }

    pub fn visible(&self) -> io::Result<Vec<Row>> {
        self.rows(self.top, self.height)
    }

    fn rows(&self, mut at: u64, count: usize) -> io::Result<Vec<Row>> {
        let mut rows = Vec::new();
        while rows.len() < count && at < self.len {
            let line = if self.hex {
                self.hex_row(at)?
            } else {
                self.line(at)?
            };
            match line.last() {
                Some(last) if last.end > at => at = last.end,
                // The file became shorter.
                _ => break,
            }
            rows.extend(line);
        }
        rows.truncate(count);
        Ok(rows)
    }

    fn hex_row(&self, at: u64) -> io::Result<Vec<Row>> {
        let data = self.read(at, HEX_ROW)?;
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let mut glyphs = Vec::new();
        let mut put = |at: u64, text: &str| {
            glyphs.extend(text.chars().map(|char| Glyph { at, char, width: 1 }));
        };
        // Not a position in the file, so that a match does not highlight it.
        const NOWHERE: u64 = u64::MAX;
        put(NOWHERE, &format!("{at:08x}  "));
        for i in 0..HEX_ROW as usize {
            match data.get(i) {
                Some(b) => put(at + i as u64, &format!("{b:02x}")),
                None => put(NOWHERE, "  "),
            }
            put(NOWHERE, if i == 7 { "  " } else { " " });
        }
        put(NOWHERE, " ");
        for (i, &b) in data.iter().enumerate() {
            let printable = b == b' ' || b.is_ascii_graphic();
            let char = if printable { char::from(b) } else { '.' };
            put(at + i as u64, char.encode_utf8(&mut [0; 4]));
        }
        Ok(vec![Row {
            start: at,
            end: at + data.len() as u64,
            glyphs,
        }])
    }

    /// One line of text, as one row or wrapped into several.
    fn line(&self, start: u64) -> io::Result<Vec<Row>> {
        let mut data = self.read(start, LINE_MAX)?;
        let newline = data.iter().position(|&b| b == b'\n');
        let mut cut = false;
        if let Some(n) = newline {
            data.truncate(n);
        } else if data.len() as u64 == LINE_MAX {
            cut = true;
            // Not in the middle of a character.
            let partial = data.iter().rev().take(3).position(|&b| b >= 0xC0);
            if let Some(n) = partial.filter(|_| std::str::from_utf8(&data).is_err()) {
                data.truncate(data.len() - n - 1);
            }
        }
        let after = start + data.len() as u64 + u64::from(newline.is_some());
        if data.last() == Some(&b'\r') {
            data.pop();
        }

        let mut rows = Vec::new();
        let mut row = Row {
            start,
            end: after,
            glyphs: Vec::new(),
        };
        let mut used = 0;
        let mut push = |at: u64, char: char, width: usize| {
            if self.wrap && used + width > self.width && !row.glyphs.is_empty() {
                let next = Row {
                    start: at,
                    end: after,
                    glyphs: Vec::new(),
                };
                let mut full = std::mem::replace(&mut row, next);
                full.end = at;
                rows.push(full);
                used = 0;
            }
            if char == '\t' {
                let spaces = TAB - used % TAB;
                let blank = Glyph {
                    at,
                    char: ' ',
                    width: 1,
                };
                row.glyphs.extend(std::iter::repeat_n(blank, spaces));
                used += spaces;
            } else {
                row.glyphs.push(Glyph { at, char, width });
                used += width;
            }
        };
        let mut at = start;
        for chunk in data.utf8_chunks() {
            for c in chunk.valid().chars() {
                match c.width() {
                    _ if c == '\t' => push(at, c, 1),
                    Some(width) => push(at, c, width),
                    // Terminal commands must not reach the terminal.
                    None => push(at, '·', 1),
                }
                at += c.len_utf8() as u64;
            }
            for _ in chunk.invalid() {
                push(at, '·', 1);
                at += 1;
            }
        }
        // The rest of a cut line continues in the same row.
        if cut && !rows.is_empty() {
            return Ok(rows);
        }
        rows.push(row);
        Ok(rows)
    }

    /// Start of the last row before `at`.
    fn previous(&self, at: u64) -> io::Result<u64> {
        if self.hex {
            return Ok(at.saturating_sub(1) / HEX_ROW * HEX_ROW);
        }
        if at == 0 {
            return Ok(0);
        }
        let from = at.saturating_sub(LINE_MAX);
        let data = self.read(from, at - from)?;
        // The last byte is the line break that ends the row we look for.
        let before = &data[..data.len().saturating_sub(1)];
        let line = match before.iter().rposition(|&b| b == b'\n') {
            Some(n) => n + 1,
            None if from == 0 => 0,
            // Inside a very long line whose start is unknown: one full row back.
            None if self.wrap && data.last() != Some(&b'\n') => {
                return Ok(from + self.row_before(&data) as u64);
            }
            None => data.iter().position(|b| b & 0xC0 != 0x80).unwrap_or(0),
        };
        let line = from + line as u64;
        if !self.wrap {
            return Ok(line);
        }
        let rows = self.line(line)?;
        let row = rows.iter().rev().find(|r| r.start < at);
        Ok(row.map_or(line, |r| r.start))
    }

    /// Where a row has to start to end together with `data`.
    fn row_before(&self, data: &[u8]) -> usize {
        let mut start = data.len();
        let mut used = 0;
        while start > 0 {
            let mut next = start - 1;
            while next > 0 && start - next < 4 && data[next] & 0xC0 == 0x80 {
                next -= 1;
            }
            let char = std::str::from_utf8(&data[next..start]).ok();
            let width = char.and_then(|c| c.chars().next()).and_then(|c| c.width());
            used += width.unwrap_or(1);
            if used > self.width && start < data.len() {
                break;
            }
            start = next;
        }
        start
    }

    /// Start of the row that contains the byte at `at`.
    fn row_start(&self, at: u64) -> io::Result<u64> {
        self.previous((at + 1).min(self.len))
    }

    pub fn up(&mut self, rows: usize) -> io::Result<()> {
        for _ in 0..rows {
            if self.top == 0 {
                break;
            }
            self.top = self.previous(self.top)?;
        }
        Ok(())
    }

    /// Stops when the last row is at the bottom.
    pub fn down(&mut self, count: usize) -> io::Result<()> {
        let rows = self.rows(self.top, self.height + count)?;
        let steps = rows.len().saturating_sub(self.height).min(count);
        if let Some(row) = rows.get(steps) {
            self.top = row.start;
        }
        Ok(())
    }

    pub fn page(&self) -> usize {
        self.height.saturating_sub(1).max(1)
    }

    pub fn home(&mut self) {
        self.top = 0;
        self.left = 0;
    }

    pub fn end(&mut self) -> io::Result<()> {
        self.top = self.len;
        self.up(self.height)?;
        // Rows of very long lines can come out shorter on the way back.
        self.down(self.height)
    }

    pub fn sideways(&mut self, columns: isize) {
        if !self.wrap && !self.hex {
            self.left = self.left.saturating_add_signed(columns);
        }
    }

    pub fn toggle_wrap(&mut self) -> io::Result<()> {
        self.wrap = !self.wrap;
        self.left = 0;
        self.top = self.row_start(self.top)?;
        Ok(())
    }

    pub fn toggle_hex(&mut self) -> io::Result<()> {
        self.hex = !self.hex;
        self.left = 0;
        self.top = self.row_start(self.top)?;
        Ok(())
    }

    /// How much of the file is above the bottom of the screen.
    pub fn percent(&self, rows: &[Row]) -> u64 {
        let end = rows.last().map_or(self.len, |r| r.end);
        (end * 100).checked_div(self.len).unwrap_or(100)
    }

    /// Empty text repeats the last search.
    pub fn start_search(&mut self, text: &str, forward: bool) {
        if !text.is_empty() {
            text.clone_into(&mut self.last_text);
            self.found = None;
        }
        if self.last_text.is_empty() {
            return;
        }
        let bytes = |s: String| s.into_bytes();
        let pattern = self
            .last_text
            .chars()
            .map(|c| {
                [
                    bytes(c.to_lowercase().collect()),
                    bytes(c.to_uppercase().collect()),
                ]
            })
            .collect();
        let next = match (self.found, forward) {
            (Some((at, _)), true) => at + 1,
            (Some((at, _)), false) => at,
            (None, _) => self.top,
        };
        self.search = Some(Search {
            pattern,
            forward,
            next,
        });
    }

    pub fn is_searching(&self) -> bool {
        self.search.is_some()
    }

    pub fn cancel_search(&mut self) {
        self.search = None;
    }

    /// Searches a bit further. `Some(false)`: reached the end without a match.
    pub fn search_step(&mut self) -> io::Result<Option<bool>> {
        let Some(mut search) = self.search.take() else {
            return Ok(None);
        };
        let longest = |c: &[Vec<u8>; 2]| c[0].len().max(c[1].len()) as u64;
        let overlap: u64 = search.pattern.iter().map(longest).sum();
        let (from, starts) = if search.forward {
            let left = self.len.saturating_sub(search.next);
            (search.next, left.min(SEARCH_STEP))
        } else {
            let from = search.next.saturating_sub(SEARCH_STEP);
            (from, search.next - from)
        };
        if starts == 0 {
            return Ok(Some(false));
        }
        let data = self.read(from, starts + overlap)?;
        let test = |i: usize| matches(&data[i..], &search.pattern).map(|len| (i, len));
        let mut places = 0..data.len().min(starts as usize);
        let hit = if search.forward {
            places.find_map(test)
        } else {
            places.rev().find_map(test)
        };
        if let Some((i, len)) = hit {
            let at = from + i as u64;
            self.found = Some((at, len as u64));
            self.show(at)?;
            return Ok(Some(true));
        }
        search.next = if search.forward { from + starts } else { from };
        self.search = Some(search);
        Ok(None)
    }

    fn show(&mut self, at: u64) -> io::Result<()> {
        let rows = self.visible()?;
        if !rows.iter().any(|r| (r.start..r.end).contains(&at)) {
            self.top = self.row_start(at)?;
            // Some lines above, to see where we are.
            self.up(self.height / 3)?;
        }
        if !self.wrap && !self.hex {
            let rows = self.rows(self.row_start(at)?, 1)?;
            let glyphs = rows.iter().flat_map(|r| &r.glyphs);
            let column: usize = glyphs.take_while(|g| g.at < at).map(|g| g.width).sum();
            if column < self.left || column + 10 > self.left + self.width {
                self.left = column.saturating_sub(self.width / 2);
            }
        }
        Ok(())
    }
}

/// Length of the match at the start of `data`.
fn matches(data: &[u8], pattern: &Pattern) -> Option<usize> {
    let mut at = 0;
    for either in pattern {
        let rest = &data[at..];
        at += either.iter().find(|c| rest.starts_with(c))?.len();
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(data: &[u8], width: usize, height: usize) -> Viewer {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        io::Write::write_all(&mut file, data).unwrap();
        let mut viewer = Viewer::open(file.path()).unwrap();
        viewer.update(width, height).unwrap();
        viewer
    }

    fn screen(viewer: &Viewer) -> Vec<String> {
        let rows = viewer.visible().unwrap();
        rows.iter()
            .map(|r| r.glyphs.iter().map(|g| g.char).collect())
            .collect()
    }

    fn search(viewer: &mut Viewer, text: &str, forward: bool) -> Option<u64> {
        viewer.start_search(text, forward);
        loop {
            match viewer.search_step().unwrap() {
                Some(true) => return viewer.found.map(|f| f.0),
                Some(false) => return None,
                None => {}
            }
        }
    }

    #[test]
    fn scrolls_wrapped_text_both_ways() {
        let mut v = viewer("abcdefgh\n\nżółw\tx\r\nlast\n".as_bytes(), 5, 3);
        assert_eq!(screen(&v), ["abcde", "fgh", ""]);
        v.end().unwrap();
        let end = v.top;
        assert_eq!(screen(&v).last().unwrap(), "last");
        v.down(5).unwrap();
        assert_eq!(v.top, end, "stays at the end");
        let mut tops = vec![v.top];
        while v.top > 0 {
            v.up(1).unwrap();
            tops.push(v.top);
        }
        while v.top < end {
            assert_eq!(tops.pop(), Some(v.top));
            v.down(1).unwrap();
        }
    }

    #[test]
    fn long_lines_and_hostile_bytes() {
        let mut data = "ż".repeat(100_000).into_bytes();
        data.extend(b"\n\x1b[2J\xff end");
        let mut v = viewer(&data, 80, 4);
        v.end().unwrap();
        assert_eq!(screen(&v).last().unwrap(), "·[2J· end");
        for _ in 0..2000 {
            v.up(1).unwrap();
            assert!(!screen(&v)[0].contains('·'), "no broken characters");
        }
        v.home();
        v.down(1500).unwrap();
        assert!(!screen(&v)[0].contains('·'));
        v.toggle_wrap().unwrap();
        v.down(100).unwrap();
        v.end().unwrap();
        assert_eq!(screen(&v).last().unwrap(), "·[2J· end");
    }

    #[test]
    fn finds_forward_and_backward_in_any_case() {
        let mut v = viewer("Żółw one\ntwo\nthree\nżÓŁW two\nend\n".as_bytes(), 40, 2);
        let first = search(&mut v, "żółw", true);
        assert_eq!(first, Some(0));
        let second = search(&mut v, "", true).unwrap();
        assert!(second > 0);
        assert!(screen(&v).iter().any(|l| l == "żÓŁW two"));
        assert_eq!(search(&mut v, "", true), None);
        assert_eq!(search(&mut v, "", false), Some(0));
        assert_eq!(search(&mut v, "missing", true), None);
    }

    #[test]
    fn finds_across_search_steps() {
        let mut data = vec![b'\n'; SEARCH_STEP as usize - 3];
        data.extend(b"needle\n");
        let mut v = viewer(&data, 40, 5);
        assert_eq!(search(&mut v, "NEEDLE", true), Some(SEARCH_STEP - 3));
        v.top = v.len;
        v.found = None;
        assert_eq!(search(&mut v, "needle", false), Some(SEARCH_STEP - 3));
    }

    #[test]
    fn binary_files_open_as_hex() {
        let mut v = viewer(b"\0ELF and more than a row", 80, 10);
        assert!(v.hex);
        assert_eq!(
            screen(&v)[0],
            "00000000  00 45 4c 46 20 61 6e 64  20 6d 6f 72 65 20 74 68  .ELF and more th"
        );
        v.toggle_hex().unwrap();
        assert_eq!(screen(&v), ["·ELF and more than a row"]);
    }

    #[test]
    fn empty_and_proc_files() {
        assert!(screen(&viewer(b"", 80, 10)).is_empty());
        if cfg!(target_os = "linux") {
            let mut v = Viewer::open(Path::new("/proc/self/status")).unwrap();
            v.update(80, 10).unwrap();
            assert!(screen(&v)[0].starts_with("Name:"));
        }
        assert!(Viewer::open(Path::new("/dev/null")).is_err());
    }
}
