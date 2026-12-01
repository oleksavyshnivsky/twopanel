//! Rendering. Every function here takes `&App` (read-only) and a ratatui `Frame`
//! and draws into it - this module never mutates application state, keeping the
//! render step a pure function of `App` (mirrored each frame in `App::run`).

use crate::app::{App, Mode, SearchKind, Side, TextPrompt};
use crate::fsops::SortMode;
use crate::fsops::{entry_type_label, format_datetime, human_size};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
    Frame,
};
use std::fs;
use std::path::Path;
use unicode_width::UnicodeWidthStr;

/// Draws one full frame: a fixed vertical layout of header / panels / status line
/// / hint line, then overlays whatever popup `app.mode` currently calls for on top
/// (popups are drawn last so they visually sit above the base UI).
pub fn draw(f: &mut Frame, app: &App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(f.size());

    draw_header(f, root[0], app);

    // Panels always split the available width 50/50 - `events::infer_panel_from_mouse`
    // relies on this same assumption for hit-testing mouse clicks.
    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root[1]);

    draw_panel(f, panels[0], app, Side::Left);
    draw_panel(f, panels[1], app, Side::Right);
    draw_status(f, root[2], app);
    draw_hints(f, root[3], app);

    match &app.mode {
        Mode::Mkdir(input) => draw_prompt(f, &app.locale.tr("mkdir-title"), input),
        Mode::Rename(input) => draw_prompt(f, &app.locale.tr("rename-title"), input),
        Mode::CreateFile(input) => draw_prompt(f, &app.locale.tr("createfile-title"), input),
        Mode::Search { kind, prompt } => draw_search_prompt(f, *kind, prompt),
        Mode::ConfirmDelete => draw_confirm(f, app),
        Mode::Message(msg) => draw_message(f, msg),
        Mode::QuickJump(sel) => draw_quickjump(f, app, *sel),
        Mode::Bookmarks {
            paths,
            selected,
            error,
            ..
        } => draw_bookmarks(f, app, paths, *selected, error.as_deref()),
        Mode::ContextMenu(sel) => draw_context_menu(f, app, *sel),
        Mode::Preview(path) => draw_preview(f, path),
        Mode::ConfirmOverwrite { op, .. } => draw_overwrite_confirm(f, app, *op),
        Mode::ConfirmSwitchToUsb(drive) => draw_usb_confirm(f, drive),
        Mode::ArchivePassword {
            presets, selected, ..
        } => draw_archive_password_picker(f, presets, *selected),
        Mode::EditArchivePassword {
            prompt,
            paste_error,
            ..
        } => draw_masked_prompt(f, "Archive password", prompt, paste_error.as_deref()),
        Mode::ExtractPassword {
            prompt,
            paste_error,
            ..
        } => draw_masked_prompt(f, "ZIP password", prompt, paste_error.as_deref()),
        Mode::ConfirmArchiveAdd(plan) => draw_archive_add_confirm(f, plan),
        Mode::AddArchivePassword {
            prompt,
            paste_error,
            ..
        } => draw_masked_prompt(f, "Existing ZIP password", prompt, paste_error.as_deref()),
        Mode::Help => draw_help(f),
        Mode::Normal => {}
    }
}

/// Truncates `text` to at most `max_width` terminal display columns, appending an
/// ellipsis if anything was cut. Uses `UnicodeWidthStr` (not `chars().count()` or
/// byte length) because some characters (e.g. CJK) occupy two display columns, so
/// naive length-based truncation would either overflow the layout or cut mid-glyph.
fn truncate_display(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut width = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let ch_width = UnicodeWidthStr::width(ch.to_string().as_str());
        if width + ch_width > max_width {
            break;
        }
        width += ch_width;
        out.push(ch);
    }
    if out.len() < text.len() && !out.is_empty() {
        // Text was cut - make room for the ellipsis by trimming trailing characters
        // until the truncated text plus the ellipsis's one column both fit.
        while UnicodeWidthStr::width(out.as_str()) > max_width.saturating_sub(1) {
            let Some(ch) = out.chars().last() else {
                break;
            };
            let ch_width = UnicodeWidthStr::width(ch.to_string().as_str());
            if ch_width == 0 {
                break;
            }
            out.pop();
            if UnicodeWidthStr::width(out.as_str()) + 1 <= max_width {
                break;
            }
        }
        if UnicodeWidthStr::width(out.as_str()) + 1 <= max_width {
            out.push('…');
        }
    }
    out
}

