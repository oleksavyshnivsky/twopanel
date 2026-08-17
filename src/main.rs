mod app;
mod fsops;
mod ui;

use app::{App, Mode};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() -> io::Result<()> {
    let mut start_left = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut start_right = start_left.clone();
    let paths = fsops::load_launch_paths();
    if paths.len() >= 2 {
        start_left = paths[0].clone();
        start_right = paths[1].clone();
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(start_left, start_right);
    let res = run(&mut terminal, &mut app);

    if let Err(e) = app.save_state() {
        eprintln!("Could not save state: {}", e);
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(e) = res {
        eprintln!("Error: {}", e);
    }
    Ok(())
}

fn run(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> io::Result<()> {
    loop {
        app.screen_width = terminal.size()?.x;
        app.screen_width = terminal.size()?.x;
        app.screen_height = terminal.size()?.y;
        terminal.draw(|f| ui::draw(f, app))?;

        if event::poll(Duration::from_millis(200))? {
            match event::read()? {
                Event::Key(key) => {
                    if key.kind == KeyEventKind::Release {
                        continue;
                    }
                    handle_key(app, key.code, key.modifiers);
                }
                Event::Mouse(mouse) => handle_mouse(app, mouse),
                Event::FocusGained => {
                    app.left.refresh();
                    app.right.refresh();
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    if matches!(app.mode, Mode::ContextMenu(_)) {
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let menu_top = app.screen_height.saturating_sub(12) / 2;
            let local_row = mouse.row.saturating_sub(menu_top);
            let item = (local_row / 2).min(4);
            app.mode = Mode::ContextMenu(item as usize);
            handle_context_menu(app, KeyCode::Enter);
        }
        return;
    }

    let Some(side) = infer_panel_from_mouse(app, mouse.column) else {
        return;
    };

    app.active = side;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let now = std::time::Instant::now();
            let is_double = matches!(app.last_mouse_click, Some((last_side, last_at)) if last_side == side && now.duration_since(last_at) < Duration::from_millis(300));
            app.last_mouse_click = Some((side, now));

            if is_double {
                if let Some(entry) = app.active_panel().current().cloned() {
                    if !entry.is_parent {
                        if entry.is_dir {
                            app.active_panel_mut().enter_selected();
                        } else if let Err(e) = fsops::open_path(&entry.path) {
                            app.set_message(format!("Could not open file: {}", e));
                        }
                    }
                }
                return;
            }

            let panel = match side {
                app::Side::Left => &mut app.left,
                app::Side::Right => &mut app.right,
            };

            let raw_index = mouse.row.saturating_sub(1) as usize;
            if !panel.entries.is_empty() {
                if mouse.modifiers.contains(KeyModifiers::CONTROL) {
                    panel.toggle_selected();
                } else {
                    let max = panel.entries.len().saturating_sub(1);
                    panel.selected = raw_index.min(max);
                }
            }
        }
        MouseEventKind::Down(MouseButton::Right) => {
            app.mode = Mode::ContextMenu(0);
        }
        _ => {}
    }
}

fn infer_panel_from_mouse(app: &App, x: u16) -> Option<app::Side> {
    let width = if app.screen_width > 0 { app.screen_width } else { 80 };
    let mid = width / 2;
    if x < mid {
        Some(app::Side::Left)
    } else {
        Some(app::Side::Right)
    }
}

fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    if let Mode::Message(_) = &app.mode {
        app.mode = Mode::Normal;
        return;
    }

    if code == KeyCode::Esc && matches!(app.mode, Mode::Normal) {
        let now = Instant::now();
        let should_quit = app
            .last_escape
            .map(|last| now.duration_since(last) < Duration::from_millis(400))
            .unwrap_or(false);
        app.last_escape = Some(now);
        if should_quit {
            app.should_quit = true;
        }
        return;
    }

    match &mut app.mode {
        Mode::Normal => handle_normal_key(app, code, mods),
        Mode::Mkdir(_) => handle_text_prompt(app, code, TextPromptKind::Mkdir),
        Mode::Rename(_) => handle_text_prompt(app, code, TextPromptKind::Rename),
        Mode::CreateFile(_) => handle_text_prompt(app, code, TextPromptKind::CreateFile),
        Mode::ConfirmDelete => handle_confirm_delete(app, code),
        Mode::QuickJump(_) => handle_quickjump(app, code),
        Mode::ContextMenu(_) => handle_context_menu(app, code),
        Mode::Preview(_) => handle_preview(app, code),
        Mode::ConfirmOverwrite { .. } => handle_overwrite_confirm(app, code),
        Mode::Message(_) => {}
    }
}

enum TextPromptKind {
    Mkdir,
    Rename,
    CreateFile,
}

fn handle_text_prompt(app: &mut App, code: KeyCode, kind: TextPromptKind) {
    let prompt: &mut app::TextPrompt = match &mut app.mode {
        Mode::Mkdir(p) | Mode::Rename(p) | Mode::CreateFile(p) => p,
        _ => return,
    };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let name = prompt.text.trim().to_string();
            app.mode = Mode::Normal;
            if name.is_empty() {
                return;
            }
            match kind {
                TextPromptKind::Mkdir => {
                    if let Err(e) = fsops::make_dir(&app.active_panel().cwd, &name) {
                        app.set_message(format!("Could not create folder: {}", e));
                    } else {
                        app.active_panel_mut().refresh();
                    }
                }
                TextPromptKind::Rename => {
                    if let Some(entry) = app.active_panel().current().cloned() {
                        if let Err(e) = fsops::rename_entry(&entry.path, &name) {
                            app.set_message(format!("Could not rename: {}", e));
                        } else {
                            app.active_panel_mut().refresh();
                        }
                    }
                }
                TextPromptKind::CreateFile => {
                    if let Err(e) = fsops::make_file(&app.active_panel().cwd, &name) {
                        app.set_message(format!("Could not create file: {}", e));
                    } else {
                        app.active_panel_mut().refresh();
                    }
                }
            }
        }
        KeyCode::Backspace => {
            prompt.delete_back();
        }
        KeyCode::Left => {
            prompt.move_left();
        }
        KeyCode::Right => {
            prompt.move_right();
        }
        KeyCode::Home => {
            prompt.cursor = 0;
        }
        KeyCode::End => {
            prompt.cursor = prompt.text.chars().count();
        }
        KeyCode::Char(c) => {
            prompt.insert_char(c);
        }
        _ => {}
    }
}

fn handle_confirm_delete(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if let Some(entry) = app.active_panel().current().cloned() {
                if !entry.is_parent {
                    if let Err(e) = fsops::delete_entry(&entry.path) {
                        app.mode = Mode::Message(format!("Could not delete: {}", e));
                        return;
                    }
                }
            }
            app.active_panel_mut().refresh();
            app.mode = Mode::Normal;
        }
        _ => app.mode = Mode::Normal,
    }
}

