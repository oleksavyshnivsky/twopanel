//! Translates raw crossterm key/mouse events into `App` state changes.
//!
//! This module has no rendering knowledge (see `ui.rs`) and no event-loop/terminal
//! setup knowledge (see `app::App::run` / `main.rs`) - it is purely "given this
//! input and the current `Mode`, what should change". Dispatch is centered on
//! `handle_key`, which routes to a mode-specific handler based on `app.mode`.

use crate::app::{self, App, Mode};
use crate::archive;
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
                enter_or_open(app);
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
    let width = if app.screen_width > 0 {
        app.screen_width
    } else {
        80
    };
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
    // Text prompts must preserve the active layout so users can enter localized
    // filenames. Everywhere else, convert character keys to the command letter
    // from the same physical key in the Latin layout.
    let accepts_text = matches!(
        &app.mode,
        Mode::Mkdir(_)
            | Mode::Rename(_)
            | Mode::CreateFile(_)
            | Mode::Search { .. }
            | Mode::EditArchivePassword { .. }
            | Mode::ExtractPassword { .. }
            | Mode::AddArchivePassword { .. }
    );
    let code = if accepts_text {
        code
    } else {
        normalize_shortcut_code(code)
    };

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
        Mode::Bookmarks { .. } => handle_bookmarks(app, code),
        Mode::ContextMenu(_) => handle_context_menu(app, code),
        Mode::Preview(_) => handle_preview(app, code),
        Mode::ConfirmOverwrite { .. } => handle_overwrite_confirm(app, code),
        Mode::ConfirmSwitchToUsb(_) => handle_usb_confirm(app, code),
        Mode::ArchivePassword { .. } => handle_archive_password(app, code),
        Mode::EditArchivePassword { .. } => handle_archive_password_edit(app, code, mods),
        Mode::ExtractPassword { .. } => handle_extract_password(app, code, mods),
        Mode::ConfirmArchiveAdd(_) => handle_archive_add_confirm(app, code),
        Mode::AddArchivePassword { .. } => handle_archive_add_password(app, code, mods),
        Mode::Message(_) => {}
        Mode::Help => handle_help(app, code),
    }
}

/// Maps characters produced by Cyrillic layouts back to the Latin letter on the
/// same physical key. Latin command letters are normalized as well so shortcuts
/// work with Caps Lock or Shift without changing text-entry behavior.
fn normalize_shortcut_code(code: KeyCode) -> KeyCode {
    let KeyCode::Char(c) = code else {
        return code;
    };

    let letter = match c {
        'q' | 'Q' | 'й' | 'Й' => 'q',
        'a' | 'A' | 'ф' | 'Ф' => 'a',
        't' | 'T' | 'е' | 'Е' => 't',
        'y' | 'Y' | 'н' | 'Н' => 'y',
        'e' | 'E' | 'у' | 'У' => 'e',
        'h' | 'H' | 'р' | 'Р' => 'h',
        'j' | 'J' | 'о' | 'О' => 'j',
        'k' | 'K' | 'л' | 'Л' => 'k',
        'l' | 'L' | 'д' | 'Д' => 'l',
        'f' | 'F' | 'а' | 'А' => 'f',
        'm' | 'M' | 'ь' | 'Ь' => 'm',
        'b' | 'B' | 'и' | 'И' => 'b',
        'd' | 'D' | 'в' | 'В' => 'd',
        'o' | 'O' | 'щ' | 'Щ' => 'o',
        other => other,
    };

    KeyCode::Char(letter)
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

/// Handles the F8/Delete confirmation popup: any key other than y/Y (or Ukrainian н/Н) cancels
/// (mirroring typical "press anything else to back out" confirm-dialog UX).
fn handle_confirm_delete(app: &mut App, code: KeyCode) {
    match code {
        // Accept 'y'/'Y' (Latin keyboard) and 'н'/'Н' (Ukrainian keyboard - same physical key)
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('н') | KeyCode::Char('Н') => {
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
            app.active_panel_mut().clear_selection();
            app.active_panel_mut().refresh();
            app.mode = Mode::Normal;
        }
        _ => app.mode = Mode::Normal,
    }
}

/// Handles the F9 drive/root picker: Up/Down move the highlighted row (clamped to
/// the list bounds), Enter jumps the active panel to the selected disc. Smart
/// behavior: if the selected disc is the same as the active panel's current disc,
/// navigate to the folder shown on the non-active panel; otherwise navigate to the
/// root of the selected disc. Esc cancels.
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
                // Determine the target directory based on whether the selected disc
                // is the same as the active panel's current disc.
                let active_disc = app.active_panel().cwd.clone();
                let target_dir = if drives_are_same(&p, &active_disc) {
                    // Same disc: navigate to the folder of the non-active panel
                    match app.active {
                        crate::app::Side::Left => app.right.cwd.clone(),
                        crate::app::Side::Right => app.left.cwd.clone(),
                    }
                } else {
                    // Different disc: check if it's the system disc, use stored dir if available, else root
                    let home_dir = fsops::get_home_dir();
                    if drives_are_same(&p, &home_dir) {
                        // System disc (where home directory is): navigate to home
                        home_dir
                    } else {
                        // Non-system disc: look for a stored directory on this disc in tabs
                        let mut stored_dir: Option<std::path::PathBuf> = None;
                        for (left, right) in &app.tabs {
                            if drives_are_same(&p, left) {
                                stored_dir = Some(left.clone());
                                break;
                            }
                            if drives_are_same(&p, right) {
                                stored_dir = Some(right.clone());
                                break;
                            }
                        }
                        // Use stored directory if found, otherwise use disc root
                        stored_dir.unwrap_or_else(|| p.clone())
                    }
                };
                app.active_panel_mut().set_dir(target_dir);
            }
            app.mode = Mode::Normal;
            // Sync the tab pair after navigation to ensure tab state is updated
            app.sync_tab_pair();
        }
        _ => {}
    }
}

fn validate_bookmark(path: &std::path::Path) -> std::io::Result<()> {
    let metadata = std::fs::metadata(path);
    if let Ok(metadata) = &metadata {
        if metadata.is_dir() {
            std::fs::read_dir(path)?;
            return Ok(());
        }
    }
    for ancestor in path.ancestors() {
        if archive::is_zip(ancestor) && ancestor.is_file() {
            let directory = path.strip_prefix(ancestor).map_err(std::io::Error::other)?;
            if directory.as_os_str().is_empty() {
                archive::list(ancestor, directory, true)?;
                return Ok(());
            }
            let parent = directory.parent().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid ZIP folder")
            })?;
            if archive::list(ancestor, parent, true)?
                .iter()
                .any(|entry| !entry.is_parent && entry.is_dir && entry.path == path)
            {
                return Ok(());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ZIP folder no longer exists",
            ));
        }
    }
    match metadata {
        Err(error) => Err(error),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "Not a folder",
        )),
    }
}