/// Draws one directory panel: a bordered box titled with the current directory,
/// a sortable column header row, and a scrolling list of entries.
fn draw_panel(f: &mut Frame, area: Rect, app: &App, side: Side) {
    let panel = match side {
        Side::Left => &app.left,
        Side::Right => &app.right,
    };
    let is_active = app.active == side;

    let title = if panel.archive.is_some() {
        format!(" ZIP: {} ", panel.cwd.display())
    } else {
        format!(" {} ", panel.cwd.display())
    };
    let border_style = if is_active {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    // One row of the inner area is used by the header, so entries only get the rest.
    let inner_height = area.height.saturating_sub(2) as usize;
    let entries_height = inner_height.saturating_sub(1);
    // Simple "scroll to keep the cursor visible" window: only slides forward once
    // the selection would fall past the last visible row, and never scrolls back
    // up past the top, so the list only moves when it actually needs to.
    let mut start = 0usize;
    if panel.selected >= entries_height && entries_height > 0 {
        start = panel.selected + 1 - entries_height;
    }

    let name_col = area.width.saturating_sub(4) as usize;
    let name_width = name_col.saturating_sub(35).max(8);

    let base_style = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    let active_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let col_style = |mode: SortMode| {
        if panel.sort_mode == mode {
            active_style
        } else {
            base_style
        }
    };
    let col_label = |text: &str, mode: SortMode, desc: bool| {
        if panel.sort_mode == mode {
            format!("{}{}", text, if desc { " \u{25BC}" } else { " \u{25B2}" })
        } else {
            text.to_string()
        }
    };

    let header_line = Line::from(vec![
        Span::styled(
            format!(
                "{:<name_width$}",
                col_label(&app.locale.tr("name"), SortMode::Name, false)
            ),
            col_style(SortMode::Name),
        ),
        Span::raw(" "),
        Span::styled(
            format!(
                "{:<6}",
                col_label(&app.locale.tr("type"), SortMode::Type, false)
            ),
            col_style(SortMode::Type),
        ),
        Span::raw(" "),
        Span::styled(
            format!(
                "{:>10}",
                col_label(&app.locale.tr("size"), SortMode::Size, true)
            ),
            col_style(SortMode::Size),
        ),
        Span::raw(" "),
        Span::styled(
            format!(
                "{:>16}",
                col_label(&app.locale.tr("date"), SortMode::Date, true)
            ),
            col_style(SortMode::Date),
        ),
    ]);

    let mut items: Vec<ListItem> = vec![ListItem::new(header_line)];

    items.extend(
        panel
            .entries
            .iter()
            .skip(start)
            .take(entries_height.max(1))
            .enumerate()
            .map(|(i, e)| {
                let idx = i + start;
                let selected = idx == panel.selected;
                let marked = panel.selected_paths.contains(&e.path);
                let label = if e.is_parent {
                    "..".to_string()
                } else if e.is_dir {
                    format!("[{}]", e.name)
                } else {
                    e.name.clone()
                };
                let type_str = if e.is_parent {
                    String::new()
                } else {
                    entry_type_label(e)
                };
                let size_str = if e.is_dir {
                    String::new()
                } else {
                    human_size(e.size)
                };
                let time_str = if e.is_dir {
                    String::new()
                } else {
                    format_datetime(e.modified)
                };
                let display_label = truncate_display(&label, name_width);
                let line = format!(
                    "{:<name_width$} {:<6} {:>10} {:>16}",
                    display_label, type_str, size_str, time_str
                );

                let mut style = if e.is_dir {
                    Style::default().fg(Color::LightBlue)
                } else {
                    Style::default().fg(Color::White)
                };
                if marked {
                    style = style.fg(Color::Yellow);
                }
                if selected && is_active {
                    style = style
                        .bg(Color::Cyan)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD);
                } else if selected {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                ListItem::new(Line::from(Span::styled(line, style)))
            }),
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border_style);
    if let Some(err) = &panel.error {
        let p = Paragraph::new(format!("Error: {}", err))
            .style(Style::default().fg(Color::Red))
            .block(block);
        f.render_widget(p, area);
    } else {
        let list = List::new(items).block(block);
        f.render_widget(list, area);
    }
}

/// Draws the top bar listing every open tab (left|right directory pair), with an
/// asterisk marking the currently active one.
fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let tab_label = if app.tabs.is_empty() {
        "[1]".to_string()
    } else {
        let mut labels = Vec::new();
        for (idx, (left, right)) in app.tabs.iter().enumerate() {
            let active = idx == app.tab_index;
            let left_disp = left.file_name().and_then(|s| s.to_str()).unwrap_or(".");
            let right_disp = right.file_name().and_then(|s| s.to_str()).unwrap_or(".");
            let marker = if active { "*" } else { " " };
            labels.push(format!(
                "{}{}:{}|{}",
                marker,
                idx + 1,
                left_disp,
                right_disp
            ));
        }
        labels.join("   ")
    };
    let text = format!("{}: {}", app.locale.tr("tab"), tab_label);
    let p = Paragraph::new(text).style(Style::default().fg(Color::Cyan));
    f.render_widget(p, area);
}

