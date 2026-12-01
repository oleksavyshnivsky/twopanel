//! Core application state and behavior.
//!
//! This module owns the `App` struct (the single source of truth for everything the
//! UI renders and the event handlers mutate) along with its two `Panel`s (left/right
//! directory listings), the `Mode` state machine that drives which popup/prompt is
//! currently active, and small supporting types (`Side`, `Locale`, `TextPrompt`, etc).
//!
//! Nothing here talks to crossterm/ratatui directly except `App::run`, which is the
//! event loop glueing input (`events` module) to rendering (`ui` module).

use crate::archive;
use crate::events;
use crate::fsops::{self, Entry, SortMode};
use crate::ui;
use crossterm::event::{self, Event, KeyEventKind};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Which of the two panels is being referred to.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Side {
    Left,
    Right,
}

/// UI language. Only affects labels returned by `Locale::tr`; it does not affect
/// file system behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locale {
    English,
    Ukrainian,
}

impl Locale {
    /// Cycles to the next supported language (used by the Ctrl+L shortcut).
    pub fn next(self) -> Self {
        match self {
            Self::English => Self::Ukrainian,
            Self::Ukrainian => Self::English,
        }
    }

    /// Translates a UI string key into the current locale's text.
    /// Unknown keys are returned unchanged so a missing translation never panics
    /// or produces an empty label, it just falls back to the raw key.
    pub fn tr(self, key: &str) -> String {
        match (self, key) {
            (Self::English, "tab") => "Tabs".to_string(),
            (Self::Ukrainian, "tab") => "Вкладки".to_string(),
            (Self::English, "name") => "Name".to_string(),
            (Self::Ukrainian, "name") => "Назва".to_string(),
            (Self::English, "size") => "Size".to_string(),
            (Self::Ukrainian, "size") => "Розмір".to_string(),
            (Self::English, "date") => "Date".to_string(),
            (Self::Ukrainian, "date") => "Дата".to_string(),
            (Self::English, "type") => "Type".to_string(),
            (Self::Ukrainian, "type") => "Тип".to_string(),
            (Self::English, "new-folder") => "New Folder".to_string(),
            (Self::Ukrainian, "new-folder") => "Нова папка".to_string(),
            (Self::English, "new-file") => "New File".to_string(),
            (Self::Ukrainian, "new-file") => "Новий файл".to_string(),
            (Self::English, "open-with") => "Open With".to_string(),
            (Self::Ukrainian, "open-with") => "Відкрити за допомогою".to_string(),
            (Self::English, "add-tab") => "Add Tab Pair".to_string(),
            (Self::Ukrainian, "add-tab") => "Додати вкладку".to_string(),
            (Self::English, "toggle-mark") => "Toggle Mark".to_string(),
            (Self::Ukrainian, "toggle-mark") => "Позначити".to_string(),
            (Self::English, "toggle-hidden") => "Toggle Hidden Files".to_string(),
            (Self::Ukrainian, "toggle-hidden") => "Приховані файли".to_string(),
            (Self::English, "eject-drive") => "Eject USB".to_string(),
            (Self::Ukrainian, "eject-drive") => "Від’єднати USB".to_string(),
            (Self::English, "archive") => "Archive selected...".to_string(),
            (Self::Ukrainian, "archive") => "Архівувати вибране...".to_string(),
            (Self::English, "bookmarks-title") => " Bookmarks (A:add  Del:remove  Enter:go  Esc:close) ".to_string(),
            (Self::Ukrainian, "bookmarks-title") => " Закладки (A:додати  Del:видалити  Enter:перейти  Esc:закрити) ".to_string(),
            (Self::English, "bookmarks-empty") => "No bookmarks. Press A to add this folder.".to_string(),
            (Self::Ukrainian, "bookmarks-empty") => "Немає закладок. Натисніть A, щоб додати цю папку.".to_string(),
            (Self::English, "bookmark-exists") => "Folder is already bookmarked.".to_string(),
            (Self::Ukrainian, "bookmark-exists") => "Ця папка вже є в закладках.".to_string(),
            (Self::English, "search-name") => "Search names".to_string(),
            (Self::Ukrainian, "search-name") => "Пошук імен".to_string(),
            (Self::English, "search-content") => "Search content".to_string(),
            (Self::Ukrainian, "search-content") => "Пошук вмісту".to_string(),
            (Self::English, "hidden-on") => "Hidden files shown".to_string(),
            (Self::Ukrainian, "hidden-on") => "Приховані файли показані".to_string(),
            (Self::English, "hidden-off") => "Hidden files hidden".to_string(),
            (Self::Ukrainian, "hidden-off") => "Приховані файли приховані".to_string(),
            (Self::English, "mkdir-title") => "New folder name:".to_string(),
            (Self::Ukrainian, "mkdir-title") => "Назва нової папки:".to_string(),
            (Self::English, "rename-title") => "Rename to:".to_string(),
            (Self::Ukrainian, "rename-title") => "Перейменувати на:".to_string(),
            (Self::English, "createfile-title") => "New file name:".to_string(),
            (Self::Ukrainian, "createfile-title") => "Назва нового файлу:".to_string(),
            (Self::English, "hints") => "Tab:switch  \u{2191}\u{2193}:move  Enter:open  Ctrl+A:archive  Ctrl+M:menu  Ctrl+F:search  Ctrl+L:lang  F1:help  F10/q:quit".to_string(),
            (Self::Ukrainian, "hints") => "Tab:перемкнути  \u{2191}\u{2193}:рух  Enter:відкрити  Ctrl+A:архів  Ctrl+M:меню  Ctrl+F:пошук  Ctrl+L:мова  F1:довідка  F10/q:вихід".to_string(),
            _ => key.to_string(),
        }
    }
}

