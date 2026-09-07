//! Translates raw crossterm key/mouse events into `App` state changes.
//!
//! This module has no rendering knowledge (see `ui.rs`) and no event-loop/terminal
//! setup knowledge (see `app::App::run` / `main.rs`) - it is purely "given this
//! input and the current `Mode`, what should change". Dispatch is centered on
//! `handle_key`, which routes to a mode-specific handler based on `app.mode`.

use crate::app::{self, App, Mode};
use crate::fsops;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::time::{Duration, Instant};

/// Handles a raw mouse event. Behavior depends heavily on `app.mode`:
/// - While a context menu is open, a left click selects/activates the item under it.
/// - Otherwise, a left click focuses whichever panel the pointer is over, moves the
///   cursor to the clicked row (or toggles selection with Ctrl held), and a second
///   quick click on the same panel (double-click) opens/enters the item.
/// - A right click anywhere (outside the context menu) opens the context menu.
pub fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    if matches!(app.mode, Mode::ContextMenu(_)) {
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            // The context menu popup is vertically centered and each item is drawn on
            // its own line preceded by a blank line, hence dividing the local row by 2
            // to map a screen row back to a menu index. Clamped to the last real item
            // (index 5) so clicking below the menu doesn't select a phantom entry.
            let menu_top = app.screen_height.saturating_sub(12) / 2;
            let local_row = mouse.row.saturating_sub(menu_top);
            let item = (local_row / 2).min(5);
            app.mode = Mode::ContextMenu(item as usize);
            // Reuse the keyboard "Enter" handler so click-to-activate and
            // keyboard-to-activate share one code path.
            handle_context_menu(app, KeyCode::Enter);
        }
        return;
    }

    let Some(side) = infer_panel_from_mouse(app, mouse.column) else {
        return;
    };

    // Clicking anywhere on a panel focuses it, even before we look at what kind of
    // click it was.
    app.active = side;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let now = std::time::Instant::now();
            // A "double-click" is: same side as the previous click, within 300ms.
            let is_double = matches!(app.last_mouse_click, Some((last_side, last_at)) if last_side == side && now.duration_since(last_at) < Duration::from_millis(300));
            app.last_mouse_click = Some((side, now));

            if is_double {
                // Double-click opens/enters the entry currently under the cursor,
                // regardless of exactly where on the row the click landed.
                if let Some(entry) = app.active_panel().current().cloned() {
                    if !entry.is_parent {
                        if entry.is_dir {
                            app.active_panel_mut().enter_selected();
                        } else if let Err(e) = fsops::open_or_run(&entry.path) {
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

            // Row 4 is where the first listing row starts (see `ui::draw_panel`'s
            // header/border layout); everything above that isn't a file row.
            let panel_top = 4u16;
            let row_in_panel = mouse.row.saturating_sub(panel_top) as usize;
            if !panel.entries.is_empty() {
                if mouse.modifiers.contains(KeyModifiers::CONTROL) {
                    // Ctrl+click marks the entry under the cursor for a bulk operation
                    // instead of moving the cursor to the click position.
                    panel.toggle_selected(1);
                } else {
                    let max = panel.entries.len().saturating_sub(1);
                    panel.selected = row_in_panel.min(max);
                }
            }
        }
        MouseEventKind::Down(MouseButton::Right) => {
            app.mode = Mode::ContextMenu(0);
        }
        _ => {}
    }
}

/// Maps a mouse column to a panel side by simple horizontal midpoint - the layout
/// always splits the screen 50/50 between the two panels (see `ui::draw`).
/// Falls back to an assumed 80-column width if the real size hasn't been recorded
/// yet (e.g. the very first event before a frame has been drawn).
fn infer_panel_from_mouse(app: &App, x: u16) -> Option<app::Side> {
    let width = if app.screen_width > 0 { app.screen_width } else { 80 };
    let mid = width / 2;
    if x < mid {
        Some(app::Side::Left)
    } else {
        Some(app::Side::Right)
    }
}

/// Top-level keyboard dispatch, called once per key-press event from `App::run`.
///
/// Two special cases are handled before mode dispatch:
/// - Any key while a `Message` popup is showing simply dismisses it (the key is
///   "consumed" and not passed through to whatever mode would normally handle it).
/// - Esc in `Normal` mode implements "press twice quickly to quit" rather than
///   quitting immediately, so a stray Esc (e.g. meant to cancel something else)
///   doesn't accidentally close the whole app.
pub fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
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

    // Route to whichever handler understands the current popup/prompt state.
    match &mut app.mode {
        Mode::Normal => handle_normal_key(app, code, mods),
        Mode::Mkdir(_) => handle_text_prompt(app, code, TextPromptKind::Mkdir),
        Mode::Rename(_) => handle_text_prompt(app, code, TextPromptKind::Rename),
        Mode::CreateFile(_) => handle_text_prompt(app, code, TextPromptKind::CreateFile),
        Mode::Search { .. } => handle_search_prompt(app, code),
        Mode::ConfirmDelete => handle_confirm_delete(app, code),
        Mode::QuickJump(_) => handle_quickjump(app, code),
        Mode::ContextMenu(_) => handle_context_menu(app, code),
        Mode::Preview(_) => handle_preview(app, code),
        Mode::ConfirmOverwrite { .. } => handle_overwrite_confirm(app, code),
        Mode::Message(_) => {}
        Mode::Help => handle_help(app, code),
    }
}

