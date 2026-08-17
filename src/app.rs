use crate::fsops::{self, Entry, SortMode};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    Copy,
    Move,
}

/// State for a single directory panel.
pub struct Panel {
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub selected: usize,
    pub offset: usize,
    pub error: Option<String>,
    pub sort_mode: SortMode,
    pub recursive: bool,
    pub selected_paths: HashSet<PathBuf>,
}

impl Panel {
    pub fn new(start: PathBuf) -> Self {
        let mut p = Panel {
            cwd: start,
            entries: Vec::new(),
            selected: 0,
            offset: 0,
            error: None,
            sort_mode: SortMode::Name,
            recursive: false,
            selected_paths: HashSet::new(),
        };
        p.refresh();
        p
    }

    fn apply_sort(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let mut entries = std::mem::take(&mut self.entries);
        fsops::sort_entries(&mut entries, self.sort_mode);
        self.entries = entries;
    }

    pub fn refresh(&mut self) {
        let entries = if self.recursive {
            fsops::read_dir_recursive(&self.cwd)
        } else {
            fsops::read_dir(&self.cwd)
        };

        match entries {
            Ok(entries) => {
                self.entries = entries;
                self.error = None;
            }
            Err(e) => {
                let fallback = if self.cwd.exists() {
                    self.cwd.clone()
                } else {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                };
                if fallback != self.cwd {
                    self.cwd = fallback;
                    self.entries = fsops::read_dir(&self.cwd).unwrap_or_default();
                    self.error = None;
                } else {
                    self.entries.clear();
                    self.error = Some(format!("{}", e));
                }
            }
        }

        self.apply_sort();
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
    }

    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    pub fn current_path(&self) -> Option<PathBuf> {
        self.current().map(|e| e.path.clone())
    }

    pub fn toggle_selected(&mut self) {
        if let Some(entry) = self.current().cloned() {
            if entry.is_parent {
                return;
            }
            let path = entry.path;
            if !self.selected_paths.insert(path.clone()) {
                self.selected_paths.remove(&path);
            }
            if self.selected + 1 < self.entries.len() {
                self.selected += 1;
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected_paths.clear();
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    pub fn move_down(&mut self) {
        if self.selected + 1 < self.entries.len() {
            self.selected += 1;
        }
    }

    pub fn page_up(&mut self, page: usize) {
        self.selected = self.selected.saturating_sub(page);
    }

    pub fn page_down(&mut self, page: usize) {
        self.selected = (self.selected + page).min(self.entries.len().saturating_sub(1));
    }

    pub fn go_top(&mut self) {
        self.selected = 0;
    }

    pub fn go_bottom(&mut self) {
        self.selected = self.entries.len().saturating_sub(1);
    }

    pub fn cycle_sort(&mut self) {
        self.sort_mode = match self.sort_mode {
            SortMode::Name => SortMode::Size,
            SortMode::Size => SortMode::Date,
            SortMode::Date => SortMode::Name,
        };
        self.refresh();
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        let mut selected = self
            .entries
            .iter()
            .filter(|e| self.selected_paths.contains(&e.path))
            .cloned()
            .collect::<Vec<_>>();
        if selected.is_empty() {
            if let Some(entry) = self.current().cloned() {
                if !entry.is_parent {
                    selected.push(entry);
                }
            }
        }
        selected
    }

    pub fn set_recursive(&mut self, recursive: bool) {
        self.recursive = recursive;
        self.refresh();
    }

    pub fn enter_selected(&mut self) {
        if let Some(e) = self.current().cloned() {
            if e.is_dir {
                self.cwd = e.path;
                self.selected = 0;
                self.offset = 0;
                self.refresh();
            }
        }
    }

    pub fn go_up_dir(&mut self) {
        if let Some(parent) = self.cwd.parent() {
            let old = self.cwd.clone();
            self.cwd = parent.to_path_buf();
            self.refresh();
            if let Some(idx) = self.entries.iter().position(|e| e.path == old) {
                self.selected = idx;
            } else {
                self.selected = 0;
            }
        }
    }

    pub fn set_dir(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.cwd = path;
        } else if let Some(parent) = path.parent() {
            self.cwd = parent.to_path_buf();
        } else {
            self.cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        }
        self.selected = 0;
        self.offset = 0;
        self.refresh();
    }
}

pub struct TextPrompt {
    pub text: String,
    pub cursor: usize,
}

impl TextPrompt {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
        }
    }

    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            cursor: text.chars().count(),
            text,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' || ch == '\r' {
            return;
        }
        let before = self.text.chars().take(self.cursor).collect::<String>();
        let after = self.text.chars().skip(self.cursor).collect::<String>();
        self.text = format!("{before}{ch}{after}");
        self.cursor += 1;
    }

    pub fn delete_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = self.text.chars().take(self.cursor.saturating_sub(1)).collect::<String>();
        let after = self.text.chars().skip(self.cursor).collect::<String>();
        self.text = format!("{before}{after}");
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
    }

    pub fn move_to_end(&mut self) {
        self.cursor = self.text.chars().count();
    }
}

