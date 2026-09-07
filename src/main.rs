//! Binary entry point: wires up the terminal (raw mode, alternate screen, mouse
//! capture), builds the `App`, hands control to `App::run` for the whole program
//! lifetime, and unwinds the terminal setup again on the way out.
//!
//! Deliberately returns nothing (no `Result`/`?`): this is the outermost frame of
//! the process, so there is nowhere further up to propagate an `Err` to. Every
//! fallible step is therefore handled inline with `match`/`if let`, printing to
//! stderr and bailing out (or, during teardown, just logging and continuing so the
//! terminal is restored as much as possible even if one step failed).

mod app;
mod events;
mod fsops;
mod ui;

use app::App;
use crossterm::{
    // event::{DisableMouseCapture, EnableMouseCapture},
    event::{DisableMouseCapture},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::path::PathBuf;

fn main() {
    // Default to the process's launch directory in both panels...
    let mut start_left = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut start_right = start_left.clone();
    // ...but prefer whatever was saved from the previous session, if available.
    let paths = fsops::load_launch_paths();
    if paths.len() >= 2 {
        start_left = paths[0].clone();
        start_right = paths[1].clone();
    }

    // Raw mode hands us every keypress unprocessed (no line buffering/echo), which
    // the TUI needs for arrow keys, function keys, etc. to work.
    if let Err(e) = enable_raw_mode() {
        eprintln!("Could not enable raw mode: {}", e);
        return;
    }

    // The alternate screen keeps the file manager's UI from scrolling into the
    // user's normal terminal history; mouse capture enables click/double-click support.
    let mut stdout = io::stdout();
    // if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
    if let Err(e) = execute!(stdout, EnterAlternateScreen) {
        eprintln!("Could not enter alternate screen: {}", e);
        let _ = disable_raw_mode();
        return;
    }

    let mut terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(terminal) => terminal,
        Err(e) => {
            eprintln!("Could not create terminal: {}", e);
            let _ = disable_raw_mode();
            return;
        }
    };

    let mut app = App::new(start_left, start_right);
    // Run the whole app; keep the result to report after the terminal is restored
    // so an error message isn't left mangled by leftover raw-mode/alt-screen state.
    let res = app.run(&mut terminal);

    // Save current directories for next launch regardless of how `run` exited.
    if let Err(e) = app.save_state() {
        eprintln!("Could not save state: {}", e);
    }

    // Best-effort teardown: attempt every step even if an earlier one failed, so we
    // leave the user's terminal in as sane a state as possible.
    if let Err(e) = disable_raw_mode() {
        eprintln!("Could not disable raw mode: {}", e);
    }
    if let Err(e) = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    ) {
        eprintln!("Could not leave alternate screen: {}", e);
    }
    if let Err(e) = terminal.show_cursor() {
        eprintln!("Could not show cursor: {}", e);
    }

    // Report the actual app error last, now that the terminal is back to normal.
    if let Err(e) = res {
        eprintln!("Error: {}", e);
    }
}