fn handle_quickjump(app: &mut App, code: KeyCode) {
    let sel = if let Mode::QuickJump(s) = app.mode {
        s
    } else {
        return;
    };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up => app.mode = Mode::QuickJump(sel.saturating_sub(1)),
        KeyCode::Down => {
            let max = app.roots.len().saturating_sub(1);
            app.mode = Mode::QuickJump((sel + 1).min(max));
        }
        KeyCode::Enter => {
            if let Some(p) = app.roots.get(sel).cloned() {
                app.active_panel_mut().set_dir(p);
            }
            app.mode = Mode::Normal;
        }
        _ => {}
    }
}

fn handle_context_menu(app: &mut App, code: KeyCode) {
    let sel = if let Mode::ContextMenu(s) = app.mode { s } else { return; };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up => app.mode = Mode::ContextMenu(sel.saturating_sub(1)),
        KeyCode::Down => app.mode = Mode::ContextMenu(sel.saturating_add(1).min(5)),
        KeyCode::Enter => {
            app.mode = Mode::Normal;
            match sel {
                0 => {
                    app.mode = Mode::Mkdir(app::TextPrompt::new());
                }
                1 => {
                    app.mode = Mode::CreateFile(app::TextPrompt::new());
                }
                2 => {
                    if let Some(entry) = app.active_panel().current() {
                        if !entry.is_parent {
                            let _ = fsops::open_with(&entry.path);
                        }
                    }
                }
                3 => {
                    app.add_panel();
                }
                4 => {
                    app.active_panel_mut().toggle_selected();
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn handle_preview(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Normal,
        _ => {}
    }
}

fn handle_overwrite_confirm(app: &mut App, code: KeyCode) {
    let entries = match &app.mode {
        Mode::ConfirmOverwrite { paths, .. } => paths.clone(),
        _ => return,
    };

    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if let Mode::ConfirmOverwrite { op, paths } = &app.mode {
                let dest = app.dest_dir();
                for src in paths {
                    let path = std::path::PathBuf::from(src);
                    match op {
                        app::TransferOp::Copy => {
                            let _ = fsops::copy_entry(&path, &dest);
                        }
                        app::TransferOp::Move => {
                            let _ = fsops::move_entry(&path, &dest);
                        }
                    }
                }
                app.mode = Mode::Normal;
                app.refresh_both();
            }
        }
        _ => app.mode = Mode::Normal,
    }

    let _ = entries;
}

#[cfg(test)]
mod tests {
    use crate::app::TextPrompt;
    use super::*;

    #[test]
    fn text_prompt_cursor_moves_and_inserts() {
        let mut prompt = TextPrompt::new();
        prompt.insert_char('a');
        prompt.insert_char('b');
        prompt.move_left();
        prompt.insert_char('x');
        assert_eq!(prompt.text, "axb");
        assert_eq!(prompt.cursor, 2);
        prompt.move_left();
        prompt.move_left();
        prompt.insert_char('y');
        assert_eq!(prompt.text, "yaxb");
        assert_eq!(prompt.cursor, 1);
    }

    #[test]
    fn double_escape_exits_only_after_second_press() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));
        app.mode = Mode::Normal;

        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(!app.should_quit);

        app.last_escape = Some(Instant::now() - Duration::from_millis(100));
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert!(app.should_quit);
    }

    #[test]
    fn mouse_panel_detection_uses_terminal_width() {
        let app = App::new(PathBuf::from("."), PathBuf::from("."));
        let app = App { screen_width: 120, ..app };
        assert!(matches!(infer_panel_from_mouse(&app, 10), Some(app::Side::Left)));
        assert!(matches!(infer_panel_from_mouse(&app, 60), Some(app::Side::Right)));
    }

    #[test]
    fn toggle_selected_moves_cursor_to_next_entry() {
        use crate::app::Panel;

        let mut panel = Panel::new(PathBuf::from("."));
        panel.entries = vec![
            crate::fsops::Entry {
                name: "a.txt".into(),
                path: PathBuf::from("./a.txt"),
                is_dir: false,
                size: 1,
                modified: None,
                is_parent: false,
            },
            crate::fsops::Entry {
                name: "b.txt".into(),
                path: PathBuf::from("./b.txt"),
                is_dir: false,
                size: 1,
                modified: None,
                is_parent: false,
            },
        ];
        panel.selected = 0;
        panel.toggle_selected();
        assert!(panel.selected_paths.contains(&PathBuf::from("./a.txt")));
        assert_eq!(panel.selected, 1);
    }
}