pub enum Mode {
    Normal,
    ConfirmDelete,
    Mkdir(TextPrompt),
    Rename(TextPrompt),
    CreateFile(TextPrompt),
    Message(String),
    QuickJump(usize),
    ContextMenu(usize),
    Preview(std::path::PathBuf),
    ConfirmOverwrite { op: TransferOp, paths: Vec<std::path::PathBuf> },
}

pub struct App {
    pub left: Panel,
    pub right: Panel,
    pub active: Side,
    pub mode: Mode,
    pub roots: Vec<PathBuf>,
    pub should_quit: bool,
    pub last_escape: Option<std::time::Instant>,
    pub screen_width: u16,
    pub screen_height: u16,
    pub last_mouse_click: Option<(Side, std::time::Instant)>,
    pub tabs: Vec<(PathBuf, PathBuf)>,
    pub tab_index: usize,
}

impl App {
    pub fn new(start_left: PathBuf, start_right: PathBuf) -> Self {
        let tabs = vec![(start_left.clone(), start_right.clone())];
        App {
            left: Panel::new(start_left),
            right: Panel::new(start_right),
            active: Side::Left,
            mode: Mode::Normal,
            roots: fsops::list_roots(),
            should_quit: false,
            last_escape: None,
            screen_width: 0,
            screen_height: 0,
            last_mouse_click: None,
            tabs,
            tab_index: 0,
        }
    }

    pub fn active_panel(&self) -> &Panel {
        match self.active {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    pub fn active_panel_mut(&mut self) -> &mut Panel {
        match self.active {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }

    pub fn inactive_panel(&self) -> &Panel {
        match self.active {
            Side::Left => &self.right,
            Side::Right => &self.left,
        }
    }

    pub fn swap_active(&mut self) {
        self.active = match self.active {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        };
    }

    pub fn dest_dir(&self) -> PathBuf {
        self.inactive_panel().cwd.clone()
    }

    pub fn refresh_both(&mut self) {
        self.left.refresh();
        self.right.refresh();
    }

    pub fn set_message(&mut self, msg: impl Into<String>) {
        self.mode = Mode::Message(msg.into());
    }

    pub fn sync_tab_pair(&mut self) {
        let pair = (self.left.cwd.clone(), self.right.cwd.clone());
        if self.tabs.is_empty() {
            self.tabs.push(pair);
            self.tab_index = 0;
            return;
        }
        if self.tab_index < self.tabs.len() {
            self.tabs[self.tab_index] = pair;
        }
    }

    pub fn apply_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let (left, right) = self.tabs[index].clone();
        self.left.set_dir(left);
        self.right.set_dir(right);
        self.tab_index = index;
    }

    pub fn add_panel(&mut self) {
        let pair = (self.left.cwd.clone(), self.right.cwd.clone());
        self.tabs.push(pair);
        self.tab_index = self.tabs.len().saturating_sub(1);
        self.apply_tab(self.tab_index);
    }

    pub fn next_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.sync_tab_pair();
        self.tab_index = (self.tab_index + 1) % self.tabs.len();
        self.apply_tab(self.tab_index);
    }

    pub fn prev_tab(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.sync_tab_pair();
        self.tab_index = self.tab_index.checked_sub(1).unwrap_or(self.tabs.len() - 1);
        self.apply_tab(self.tab_index);
    }

    pub fn save_state(&mut self) -> std::io::Result<()> {
        self.sync_tab_pair();
        fsops::save_launch_paths(&self.left.cwd, &self.right.cwd)
    }
}