fn open_bookmarks(app: &mut App, storage: std::path::PathBuf) {
    match fsops::load_bookmarks(&storage) {
        Ok(paths) => {
            app.mode = Mode::Bookmarks {
                paths,
                selected: 0,
                storage,
                error: None,
            }
        }
        Err(error) => app.set_message(format!("Could not load bookmarks: {}", error)),
    }
}

fn handle_bookmarks(app: &mut App, code: KeyCode) {
    let Mode::Bookmarks {
        paths,
        selected,
        storage,
        ..
    } = &app.mode
    else {
        return;
    };
    let (mut paths, selected, storage) = (paths.clone(), *selected, storage.clone());
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => {
            let next = match code {
                KeyCode::Up => selected.saturating_sub(1),
                KeyCode::Down => (selected + 1).min(paths.len().saturating_sub(1)),
                KeyCode::Home => 0,
                KeyCode::End => paths.len().saturating_sub(1),
                _ => unreachable!(),
            };
            app.mode = Mode::Bookmarks {
                paths,
                selected: next,
                storage,
                error: None,
            };
        }
        KeyCode::Char('a') => {
            let result = std::path::absolute(&app.active_panel().cwd).and_then(|path| {
                validate_bookmark(&path)?;
                Ok(path)
            });
            let path = match result {
                Ok(path) => path,
                Err(error) => {
                    if let Mode::Bookmarks { error: message, .. } = &mut app.mode {
                        *message = Some(format!("Could not bookmark folder: {}", error));
                    }
                    return;
                }
            };
            if paths.contains(&path) {
                if let Mode::Bookmarks { error, .. } = &mut app.mode {
                    *error = Some(app.locale.tr("bookmark-exists"));
                }
                return;
            }
            paths.push(path);
            match fsops::save_bookmarks(&storage, &paths) {
                Ok(()) => {
                    app.mode = Mode::Bookmarks {
                        selected: paths.len() - 1,
                        paths,
                        storage,
                        error: None,
                    }
                }
                Err(error) => {
                    if let Mode::Bookmarks { error: message, .. } = &mut app.mode {
                        *message = Some(format!("Could not save bookmarks: {}", error));
                    }
                }
            }
        }
        KeyCode::Delete if selected < paths.len() => {
            paths.remove(selected);
            match fsops::save_bookmarks(&storage, &paths) {
                Ok(()) => {
                    app.mode = Mode::Bookmarks {
                        selected: selected.min(paths.len().saturating_sub(1)),
                        paths,
                        storage,
                        error: None,
                    }
                }
                Err(error) => {
                    if let Mode::Bookmarks { error: message, .. } = &mut app.mode {
                        *message = Some(format!("Could not save bookmarks: {}", error));
                    }
                }
            }
        }
        KeyCode::Enter => {
            let Some(path) = paths.get(selected) else {
                return;
            };
            let result = validate_bookmark(path).and_then(|()| {
                let active = app.active_panel();
                let mut panel = app::Panel::new(path.clone());
                panel.show_hidden = active.show_hidden;
                panel.sort_mode = active.sort_mode;
                panel.search_kind = active.search_kind;
                panel.refresh();
                if let Some(error) = &panel.error {
                    return Err(std::io::Error::other(error.clone()));
                }
                if panel.cwd != *path {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Folder is no longer available",
                    ));
                }
                Ok(panel)
            });
            match result {
                Ok(panel) => {
                    *app.active_panel_mut() = panel;
                    app.mode = Mode::Normal;
                    app.sync_tab_pair();
                }
                Err(error) => {
                    if let Mode::Bookmarks { error: message, .. } = &mut app.mode {
                        *message = Some(format!("Could not open bookmark: {}", error));
                    }
                }
            }
        }
        _ => {}
    }
}

/// Checks if two paths are on the same disc. On Windows, compares drive letters;
/// on Unix-like systems, always returns true (single filesystem is the common case).
#[cfg(target_os = "windows")]
fn drives_are_same(path1: &std::path::Path, path2: &std::path::Path) -> bool {
    let drive1 = fsops::windows_drive_prefix(path1);
    let drive2 = fsops::windows_drive_prefix(path2);
    drive1 == drive2 && drive1.is_some()
}

#[cfg(not(target_os = "windows"))]
fn drives_are_same(_: &std::path::Path, _: &std::path::Path) -> bool {
    // On Unix-like systems, treat all paths as being on the "same" filesystem
    // since multi-mount scenarios are rarer and harder to detect without stat calls.
    true
}

/// Handles the Ctrl+M / right-click context menu. The menu item order here must
/// stay in sync with the labels drawn by `ui::draw_context_menu`. Each `sel` value
/// maps to one action: 0=New Folder, 1=New File, 2=Open With, 3=Add Tab Pair,
/// 4=Toggle Mark, 5=Toggle Hidden Files, 6=Eject USB, 7=Archive.
fn handle_context_menu(app: &mut App, code: KeyCode) {
    let sel = if let Mode::ContextMenu(s) = app.mode {
        s
    } else {
        return;
    };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up => app.mode = Mode::ContextMenu(sel.saturating_sub(1)),
        KeyCode::Down => app.mode = Mode::ContextMenu(sel.saturating_add(1).min(7)),
        KeyCode::Enter => {
            app.mode = Mode::Normal;
            if app.active_panel().archive.is_some() && matches!(sel, 0 | 1 | 2 | 7) {
                app.set_message("ZIP entries cannot be modified here. Use F5 to extract.");
                return;
            }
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
                7 => start_archive(app),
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
        // Accept 'y'/'Y' (Latin keyboard) and 'н'/'Н' (Ukrainian keyboard - same physical key)
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('н') | KeyCode::Char('Н') => {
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
                app.active_panel_mut().clear_selection();
                app.refresh_both();
            }
        }
        _ => app.mode = Mode::Normal,
    }
}