/// Which bulk file operation a pending overwrite confirmation applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    Copy,
    Move,
}

/// Whether the active search prompt matches file/folder names or file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Name,
    Content,
}

/// State for a single directory panel.
///
/// A `Panel` only tracks *what to display and how it's currently filtered/sorted*;
/// it does not know whether it is the "active" (focused) panel or which side of the
/// screen it is drawn on - that's tracked by `App::active`.
pub struct Panel {
    /// Directory currently being displayed.
    pub cwd: PathBuf,
    /// Archive file containing the virtual directory in `cwd`, if any.
    pub archive: Option<PathBuf>,
    /// Entries for `cwd`, after hidden-file filtering, search filtering, and sorting.
    pub entries: Vec<Entry>,
    /// Index into `entries` of the highlighted row.
    pub selected: usize,
    /// Scroll offset (currently unused by rendering logic in `ui.rs`, kept for future use).
    pub offset: usize,
    /// Set when the last `refresh()` failed to read the directory (e.g. permissions,
    /// or a removable drive that was unplugged); shown in place of the listing.
    pub error: Option<String>,
    pub sort_mode: SortMode,
    /// When true, listings are flattened recursively instead of one level deep.
    pub recursive: bool,
    pub show_hidden: bool,
    /// Active filter text, if any; `None` means "show everything".
    pub search_query: Option<String>,
    pub search_kind: SearchKind,
    /// Multi-selected files/folders (for bulk copy/move), keyed by absolute path.
    pub selected_paths: HashSet<PathBuf>,
    selection_range: Option<SelectionRange>,
}

struct SelectionRange {
    anchor: usize,
    previous_marks: HashSet<PathBuf>,
}

impl Panel {
    /// Builds a `Panel` pointed at `start` with default settings.
    ///
    /// This intentionally does *not* read the directory yet - `entries` starts empty.
    /// Callers must call `refresh()` once after construction (or after changing
    /// `recursive`/`show_hidden`/`search_query`) to populate `entries`. Keeping side
    /// effects out of the constructor makes `new()` a plain, cheap value builder.
    pub fn new(start: PathBuf) -> Self {
        let archive = start
            .ancestors()
            .find(|path| archive::is_zip(path) && path.is_file())
            .map(Path::to_path_buf);
        Panel {
            cwd: start,
            archive,
            entries: Vec::new(),
            selected: 0,
            offset: 0,
            error: None,
            sort_mode: SortMode::Name,
            recursive: false,
            show_hidden: false,
            search_query: None,
            search_kind: SearchKind::Name,
            selected_paths: HashSet::new(),
            selection_range: None,
        }
    }

    /// Sorts `entries` in place according to `sort_mode`. Directories vs. files
    /// ordering and the actual comparator live in `fsops::sort_entries`.
    fn apply_sort(&mut self) {
        fsops::sort_entries(&mut self.entries, self.sort_mode);
    }