/// Distinguishes which action a generic `TextPrompt` (Mkdir/Rename/CreateFile)
/// should perform once the user presses Enter. Search has its own dedicated
/// `handle_search_prompt` instead of going through this enum.
enum TextPromptKind {
    Mkdir,
    Rename,
    CreateFile,
}

/// Shared editing logic for the Mkdir/Rename/CreateFile popups: arrow keys and
/// Backspace edit the embedded `TextPrompt`, Esc cancels, and Enter commits by
/// calling the relevant `fsops` function and refreshing the active panel.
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
                        let new_path = app.active_panel().cwd.join(&name);
                        app.active_panel_mut().refresh();
                        app.active_panel_mut().select_path(&new_path);
                    }
                }
                TextPromptKind::Rename => {
                    if let Some(entry) = app.active_panel().current().cloned() {
                        if let Err(e) = fsops::rename_entry(&entry.path, &name) {
                            app.set_message(format!("Could not rename: {}", e));
                        } else {
                            let new_path = entry.path.parent().unwrap_or(&entry.path).join(&name);
                            app.active_panel_mut().refresh();
                            app.active_panel_mut().select_path(&new_path);
                        }
                    }
                }
                TextPromptKind::CreateFile => {
                    if let Err(e) = fsops::make_file(&app.active_panel().cwd, &name) {
                        app.set_message(format!("Could not create file: {}", e));
                    } else {
                        let new_path = app.active_panel().cwd.join(&name);
                        app.active_panel_mut().refresh();
                        app.active_panel_mut().select_path(&new_path);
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

/// Editing logic for the Ctrl+F / Ctrl+Shift+F search popup. Similar shape to
/// `handle_text_prompt` but kept separate because the prompt lives inside
/// `Mode::Search { kind, prompt }` (an extra field) rather than a bare `TextPrompt`,
/// and confirming applies the query as a live filter instead of calling into `fsops`.
fn handle_search_prompt(app: &mut App, code: KeyCode) {
    let kind = match &app.mode {
        Mode::Search { kind, .. } => *kind,
        _ => return,
    };

    match code {
        KeyCode::Esc => {
            app.active_panel_mut().clear_search();
            app.mode = Mode::Normal;
        }
        KeyCode::Enter => {
            let query = match &app.mode {
                Mode::Search { prompt, .. } => prompt.text.trim().to_string(),
                _ => return,
            };
            app.active_panel_mut().set_search(kind, query.clone());
            app.mode = Mode::Normal;
            if query.is_empty() {
                app.set_message(if matches!(kind, app::SearchKind::Content) {
                    app.locale.tr("search-content")
                } else {
                    app.locale.tr("search-name")
                });
            }
        }
        KeyCode::Backspace => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.delete_back();
            }
        }
        KeyCode::Left => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.move_left();
            }
        }
        KeyCode::Right => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.move_right();
            }
        }
        KeyCode::Home => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.cursor = prompt.text.chars().count();
            }
        }
        KeyCode::Char(c) => {
            if let Mode::Search { prompt, .. } = &mut app.mode {
                prompt.insert_char(c);
            }
        }
        _ => {}
    }
}