/// Handles the "new USB detected, switch right panel?" confirmation popup.
/// 'y'/'Y' (or Ukrainian 'н'/'Н') switches the right panel to the detected drive,
/// anything else cancels and returns to normal mode.
fn handle_usb_confirm(app: &mut App, code: KeyCode) {
    match code {
        // Accept 'y'/'Y' (Latin keyboard) and 'н'/'Н' (Ukrainian keyboard - same physical key)
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('н') | KeyCode::Char('Н') => {
            if let Mode::ConfirmSwitchToUsb(drive) = &app.mode {
                let drive = drive.clone();
                app.right.set_dir(drive);
                app.mode = Mode::Normal;
            }
        }
        _ => app.mode = Mode::Normal,
    }
}

fn start_archive(app: &mut App) {
    if app.active_panel().archive.is_some() || app.inactive_panel().archive.is_some() {
        app.set_message("ZIP panels cannot be used to create archives.");
        return;
    }
    let paths: Vec<_> = app
        .active_panel()
        .selected_entries()
        .into_iter()
        .filter(|entry| !entry.is_parent)
        .map(|entry| entry.path)
        .collect();
    if paths.is_empty() {
        app.set_message("No files selected for archiving.");
        return;
    }
    let saved = fsops::load_archive_passwords();
    app.mode = Mode::ArchivePassword {
        paths,
        presets: fsops::archive_password_presets(&saved),
        selected: 0,
    };
}

fn handle_archive_password(app: &mut App, code: KeyCode) {
    let (paths, presets, selected) = match &app.mode {
        Mode::ArchivePassword {
            paths,
            presets,
            selected,
        } => (paths.clone(), presets.clone(), *selected),
        _ => return,
    };
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Up => {
            app.mode = Mode::ArchivePassword {
                paths,
                presets,
                selected: selected.saturating_sub(1),
            };
        }
        KeyCode::Down => {
            let next = selected
                .saturating_add(1)
                .min(presets.len().saturating_sub(1));
            app.mode = Mode::ArchivePassword {
                paths,
                presets,
                selected: next,
            };
        }
        KeyCode::Char('a') => {
            app.mode = Mode::EditArchivePassword {
                paths,
                presets,
                editing: None,
                prompt: app::TextPrompt::new(),
                paste_error: None,
            };
        }
        KeyCode::Char('e') if selected >= fsops::ARCHIVE_DATE_PRESET_COUNT => {
            let prompt = app::TextPrompt::with_text(presets[selected].clone());
            app.mode = Mode::EditArchivePassword {
                paths,
                presets,
                editing: Some(selected - fsops::ARCHIVE_DATE_PRESET_COUNT),
                prompt,
                paste_error: None,
            };
        }
        KeyCode::Delete if selected >= fsops::ARCHIVE_DATE_PRESET_COUNT => {
            let mut saved = presets
                .into_iter()
                .skip(fsops::ARCHIVE_DATE_PRESET_COUNT)
                .collect::<Vec<_>>();
            saved.remove(selected - fsops::ARCHIVE_DATE_PRESET_COUNT);
            match fsops::save_archive_passwords(&saved) {
                Ok(()) => {
                    app.mode = Mode::ArchivePassword {
                        paths,
                        presets: fsops::archive_password_presets(&saved),
                        selected: selected.saturating_sub(1),
                    };
                }
                Err(e) => app.set_message(format!("Could not save password presets: {}", e)),
            }
        }
        KeyCode::Enter => {
            let Some(password) = presets.get(selected) else {
                return;
            };
            match fsops::find_archive_backend() {
                Err(e) => app.set_message(e.to_string()),
                Ok(backend) => {
                    let source = app.active_panel().cwd.clone();
                    let destination = app.dest_dir();
                    match fsops::create_zip_archive(
                        &backend,
                        &source,
                        &destination,
                        &paths,
                        password,
                    ) {
                        Ok(archive) => {
                            app.clear_all_selections();
                            app.inactive_panel_mut().refresh();
                            app.inactive_panel_mut().select_path(&archive);
                            app.set_message(format!(
                                "Created {}",
                                archive.file_name().unwrap_or_default().to_string_lossy()
                            ));
                        }
                        Err(e) => app.set_message(format!("Could not create ZIP archive: {}", e)),
                    }
                }
            }
        }
        _ => {}
    }
}

fn handle_archive_password_edit(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    #[cfg(windows)]
    if is_password_paste_shortcut(code, mods) {
        apply_password_paste(app, read_windows_clipboard());
        return;
    }

    // Control shortcuts should never insert their letter into a password.
    if matches!(code, KeyCode::Char(_))
        && mods.contains(KeyModifiers::CONTROL)
        && !mods.contains(KeyModifiers::ALT)
    {
        return;
    }

    let (paths, presets, editing) = match &app.mode {
        Mode::EditArchivePassword {
            paths,
            presets,
            editing,
            ..
        } => (paths.clone(), presets.clone(), *editing),
        _ => return,
    };
    match code {
        KeyCode::Esc => {
            app.mode = Mode::ArchivePassword {
                paths,
                presets,
                selected: editing.map_or(0, |index| index + fsops::ARCHIVE_DATE_PRESET_COUNT),
            };
        }
        KeyCode::Enter => {
            let password = match &app.mode {
                Mode::EditArchivePassword { prompt, .. } => prompt.text.clone(),
                _ => return,
            };
            if password.is_empty() {
                app.set_message("Archive password cannot be empty.");
                return;
            }
            let mut saved = presets
                .into_iter()
                .skip(fsops::ARCHIVE_DATE_PRESET_COUNT)
                .collect::<Vec<_>>();
            match editing {
                Some(index) if index < saved.len() => saved[index] = password,
                Some(_) => {}
                None => saved.push(password),
            }
            match fsops::save_archive_passwords(&saved) {
                Ok(()) => {
                    let selected = editing.map_or(
                        saved.len().saturating_sub(1) + fsops::ARCHIVE_DATE_PRESET_COUNT,
                        |index| index + fsops::ARCHIVE_DATE_PRESET_COUNT,
                    );
                    app.mode = Mode::ArchivePassword {
                        paths,
                        presets: fsops::archive_password_presets(&saved),
                        selected,
                    };
                }
                Err(e) => app.set_message(format!("Could not save password presets: {}", e)),
            }
        }
        KeyCode::Backspace => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.delete_back();
            }
        }
        KeyCode::Left => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.move_left();
            }
        }
        KeyCode::Right => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.move_right();
            }
        }
        KeyCode::Home => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.cursor = prompt.text.chars().count();
            }
        }
        KeyCode::Char(c) => {
            if let Mode::EditArchivePassword { prompt, .. } = &mut app.mode {
                prompt.insert_char(c);
            }
        }
        _ => {}
    }
}