/// Draws the status line describing the entry currently under the cursor in the
/// active panel (name, kind, size, date, full path), or just the current
/// directory if the panel is empty.
fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    let panel = app.active_panel();
    let text = if let Some(e) = panel.current() {
        let full = if e.is_parent {
            panel.cwd.display().to_string()
        } else {
            e.path.display().to_string()
        };
        if e.is_parent {
            format!("Parent: {}", full)
        } else {
            let kind = if e.is_dir { "dir" } else { "file" };
            let size = if e.is_dir {
                String::new()
            } else {
                format!("{}  ", human_size(e.size))
            };
            let date = if e.is_dir {
                String::new()
            } else {
                format!("{}", format_datetime(e.modified))
            };
            format!("{}  [{}]  {}{}  {}", e.name, kind, size, date, full)
        }
    } else {
        format!("Current path: {}", panel.cwd.display())
    };
    let p = Paragraph::new(text).style(Style::default().fg(Color::Yellow));
    f.render_widget(p, area);
}

/// Draws the always-visible one-line keyboard shortcut cheat sheet at the bottom
/// of the screen.
fn draw_hints(f: &mut Frame, area: Rect, app: &App) {
    let text = app.locale.tr("hints");
    let p = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(p, area);
}

/// Draws the Ctrl+F / Ctrl+Shift+F search popup - just a `draw_prompt` with a
/// label that reflects which `SearchKind` is active.
fn draw_search_prompt(f: &mut Frame, kind: SearchKind, prompt: &TextPrompt) {
    let label = match kind {
        SearchKind::Name => "Search by name",
        SearchKind::Content => "Search file content",
    };
    draw_prompt(f, label, prompt);
}