fn handle_normal_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    match code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::F(10) => app.should_quit = true,
        KeyCode::Tab => app.swap_active(),
        KeyCode::PageUp if mods.contains(KeyModifiers::CONTROL) => app.prev_tab(),
        KeyCode::PageDown if mods.contains(KeyModifiers::CONTROL) => app.next_tab(),
        KeyCode::PageUp => app.active_panel_mut().page_up(12),
        KeyCode::PageDown => app.active_panel_mut().page_down(12),
        KeyCode::Up | KeyCode::Char('k') => app.active_panel_mut().move_up(),
        KeyCode::Down | KeyCode::Char('j') => app.active_panel_mut().move_down(),
        KeyCode::Home => app.active_panel_mut().go_top(),
        KeyCode::End => app.active_panel_mut().go_bottom(),
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
            let panel = app.active_panel().current().cloned();
            if let Some(entry) = panel {
                if entry.is_parent {
                    app.active_panel_mut().go_up_dir();
                } else if entry.is_dir {
                    app.active_panel_mut().enter_selected();
                } else if !entry.is_parent {
                    if let Err(e) = fsops::open_path(&entry.path) {
                        app.set_message(format!("Could not open file: {}", e));
                    }
                }
            }
        }
        KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => app.active_panel_mut().go_up_dir(),
        KeyCode::F(2) => {
            if let Some(e) = app.active_panel().current() {
                if !e.is_parent {
                    app.mode = Mode::Rename(app::TextPrompt::with_text(e.name.clone()));
                }
            }
        }
        KeyCode::F(3) => {
            if let Some(entry) = app.active_panel().current() {
                if !entry.is_parent {
                    app.mode = Mode::Preview(entry.path.clone());
                }
            }
        }
        KeyCode::F(4) => app.active_panel_mut().cycle_sort(),
        KeyCode::F(5) => do_copy(app),
        KeyCode::F(6) => do_move(app),
        KeyCode::F(7) => app.mode = Mode::Mkdir(app::TextPrompt::new()),
        KeyCode::F(8) | KeyCode::Delete => {
            if let Some(e) = app.active_panel().current() {
                if !e.is_parent {
                    app.mode = Mode::ConfirmDelete;
                }
            }
        }
        KeyCode::F(9) => {
            app.roots = fsops::list_roots();
            app.mode = Mode::QuickJump(0);
        }
        KeyCode::Char(' ') => app.active_panel_mut().toggle_selected(),
        KeyCode::Char('b') if mods.contains(KeyModifiers::CONTROL) => {
            let panel = app.active_panel_mut();
            panel.recursive = !panel.recursive;
            panel.refresh();
        }
        KeyCode::Char('m') if mods.contains(KeyModifiers::CONTROL) => {
            app.mode = Mode::ContextMenu(0);
        }
        _ => {}
    }
    app.sync_tab_pair();
}

