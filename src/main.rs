//! midrust: a simple single-panel file manager for the terminal.

mod app;
mod archive;
mod clipboard;
mod config;
mod input;
mod listing;
mod ops;
mod theme;
mod trash;
mod ui;
mod viewer;

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{Clear, ClearType, EnterAlternateScreen, enable_raw_mode};
use ratatui::{DefaultTerminal, Terminal};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;

use app::{Action, App, External};
use config::Config;

const USAGE: &str = "\
Usage: midrust [FOLDER]

  -h, --help         show this text
  -V, --version      show the version

Press F1 in the app for the keys.";

fn main() -> ExitCode {
    let argument = std::env::args_os().nth(1);
    match argument.as_ref().and_then(|a| a.to_str()) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            if let Some(path) = config::path() {
                println!("Settings: {}", path.display());
            }
            return ExitCode::SUCCESS;
        }
        Some("-V" | "--version") => {
            println!("midrust {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    match start(argument.map(PathBuf::from)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Unlike `eprintln!`, does not panic when the terminal is gone.
            let _ = writeln!(io::stderr(), "midrust: {e}");
            ExitCode::FAILURE
        }
    }
}

fn start(argument: Option<PathBuf>) -> Result<(), Box<dyn Error>> {
    let (config, problem) = match config::path() {
        Some(path) => config::load(&path),
        None => (Config::default(), None),
    };
    let last_folder = config::last_folder_path().filter(|_| config.remember_folder);
    let mut app = open(argument, last_folder.as_deref(), config)?;
    if let Some(problem) = problem {
        app.message("Settings", problem);
    }

    // Ctrl+C in an editor or command also reaches this process. Handled, not
    // ignored: programs started from here would inherit "ignored".
    for signal in [SIGINT, SIGQUIT] {
        signal_hook::flag::register(signal, Arc::new(AtomicBool::new(false)))?;
    }

    // On a thread of its own: the main one may be waiting for an editor, and
    // reading keys from a closed terminal never returns.
    let mut signals = Signals::new([SIGHUP, SIGTERM])?;
    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            // No half copies, and a usable terminal.
            ops::stop_running();
            leave();
            std::process::exit(128 + signal);
        }
    });

    let mut terminal = ratatui::try_init()?;
    // Pasted text must not be taken for keys: "d" would delete.
    let result = execute!(io::stdout(), EnableBracketedPaste)
        .and_then(|()| main_loop(&mut terminal, &mut app));
    app.stop();
    leave();
    result?;
    if let Some(file) = last_folder {
        config::save_last_folder(&file, &app.folder)
            .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
    }
    Ok(())
}

/// The folder that was asked for, or the one from last time, or the current one.
fn open(
    argument: Option<PathBuf>,
    last_folder: Option<&Path>,
    config: Config,
) -> Result<App, Box<dyn Error>> {
    if argument.is_none()
        && let Some(folder) = last_folder.and_then(config::load_last_folder)
        // Fails if it was deleted meanwhile, or is on a disk that is not there.
        && let Ok(app) = App::new(folder, config.clone())
    {
        return Ok(app);
    }
    let folder = match argument {
        Some(path) => {
            std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => std::env::current_dir()?,
    };
    let app = App::new(folder.clone(), config).map_err(|e| format!("{}: {e}", folder.display()))?;
    Ok(app)
}

fn leave() {
    // On the way out there is nothing better to do about a failure.
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    let _ = ratatui::try_restore();
}

fn main_loop(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    loop {
        terminal.draw(|frame| ui::draw(frame, app))?;
        if event::poll(app.patience())? {
            let action = match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                Event::Paste(text) => {
                    app.paste(&text);
                    None
                }
                _ => None,
            };
            match action {
                Some(Action::Quit) => return Ok(()),
                Some(Action::Run(external)) => {
                    leave();
                    let result = run(*external);
                    enable_raw_mode()?;
                    execute!(
                        io::stdout(),
                        EnterAlternateScreen,
                        Clear(ClearType::All),
                        EnableBracketedPaste
                    )?;
                    // Draws everything again. `terminal.clear()` would first ask
                    // the terminal for the cursor and swallow keys meanwhile.
                    *terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
                    app.reload(None);
                    if let Err(e) = result {
                        app.message("Cannot run", e);
                    }
                }
                Some(Action::CopyText(text)) => {
                    if let Err(e) = clipboard::copy(&text) {
                        app.message("Cannot copy to the clipboard", e.to_string());
                    }
                }
                None => {}
            }
        }
        app.tick();
    }
}

fn run(external: External) -> Result<(), String> {
    let External { mut command, pause } = external;
    let status = command
        .status()
        .map_err(|e| format!("{}: {e}", program(&command)))?;
    if pause {
        if !status.success() {
            println!("\n[{status}]");
        }
        print!("\nPress Enter to return to midrust ");
        let wait = io::stdout()
            .flush()
            .and_then(|()| io::stdin().read_line(&mut String::new()));
        wait.map_err(|e| e.to_string())?;
    } else if status.code() == Some(127) {
        return Err("The program was not found. Check \"editor\" in the settings.".into());
    }
    Ok(())
}

fn program(command: &Command) -> std::path::Display<'_> {
    Path::new(command.get_program()).display()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_in_the_last_folder_if_it_is_still_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let file = root.join("state/last-folder");
        let last = root.join("last one\n");
        std::fs::create_dir(&last).unwrap();
        let folder = |argument: Option<&Path>| {
            let argument = argument.map(Path::to_path_buf);
            open(argument, Some(&file), Config::default())
                .unwrap()
                .folder
        };
        let current = std::env::current_dir().unwrap();
        assert_eq!(folder(None), current, "nothing saved yet");
        config::save_last_folder(&file, &last).unwrap();
        assert_eq!(folder(None), last);
        assert_eq!(folder(Some(&root)), root, "an argument wins");
        std::fs::remove_dir(&last).unwrap();
        assert_eq!(folder(None), current);
        std::fs::write(&file, "nonsense").unwrap();
        assert_eq!(folder(None), current);
    }
}