    /// Re-reads `cwd` from disk and rebuilds `entries`, applying the current
    /// search filter and sort order. This is the single choke point every mutation
    /// (navigation, toggling hidden files, renaming, etc.) funnels through so the
    /// panel's displayed state never drifts from what's actually in `entries`.
    pub fn refresh(&mut self) {
        self.finish_selection_range();
        let entries = if let Some(archive) = &self.archive {
            archive::list(
                archive,
                self.cwd.strip_prefix(archive).unwrap_or(Path::new("")),
                self.show_hidden,
            )
        } else if self.recursive {
            fsops::read_dir_recursive(&self.cwd, self.show_hidden)
        } else {
            fsops::read_dir(&self.cwd, self.show_hidden)
        };

        match entries {
            Ok(entries) => {
                self.entries = entries;
                self.error = None;
            }
            Err(e) => {
                if self.archive.is_some() {
                    self.entries.clear();
                    self.error = Some(e.to_string());
                    return;
                }
                // The directory could not be read (deleted, unmounted drive, etc).
                // Try to fall back to a directory that still exists rather than
                // leaving the panel stuck on a dead path.
                let fallback = if self.cwd.exists() {
                    self.cwd.clone()
                } else {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                };
                if fallback != self.cwd {
                    self.cwd = fallback;
                    self.entries = fsops::read_dir(&self.cwd, self.show_hidden).unwrap_or_default();
                    self.error = None;
                } else {
                    // Already at the fallback and it still failed - surface the error instead
                    // of silently showing an empty panel.
                    self.entries.clear();
                    self.error = Some(format!("{}", e));
                }
            }
        }

        self.apply_search_filter();
        self.apply_sort();
        self.selected_paths
            .retain(|path| self.entries.iter().any(|entry| &entry.path == path));
        // Clamp selection in case the new listing is shorter than before (e.g. a file
        // that was selected got deleted, or we navigated into a smaller directory).
        if self.selected >= self.entries.len() {
            self.selected = self.entries.len().saturating_sub(1);
        }
    }

    /// Sets (or clears, if `query` is blank) the active search filter and re-runs
    /// `refresh()` so the filtered listing is immediately visible.
    pub fn set_search(&mut self, kind: SearchKind, query: String) {
        self.clear_selection();
        self.search_kind = kind;
        self.search_query = if query.trim().is_empty() {
            None
        } else {
            Some(query.trim().to_string())
        };
        self.refresh();
    }

    /// Drops the active search filter and shows the full directory listing again.
    pub fn clear_search(&mut self) {
        self.clear_selection();
        self.search_query = None;
        self.refresh();
    }

    pub fn clear_selection(&mut self) {
        self.selected_paths.clear();
        self.finish_selection_range();
    }

    pub fn finish_selection_range(&mut self) {
        self.selection_range = None;
    }

    pub fn extend_selection(&mut self, target: usize) {
        if self.entries.is_empty() || target >= self.entries.len() || target == self.selected {
            return;
        }
        let range = self.selection_range.get_or_insert_with(|| SelectionRange {
            anchor: self.selected,
            previous_marks: self.selected_paths.clone(),
        });
        self.selected_paths.clone_from(&range.previous_marks);
        for entry in &self.entries[range.anchor.min(target)..=range.anchor.max(target)] {
            if !entry.is_parent {
                self.selected_paths.insert(entry.path.clone());
            }
        }
        self.selected = target;
    }

    /// Removes entries from `self.entries` that don't match `search_query`.
    /// Called from within `refresh()` after the directory has been (re)read.
    fn apply_search_filter(&mut self) {
        let Some(query) = self
            .search_query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        else {
            return;
        };
        let lowered = query.to_lowercase();
        self.entries.retain(|entry| {
            // The ".." parent-directory entry must always stay navigable, search or not.
            if entry.is_parent {
                return true;
            }
            match self.search_kind {
                SearchKind::Name => entry.name.to_lowercase().contains(&lowered),
                SearchKind::Content => {
                    if entry.is_dir {
                        return false;
                    }
                    // Content search is best-effort: unreadable/binary files simply
                    // don't match rather than aborting the whole filter.
                    std::fs::read_to_string(&entry.path)
                        .map(|text| text.to_lowercase().contains(&lowered))
                        .unwrap_or(false)
                }
            }
        });
    }