/// Handles the F8/Delete confirmation popup: any key other than y/Y cancels
/// (mirroring typical "press anything else to back out" confirm-dialog UX).
fn handle_confirm_delete(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if let Some(entry) = app.active_panel().current().cloned() {
                if !entry.is_parent {
                    if let Err(e) = fsops::delete_entry(&entry.path) {
                        // Deletion failed - surface the error instead of silently
                        // returning to Normal mode as if nothing happened.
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

/// Handles the F9 drive/root picker: Up/Down move the highlighted row (clamped to
/// the list bounds), Enter jumps the active panel there, Esc cancels.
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

/// Handles the Ctrl+M / right-click context menu. The menu item order here must
/// stay in sync with the labels drawn by `ui::draw_context_menu`. Each `sel` value
/// maps to one action: 0=New Folder, 1=New File, 2=Open With, 3=Add Tab Pair,
/// 4=Toggle Mark, 5=Toggle Hidden Files, 6=Eject USB.
fn handle_context_menu(app: &mut App, code: KeyCode) {
    let sel = if let Mode::ContextMenu(s) = app.mode { s } else { return; };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up => app.mode = Mode::ContextMenu(sel.saturating_sub(1)),
        KeyCode::Down => app.mode = Mode::ContextMenu(sel.saturating_add(1).min(6)),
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
                    app.active_panel_mut().toggle_selected(1);
                }
                5 => {
                    app.active_panel_mut().toggle_hidden_files();
                }
                6 => {
                    eject_active_drive(app);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Handles the F3 read-only preview popup: Esc or 'q' closes it, everything else
/// is ignored (there's no scrolling/interaction beyond dismissing it).
fn handle_preview(app: &mut App, code: KeyCode) {
    match code {
        KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Normal,
        _ => {}
    }
}

/// Handles the F1 keyboard shortcut reference: any key closes it.
fn handle_help(app: &mut App, _code: KeyCode) {
    app.mode = Mode::Normal;
}

/// Handles the "this would overwrite existing files" confirmation raised by
/// `do_copy`/`do_move` when a bulk operation collides with existing files at the
/// destination. Confirming performs every pending transfer; per-file errors are
/// intentionally swallowed (`let _ =`) here since a bulk operation on N files
/// shouldn't abort or block on a message popup for each individual failure.
fn handle_overwrite_confirm(app: &mut App, code: KeyCode) {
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
}

/// The main keymap for `Mode::Normal`. Every arm mutates `app` directly rather
/// than returning a value, since key handling here is inherently about causing
/// side effects (moving the cursor, opening a popup, copying files, ...).
/// `app.sync_tab_pair()` runs unconditionally at the end because almost any key
/// press here could have changed a panel's `cwd`, and it's cheap/idempotent to
/// keep the current tab's bookmark up to date on every keystroke rather than
/// tracking exactly which branches need it.
fn handle_normal_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    match code {
        KeyCode::Char('q') => app.should_quit = true,
        KeyCode::F(1) => app.mode = Mode::Help,
        KeyCode::F(10) => app.should_quit = true,
        KeyCode::Tab => app.swap_active(),
        KeyCode::Char('t') if mods.contains(KeyModifiers::CONTROL) => app.add_panel(),
        KeyCode::PageUp if mods.contains(KeyModifiers::CONTROL) => app.prev_tab(),
        KeyCode::PageDown if mods.contains(KeyModifiers::CONTROL) => app.next_tab(),
        KeyCode::PageUp => app.active_panel_mut().page_up(12),
        KeyCode::PageDown => app.active_panel_mut().page_down(12),
        KeyCode::Up if mods.contains(KeyModifiers::CONTROL) => app.active_panel_mut().toggle_selected(-1),
        KeyCode::Down if mods.contains(KeyModifiers::CONTROL) => app.active_panel_mut().toggle_selected(1),
        KeyCode::Up | KeyCode::Char('k') => app.active_panel_mut().move_up(),
        KeyCode::Down | KeyCode::Char('j') => app.active_panel_mut().move_down(),
        KeyCode::Home => app.active_panel_mut().go_top(),
        KeyCode::End => app.active_panel_mut().go_bottom(),
        KeyCode::Char('l') => {
            if mods.contains(KeyModifiers::CONTROL) {
                app.cycle_locale();
            } else {
                enter_or_open(app);
            }
        }
        KeyCode::Enter => enter_or_open(app),
        KeyCode::Char('h') => {
            if mods.contains(KeyModifiers::CONTROL) {
                app.toggle_hidden_files();
            } else {
                app.active_panel_mut().go_up_dir();
            }
        }
        KeyCode::Backspace | KeyCode::Left => app.active_panel_mut().go_up_dir(),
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
        KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL) => {
            app.mode = Mode::Search {
                kind: app::SearchKind::Name,
                prompt: app::TextPrompt::new(),
            };
        }
        KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT) => {
            app.mode = Mode::Search {
                kind: app::SearchKind::Content,
                prompt: app::TextPrompt::new(),
            };
        }
        KeyCode::Char('m') if mods.contains(KeyModifiers::CONTROL) => {
            app.mode = Mode::ContextMenu(0);
        }
        KeyCode::Char('e') if mods.contains(KeyModifiers::CONTROL) => {
            eject_active_drive(app);
        }
        KeyCode::Char(' ') => app.active_panel_mut().toggle_selected(1),
        KeyCode::Char('b') if mods.contains(KeyModifiers::CONTROL) => {
            let panel = app.active_panel_mut();
            panel.recursive = !panel.recursive;
            panel.refresh();
        }
        _ => {}
    }
    app.sync_tab_pair();
}

/// Shared behavior for Enter/'l': navigate into a directory, go up via "..",
/// or open a regular file - running it if it's a recognized shell script (see
/// `fsops::run_script`), otherwise via the OS default handler.
fn enter_or_open(app: &mut App) {
    let panel = app.active_panel().current().cloned();
    if let Some(entry) = panel {
        if entry.is_parent {
            app.active_panel_mut().go_up_dir();
        } else if entry.is_dir {
            app.active_panel_mut().enter_selected();
        } else if let Err(e) = fsops::open_or_run(&entry.path) {
            app.set_message(format!("Could not open file: {}", e));
        }
    }
}

/// F5: copies the active panel's selected entries (or just the highlighted one)
/// into the other panel's directory.
///
/// Each entry is checked individually for a same-source-and-destination guard and
/// for a pre-existing file at the destination; anything that would collide is
/// deferred into `pending` and, if non-empty, surfaced as one combined overwrite
/// confirmation rather than prompting per-file. Entries that don't collide are
/// copied immediately so a large batch isn't held up waiting on confirmation for
/// the few that do.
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

/// F6: same collision-batching strategy as `do_copy`, but moves entries instead
/// (see `fsops::move_entry` for the rename-with-copy-fallback logic).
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

/// Ejects the drive the active panel is on. Checks removability *before* doing
/// anything else, so trying to eject a fixed/system drive just shows a message
/// instead of relocating panels off a drive that was never going to be ejected.
fn eject_active_drive(app: &mut App) {
    let path = app.active_panel().cwd.clone();
    match fsops::is_removable_drive(&path) {
        Ok(true) => {
            app.relocate_panels_off_drive(&path);
            if let Err(e) = fsops::eject_drive(&path) {
                app.set_message(format!("Could not eject drive: {}", e));
            }
        }
        Ok(false) => app.set_message("This is not a removable drive."),
        Err(e) => app.set_message(format!("Could not eject drive: {}", e)),
    }
}

/// Unit tests covering the trickier, purely logical bits of this module (cursor
/// math, timing-based gestures, hit-testing) that don't need a real terminal.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TextPrompt;
    use std::path::PathBuf;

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
        panel.toggle_selected(1);
        assert!(panel.selected_paths.contains(&PathBuf::from("./a.txt")));
        assert_eq!(panel.selected, 1);
    }
}