/// Computes a `Rect` centered within `r`, sized to `pct_x`/`pct_y` percent of its
/// width/height. Shared by every popup (prompts, confirmations, menus, preview) so
/// they're all positioned consistently.
fn centered_rect(pct_x: u16, pct_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

/// Draws a single-line text input popup (used by Mkdir/Rename/CreateFile/Search),
/// rendering a fake block cursor ('█') at `prompt.cursor` since ratatui has no
/// built-in text-cursor widget.
fn draw_prompt(f: &mut Frame, title: &str, prompt: &TextPrompt) {
    let area = centered_rect(60, 20, f.size());
    f.render_widget(Clear, area);

    let before = prompt.text.chars().take(prompt.cursor).collect::<String>();
    let after = prompt.text.chars().skip(prompt.cursor).collect::<String>();
    let text = format!("{}\n\n> {}{}{}", title, before, "█", after);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Input (Enter=OK, Esc=cancel) ");
    let p = Paragraph::new(text)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

/// Draws the F8/Delete "are you sure?" confirmation popup.
fn draw_confirm(f: &mut Frame, app: &App) {
    let area = centered_rect(50, 20, f.size());
    f.render_widget(Clear, area);
    let name = app
        .active_panel()
        .current()
        .map(|e| e.name.clone())
        .unwrap_or_default();
    let text = format!("Delete \"{}\"?\n\n(y/Н = yes, n/Esc = cancel)", name);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Confirm delete ")
        .border_style(Style::default().fg(Color::Red));
    let p = Paragraph::new(text).block(block);
    f.render_widget(p, area);
}

/// Draws a dismissible message popup, auto-detecting whether it looks like an
/// error (by scanning for common error-ish substrings) purely to pick a red vs.
/// white color scheme - there's no separate "is this an error" flag on `Mode::Message`.
fn draw_message(f: &mut Frame, msg: &str) {
    let is_error = msg.to_lowercase().contains("error")
        || msg.starts_with("Could not")
        || msg.contains("failed");

    // Size the box to fit the message so long errors aren't clipped.
    let area = centered_rect(70, 60, f.size());
    f.render_widget(Clear, area);
    let title = if is_error {
        " Error (press any key) "
    } else {
        " Message (press any key) "
    };
    let border_color = if is_error { Color::Red } else { Color::White };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(border_color));
    let text_color = if is_error { Color::Red } else { Color::White };
    let p = Paragraph::new(msg)
        .block(block)
        .style(Style::default().fg(text_color))
        .wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

/// Draws the "this would overwrite existing files, continue?" popup shown by
/// `events::do_copy`/`do_move` when a pending transfer collides with the destination.
fn draw_overwrite_confirm(f: &mut Frame, app: &App, op: crate::app::TransferOp) {
    let area = centered_rect(55, 26, f.size());
    f.render_widget(Clear, area);
    let name = app
        .active_panel()
        .current()
        .map(|e| e.name.clone())
        .unwrap_or_default();
    let action = match op {
        crate::app::TransferOp::Copy => "Copy",
        crate::app::TransferOp::Move => "Move",
    };
    let text = format!("{} selected item(s) would overwrite an existing file in the target folder.\n\nContinue?\n\n(y/Н = yes, n/Esc = cancel)\n\nCurrent: {}", action, name);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Overwrite target? ")
        .border_style(Style::default().fg(Color::Yellow));
    let p = Paragraph::new(text)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

fn draw_archive_add_confirm(f: &mut Frame, plan: &crate::archive::AddPlan) {
    let area = centered_rect(75, 50, f.size());
    f.render_widget(Clear, area);
    let names = plan
        .conflicts
        .iter()
        .take(3)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "Replace {} existing ZIP file(s)?\nOld compressed data remains recoverable in the ZIP.\n(y/Н = yes, n/Esc = cancel)\n\n{}",
        plan.conflicts.len(), names
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Replace ZIP entries? ")
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(
        Paragraph::new(text).block(block).wrap(Wrap { trim: false }),
        area,
    );
}

/// Draws the "new USB drive detected, switch right panel to it?" confirmation popup.
fn draw_usb_confirm(f: &mut Frame, drive: &std::path::Path) {
    let area = centered_rect(55, 20, f.size());
    f.render_widget(Clear, area);
    let drive_name = drive.display().to_string();
    let text = format!(
        "New USB drive detected:\n{}\n\nSwitch right panel to it?\n\n(y/Н = yes, n/Esc = cancel)",
        drive_name
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" USB Drive Detected ")
        .border_style(Style::default().fg(Color::Green));
    let p = Paragraph::new(text)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

/// Draws the F9 drive/mount quick-jump list, highlighting the `sel`-th row.
fn draw_quickjump(f: &mut Frame, app: &App, sel: usize) {
    let area = centered_rect(60, 60, f.size());
    f.render_widget(Clear, area);
    let items: Vec<ListItem> = app
        .roots
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let style = if i == sel {
                Style::default().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(Span::styled(p.display().to_string(), style)))
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Jump to drive / mount (Enter=go, Esc=cancel) ");
    let list = List::new(items).block(block);
    f.render_widget(list, area);
}

fn draw_bookmarks(
    f: &mut Frame,
    app: &App,
    paths: &[std::path::PathBuf],
    selected: usize,
    error: Option<&str>,
) {
    let area = centered_rect(80, 70, f.size());
    f.render_widget(Clear, area);
    let height = area.height.saturating_sub(2) as usize;
    let capacity = height.saturating_sub(usize::from(error.is_some()));
    let start = (selected + 1).saturating_sub(capacity.max(1));
    let mut items = Vec::new();
    if let Some(error) = error {
        items.push(ListItem::new(Line::from(Span::styled(
            error,
            Style::default().fg(Color::Red),
        ))));
    }
    if paths.is_empty() {
        items.push(ListItem::new(app.locale.tr("bookmarks-empty")));
    } else {
        items.extend(
            paths
                .iter()
                .enumerate()
                .skip(start)
                .take(capacity)
                .map(|(index, path)| {
                    let style = if index == selected {
                        Style::default().bg(Color::Cyan).fg(Color::Black)
                    } else {
                        Style::default()
                    };
                    ListItem::new(Line::from(Span::styled(path.display().to_string(), style)))
                }),
        );
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(app.locale.tr("bookmarks-title"));
    f.render_widget(List::new(items).block(block), area);
}

#[cfg(test)]
mod bookmark_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use std::path::PathBuf;

    #[test]
    fn picker_scrolls_to_the_selected_bookmark() {
        let app = App::new(PathBuf::from("."), PathBuf::from("."));
        let paths: Vec<_> = (0..20)
            .map(|i| PathBuf::from(format!("folder-{i:02}")))
            .collect();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| draw_bookmarks(frame, &app, &paths, 19, None))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("folder-19"));
        assert!(!screen.contains("folder-00"));
    }
}

/// Draws the Ctrl+M / right-click context menu. Item order here must stay in
/// sync with the index-based dispatch in `events::handle_context_menu`.
fn draw_context_menu(f: &mut Frame, app: &App, sel: usize) {
    let area = centered_rect(40, 48, f.size());
    f.render_widget(Clear, area);
    let items = [
        app.locale.tr("new-folder"),
        app.locale.tr("new-file"),
        app.locale.tr("open-with"),
        app.locale.tr("add-tab"),
        app.locale.tr("toggle-mark"),
        app.locale.tr("toggle-hidden"),
        app.locale.tr("eject-drive"),
        app.locale.tr("archive"),
    ];
    let list: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let style = if i == sel {
                Style::default().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(Span::styled(text.clone(), style)))
        })
        .collect();
    let block = Block::default().borders(Borders::ALL).title(" Context ");
    f.render_widget(List::new(list).block(block), area);
}