#[cfg(windows)]
fn is_password_paste_shortcut(code: KeyCode, mods: KeyModifiers) -> bool {
    (mods.contains(KeyModifiers::CONTROL)
        && !mods.contains(KeyModifiers::ALT)
        && matches!(code, KeyCode::Char('v' | 'V' | 'м' | 'М' | '\u{16}')))
        || (code == KeyCode::Insert && mods == KeyModifiers::SHIFT)
}

#[cfg(any(windows, test))]
fn apply_password_paste(app: &mut App, result: Result<String, String>) {
    let (prompt, paste_error) = match &mut app.mode {
        Mode::EditArchivePassword {
            prompt,
            paste_error,
            ..
        }
        | Mode::ExtractPassword {
            prompt,
            paste_error,
            ..
        } => (prompt, paste_error),
        Mode::AddArchivePassword {
            prompt,
            paste_error,
            ..
        } => (prompt, paste_error),
        _ => return,
    };
    match result {
        Ok(text) if text.chars().any(char::is_control) => {
            *paste_error = Some("Clipboard contains control characters or line breaks.".into());
        }
        Ok(text) => {
            for ch in text.chars() {
                prompt.insert_char(ch);
            }
            *paste_error = None;
        }
        Err(error) => *paste_error = Some(error),
    }
}

#[cfg(windows)]
fn read_windows_clipboard() -> Result<String, String> {
    use std::{io, ptr, slice};
    use winapi::um::errhandlingapi::SetLastError;
    use winapi::um::winbase::{GlobalLock, GlobalSize, GlobalUnlock};
    use winapi::um::winuser::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, CF_UNICODETEXT,
    };

    // The clipboard owns the global-memory handle; copy its UTF-16 data before
    // unlocking it and closing the clipboard.
    unsafe {
        if OpenClipboard(ptr::null_mut()) == 0 {
            return Err(format!(
                "Could not open clipboard: {}",
                io::Error::last_os_error()
            ));
        }
        let result = (|| {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Err("Clipboard does not contain text.".to_string());
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return Err(format!(
                    "Could not read clipboard: {}",
                    io::Error::last_os_error()
                ));
            }
            let size = GlobalSize(handle);
            if size < 2 || size % 2 != 0 || size > isize::MAX as usize {
                return Err("Clipboard text has an invalid size.".to_string());
            }
            let data = GlobalLock(handle).cast::<u16>();
            if data.is_null() {
                return Err(format!(
                    "Could not lock clipboard: {}",
                    io::Error::last_os_error()
                ));
            }
            let units = slice::from_raw_parts(data, size / 2);
            let text = match units.iter().position(|&unit| unit == 0) {
                Some(end) => String::from_utf16(&units[..end])
                    .map_err(|_| "Clipboard text is not valid Unicode.".to_string()),
                None => Err("Clipboard text is not terminated.".to_string()),
            };
            SetLastError(0);
            let unlocked = GlobalUnlock(handle);
            let error = io::Error::last_os_error();
            if unlocked == 0 && error.raw_os_error() != Some(0) {
                return Err(format!("Could not unlock clipboard: {error}"));
            }
            text
        })();
        if CloseClipboard() == 0 {
            return Err(format!(
                "Could not close clipboard: {}",
                io::Error::last_os_error()
            ));
        }
        result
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
    let extending_selection = matches!(code, KeyCode::Up | KeyCode::Down)
        && mods.contains(KeyModifiers::SHIFT)
        && !mods.contains(KeyModifiers::CONTROL);
    if !extending_selection {
        app.active_panel_mut().finish_selection_range();
    }
    if app.active_panel().archive.is_some()
        && (matches!(
            code,
            KeyCode::F(2)
                | KeyCode::F(3)
                | KeyCode::F(6)
                | KeyCode::F(7)
                | KeyCode::F(8)
                | KeyCode::Delete
        ) || matches!(code, KeyCode::Char('b') if mods.contains(KeyModifiers::CONTROL))
            || matches!(code, KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)))
    {
        app.set_message("ZIP entries cannot be modified here. Use F5 to extract.");
        return;
    }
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
        KeyCode::Up if mods.contains(KeyModifiers::CONTROL) => {
            app.active_panel_mut().toggle_selected(-1)
        }
        KeyCode::Down if mods.contains(KeyModifiers::CONTROL) => {
            app.active_panel_mut().toggle_selected(1)
        }
        KeyCode::Up if extending_selection => {
            let panel = app.active_panel_mut();
            panel.extend_selection(panel.selected.saturating_sub(1));
        }
        KeyCode::Down if extending_selection => {
            let panel = app.active_panel_mut();
            panel.extend_selection((panel.selected + 1).min(panel.entries.len().saturating_sub(1)));
        }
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
        KeyCode::Enter | KeyCode::Right => enter_or_open(app),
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
        KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT) => {
            app.mode = Mode::Search {
                kind: app::SearchKind::Content,
                prompt: app::TextPrompt::new(),
            };
        }
        KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL) => {
            app.mode = Mode::Search {
                kind: app::SearchKind::Name,
                prompt: app::TextPrompt::new(),
            };
        }
        KeyCode::Char('m') if mods.contains(KeyModifiers::CONTROL) => {
            app.mode = Mode::ContextMenu(0);
        }
        KeyCode::Char('a') if mods.contains(KeyModifiers::CONTROL) => start_archive(app),
        KeyCode::Char('d')
            if mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) =>
        {
            open_bookmarks(app, fsops::bookmarks_path());
        }
        KeyCode::Char('o')
            if mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) =>
        {
            let source = app.active_panel();
            let path = source.cwd.clone();
            let unavailable = source
                .archive
                .as_ref()
                .map_or_else(|| !path.is_dir(), |archive| !archive.is_file());
            if unavailable {
                app.set_message("The active panel's path is no longer available.");
            } else if app.inactive_panel().cwd != path {
                let other = app.inactive_panel_mut();
                other.search_query = None;
                other.recursive = false;
                other.set_dir(path);
            }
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
        } else if let Some(archive_path) = app.active_panel().archive.clone() {
            match entry.path.strip_prefix(&archive_path) {
                Ok(relative) => {
                    open_archive_entry(app, archive_path.clone(), relative.to_path_buf(), None)
                }
                Err(e) => app.set_message(format!("Could not open ZIP entry: {}", e)),
            }
        } else if archive::is_zip(&entry.path) {
            if let Err(e) = app.active_panel_mut().open_archive(entry.path) {
                app.set_message(format!("Could not open ZIP: {}", e));
            }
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
    if app.inactive_panel().archive.is_some() {
        if app.active_panel().archive.is_some() {
            app.set_message("Copying directly between ZIP archives is not supported.");
        } else {
            start_add_to_archive(app);
        }
        return;
    }
    if app.active_panel().archive.is_some() {
        extract_selected(app, None);
        return;
    }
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
        app.active_panel_mut().clear_selection();
        app.mode = Mode::ConfirmOverwrite {
            op: app::TransferOp::Copy,
            paths: pending,
        };
    } else {
        app.active_panel_mut().clear_selection();
        app.refresh_both();
    }
}