    /// The entry currently under the cursor, if the panel isn't empty.
    pub fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    /// Toggles multi-select on the highlighted entry (Space key / Ctrl+click /
    /// Ctrl+Up / Ctrl+Down), then moves the cursor one row in `dir` (negative =
    /// up, positive = down, zero = stay put), clamped to the listing bounds.
    /// Mirrors the "mark and move on" flow of classic dual-panel file managers.
    pub fn toggle_selected(&mut self, dir: i8) {
        if let Some(entry) = self.current().cloned() {
            if entry.is_parent {
                return;
            }
            let path = entry.path;
            // `insert` returns false if the path was already present, meaning this
            // is a second toggle - so we remove it instead (a real toggle).
            if !self.selected_paths.insert(path.clone()) {
                self.selected_paths.remove(&path);
            }
            if dir > 0 && self.selected + 1 < self.entries.len() {
                self.selected += 1;
            } else if dir < 0 && self.selected > 0 {
                self.selected -= 1;
            }
        }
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

    /// Moves the cursor up by `page` rows, clamping at the top.
    pub fn page_up(&mut self, page: usize) {
        self.selected = self.selected.saturating_sub(page);
    }

    /// Moves the cursor down by `page` rows, clamping at the last entry.
    pub fn page_down(&mut self, page: usize) {
        self.selected = (self.selected + page).min(self.entries.len().saturating_sub(1));
    }

    pub fn go_top(&mut self) {
        self.selected = 0;
    }

    pub fn go_bottom(&mut self) {
        self.selected = self.entries.len().saturating_sub(1);
    }

    /// Rotates through Name -> Size -> Date -> Type -> Name sort orders and re-sorts.
    pub fn cycle_sort(&mut self) {
        self.sort_mode = match self.sort_mode {
            SortMode::Name => SortMode::Size,
            SortMode::Size => SortMode::Date,
            SortMode::Date => SortMode::Type,
            SortMode::Type => SortMode::Name,
        };
        self.refresh();
    }

    /// Returns the entries that a bulk operation (copy/move) should act on:
    /// the multi-selected set if non-empty, otherwise just the entry under the
    /// cursor. This lets F5/F6 work both for "select a bunch then copy" and the
    /// simpler "just copy what I'm standing on" flows.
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

    pub fn toggle_hidden_files(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.refresh();
    }

    /// Navigates into the highlighted directory (no-op if the entry is a file).
    /// Resets cursor/scroll since we're now looking at an unrelated listing.
    pub fn enter_selected(&mut self) {
        if let Some(e) = self.current().cloned() {
            if e.is_dir {
                self.clear_selection();
                self.cwd = e.path;
                self.selected = 0;
                self.offset = 0;
                self.refresh();
                self.select_todays_folder();
            }
        }
    }

    pub fn open_archive(&mut self, path: PathBuf) -> io::Result<()> {
        archive::list(&path, Path::new(""), self.show_hidden)?;
        self.clear_selection();
        self.archive = Some(path.clone());
        self.cwd = path;
        self.recursive = false;
        self.search_query = None;
        self.selected = 0;
        self.offset = 0;
        self.refresh();
        Ok(())
    }

    /// If the directory just entered contains a subfolder named after today's
    /// date, moves the cursor there instead of leaving it on the first entry -
    /// a convenience for the common daily working-folder layout.
    fn select_todays_folder(&mut self) {
        if let Some(idx) = self
            .entries
            .iter()
            .position(|e| e.is_dir && !e.is_parent && fsops::is_todays_date_name(&e.name))
        {
            self.selected = idx;
        }
    }

    /// Navigates to the parent directory and re-selects the entry we came from,
    /// so pressing "up a directory" repeatedly feels stable rather than always
    /// resetting the cursor to the top. Also drops recursive mode and any active
    /// search filter, since a plain listing of the parent is the more natural
    /// interpretation of "go up".
    pub fn go_up_dir(&mut self) {
        if let Some(parent) = self.cwd.parent().map(Path::to_path_buf) {
            self.clear_selection();
            let old = self.cwd.clone();
            if self.archive.as_ref() == Some(&old) {
                self.archive = None;
            }
            self.cwd = parent;
            self.recursive = false;
            self.search_query = None;
            self.refresh();
            self.select_path(&old);
        }
    }

    /// Moves the cursor to the entry matching `path`, if it's present in the
    /// current listing; otherwise leaves the selection untouched. Used after a
    /// refresh to keep the cursor on a specific entry (e.g. one just created,
    /// renamed, or navigated away from) instead of resetting to the top.
    pub fn select_path(&mut self, path: &Path) {
        if let Some(idx) = self.entries.iter().position(|e| e.path == path) {
            self.selected = idx;
        }
    }

    /// Jumps directly to `path` (used by quick-jump/drive list and tab switching).
    /// If `path` isn't a directory (e.g. it no longer exists), falls back to its
    /// parent, and if even that is unavailable, to the process's current directory.
    pub fn set_dir(&mut self, path: PathBuf) {
        self.clear_selection();
        self.archive = path
            .ancestors()
            .find(|ancestor| archive::is_zip(ancestor) && ancestor.is_file())
            .map(Path::to_path_buf);
        if self.archive.is_some() || path.is_dir() {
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

/// A single-line editable text buffer used by every text-input popup (mkdir,
/// rename, create file, search). Tracks the cursor as a *character* index (not a
/// byte index) so editing behaves correctly with multi-byte UTF-8 text.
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

    /// Starts the prompt pre-filled with `text` and the cursor placed at the end
    /// (used by rename, so the caret starts after the existing file name).
    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            cursor: text.chars().count(),
            text,
        }
    }

    /// Inserts `ch` at the cursor and advances the cursor past it.
    /// Newlines are rejected since this is strictly a single-line field.
    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' || ch == '\r' {
            return;
        }
        // Rebuilding via chars() (rather than byte slicing) keeps this correct for
        // multi-byte UTF-8 characters at the cost of being O(n) per keystroke -
        // fine given these are short, human-typed strings.
        let before = self.text.chars().take(self.cursor).collect::<String>();
        let after = self.text.chars().skip(self.cursor).collect::<String>();
        self.text = format!("{before}{ch}{after}");
        self.cursor += 1;
    }

    /// Backspace: removes the character before the cursor, if any.
    pub fn delete_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let before = self
            .text
            .chars()
            .take(self.cursor.saturating_sub(1))
            .collect::<String>();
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
}

