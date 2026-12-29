use std::os::unix::fs::PermissionsExt;
use std::time::Instant;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tempfile::TempDir;

use super::*;
use crate::listing::SortBy;
use crate::ui;

struct Test {
    app: App,
    dir: TempDir,
}

impl Test {
    /// Has `docs/` with `a.txt`, `target/`, `.hidden`, `b.txt` and `run.sh`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        fs::create_dir(at("docs")).unwrap();
        fs::create_dir(at("target")).unwrap();
        fs::write(at("docs/a.txt"), "inside").unwrap();
        fs::write(at(".hidden"), "").unwrap();
        fs::write(at("b.txt"), "hello world\nsecond line\n").unwrap();
        fs::write(at("run.sh"), "x".repeat(2048)).unwrap();
        fs::set_permissions(at("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let app = App::new(dir.path().to_path_buf(), Config::default()).unwrap();
        Self { app, dir }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn press(&mut self, code: KeyCode) -> Option<Action> {
        self.app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(&mut self, c: char) {
        self.app
            .key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn keys(&mut self, text: &str) {
        for c in text.chars() {
            self.press(KeyCode::Char(c));
        }
    }

    /// Replaces the text of the open dialog and confirms.
    fn answer(&mut self, text: &str) {
        self.press(KeyCode::End);
        self.app
            .key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        self.app.paste(text);
        self.press(KeyCode::Enter);
    }

    fn go(&mut self, name: &str) {
        let found = self.app.entries.iter().position(|e| e.name == name);
        self.app.cursor = found.unwrap_or_else(|| panic!("{name} is not in the list"));
    }

    /// Until the job is done or asks something.
    fn wait(&mut self) {
        let start = Instant::now();
        while self.app.job.is_some() && self.app.dialog.is_none() {
            assert!(start.elapsed() < Duration::from_secs(20), "job hangs");
            self.app.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn current(&self) -> &str {
        self.app.current().unwrap().name.to_str().unwrap()
    }

    fn screen(&mut self, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui::draw(f, &mut self.app)).unwrap();
        terminal.backend().to_string()
    }
}

#[test]
fn walks_through_folders() {
    let mut t = Test::new();
    assert_eq!(t.current(), "docs");
    t.press(KeyCode::Right);
    assert_eq!(t.app.folder, t.at("docs"));
    assert_eq!(t.current(), "a.txt");
    t.press(KeyCode::Right);
    assert_eq!(t.app.folder, t.at("docs"), "Right does not open files");
    t.press(KeyCode::Left);
    assert_eq!(t.app.folder, t.dir.path());
    assert_eq!(t.current(), "docs", "the cursor is where we came from");
}

#[test]
fn shows_and_hides_dot_files() {
    let mut t = Test::new();
    t.go("run.sh");
    assert_eq!(t.app.real_entries().count(), 4);
    t.keys(".");
    assert_eq!(t.app.real_entries().count(), 4, "a dot does nothing");
    t.ctrl('h');
    assert_eq!(t.app.real_entries().count(), 5);
    assert_eq!(t.current(), "run.sh");
    t.go(".hidden");
    t.keys(" ");
    t.ctrl('h');
    assert!(t.app.marks.is_empty(), "nothing invisible stays marked");
}

#[test]
fn copies_and_moves_with_the_clipboard() {
    let mut t = Test::new();
    t.go("b.txt");
    t.keys("y");
    t.go("target");
    t.press(KeyCode::Enter);
    t.keys("p");
    t.wait();
    assert_eq!(t.current(), "b.txt");
    t.keys("p");
    t.wait();
    assert!(matches!(t.app.dialog, Some(Dialog::Conflict { .. })));
    t.press(KeyCode::Esc);
    t.wait();
    t.keys("yp");
    t.wait();
    assert!(t.at("target/b (2).txt").exists(), "a copy next to it");
    t.press(KeyCode::Left);

    // Marks this one and the next, b.txt.
    t.app.config.mark_moves_down = true;
    t.go("run.sh");
    t.keys("  x");
    t.keys("p");
    assert!(t.app.status.contains("already"), "{}", t.app.status);
    t.go("docs");
    t.press(KeyCode::Enter);
    t.keys("p");
    t.wait();
    assert!(t.at("docs/b.txt").exists() && t.at("docs/run.sh").exists());
    assert!(!t.at("b.txt").exists() && !t.at("run.sh").exists());
    assert!(t.app.clipboard.is_none());
}

#[test]
fn copies_to_a_typed_path() {
    let mut t = Test::new();
    t.go("b.txt");
    t.press(KeyCode::F(5));
    t.answer("missing/");
    assert!(t.screen(80, 20).contains("does not exist"));
    t.answer("docs");
    t.wait();
    assert!(t.at("docs/b.txt").exists());
    t.go("b.txt");
    t.press(KeyCode::F(6));
    t.answer("docs/../docs/renamed");
    t.wait();
    assert!(t.at("docs/renamed").exists() && !t.at("b.txt").exists());
}

#[test]
fn asks_before_overwriting() {
    let mut t = Test::new();
    fs::write(t.at("docs/b.txt"), "old").unwrap();
    let old = fs::File::options().append(true).open(t.at("docs/b.txt"));
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    old.unwrap().set_modified(time).unwrap();
    let text = |t: &Test| fs::read_to_string(t.at("docs/b.txt")).unwrap();
    for (key, expected) in [
        (KeyCode::Esc, "old"),
        (KeyCode::Char('s'), "old"),
        (KeyCode::Char('o'), "hello world\nsecond line\n"),
    ] {
        t.go("b.txt");
        t.press(KeyCode::F(5));
        t.answer("docs");
        t.wait();
        let screen = t.screen(80, 20);
        assert!(screen.contains("Already exists"));
        // 24 bytes from a moment ago against 3 from the past.
        let line = |start: &str| screen.lines().find(|l| l.contains(start)).unwrap();
        assert!(line("existing").contains("3 B  2001-09-0") && !line("existing").contains("newer"));
        assert!(line("new  ").contains("24 B") && line("new  ").contains("newer"));
        t.press(key);
        t.wait();
        assert_eq!(text(&t), expected);
        assert!(t.app.dialog.is_none());
    }
}

#[test]
fn deleting_needs_the_right_answer() {
    let mut t = Test::new();
    t.go("docs");
    t.app.key(KeyEvent::new(KeyCode::F(8), KeyModifiers::SHIFT));
    assert!(t.screen(80, 20).contains("Delete forever?"));
    t.press(KeyCode::Enter);
    assert!(t.app.job.is_none() && t.app.dialog.is_some());
    t.press(KeyCode::Esc);
    assert!(t.at("docs").exists());
    t.keys("Dy");
    t.wait();
    assert!(!t.at("docs").exists());

    t.go("b.txt");
    t.press(KeyCode::F(8));
    let screen = t.screen(80, 20);
    assert!(screen.contains("Move to trash?") && screen.contains("b.txt"));
    t.keys("n");
    assert!(t.at("b.txt").exists());
}

#[test]
fn renames_and_creates() {
    let mut t = Test::new();
    t.go("b.txt");
    t.press(KeyCode::F(2));
    t.answer("run.sh");
    assert!(t.screen(80, 20).contains("already exists"));
    assert_eq!(fs::read(t.at("run.sh")).unwrap().len(), 2048);
    t.answer("c.txt");
    assert_eq!(t.current(), "c.txt");
    t.press(KeyCode::F(7));
    t.answer("a/b");
    assert!(t.screen(80, 20).contains("cannot contain /"));
    t.answer("new");
    assert!(t.at("new").is_dir());
    assert_eq!(t.current(), "new");
}

#[test]
fn changes_permissions() {
    let mut t = Test::new();
    let mode = |t: &Test| fs::metadata(t.at("run.sh")).unwrap().mode() & 0o7777;
    t.go("run.sh");
    t.press(KeyCode::F(9));
    t.keys("640");
    t.press(KeyCode::Enter);
    assert_eq!(mode(&t), 0o640);
    // Owner, execute.
    t.press(KeyCode::F(9));
    t.press(KeyCode::Right);
    t.press(KeyCode::Right);
    t.keys(" ");
    assert!(t.screen(80, 20).contains("0740  rwxr-----"));
    t.press(KeyCode::Enter);
    assert_eq!(mode(&t), 0o740);
}

#[test]
fn views_and_searches() {
    let mut t = Test::new();
    t.go("b.txt");
    t.press(KeyCode::F(3));
    assert!(t.screen(80, 20).contains("second line"));
    t.press(KeyCode::Char('/'));
    t.answer("SECOND");
    t.app.tick();
    assert!(t.app.viewer.as_ref().unwrap().1.found.is_some());
    t.keys("n");
    while t.app.viewer.as_ref().unwrap().1.is_searching() {
        t.app.tick();
    }
    assert!(t.screen(80, 20).contains("Not found"));
    t.press(KeyCode::F(3));
    assert!(t.app.viewer.is_none());
}

#[test]
fn editor_gets_arguments_and_odd_names() {
    let mut t = Test::new();
    fs::write(t.at("it's $HOME;x"), "").unwrap();
    t.app.config.editor = "printf '%s|' -w".into();
    t.app.reload(None);
    t.go("it's $HOME;x");
    let Some(Action::Run(mut external)) = t.press(KeyCode::F(4)) else {
        panic!("no editor");
    };
    let output = external.command.output().unwrap();
    let expected = format!("-w|{}|", t.at("it's $HOME;x").display());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    t.go("docs");
    assert!(t.press(KeyCode::F(4)).is_none());
}

#[test]
fn runs_commands_and_cd() {
    let mut t = Test::new();
    t.go("b.txt");
    t.keys(" ");
    t.keys(":");
    t.app.paste("cat \"$@\"");
    let Some(Action::Run(mut external)) = t.press(KeyCode::Enter) else {
        panic!("no command");
    };
    let output = external.command.output().unwrap();
    assert!(output.stdout.starts_with(b"hello"));
    t.keys(":");
    t.answer("cd docs");
    assert_eq!(t.app.folder, fs::canonicalize(t.at("docs")).unwrap());
    t.keys(":");
    t.press(KeyCode::Up);
    t.press(KeyCode::Up);
    assert!(t.screen(80, 20).contains("cat \"$@\""));
}

#[test]
fn commands_get_names_that_are_no_options() {
    let mut t = Test::new();
    fs::write(t.at("-rf"), "").unwrap();
    t.app.reload(None);
    t.go("-rf");
    t.press(KeyCode::Char(':'));
    t.app.paste("printf '%s,' \"$f\" \"$@\" > out");
    let Some(Action::Run(mut external)) = t.press(KeyCode::Enter) else {
        panic!("nothing to run");
    };
    assert!(external.command.status().unwrap().success());
    assert_eq!(fs::read_to_string(t.at("out")).unwrap(), "./-rf,./-rf,");
    assert_eq!(argument(OsStr::new("b.txt")), "b.txt");
}

#[test]
fn commands_run_in_a_shell_that_knows_them() {
    let shell = |s: &str| command_shell(s.into());
    assert_eq!(shell("/usr/bin/zsh"), "/usr/bin/zsh");
    assert_eq!(shell("bash"), "bash");
    assert_eq!(shell("/usr/bin/fish"), "sh");
    assert_eq!(shell("/bin/tcsh"), "sh");
}

#[test]
fn cd_understands_quotes() {
    let mut t = Test::new();
    fs::create_dir(t.at("my folder")).unwrap();
    fs::create_dir(t.at("a\\ b")).unwrap();
    for (typed, name) in [
        ("cd my folder", "my folder"),
        ("cd \"my folder\"", "my folder"),
        ("cd 'my folder'", "my folder"),
        ("cd my\\ folder/", "my folder"),
        ("cd a\\ b", "a\\ b"),
    ] {
        t.press(KeyCode::Char(':'));
        t.app.paste(typed);
        t.press(KeyCode::Enter);
        assert_eq!(t.app.folder, t.at(name), "{typed}");
        t.press(KeyCode::Left);
    }
}

#[test]
fn what_is_left_stays_marked() {
    let mut t = Test::new();
    fs::write(t.at("target/b.txt"), "old").unwrap();
    for name in ["b.txt", "run.sh"] {
        t.go(name);
        t.press(KeyCode::Char(' '));
    }
    let target = t.at("target");
    t.press(KeyCode::F(5));
    t.answer(target.to_str().unwrap());
    t.wait();
    t.press(KeyCode::Char('s'));
    t.wait();
    assert!(t.at("target/run.sh").exists());
    let left: Vec<_> = t.app.marks.iter().collect();
    assert_eq!(left, ["b.txt"]);
}

#[test]
fn survives_a_deleted_folder() {
    let mut t = Test::new();
    t.press(KeyCode::Enter);
    fs::remove_dir_all(t.at("docs")).unwrap();
    t.app.tick();
    assert_eq!(t.app.folder, t.dir.path());
}

#[test]
fn pasted_text_presses_no_keys() {
    let mut t = Test::new();
    t.app.paste("Dy");
    assert!(t.app.dialog.is_none() && t.app.job.is_none());
}

#[test]
fn extracts_archives() {
    let mut t = Test::new();
    let tar = Command::new("tar")
        .args(["-czf", "pack.tar.gz", "b.txt"])
        .current_dir(t.dir.path())
        .status();
    assert!(tar.unwrap().success());
    t.app.reload(None);
    t.go("pack.tar.gz");
    t.ctrl('u');
    t.press(KeyCode::Enter);
    t.wait();
    assert_eq!(t.current(), "pack");
    assert!(t.at("pack/b.txt").exists());

    t.go("pack.tar.gz");
    t.ctrl('u');
    assert!(t.screen(80, 20).contains("pack (2)"));
    t.answer("docs");
    assert!(t.screen(80, 20).contains("already exists"));
    t.answer("other");
    t.wait();
    assert_eq!(t.current(), "other");
    assert!(t.at("other/b.txt").exists());
}

#[test]
fn help_shows_the_version_and_all_keys() {
    let mut t = Test::new();
    t.press(KeyCode::F(1));
    let screen = t.screen(80, 24);
    let version = concat!("midrust ", env!("CARGO_PKG_VERSION"));
    // The first and last line: nothing is cut off in a small terminal.
    for text in [
        version,
        "Up Down PgUp",
        "Ctrl+D",
        "settings folder",
        "Viewer: / search",
    ] {
        assert!(screen.contains(text), "{text} missing in\n{screen}");
    }
    t.press(KeyCode::Esc);
    assert!(t.app.dialog.is_none());
}

#[test]
fn sorts_by_extension_from_a_to_z_by_default() {
    let mut t = Test::new();
    for name in ["a.zip", "z.avi", "plain"] {
        fs::write(t.at(name), "").unwrap();
    }
    t.app.reload(None);
    let names: Vec<_> = t
        .app
        .real_entries()
        .map(|e| e.name.to_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "docs", "target", "plain", "z.avi", "run.sh", "b.txt", "a.zip"
        ]
    );
}

#[test]
fn starts_with_the_sorting_from_the_settings() {
    let t = Test::new();
    let config = Config {
        sort_by: SortBy::Size,
        sort_reverse: true,
        ..Config::default()
    };
    let app = App::new(t.dir.path().to_path_buf(), config).unwrap();
    let names: Vec<_> = app
        .real_entries()
        .map(|e| e.name.to_str().unwrap())
        .collect();
    assert_eq!(names, ["target", "docs", "b.txt", "run.sh"]);
}

#[test]
fn extension_column() {
    let mut t = Test::new();
    fs::write(t.at("x.a long ending"), "").unwrap();
    t.app.reload(None);
    let screen = t.screen(80, 12);
    assert!(screen.contains("run.sh") && !screen.contains("Ext"));
    t.app.config.extension_column = true;
    t.app.config.sort_by = SortBy::Extension;
    let screen = t.screen(80, 12);
    println!("{screen}");
    assert!(screen.contains("Ext ↓") && !screen.contains("run.sh"));
    assert!(screen.contains("x.a long ending"));
    let column = |text: &str| {
        let line = screen.lines().find(|l| l.contains(text)).unwrap();
        line.chars().count() - line[line.find(text).unwrap()..].chars().count()
    };
    assert_eq!(column("Ext ↓"), column("sh   "));
    // Not enough space: whole names again.
    assert!(t.screen(50, 12).contains("run.sh"));
}

#[test]
fn parent_line_leads_up_and_nowhere_else() {
    let mut t = Test::new();
    t.go("docs");
    t.press(KeyCode::Enter);
    assert_eq!(t.current(), "a.txt", "the cursor starts on a real entry");
    let screen = t.screen(80, 12);
    assert!(screen.lines().nth(2).unwrap().starts_with("\"  .. "));

    t.press(KeyCode::Up);
    assert!(t.app.on_parent());
    // Every action on it does nothing.
    for key in "rvemdDyxCM".chars() {
        assert!(t.press(KeyCode::Char(key)).is_none());
        assert!(t.app.dialog.is_none() && t.app.viewer.is_none(), "{key}");
    }
    t.ctrl('u');
    assert!(t.app.dialog.is_none() && t.app.clipboard.is_none() && t.app.job.is_none());
    t.app.reload(None);
    t.keys("sS");
    assert!(t.app.on_parent(), "stays there and on top");
    t.ctrl('a');
    assert_eq!(t.app.marks.len(), 1);
    t.ctrl('a');
    t.keys(" ");
    assert!(t.app.marks.is_empty() && t.app.on_parent());

    t.press(KeyCode::Enter);
    assert_eq!(t.app.folder, t.dir.path());
    assert_eq!(t.current(), "docs");
}

#[test]
fn parent_line_in_empty_and_top_folders() {
    let mut t = Test::new();
    t.go("target");
    t.press(KeyCode::Enter);
    assert!(t.app.on_parent());
    assert_eq!(t.app.summary(), "This folder is empty");
    t.press(KeyCode::Right);
    assert_eq!(t.current(), "target");
    let top = App::new("/".into(), Config::default()).unwrap();
    assert!(!top.entries.iter().any(Entry::is_parent));
}

#[test]
fn marking_moves_down_only_if_set() {
    let mut t = Test::new();
    for key in [KeyCode::Char(' '), KeyCode::Insert] {
        t.go("docs");
        t.press(key);
        assert_eq!((t.current(), t.app.marks.len()), ("docs", 1));
        t.press(key);
        assert_eq!((t.current(), t.app.marks.len()), ("docs", 0));
    }
    t.app.config.mark_moves_down = true;
    t.keys(" ");
    assert_eq!((t.current(), t.app.marks.len()), ("target", 1));
}

#[test]
fn shift_and_arrows_mark_a_row_of_entries() {
    let mut t = Test::new();
    let shift = |t: &mut Test, code| t.app.key(KeyEvent::new(code, KeyModifiers::SHIFT));
    let marked = |t: &Test| -> Vec<String> {
        let names = t.app.chosen().into_iter().map(|e| e.name.clone());
        names.map(|n| n.into_string().unwrap()).collect()
    };
    t.go("docs");
    for _ in 0..3 {
        shift(&mut t, KeyCode::Down);
    }
    assert_eq!(marked(&t), ["docs", "target", "run.sh"]);
    assert_eq!(t.current(), "b.txt");
    // On the last one, each press flips it.
    for count in [4, 3, 4] {
        shift(&mut t, KeyCode::Down);
        assert_eq!((t.current(), t.app.marks.len()), ("b.txt", count));
    }

    // The same way back unmarks.
    shift(&mut t, KeyCode::Up);
    shift(&mut t, KeyCode::Up);
    assert_eq!(marked(&t), ["docs", "target"]);
    for _ in 0..5 {
        shift(&mut t, KeyCode::Up);
    }
    assert!(t.app.on_parent() && t.app.marks.is_empty());

    // Going down again over a marked one flips each of them.
    t.go("target");
    t.keys(" ");
    t.go("docs");
    for _ in 0..3 {
        shift(&mut t, KeyCode::Down);
    }
    assert_eq!(marked(&t), ["docs", "run.sh"]);
}

#[test]
fn finds_names_while_typing() {
    let mut t = Test::new();
    fs::write(t.at("my run.txt"), "").unwrap();
    t.app.reload(None);
    t.go("target");
    t.keys("/RU");
    assert_eq!(t.current(), "run.sh", "the start of a name wins");
    assert!(t.screen(80, 20).contains("Find: RU"));
    t.press(KeyCode::Down);
    assert_eq!(t.current(), "my run.txt");
    t.press(KeyCode::Down);
    assert_eq!(t.current(), "run.sh", "starts again");
    t.press(KeyCode::Up);
    assert_eq!(t.current(), "my run.txt");
    t.keys("x");
    assert_eq!(t.current(), "my run.txt");
    assert!(t.screen(80, 20).contains("not found"));
    t.press(KeyCode::Esc);
    assert_eq!(t.current(), "target");
    t.keys("/b.");
    t.press(KeyCode::Enter);
    assert_eq!(t.current(), "b.txt");
    assert!(t.app.dialog.is_none() && t.app.marks.is_empty());
}

#[test]
fn marks_by_pattern_and_inverts() {
    let mut t = Test::new();
    t.keys("+");
    t.answer("*.jpg");
    assert!(t.screen(80, 20).contains("no name matches"));
    t.answer("*.T?T");
    assert_eq!(t.app.chosen_paths(), [t.at("b.txt")]);
    t.keys("*");
    assert_eq!(t.app.marks.len(), 3);
    assert!(!t.app.marks.contains(OsStr::new("b.txt")) && !t.app.marks.contains(OsStr::new("..")));
    t.keys("-");
    t.answer("run*");
    assert_eq!(t.app.marks.len(), 2);
    t.keys("**");
    assert_eq!(t.app.marks.len(), 2);
}

#[test]
fn stopping_leaves_no_half_copy() {
    let mut t = Test::new();
    fs::write(t.at("docs/b.txt"), "old").unwrap();
    fs::File::create(t.at("big"))
        .unwrap()
        .set_len(3 << 30)
        .unwrap();
    t.app.reload(None);
    t.go("big");
    t.press(KeyCode::F(5));
    t.answer("docs");
    t.app.stop();
    // Either finished in time or gone.
    let names = fs::read_dir(t.at("docs"))
        .unwrap()
        .map(|e| e.unwrap().file_name());
    assert!(
        names
            .into_iter()
            .all(|n| !n.to_str().unwrap().ends_with(".tmp"))
    );

    // Also while it waits for an answer.
    t.go("b.txt");
    t.press(KeyCode::F(5));
    t.answer("docs");
    t.wait();
    let start = Instant::now();
    t.app.stop();
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(fs::read(t.at("docs/b.txt")).unwrap(), b"old");
}

#[test]
fn copies_paths_as_text() {
    let mut t = Test::new();
    let copied = |action| match action {
        Some(Action::CopyText(text)) => String::from_utf8(text).unwrap(),
        other => panic!("{other:?}"),
    };
    let path = |t: &Test, name: &str| t.at(name).to_str().unwrap().to_owned();
    t.go("b.txt");
    let text = copied(t.press(KeyCode::Char('c')));
    assert_eq!(text, path(&t, "b.txt"));
    assert!(t.app.status.starts_with("Path copied: /"));
    t.keys("+");
    t.answer("*s*");
    let text = copied(t.press(KeyCode::Char('c')));
    assert_eq!(
        text,
        format!("{}\n{}", path(&t, "docs"), path(&t, "run.sh"))
    );
    t.press(KeyCode::Esc);
    t.press(KeyCode::Home);
    let text = copied(t.press(KeyCode::Char('c')));
    assert_eq!(
        text,
        t.dir.path().to_str().unwrap(),
        "`..` gives this folder"
    );
}

#[test]
fn shows_the_settings_file() {
    let mut t = Test::new();
    let file = t.at("docs/config.toml");
    fs::write(&file, "").unwrap();
    t.app.show_file(&file);
    assert_eq!(t.app.folder, t.at("docs"));
    assert_eq!(t.current(), "config.toml");
    t.app.show_file(Path::new("/missing/config.toml"));
    assert_eq!(t.app.folder, t.at("docs"));
    assert!(t.app.status.starts_with("/missing: "));
}

#[test]
fn theme_colors_reach_the_screen() {
    use ratatui::style::Color;
    let mut t = Test::new();
    let text = "theme = 'gruvbox'\n[colors]\nmarked = '#010203'";
    t.app.config = toml::from_str(text).unwrap();
    let theme = t.app.config.theme();
    t.go("b.txt");
    t.keys(" ");
    t.go("docs");
    let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
    terminal.draw(|f| ui::draw(f, &mut t.app)).unwrap();
    let buffer = terminal.backend().buffer();
    let color = |name: &str| {
        let row = (0..12).find(|&y| {
            let line: String = (0..80).map(|x| buffer[(x, y)].symbol()).collect();
            line.contains(name)
        });
        buffer[(3, row.unwrap())].style()
    };
    assert_eq!(color("target/").fg, Some(theme.folder));
    assert_eq!(color("b.txt").fg, Some(Color::Rgb(1, 2, 3)));
    assert_eq!(buffer[(0, 0)].style().bg, Some(theme.bar));
    // The background stays that of the terminal.
    assert_eq!(color("target/").bg, Some(Color::Reset));
}

#[test]
fn goes_to_bookmarks() {
    let mut t = Test::new();
    let docs = t.at("docs");
    t.app.config.bookmarks = vec!["/missing".into(), docs.to_str().unwrap().into()];
    t.ctrl('d');
    assert!(t.screen(80, 20).contains("Bookmarks"));
    t.press(KeyCode::Esc);
    assert_eq!(t.app.folder, t.dir.path());

    t.ctrl('d');
    t.press(KeyCode::Enter);
    assert_eq!(t.app.folder, t.dir.path());
    assert!(t.app.status.starts_with("/missing: "), "{}", t.app.status);

    t.ctrl('d');
    t.press(KeyCode::Down);
    t.press(KeyCode::Down);
    t.press(KeyCode::Enter);
    assert_eq!(t.app.folder, docs);
    assert!(t.app.dialog.is_none());

    t.app.config.bookmarks.clear();
    t.ctrl('d');
    assert!(t.app.dialog.is_none() && t.app.status.contains("No bookmarks"));
}

#[test]
fn asks_before_quitting() {
    let mut t = Test::new();
    for key in [KeyCode::Char('q'), KeyCode::F(10)] {
        assert!(t.press(key).is_none());
        assert!(t.screen(80, 20).contains("Quit midrust?"));
        assert!(t.press(KeyCode::Esc).is_none());
        assert!(t.app.dialog.is_none());
    }
    t.keys("q");
    assert!(matches!(t.press(KeyCode::Enter), Some(Action::Quit)));
}

#[test]
fn draws_at_any_size() {
    let mut t = Test::new();
    let screen = t.screen(80, 12);
    for text in [
        "docs/",
        "run.sh",
        "2.0 K",
        "-rwxr-xr-x",
        "Modified",
        "8Delete",
    ] {
        assert!(screen.contains(text), "{text} missing in\n{screen}");
    }
    let dialogs = [KeyCode::F(1), KeyCode::F(5), KeyCode::F(8), KeyCode::F(9)];
    for (width, height) in [(1, 1), (5, 3), (20, 5), (50, 10), (200, 60)] {
        t.screen(width, height);
        for key in dialogs {
            t.press(key);
            t.screen(width, height);
            t.press(KeyCode::Esc);
        }
        t.go("b.txt");
        t.press(KeyCode::F(3));
        t.screen(width, height);
        t.press(KeyCode::Esc);
    }
}