fn start_add_to_archive(app: &mut App) {
    let sources: Vec<_> = app
        .active_panel()
        .selected_entries()
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    if sources.is_empty() {
        return;
    }
    let destination = app.inactive_panel();
    let Some(archive_path) = destination.archive.as_ref() else {
        return;
    };
    let directory = match destination.cwd.strip_prefix(archive_path) {
        Ok(directory) => directory,
        Err(e) => {
            app.set_message(format!("Could not find ZIP destination: {}", e));
            return;
        }
    };
    match archive::prepare_add(archive_path, directory, &sources) {
        Ok(plan) if !plan.conflicts.is_empty() => app.mode = Mode::ConfirmArchiveAdd(plan),
        Ok(plan) => continue_archive_add(app, plan),
        Err(e) => app.set_message(format!("Could not add to ZIP: {}", e)),
    }
}

fn continue_archive_add(app: &mut App, plan: archive::AddPlan) {
    if plan.encrypted {
        app.mode = Mode::AddArchivePassword {
            plan,
            prompt: app::TextPrompt::new(),
            paste_error: None,
        };
    } else {
        finish_archive_add(app, &plan, None);
    }
}

fn finish_archive_add(app: &mut App, plan: &archive::AddPlan, password: Option<&str>) {
    app.mode = Mode::Normal;
    match archive::add(plan, password) {
        Ok(()) => {
            app.active_panel_mut().clear_selection();
            app.refresh_both();
        }
        Err(e) => app.set_message(format!("Could not add to ZIP: {}", e)),
    }
}

fn handle_archive_add_confirm(app: &mut App, code: KeyCode) {
    if code == KeyCode::Char('y') {
        if let Mode::ConfirmArchiveAdd(plan) = &app.mode {
            let plan = plan.clone();
            continue_archive_add(app, plan);
        }
    } else {
        app.mode = Mode::Normal;
    }
}

fn handle_archive_add_password(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    #[cfg(windows)]
    if is_password_paste_shortcut(code, mods) {
        apply_password_paste(app, read_windows_clipboard());
        return;
    }
    match code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            if let Mode::AddArchivePassword { plan, prompt, .. } = &app.mode {
                let plan = plan.clone();
                let password = prompt.text.clone();
                finish_archive_add(app, &plan, Some(&password));
            }
        }
        _ if mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) => {}
        _ => {
            if let Mode::AddArchivePassword { prompt, .. } = &mut app.mode {
                match code {
                    KeyCode::Backspace => prompt.delete_back(),
                    KeyCode::Left => prompt.move_left(),
                    KeyCode::Right => prompt.move_right(),
                    KeyCode::Home => prompt.cursor = 0,
                    KeyCode::End => prompt.cursor = prompt.text.chars().count(),
                    KeyCode::Char(c) if !c.is_control() => prompt.insert_char(c),
                    _ => {}
                }
            }
        }
    }
}

/// F6: same collision-batching strategy as `do_copy`, but moves entries instead
/// (see `fsops::move_entry` for the rename-with-copy-fallback logic).
fn do_move(app: &mut App) {
    if app.inactive_panel().archive.is_some() {
        app.set_message("Cannot move into a ZIP panel.");
        return;
    }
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
        app.active_panel_mut().clear_selection();
        app.mode = Mode::ConfirmOverwrite {
            op: app::TransferOp::Move,
            paths: pending,
        };
    } else {
        app.active_panel_mut().clear_selection();
        app.refresh_both();
    }
}

fn extract_selected(app: &mut App, password: Option<&str>) {
    let panel = app.active_panel();
    let Some(archive_path) = panel.archive.clone() else {
        return;
    };
    let directory = panel
        .cwd
        .strip_prefix(&archive_path)
        .unwrap_or(std::path::Path::new(""))
        .to_path_buf();
    let selections: Vec<_> = panel
        .selected_entries()
        .iter()
        .filter_map(|entry| {
            entry
                .path
                .strip_prefix(&archive_path)
                .ok()
                .map(std::path::Path::to_path_buf)
        })
        .collect();
    if selections.is_empty() {
        return;
    }
    if password.is_none() {
        match archive::needs_password(&archive_path, &selections) {
            Ok(true) => {
                app.mode = Mode::ExtractPassword {
                    prompt: app::TextPrompt::new(),
                    paste_error: None,
                    open_entry: None,
                };
                return;
            }
            Ok(false) => {}
            Err(e) => {
                app.set_message(format!("Could not read ZIP: {}", e));
                return;
            }
        }
    }
    let result = archive::extract(
        &archive_path,
        &directory,
        &selections,
        &app.dest_dir(),
        password,
    );
    app.mode = Mode::Normal;
    match result {
        Ok(()) => {
            app.active_panel_mut().clear_selection();
            app.refresh_both();
        }
        Err(e) => {
            app.inactive_panel_mut().refresh();
            app.set_message(format!("Extraction failed: {}", e));
        }
    }
}

fn open_archive_entry(
    app: &mut App,
    archive_path: std::path::PathBuf,
    entry: std::path::PathBuf,
    password: Option<&str>,
) {
    if password.is_none() {
        match archive::needs_password(&archive_path, std::slice::from_ref(&entry)) {
            Ok(true) => {
                app.mode = Mode::ExtractPassword {
                    prompt: app::TextPrompt::new(),
                    paste_error: None,
                    open_entry: Some((archive_path, entry)),
                };
                return;
            }
            Ok(false) => {}
            Err(e) => {
                app.set_message(format!("Could not read ZIP: {}", e));
                return;
            }
        }
    }
    app.mode = Mode::Normal;
    if let Err(e) = archive::open_file(&archive_path, &entry, password, fsops::open_or_run) {
        app.set_message(format!("Could not open ZIP entry: {}", e));
    }
}