/// The UI state machine. Exactly one mode is active at a time, and `events.rs`
/// dispatches key presses differently depending on which variant `App::mode` is in
/// (see `events::handle_key`). Popups own their own transient state (e.g. the
/// `TextPrompt` for a rename) so it doesn't need to live permanently on `App`.
pub enum Mode {
    /// Default state: arrow keys move the cursor, function keys trigger actions.
    Normal,
    /// "Delete this?" yes/no popup.
    ConfirmDelete,
    Mkdir(TextPrompt),
    Rename(TextPrompt),
    CreateFile(TextPrompt),
    ArchivePassword {
        paths: Vec<std::path::PathBuf>,
        presets: Vec<String>,
        selected: usize,
    },
    EditArchivePassword {
        paths: Vec<std::path::PathBuf>,
        presets: Vec<String>,
        editing: Option<usize>,
        prompt: TextPrompt,
        paste_error: Option<String>,
    },
    ExtractPassword {
        prompt: TextPrompt,
        paste_error: Option<String>,
        open_entry: Option<(PathBuf, PathBuf)>,
    },
    ConfirmArchiveAdd(archive::AddPlan),
    AddArchivePassword {
        plan: archive::AddPlan,
        prompt: TextPrompt,
        paste_error: Option<String>,
    },
    /// Name/content search prompt; `kind` selects which `apply_search_filter` branch runs.
    Search {
        kind: SearchKind,
        prompt: TextPrompt,
    },
    /// A dismissible informational or error popup; any keypress closes it.
    Message(String),
    /// Drive/root picker; `usize` is the highlighted row.
    QuickJump(usize),
    Bookmarks {
        paths: Vec<PathBuf>,
        selected: usize,
        storage: PathBuf,
        error: Option<String>,
    },
    /// Right-click / Ctrl+M popup menu; `usize` is the highlighted row.
    ContextMenu(usize),
    /// Read-only text preview of a file (F3).
    Preview(std::path::PathBuf),
    /// "This would overwrite existing files, continue?" popup for a pending
    /// copy/move, holding the destination-colliding source paths.
    ConfirmOverwrite {
        op: TransferOp,
        paths: Vec<std::path::PathBuf>,
    },
    /// "New USB drive detected, switch right panel to it?" yes/no popup.
    ConfirmSwitchToUsb(std::path::PathBuf),
    /// Full keyboard shortcut reference (F1).
    Help,
}

