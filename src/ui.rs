use crate::app::{App, Mode, Side, TextPrompt};
use crate::fsops::{format_datetime, human_size};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph},
    Frame,
};
use std::fs;
use std::path::Path;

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

    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(root[1]);

    draw_panel(f, panels[0], app, Side::Left);
    draw_panel(f, panels[1], app, Side::Right);
    draw_status(f, root[2], app);
    draw_hints(f, root[3]);

    match &app.mode {
        Mode::Mkdir(input) => draw_prompt(f, "New folder name:", input),
        Mode::Rename(input) => draw_prompt(f, "Rename to:", input),
        Mode::CreateFile(input) => draw_prompt(f, "New file name:", input),
        Mode::ConfirmDelete => draw_confirm(f, app),
        Mode::Message(msg) => draw_message(f, msg),
        Mode::QuickJump(sel) => draw_quickjump(f, app, *sel),
        Mode::ContextMenu(sel) => draw_context_menu(f, app, *sel),
        Mode::Preview(path) => draw_preview(f, path),
        Mode::ConfirmOverwrite { op, .. } => draw_overwrite_confirm(f, app, *op),
        Mode::Normal => {}
    }
}

fn draw_panel(f: &mut Frame, area: Rect, app: &App, side: Side) {
    let panel = match side {
        Side::Left => &app.left,
        Side::Right => &app.right,
    };
    let is_active = app.active == side;

    let title = format!(" {} ", panel.cwd.display());
    let border_style = if is_active {
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let inner_height = area.height.saturating_sub(2) as usize;
    let mut start = 0usize;
    if panel.selected >= inner_height && inner_height > 0 {
        start = panel.selected + 1 - inner_height;
    }

    let items: Vec<ListItem> = panel
        .entries
        .iter()
        .skip(start)
        .take(inner_height.max(1))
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
            let meta = if e.is_dir {
                String::new()
            } else {
                format!(" {} {}", size_str, time_str)
            };
            let pad = area.width.saturating_sub(4) as usize;
            let name_width = pad.saturating_sub(meta.len().max(1)).max(1);
            let display_label = if label.len() > name_width {
                label.chars().take(name_width.saturating_sub(1)).collect::<String>() + "…"
            } else {
                format!("{:<width$}", label, width = name_width)
            };
            let line = format!("{}{}", display_label, meta);

            let mut style = if e.is_dir {
                Style::default().fg(Color::LightBlue)
            } else {
                Style::default().fg(Color::White)
            };
            if marked {
                style = style.fg(Color::Yellow);
            }
            if selected && is_active {
                style = style.bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD);
            } else if selected {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            ListItem::new(Line::from(Span::styled(line, style)))
        })
        .collect();

    let block = Block::default().borders(Borders::ALL).title(title).border_style(border_style);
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
            labels.push(format!("{}{}:{}|{}", marker, idx + 1, left_disp, right_disp));
        }
        labels.join("   ")
    };
    let text = format!("Tabs: {}", tab_label);
    let p = Paragraph::new(text).style(Style::default().fg(Color::Cyan));
    f.render_widget(p, area);
}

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
            let size = if e.is_dir { String::new() } else { format!("{}  ", human_size(e.size)) };
            let date = if e.is_dir { String::new() } else { format!("{}", format_datetime(e.modified)) };
            format!("{}  [{}]  {}{}  {}", e.name, kind, size, date, full)
        }
    } else {
        format!("Current path: {}", panel.cwd.display())
    };
    let p = Paragraph::new(text).style(Style::default().fg(Color::Yellow));
    f.render_widget(p, area);
}

fn draw_hints(f: &mut Frame, area: Rect) {
    let text = "Tab:switch  ↑↓:move  Enter:open  Bksp:up  F2:rename  F5:copy  F6:move  F7:mkdir  F8/Del:delete  F9:drives  F10/q:quit";
    let p = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(p, area);
}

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

fn draw_prompt(f: &mut Frame, title: &str, prompt: &TextPrompt) {
    let area = centered_rect(60, 20, f.size());
    f.render_widget(Clear, area);

    let before = prompt.text.chars().take(prompt.cursor).collect::<String>();
    let after = prompt.text.chars().skip(prompt.cursor).collect::<String>();
    let text = format!("{}\n\n> {}{}{}", title, before, "█", after);
    let block = Block::default().borders(Borders::ALL).title(" Input (Enter=OK, Esc=cancel) ");
    let p = Paragraph::new(text).block(block).style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

fn draw_confirm(f: &mut Frame, app: &App) {
    let area = centered_rect(50, 20, f.size());
    f.render_widget(Clear, area);
    let name = app
        .active_panel()
        .current()
        .map(|e| e.name.clone())
        .unwrap_or_default();
    let text = format!("Delete \"{}\"?\n\n(y = yes, n/Esc = cancel)", name);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Confirm delete ")
        .border_style(Style::default().fg(Color::Red));
    let p = Paragraph::new(text).block(block);
    f.render_widget(p, area);
}

fn draw_message(f: &mut Frame, msg: &str) {
    let area = centered_rect(60, 20, f.size());
    f.render_widget(Clear, area);
    let block = Block::default().borders(Borders::ALL).title(" Message (press any key) ");
    let p = Paragraph::new(msg).block(block).style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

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
    let text = format!("{} selected item(s) would overwrite an existing file in the target folder.\n\nContinue?\n\n(y = yes, n/Esc = cancel)\n\nCurrent: {}", action, name);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Overwrite target? ")
        .border_style(Style::default().fg(Color::Yellow));
    let p = Paragraph::new(text).block(block).style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}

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

fn draw_context_menu(f: &mut Frame, app: &App, sel: usize) {
    let area = centered_rect(40, 35, f.size());
    f.render_widget(Clear, area);
    let items = vec![
        "New Folder",
        "New File",
        "Open With",
        "Add Tab Pair",
        "Toggle Mark",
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
            ListItem::new(Line::from(Span::styled(*text, style)))
        })
        .collect();
    let block = Block::default().borders(Borders::ALL).title(" Context ");
    f.render_widget(List::new(list).block(block), area);
}

fn draw_preview(f: &mut Frame, path: &Path) {
    let area = centered_rect(70, 40, f.size());
    f.render_widget(Clear, area);
    let block = Block::default().borders(Borders::ALL).title(" Quick preview (Esc=close) ");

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
        Err(_) => format!("Binary or non-text file: {}\n\nSize: {}", path.display(), human_size(fs::metadata(path).map(|m| m.len()).unwrap_or(0))),
    };

    let p = Paragraph::new(text).block(block).style(Style::default().fg(Color::White));
    f.render_widget(p, area);
}