fn handle_extract_password(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    #[cfg(windows)]
    if is_password_paste_shortcut(code, mods) {
        apply_password_paste(app, read_windows_clipboard());
        return;
    }
    if code == KeyCode::Esc {
        app.mode = Mode::Normal;
        return;
    }
    if code == KeyCode::Enter {
        if let Mode::ExtractPassword {
            prompt, open_entry, ..
        } = &app.mode
        {
            let password = prompt.text.clone();
            if let Some((archive, entry)) = open_entry.clone() {
                open_archive_entry(app, archive, entry, Some(&password));
            } else {
                extract_selected(app, Some(&password));
            }
        }
        return;
    }
    if mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT) {
        return;
    }
    if let Mode::ExtractPassword { prompt, .. } = &mut app.mode {
        match code {
            KeyCode::Backspace => prompt.delete_back(),
            KeyCode::Left => prompt.move_left(),
            KeyCode::Right => prompt.move_right(),
            KeyCode::Home => prompt.cursor = 0,
            KeyCode::End => prompt.cursor = prompt.text.chars().count(),
            KeyCode::Char(c) if !c.is_control() => prompt.insert_char(c),
            _ => {}
        }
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
    fn bookmarks_add_select_remove_and_reload_for_both_panels() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        let storage = temp.path().join("bookmarks");
        let mut app = App::new(left.clone(), right.clone());

        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::Char('ф'), KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Char('a'), KeyModifiers::empty());
        assert!(
            matches!(&app.mode, Mode::Bookmarks { paths, error: Some(_), .. } if paths == &vec![left.clone()])
        );
        assert_eq!(fsops::load_bookmarks(&storage).unwrap(), vec![left.clone()]);
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());

        app.swap_active();
        app.right.recursive = true;
        app.right.search_query = Some("old filter".into());
        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::Char('a'), KeyModifiers::empty());
        assert_eq!(
            fsops::load_bookmarks(&storage).unwrap(),
            vec![left.clone(), right.clone()]
        );
        handle_key(&mut app, KeyCode::Home, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.active, app::Side::Right);
        assert_eq!(app.right.cwd, left);
        assert_eq!(app.left.cwd, left);
        assert!(!app.right.recursive);
        assert!(app.right.search_query.is_none());
        assert_eq!(app.tabs[app.tab_index].1, left);

        app.swap_active();
        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::End, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert_eq!(app.left.cwd, right);
        assert_eq!(app.tabs[app.tab_index].0, right);
        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::Delete, KeyModifiers::empty());
        assert_eq!(fsops::load_bookmarks(&storage).unwrap(), vec![right]);
    }

    #[test]
    fn bookmark_failures_preserve_picker_and_panel_state() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let storage = temp.path().join("bookmarks");
        fsops::save_bookmarks(&storage, std::slice::from_ref(&folder)).unwrap();
        let mut app = App::new(temp.path().to_path_buf(), temp.path().to_path_buf());
        open_bookmarks(&mut app, storage.clone());
        std::fs::remove_dir(&folder).unwrap();
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert_eq!(app.left.cwd, temp.path());
        assert!(
            matches!(&app.mode, Mode::Bookmarks { paths, error: Some(_), .. } if paths == &vec![folder.clone()])
        );
        assert_eq!(
            fsops::load_bookmarks(&storage).unwrap(),
            vec![folder.clone()]
        );

        let invalid_storage = temp.path().join("not-a-directory").join("bookmarks");
        std::fs::write(invalid_storage.parent().unwrap(), b"file").unwrap();
        app.mode = Mode::Bookmarks {
            paths: vec![folder.clone()],
            selected: 0,
            storage: invalid_storage,
            error: None,
        };
        handle_key(&mut app, KeyCode::Delete, KeyModifiers::empty());
        assert!(
            matches!(&app.mode, Mode::Bookmarks { paths, error: Some(_), .. } if paths == &vec![folder])
        );
        handle_key(&mut app, KeyCode::Char('a'), KeyModifiers::empty());
        assert!(
            matches!(&app.mode, Mode::Bookmarks { paths, error: Some(_), .. } if paths.len() == 1)
        );
    }

    #[test]
    fn bookmarks_open_zip_folders_and_reject_missing_ones() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let zip_path = temp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file(".hidden/file.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"data").unwrap();
        zip.finish().unwrap();
        let storage = temp.path().join("bookmarks");
        let folder = zip_path.join(".hidden");
        let mut app = App::new(temp.path().to_path_buf(), temp.path().to_path_buf());
        app.left.open_archive(zip_path.clone()).unwrap();
        app.left.set_dir(folder.clone());
        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::Char('a'), KeyModifiers::empty());
        assert_eq!(
            fsops::load_bookmarks(&storage).unwrap(),
            vec![folder.clone()]
        );
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        app.left.set_dir(temp.path().to_path_buf());
        open_bookmarks(&mut app, storage.clone());
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert_eq!(app.left.cwd, folder);
        assert_eq!(app.left.archive, Some(zip_path.clone()));
        assert!(app
            .left
            .entries
            .iter()
            .any(|entry| entry.name == "file.txt"));

        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file("other.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.finish().unwrap();
        app.left.set_dir(temp.path().to_path_buf());
        open_bookmarks(&mut app, storage);
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(&app.mode, Mode::Bookmarks { error: Some(_), .. }));
        assert_eq!(app.left.cwd, temp.path());
    }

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
    fn localized_shortcut_letters_use_latin_physical_key() {
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('й')),
            KeyCode::Char('q')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('о')),
            KeyCode::Char('j')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('р')),
            KeyCode::Char('h')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('а')),
            KeyCode::Char('f')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('ь')),
            KeyCode::Char('m')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('Н')),
            KeyCode::Char('y')
        );
        assert_eq!(
            normalize_shortcut_code(KeyCode::Char('в')),
            KeyCode::Char('d')
        );
    }

    #[test]
    fn localized_command_open_context_menu() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));

        handle_key(&mut app, KeyCode::Char('ь'), KeyModifiers::CONTROL);

        assert!(matches!(app.mode, Mode::ContextMenu(0)));
    }

    #[test]
    fn ctrl_o_opens_active_directory_in_other_panel() {
        let temp = tempfile::tempdir().unwrap();
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        let mut app = App::new(left.clone(), right.clone());
        app.right.recursive = true;
        app.right.search_query = Some("old filter".into());
        app.right.selected_paths.insert(right.join("marked"));

        handle_key(&mut app, KeyCode::Char('щ'), KeyModifiers::CONTROL);
        assert_eq!(app.right.cwd, left);
        assert!(!app.right.recursive);
        assert!(app.right.search_query.is_none());
        assert!(app.right.selected_paths.is_empty());
        assert_eq!(app.tabs[app.tab_index].1, app.right.cwd);
        assert_eq!(app.active, app::Side::Left);
        app.right.selected_paths.insert(left.join("marked"));
        handle_key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(app.right.selected_paths.contains(&left.join("marked")));

        app.right.set_dir(right.clone());
        app.swap_active();
        handle_key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert_eq!(app.left.cwd, right);
        assert_eq!(app.active, app::Side::Right);
        assert_eq!(app.tabs[app.tab_index].0, app.left.cwd);
    }

    #[test]
    fn ctrl_o_opens_archive_subdirectory_in_other_panel() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let zip_path = temp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file("folder/file.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"data").unwrap();
        zip.finish().unwrap();
        let mut app = App::new(temp.path().to_path_buf(), temp.path().to_path_buf());
        app.left.open_archive(zip_path.clone()).unwrap();
        app.left.select_path(&zip_path.join("folder"));
        app.left.enter_selected();

        handle_key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);

        assert_eq!(app.right.cwd, zip_path.join("folder"));
        assert_eq!(app.right.archive.as_ref(), Some(&zip_path));
        assert!(app
            .right
            .entries
            .iter()
            .any(|entry| entry.name == "file.txt"));
        assert_eq!(app.tabs[app.tab_index].1, app.right.cwd);
    }

    #[test]
    fn ctrl_o_keeps_other_panel_when_active_path_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        let mut app = App::new(source.clone(), destination.clone());
        std::fs::remove_dir(&source).unwrap();
        handle_key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(matches!(app.mode, Mode::Message(_)));
        assert_eq!(app.right.cwd, destination);
    }

    #[test]
    fn text_prompts_keep_localized_characters() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));
        app.mode = Mode::Mkdir(TextPrompt::new());

        handle_key(&mut app, KeyCode::Char('й'), KeyModifiers::empty());

        let Mode::Mkdir(prompt) = app.mode else {
            panic!("prompt mode changed");
        };
        assert_eq!(prompt.text, "й");
    }

    #[test]
    fn password_paste_inserts_unicode_at_cursor_and_preserves_input_on_error() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));
        let mut prompt = TextPrompt::with_text("ab");
        prompt.move_left();
        app.mode = Mode::EditArchivePassword {
            paths: vec![],
            presets: vec![],
            editing: None,
            prompt,
            paste_error: None,
        };

        apply_password_paste(&mut app, Ok("пароль🔑".into()));
        apply_password_paste(&mut app, Ok("bad\nvalue".into()));
        let Mode::EditArchivePassword {
            prompt,
            paste_error,
            ..
        } = &app.mode
        else {
            panic!("password editor closed");
        };
        assert_eq!(prompt.text, "aпароль🔑b");
        assert_eq!(prompt.cursor, 8);
        assert!(paste_error.is_some());

        apply_password_paste(&mut app, Err("Clipboard unavailable".into()));
        let Mode::EditArchivePassword {
            prompt,
            paste_error,
            ..
        } = &app.mode
        else {
            panic!("password editor closed");
        };
        assert_eq!(prompt.text, "aпароль🔑b");
        assert_eq!(paste_error.as_deref(), Some("Clipboard unavailable"));

        apply_password_paste(&mut app, Ok("!".into()));
        let Mode::EditArchivePassword {
            prompt,
            paste_error,
            ..
        } = &app.mode
        else {
            panic!("password editor closed");
        };
        assert_eq!(prompt.text, "aпароль🔑!b");
        assert!(paste_error.is_none());
    }

    #[test]
    fn password_editor_does_not_insert_control_shortcut_letters() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));
        app.mode = Mode::EditArchivePassword {
            paths: vec![],
            presets: vec![],
            editing: None,
            prompt: TextPrompt::new(),
            paste_error: None,
        };
        handle_key(&mut app, KeyCode::Char('x'), KeyModifiers::CONTROL);
        handle_key(&mut app, KeyCode::Char('x'), KeyModifiers::empty());
        let Mode::EditArchivePassword { prompt, .. } = app.mode else {
            panic!("password editor closed");
        };
        assert_eq!(prompt.text, "x");
    }

    #[cfg(windows)]
    #[test]
    fn password_paste_shortcuts_do_not_capture_altgr() {
        assert!(is_password_paste_shortcut(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL
        ));
        assert!(is_password_paste_shortcut(
            KeyCode::Char('м'),
            KeyModifiers::CONTROL
        ));
        assert!(is_password_paste_shortcut(
            KeyCode::Insert,
            KeyModifiers::SHIFT
        ));
        assert!(!is_password_paste_shortcut(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        ));
        assert!(!is_password_paste_shortcut(
            KeyCode::Char('v'),
            KeyModifiers::empty()
        ));
    }

    #[test]
    fn mouse_panel_detection_uses_terminal_width() {
        let app = App::new(PathBuf::from("."), PathBuf::from("."));
        let app = App {
            screen_width: 120,
            ..app
        };
        assert!(matches!(
            infer_panel_from_mouse(&app, 10),
            Some(app::Side::Left)
        ));
        assert!(matches!(
            infer_panel_from_mouse(&app, 60),
            Some(app::Side::Right)
        ));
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

    #[test]
    fn shift_arrows_extend_and_shrink_range_without_losing_existing_marks() {
        let mut app = App::new(PathBuf::from("."), PathBuf::from("."));
        app.left.entries = ["..", "a", "b", "c", "d"]
            .into_iter()
            .map(|name| fsops::Entry {
                name: name.into(),
                path: PathBuf::from(name),
                is_dir: name == "..",
                size: 0,
                modified: None,
                is_parent: name == "..",
            })
            .collect();
        app.left.selected = 1;
        app.left.selected_paths.insert(PathBuf::from("c"));
        handle_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        assert_eq!(app.left.selected, 2);
        assert_eq!(
            app.left.selected_paths,
            ["a", "b", "c"].into_iter().map(PathBuf::from).collect()
        );
        handle_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        handle_key(&mut app, KeyCode::Up, KeyModifiers::SHIFT);
        handle_key(&mut app, KeyCode::Up, KeyModifiers::SHIFT);
        handle_key(&mut app, KeyCode::Up, KeyModifiers::SHIFT);
        assert_eq!(app.left.selected, 0);
        assert_eq!(
            app.left.selected_paths,
            ["a", "c"].into_iter().map(PathBuf::from).collect()
        );
        handle_key(&mut app, KeyCode::Down, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        assert_eq!(
            app.left.selected_paths,
            ["a", "b", "c"].into_iter().map(PathBuf::from).collect()
        );
        handle_key(&mut app, KeyCode::Down, KeyModifiers::CONTROL);
        assert!(!app.left.selected_paths.contains(&PathBuf::from("b")));
    }

    #[test]
    fn shift_selected_files_are_copied_with_f5() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(source.join(name), name).unwrap();
        }
        let mut app = App::new(source.clone(), destination.clone());
        app.left.select_path(&source.join("a.txt"));
        handle_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        assert_eq!(
            std::fs::read_to_string(destination.join("a.txt")).unwrap(),
            "a.txt"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("b.txt")).unwrap(),
            "b.txt"
        );
        assert!(!destination.join("c.txt").exists());
    }

    #[test]
    fn shift_selected_zip_entries_are_extracted_with_f5() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("destination");
        std::fs::create_dir(&destination).unwrap();
        let zip_path = temp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        for name in ["a.txt", "b.txt", "c.txt"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(name.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let mut app = App::new(temp.path().to_path_buf(), destination.clone());
        app.left.open_archive(zip_path.clone()).unwrap();
        app.left.select_path(&zip_path.join("a.txt"));
        handle_key(&mut app, KeyCode::Down, KeyModifiers::SHIFT);
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        assert_eq!(
            std::fs::read_to_string(destination.join("a.txt")).unwrap(),
            "a.txt"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("b.txt")).unwrap(),
            "b.txt"
        );
        assert!(!destination.join("c.txt").exists());
    }

    #[test]
    fn f5_into_zip_confirms_replacement_and_preserves_selection_on_cancel() {
        use std::io::{Read, Write};
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let item = source.join("file.txt");
        std::fs::write(&item, "new").unwrap();
        let zip_path = temp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file(
            "file.txt",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )
        .unwrap();
        zip.write_all(b"old-zip-content-12345").unwrap();
        zip.finish().unwrap();
        let original = std::fs::read(&zip_path).unwrap();

        let mut app = App::new(source, temp.path().to_path_buf());
        app.right.open_archive(zip_path.clone()).unwrap();
        app.left.select_path(&item);
        app.left.selected_paths.insert(item.clone());
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::ConfirmArchiveAdd(_)));
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        assert_eq!(std::fs::read(&zip_path).unwrap(), original);
        assert!(app.left.selected_paths.contains(&item));
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Char('y'), KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.left.selected_paths.is_empty());
        assert!(app
            .right
            .entries
            .iter()
            .any(|entry| entry.name == "file.txt"));
        assert!(std::fs::read(&zip_path)
            .unwrap()
            .windows(b"old-zip-content-12345".len())
            .any(|bytes| bytes == b"old-zip-content-12345"));
        let mut zip = zip::ZipArchive::new(std::fs::File::open(zip_path).unwrap()).unwrap();
        let mut data = String::new();
        zip.by_name("file.txt")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "new");
    }

    #[test]
    fn f5_into_encrypted_zip_requests_and_checks_password() {
        use std::io::{Read, Write};
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let item = source.join("new.txt");
        std::fs::write(&item, "new").unwrap();
        let zip_path = temp.path().join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file(
            "existing.txt",
            zip::write::SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "secret"),
        )
        .unwrap();
        zip.write_all(b"existing").unwrap();
        zip.finish().unwrap();
        let original = std::fs::read(&zip_path).unwrap();
        let mut app = App::new(source, temp.path().to_path_buf());
        app.right.open_archive(zip_path.clone()).unwrap();
        app.left.select_path(&item);
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::AddArchivePassword { .. }));
        apply_password_paste(&mut app, Ok("wrong".to_string()));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Message(_)));
        assert_eq!(std::fs::read(&zip_path).unwrap(), original);
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        apply_password_paste(&mut app, Ok("secret".to_string()));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Normal));
        let mut zip = zip::ZipArchive::new(std::fs::File::open(zip_path).unwrap()).unwrap();
        let mut data = String::new();
        zip.by_name_decrypt("new.txt", b"secret")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "new");
    }

    #[test]
    fn directory_navigation_clears_marks() {
        use crate::app::Panel;

        let mut panel = Panel::new(std::env::current_dir().unwrap());
        panel.selected_paths.insert(PathBuf::from("./marked.txt"));

        panel.set_dir(std::env::current_dir().unwrap());

        assert!(panel.selected_paths.is_empty());
    }

    #[test]
    fn search_change_clears_marks() {
        use crate::app::{Panel, SearchKind};

        let mut panel = Panel::new(std::env::current_dir().unwrap());
        panel.selected_paths.insert(PathBuf::from("./marked.txt"));

        panel.set_search(SearchKind::Name, "unlikely-match".to_string());

        assert!(panel.selected_paths.is_empty());
    }

    #[test]
    fn zip_navigation_and_f5_extract_encrypted_file() {
        use std::io::Write;
        let base = std::env::temp_dir().join(format!(
            "twopanel-zip-events-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = base.join("source");
        let dest = base.join("dest");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir(&dest).unwrap();
        let zip_path = source.join("test.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path).unwrap());
        zip.start_file(
            "folder/secret.txt",
            zip::write::SimpleFileOptions::default()
                .with_aes_encryption(zip::AesMode::Aes256, "secret"),
        )
        .unwrap();
        zip.write_all(b"contents").unwrap();
        zip.finish().unwrap();

        let mut app = App::new(source.clone(), dest.clone());
        app.left.select_path(&zip_path);
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert_eq!(app.left.archive.as_ref(), Some(&zip_path));
        app.left.select_path(&zip_path.join("folder"));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        app.add_panel();
        assert_eq!(app.left.archive.as_ref(), Some(&zip_path));
        assert_eq!(app.left.cwd, zip_path.join("folder"));
        app.left
            .select_path(&zip_path.join("folder").join("secret.txt"));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(
            app.mode,
            Mode::ExtractPassword {
                open_entry: Some(_),
                ..
            }
        ));
        handle_key(&mut app, KeyCode::Esc, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::F(8), KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Message(_)));
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::F(5), KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::ExtractPassword { .. }));
        for ch in "secret".chars() {
            handle_key(&mut app, KeyCode::Char(ch), KeyModifiers::empty());
        }
        handle_key(&mut app, KeyCode::Enter, KeyModifiers::empty());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(std::fs::read(dest.join("secret.txt")).unwrap(), b"contents");
        handle_key(&mut app, KeyCode::Backspace, KeyModifiers::empty());
        handle_key(&mut app, KeyCode::Backspace, KeyModifiers::empty());
        assert!(app.left.archive.is_none());
        assert_eq!(app.left.cwd, source);
        assert_eq!(app.left.current().unwrap().path, zip_path);
        std::fs::remove_dir_all(base).unwrap();
    }
}