/// Top-level application state: both panels, which one is focused, the current
/// popup/prompt (`mode`), tab bookmarks, and bookkeeping needed to interpret raw
/// input events (double-escape-to-quit timing, double-click timing, terminal size).
pub struct App {
    pub left: Panel,
    pub right: Panel,
    pub active: Side,
    pub mode: Mode,
    /// Filesystem roots (drive letters / mount points) shown by quick-jump (F9).
    pub roots: Vec<PathBuf>,
    pub should_quit: bool,
    /// Timestamp of the last unhandled Esc press, used to detect a double-Esc
    /// "really quit" gesture without needing a separate confirmation popup.
    pub last_escape: Option<std::time::Instant>,
    pub screen_width: u16,
    pub screen_height: u16,
    /// Side and timestamp of the last left-click, used to detect double-clicks.
    pub last_mouse_click: Option<(Side, std::time::Instant)>,
    /// Saved (left cwd, right cwd) pairs; each entry is one "tab".
    pub tabs: Vec<(PathBuf, PathBuf)>,
    pub tab_index: usize,
    pub locale: Locale,
    /// Roots seen as of the last `check_new_removable_drives` pass, used to tell
    /// a newly-connected drive apart from ones already present at startup.
    pub known_roots: HashSet<PathBuf>,
}

impl App {
    /// Builds the initial application state with both panels pointed at the given
    /// starting directories and immediately populated (unlike `Panel::new`, which
    /// leaves `entries` empty until explicitly refreshed).
    pub fn new(start_left: PathBuf, start_right: PathBuf) -> Self {
        let tabs = vec![(start_left.clone(), start_right.clone())];
        let mut left = Panel::new(start_left);
        left.refresh();
        let mut right = Panel::new(start_right);
        right.refresh();
        App {
            left,
            right,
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
            locale: Locale::Ukrainian,
            known_roots: fsops::list_roots().into_iter().collect(),
        }
    }

    /// The main draw/input loop, run once per process lifetime from `main()`.
    ///
    /// Each iteration: record the current terminal size (panels/mouse hit-testing
    /// need it), draw a frame, then wait up to 100ms for an input event. Rust/the
    /// terminal backend are fast enough that a 100ms poll timeout costs nothing
    /// noticeable while keeping CPU usage near zero when idle (as opposed to
    /// busy-polling with no wait).
    pub fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
        loop {
            // Re-assert raw mode every iteration: it's a cheap, idempotent no-op
            // when already enabled, but guards against external processes we
            // spawn (opening a script, ejecting a drive, ...) leaving our own
            // console back in "cooked" line-input mode, which would otherwise
            // make every Ctrl+<letter> shortcut silently stop working.
            crossterm::terminal::enable_raw_mode()?;
            // `Terminal::size()` returns a `Rect` whose `x`/`y` are the origin (always 0
            // for the whole-terminal case) - the actual dimensions are `width`/`height`.
            let size = terminal.size()?;
            self.screen_width = size.width;
            self.screen_height = size.height;
            self.check_new_removable_drives();
            terminal.draw(|f| ui::draw(f, self))?;

            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => {
                        // Windows/crossterm reports both press and release; only act on press
                        // (and repeat) to avoid double-handling every keystroke.
                        if key.kind == KeyEventKind::Release {
                            continue;
                        }
                        events::handle_key(self, key.code, key.modifiers);
                    }
                    Event::Mouse(mouse) => events::handle_mouse(self, mouse),
                    Event::FocusGained => {
                        // The terminal regained focus - the file system may have changed
                        // while we were unfocused, so refresh both panels defensively.
                        self.left.refresh();
                        self.right.refresh();
                    }
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }

            if self.should_quit {
                break;
            }
        }
        Ok(())
    }

    /// Detects removable drives that weren't present the last time this ran and
    /// prompts the user to switch the right panel to the new drive if exactly one
    /// is detected, or shows a message if multiple drives appear at once.
    /// Runs once per `run` loop iteration, so a newly plugged-in drive shows up within ~100ms.
    /// Never interrupts the user if a modal dialog is already active.
    fn check_new_removable_drives(&mut self) {
        let current: HashSet<PathBuf> = fsops::list_roots().into_iter().collect();
        let mut new_roots: Vec<PathBuf> = current.difference(&self.known_roots).cloned().collect();
        new_roots.sort();

        // Only process one new drive at a time, and only if we're in Normal mode
        // (to avoid interrupting an active prompt/confirmation).
        if new_roots.len() == 1 && matches!(self.mode, Mode::Normal) {
            let new_drive = new_roots[0].clone();
            self.mode = Mode::ConfirmSwitchToUsb(new_drive);
        } else if !new_roots.is_empty() && matches!(self.mode, Mode::Normal) {
            // Multiple drives detected at once - show a message instead to avoid modal fatigue
            let drives: Vec<String> = new_roots.iter().map(|p| p.display().to_string()).collect();
            self.set_message(format!("New drives detected: {}", drives.join(", ")));
        }

        self.known_roots = current;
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

    pub fn inactive_panel_mut(&mut self) -> &mut Panel {
        match self.active {
            Side::Left => &mut self.right,
            Side::Right => &mut self.left,
        }
    }

    pub fn swap_active(&mut self) {
        self.active = match self.active {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        };
    }

    /// Copy/move operations always target the *other* panel's current directory -
    /// this is the classic dual-panel file manager convention.
    pub fn dest_dir(&self) -> PathBuf {
        self.inactive_panel().cwd.clone()
    }

    pub fn refresh_both(&mut self) {
        self.left.refresh();
        self.right.refresh();
    }

    pub fn clear_all_selections(&mut self) {
        self.left.clear_selection();
        self.right.clear_selection();
    }

    /// Opens a dismissible popup showing `msg` (used for both errors and info).
    pub fn set_message(&mut self, msg: impl Into<String>) {
        self.mode = Mode::Message(msg.into());
    }

    pub fn cycle_locale(&mut self) {
        self.locale = self.locale.next();
    }

    pub fn toggle_hidden_files(&mut self) {
        self.left.toggle_hidden_files();
        self.right.toggle_hidden_files();
    }

    /// Moves any panel currently browsing the same drive as `target` to a safe
    /// fallback directory before ejecting it, so a completed eject doesn't leave
    /// a panel stuck showing a now-inaccessible location, and our own directory
    /// listing can't be a reason Windows fails to fully release the drive.
    #[cfg(target_os = "windows")]
    pub fn relocate_panels_off_drive(&mut self, target: &Path) {
        let Some(drive) = fsops::windows_drive_prefix(target) else {
            return;
        };
        let fallback = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if fsops::windows_drive_prefix(&self.left.cwd).as_deref() == Some(drive.as_str()) {
            self.left.set_dir(fallback.clone());
        }
        if fsops::windows_drive_prefix(&self.right.cwd).as_deref() == Some(drive.as_str()) {
            self.right.set_dir(fallback);
        }
    }

    #[cfg(not(target_os = "windows"))]
    pub fn relocate_panels_off_drive(&mut self, _target: &Path) {}

    /// Writes the current (left, right) directory pair back into the active tab
    /// slot so switching away and back restores where we were. Called after every
    /// normal-mode key press since any of them might change a panel's `cwd`.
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

    /// Restores both panels to the directory pair stored for tab `index`.
    pub fn apply_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let (left, right) = self.tabs[index].clone();
        self.left.set_dir(left);
        self.right.set_dir(right);
        self.tab_index = index;
    }

    /// Creates a new tab bookmarking the current (left, right) pair and switches
    /// to it (the panels themselves don't change since the new tab is a copy of
    /// wherever we already are - it just becomes an anchor point).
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

    /// Persists the current left/right directories to disk so the next launch can
    /// restore them (see `fsops::save_launch_paths` / `load_launch_paths`).
    pub fn save_state(&mut self) -> std::io::Result<()> {
        self.sync_tab_pair();
        fsops::save_launch_paths(&self.left.cwd, &self.right.cwd)
    }
}