fn draw_archive_password_picker(f: &mut Frame, presets: &[String], selected: usize) {
    let area = centered_rect(60, 50, f.size());
    f.render_widget(Clear, area);
    let items = presets
        .iter()
        .enumerate()
        .map(|(index, password)| {
            let label = if index == 0 {
                format!("Today YYYYMMDD: {password}")
            } else if index == 1 {
                format!("Today DDMM: {password}")
            } else {
                format!(
                    "Saved preset {}: {}",
                    index - 1,
                    "•".repeat(password.chars().count())
                )
            };
            let style = if index == selected {
                Style::default().bg(Color::Cyan).fg(Color::Black)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(Span::styled(label, style)))
        })
        .collect::<Vec<_>>();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" ZIP password (Enter=archive, A=add, E=edit, Del=remove, Esc=cancel) ");
    f.render_widget(List::new(items).block(block), area);
}

fn draw_masked_prompt(f: &mut Frame, title: &str, prompt: &TextPrompt, error: Option<&str>) {
    let area = centered_rect(60, if error.is_some() { 60 } else { 20 }, f.size());
    f.render_widget(Clear, area);
    let before = "•".repeat(prompt.text.chars().take(prompt.cursor).count());
    let after = "•".repeat(prompt.text.chars().skip(prompt.cursor).count());
    let text = format!("{title}\n\n> {before}█{after}\n{}", error.unwrap_or(""));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Password (Enter=confirm, Esc=cancel) ");
    f.render_widget(
        Paragraph::new(text)
            .block(block)
            .style(Style::default().fg(Color::White))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// Draws the F3 quick preview popup: the first 18 lines of the file if it's valid
/// UTF-8 text, or a fallback message with the file's size if it looks binary/isn't
/// decodable as text (no attempt is made to detect binary content up front - it's
/// simpler and just as correct to let `read_to_string` fail and handle that).
fn draw_preview(f: &mut Frame, path: &Path) {
    let area = centered_rect(70, 40, f.size());
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Quick preview (Esc=close) ");

    let text = match fs::read_to_string(path) {
        Ok(contents) => {
            let mut lines = contents.lines();
            let mut preview = String::new();
            for _ in 0..18 {
                match lines.next() {
                    Some(line) => preview.push_str(line),
                    None => break,
                }
                preview.push('\n');
            }
            if preview.is_empty() {
                "(empty file)".to_string()
            } else {
                preview
            }
        }
        Err(_) => format!(
            "Binary or non-text file: {}\n\nSize: {}",
            path.display(),
            human_size(fs::metadata(path).map(|m| m.len()).unwrap_or(0))
        ),
    };

    let p = Paragraph::new(text)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

/// Draws the F1 keyboard shortcut reference. Kept in one language (English)
/// rather than wired through `Locale::tr`, since it's a long block of largely
/// symbolic key names rather than short UI labels.
fn draw_help(f: &mut Frame) {
    let area = centered_rect(70, 80, f.size());
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Keyboard shortcuts (any key closes) ");
    let text = "\
Navigation
  \u{2191}/k \u{2193}/j       move cursor        Home/End      first/last entry
  PageUp/Down    scroll a page      Tab           switch panel
  Enter/l        open / enter dir   Backspace/h/\u{2190} go up a directory
  Ctrl+PgUp/Dn   previous/next tab  Ctrl+T        new tab pair
  Ctrl+D         folder bookmarks

Files
  Space          mark / unmark      Ctrl+\u{2191}/\u{2193}      mark / unmark + move
  Shift+\u{2191}/\u{2193}      select range        Ctrl+O        same path in other panel
  Ctrl+B         toggle recursive view
  F2             rename             F3            quick preview
  F4             cycle sort column  F5            copy / ZIP add / extract
  F6             move to other panel F7           new folder
  F8/Delete      delete             F9            jump to drive/mount
  Ctrl+F         search by name     Ctrl+Shift+F  search by content
  Ctrl+H         toggle hidden      Ctrl+E        eject drive
  Ctrl+A         archive selected as encrypted ZIP
  Ctrl+M         context menu

Other
  Ctrl+L         switch language    F1            this help
  F10/q          quit               Esc Esc       quit (double press)";
    let p = Paragraph::new(text)
        .block(block)
        .style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}