fn do_copy(app: &mut App) {
    let panel = app.active_panel();
    let entries = panel.selected_entries();
    if entries.is_empty() {
        return;
    }
    let dest = app.dest_dir();
    let mut pending = Vec::new();
    for entry in entries {
        if entry.is_parent {
            continue;
        }
        if dest == entry.path {
            app.set_message("Source and destination are the same.");
            return;
        }
        let target = dest.join(entry.path.file_name().unwrap_or_default());
        if target.exists() {
            pending.push(entry.path.clone());
        } else {
            match fsops::copy_entry(&entry.path, &dest) {
                Ok(()) => {}
                Err(e) => {
                    app.set_message(format!("Copy failed: {}", e));
                    return;
                }
            }
        }
    }
    if !pending.is_empty() {
        app.mode = Mode::ConfirmOverwrite { op: app::TransferOp::Copy, paths: pending };
    } else {
        app.refresh_both();
    }
}

fn do_move(app: &mut App) {
    let panel = app.active_panel();
    let entries = panel.selected_entries();
    if entries.is_empty() {
        return;
    }
    let dest = app.dest_dir();
    let mut pending = Vec::new();
    for entry in entries {
        if entry.is_parent {
            continue;
        }
        if dest == entry.path {
            app.set_message("Source and destination are the same.");
            return;
        }
        let target = dest.join(entry.path.file_name().unwrap_or_default());
        if target.exists() {
            pending.push(entry.path.clone());
        } else {
            match fsops::move_entry(&entry.path, &dest) {
                Ok(()) => {}
                Err(e) => {
                    app.set_message(format!("Move failed: {}", e));
                    return;
                }
            }
        }
    }
    if !pending.is_empty() {
        app.mode = Mode::ConfirmOverwrite { op: app::TransferOp::Move, paths: pending };
    } else {
        app.refresh_both();
    }
}
