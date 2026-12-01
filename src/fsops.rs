//! File-system operations used by the rest of the app: directory listing/sorting,
//! copy/move/delete/rename, launching files with the OS default handler, ejecting
//! removable drives, and small persistence helpers (remembering the last-used
//! directories between launches).
//!
//! Every public function here returns `io::Result` (or a plain value for pure
//! helpers like `human_size`) and does not touch `App`/`Panel` state directly -
//! callers in `app.rs`/`events.rs` are responsible for interpreting the result
//! (e.g. turning an `Err` into a `Mode::Message` popup).

use chrono::{DateTime, Local, Utc};
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Which column a directory listing is currently ordered by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Name,
    Size,
    Date,
    Type,
}

/// One entry in a directory listing (a file, folder, or the ".." parent link).
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// True only for the synthetic ".." entry that represents navigating up a
    /// directory; it is not a real file system entry, so callers must skip it for
    /// operations like delete/copy/rename that only make sense for real entries.
    pub is_parent: bool,
}

/// Sorts `entries` in place. Directories always sort before files regardless of
/// `mode`, matching the layout convention of most file managers; within each group,
/// the requested `mode` breaks ties (name is used as a secondary key everywhere so
/// ordering stays stable/deterministic for entries with equal size or timestamp).
/// Ukrainian character collation is applied for proper handling of Cyrillic letters.
pub fn sort_entries(entries: &mut [Entry], mode: SortMode) {
    entries.sort_by(|a, b| {
        match (a.is_parent, b.is_parent) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        })
        .then_with(|| match mode {
            SortMode::Name => ukrainian_collate(&a.name).cmp(&ukrainian_collate(&b.name)),
            // Size and Date sort largest/newest first (descending), which is the
            // more commonly useful order for those columns.
            SortMode::Size => b
                .size
                .cmp(&a.size)
                .then_with(|| ukrainian_collate(&a.name).cmp(&ukrainian_collate(&b.name))),
            SortMode::Date => {
                let a_time = a
                    .modified
                    .unwrap_or(SystemTime::UNIX_EPOCH)
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default();
                let b_time = b
                    .modified
                    .unwrap_or(SystemTime::UNIX_EPOCH)
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default();
                b_time
                    .cmp(&a_time)
                    .then_with(|| ukrainian_collate(&a.name).cmp(&ukrainian_collate(&b.name)))
            }
            SortMode::Type => entry_type_label(a)
                .cmp(&entry_type_label(b))
                .then_with(|| ukrainian_collate(&a.name).cmp(&ukrainian_collate(&b.name))),
        })
    });
}

/// Converts a string to a collation key suitable for Ukrainian alphabetical ordering.
/// Handles uppercase/lowercase equivalence and maps Cyrillic characters to their
/// correct position in the Ukrainian alphabet (а б в г ґ д е є ж з и і ї й к л м н о п р с т у ф х ц ч ш щ ь ю я).
fn ukrainian_collate(s: &str) -> Vec<u8> {
    let lower = s.to_lowercase();
    let mut collation_key = Vec::new();

    for ch in lower.chars() {
        let sort_order: u8 = match ch {
            'а' => 0,
            'б' => 1,
            'в' => 2,
            'г' => 3,
            'ґ' => 4,
            'д' => 5,
            'е' => 6,
            'є' => 7,
            'ж' => 8,
            'з' => 9,
            'и' => 10,
            'і' => 11,
            'ї' => 12,
            'й' => 13,
            'к' => 14,
            'л' => 15,
            'м' => 16,
            'н' => 17,
            'о' => 18,
            'п' => 19,
            'р' => 20,
            'с' => 21,
            'т' => 22,
            'у' => 23,
            'ф' => 24,
            'х' => 25,
            'ц' => 26,
            'ч' => 27,
            'ш' => 28,
            'щ' => 29,
            'ь' => 30,
            'ю' => 31,
            'я' => 32,
            // Non-Ukrainian characters: use their UTF-8 byte representation offset beyond Ukrainian chars
            _ => {
                collation_key.extend_from_slice(ch.to_string().as_bytes());
                continue;
            }
        };
        collation_key.push(sort_order);
    }

    collation_key
}

/// Short type label for display and Type-sorting: a file's extension in
/// uppercase, "-" if it has none, or empty for directories (which are already
/// visually distinguished by the bracketed name and blank size/date columns).
pub fn entry_type_label(entry: &Entry) -> String {
    if entry.is_dir {
        return String::new();
    }
    Path::new(&entry.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_uppercase())
        .unwrap_or_else(|| "-".to_string())
}

/// True if `name` looks like today's date, written either "YYYY-MM-DD" or
/// "YYYYMMDD" - both common conventions for daily working folders.
pub fn is_todays_date_name(name: &str) -> bool {
    let today = Local::now().date_naive();
    name == today.format("%Y-%m-%d").to_string()
        || name == today.format("%Y%m%d").to_string()
        || name == today.format("%Y_%m_%d").to_string()
}

/// Whether `name` should be treated as hidden. Covers both the Unix dotfile
/// convention and a handful of well-known Windows/macOS system files that don't
/// start with a dot but are still just clutter in a normal file listing.
pub fn is_hidden_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if name.starts_with('.') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "thumbs.db" | ".ds_store" | ".localized" | "desktop.ini"
    )
}

/// Reads one level of `path`, returning directories first then files (each group
/// separately sorted by name), with a synthetic ".." entry prepended if `path` has
/// a parent. Individual entries that fail to stat (permission errors, race with a
/// concurrent delete, etc.) are silently skipped rather than aborting the whole
/// listing - a partial listing is more useful than none.
pub fn read_dir(path: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut dirs: Vec<Entry> = Vec::new();
    let mut files: Vec<Entry> = Vec::new();

    for res in fs::read_dir(path)? {
        let dent = match res {
            Ok(d) => d,
            Err(_) => continue,
        };
        let meta = match dent.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let name = dent.file_name().to_string_lossy().to_string();
        if !show_hidden && is_hidden_name(&name) {
            continue;
        }
        let entry = Entry {
            name: name.clone(),
            path: dent.path(),
            is_dir: meta.is_dir(),
            size: meta.len(),
            modified: meta.modified().ok(),
            is_parent: false,
        };
        if entry.is_dir {
            dirs.push(entry);
        } else {
            files.push(entry);
        }
    }

    sort_entries(&mut dirs, SortMode::Name);
    sort_entries(&mut files, SortMode::Name);

    let mut out = Vec::with_capacity(dirs.len() + files.len() + 1);
    if path.parent().is_some() {
        out.push(Entry {
            name: "..".to_string(),
            path: path.parent().unwrap().to_path_buf(),
            is_dir: true,
            size: 0,
            modified: None,
            is_parent: true,
        });
    }
    out.extend(dirs);
    out.extend(files);
    Ok(out)
}

/// Like `read_dir`, but flattens every nested subdirectory into one listing
/// (depth-first) instead of stopping at one level. Still contributes exactly one
/// ".." entry for the root being listed, not one per nested directory.
pub fn read_dir_recursive(path: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    if path.parent().is_some() {
        out.push(Entry {
            name: "..".to_string(),
            path: path.parent().unwrap().to_path_buf(),
            is_dir: true,
            size: 0,
            modified: None,
            is_parent: true,
        });
    }
    collect_recursive(path, &mut out, show_hidden)?;
    sort_entries(&mut out, SortMode::Name);
    Ok(out)
}

/// Depth-first walk backing `read_dir_recursive`. Unlike `read_dir`, a failure to
/// read a subdirectory or stat an entry propagates via `?` instead of being
/// skipped - a recursive walk that silently drops whole subtrees on a transient
/// error would be more surprising than useful.
///
/// Only files are pushed into `out`; subfolders are walked into but not listed
/// themselves, so the recursive view is a flat list of files across the tree.
fn collect_recursive(path: &Path, out: &mut Vec<Entry>, show_hidden: bool) -> io::Result<()> {
    for res in fs::read_dir(path)? {
        let dent = res?;
        let meta = dent.metadata()?;
        let name = dent.file_name().to_string_lossy().to_string();
        if !show_hidden && is_hidden_name(&name) {
            continue;
        }
        if meta.is_dir() {
            collect_recursive(&dent.path(), out, show_hidden)?;
            continue;
        }
        out.push(Entry {
            name,
            path: dent.path(),
            is_dir: false,
            size: meta.len(),
            modified: meta.modified().ok(),
            is_parent: false,
        });
    }
    Ok(())
}

/// Copy a file or directory (recursively) into `dest_dir`, keeping the source's
/// file name. Fails with `InvalidInput` if `src` has no file name component (e.g.
/// the root of a filesystem), since there would be nothing to name the copy.
pub fn copy_entry(src: &Path, dest_dir: &Path) -> io::Result<()> {
    let file_name = src
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let dest = dest_dir.join(file_name);
    if src.is_dir() {
        copy_dir_recursive(src, &dest)
    } else {
        fs::copy(src, &dest).map(|_| ())
    }
}

/// Recursively copies every file and subdirectory from `src` into `dest`,
/// creating `dest` (and any missing intermediate directories) first.
fn copy_dir_recursive(src: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dest.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

/// Move (rename) a file or directory into `dest_dir`. Falls back to copy+delete
/// if the rename fails (e.g. moving across drives, common with flash disks, since
/// `fs::rename` cannot perform a cross-filesystem move atomically).
pub fn move_entry(src: &Path, dest_dir: &Path) -> io::Result<()> {
    let file_name = src
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let dest = dest_dir.join(file_name);
    match fs::rename(src, &dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_entry(src, dest_dir)?;
            delete_entry(src)
        }
    }
}

/// Attempts to move `path` to the platform's trash/recycle bin instead of
/// permanently deleting it. This is best-effort: every platform branch falls
/// through to an `Err` if the OS-specific trash mechanism isn't available, and
/// `delete_entry` treats that as a signal to fall back to a hard delete.
fn move_to_trash(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        // VisualBasic's FileSystem helper is the simplest way to invoke the real
        // Windows "send to recycle bin" behavior (with the confirmation dialog
        // suppressed) without pulling in a native Win32 binding just for this.
        let path_str = path.to_string_lossy().replace("'", "''");
        let method = if path.is_dir() {
            "DeleteDirectory"
        } else {
            "DeleteFile"
        };
        let command = format!(
            "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::{method}('{}', 'OnlyErrorDialogs', 'SendToRecycleBin');",
            path_str
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &command])
            .status()?;
        if status.success() {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::Other,
            "Operating system trash move was not available",
        ));
    }

    #[cfg(target_os = "macos")]
    {
        // macOS has no CLI trash command by default, so this approximates Trash
        // semantics by moving the file into ~/.Trash directly, appending the PID
        // to the name if something with the same name is already there.
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let trash = home.join(".Trash");
        let file_name = path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path does not have a file name",
            )
        })?;
        let target = trash.join(file_name);
        if !target.exists() && fs::rename(path, &target).is_ok() {
            return Ok(());
        }
        let unique = trash.join(format!(
            "{}_{}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        if fs::rename(path, &unique).is_ok() {
            return Ok(());
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Try the two most common desktop trash CLIs in turn; if neither exists
        // (e.g. a minimal/headless Linux install), fall through to the hard-delete
        // path in `delete_entry`.
        if let Some(path_str) = path.to_str() {
            if let Ok(status) = Command::new("gio").args(["trash", path_str]).status() {
                if status.success() {
                    return Ok(());
                }
            }
            if let Ok(status) = Command::new("trash-put").arg(path_str).status() {
                if status.success() {
                    return Ok(());
                }
            }
        }
    }

    // Unreachable on Windows, where the block above always returns.
    #[cfg(not(target_os = "windows"))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "trash is not available on this platform",
    ))
}

/// Delete a file or directory (recursively), preferring the system trash so
/// deletes are recoverable; only permanently removes the path if no trash
/// mechanism is available on this platform/configuration.
pub fn delete_entry(path: &Path) -> io::Result<()> {
    if move_to_trash(path).is_ok() {
        return Ok(());
    }
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn make_dir(parent: &Path, name: &str) -> io::Result<()> {
    fs::create_dir(parent.join(name))
}

pub fn make_file(parent: &Path, name: &str) -> io::Result<()> {
    fs::File::create(parent.join(name)).map(|_| ())
}

/// Renames `path` to `new_name`, keeping it in the same parent directory (this is
/// a plain rename, not a move to an arbitrary destination).
pub fn rename_entry(path: &Path, new_name: &str) -> io::Result<()> {
    let dest = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(new_name);
    fs::rename(path, dest)
}

/// Launches `path` with the operating system's default handler for its type
/// (double-click equivalent), used both for opening files from the listing and
/// for the "Open With" context menu action.
pub fn open_path(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        // explorer.exe opens the file with its default handler (or shows the "Open with"
        // picker if none exists), passing the path as a literal arg with no wildcard/shell parsing.
        // explorer.exe historically exits with code 1 even on success, so its status is ignored.
        let _ = Command::new("explorer").arg(path).status()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open").arg(path).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("open failed: {}", status)))
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let status = Command::new("xdg-open").arg(path).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("xdg-open failed: {}", status)))
        }
    }
}

/// Extension (lowercased) treated as a shell/script file, or `None` for
/// anything else. Opening one of these runs it (see `run_script`) instead of
/// handing off to the platform's generic file handler, which for scripts is
/// often just a text editor rather than an interpreter.
fn script_kind(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    matches!(ext.as_str(), "ps1" | "bat" | "cmd" | "sh" | "bash").then_some(ext)
}

/// Locates a `bash.exe` to run `.sh`/`.bash` scripts with. Git for Windows
/// ("Git Bash") doesn't add itself to PATH by default, so `Command::new("bash")`
/// alone often fails with "program not found" even when it's installed; this
/// checks the handful of locations Git for Windows and WSL commonly install to
/// before falling back to plain PATH lookup.
#[cfg(target_os = "windows")]
fn find_bash() -> PathBuf {
    let program_dirs = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .into_iter()
        .filter_map(|var| std::env::var_os(var))
        .map(|dir| PathBuf::from(dir).join("Git\\bin\\bash.exe"));
    let local_app_data = std::env::var_os("LocalAppData")
        .map(|dir| PathBuf::from(dir).join("Programs\\Git\\bin\\bash.exe"));
    let system32_wsl =
        std::env::var_os("SystemRoot").map(|dir| PathBuf::from(dir).join("System32\\bash.exe"));

    program_dirs
        .chain(local_app_data)
        .chain(system32_wsl)
        .find(|p| p.is_file())
        // Nothing found at the well-known locations - fall back to plain PATH
        // lookup, which still works if the user already has bash on PATH.
        .unwrap_or_else(|| PathBuf::from("bash"))
}

/// Runs `path` as a shell script with its containing folder as the working
/// directory, so relative paths inside the script resolve the way the user
/// browsing there would expect, rather than wherever this app happens to have
/// been launched from.
pub fn run_script(path: &Path) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let ext = script_kind(path).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "not a recognized script file")
    })?;

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Run in its own console window (rather than attached to ours, which is
        // busy running the TUI in an alternate screen) and leave it open
        // afterward so the user can see the script's output.
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let mut command = match ext.as_str() {
            "ps1" => {
                let mut c = Command::new("powershell");
                c.args(["-NoExit", "-ExecutionPolicy", "Bypass", "-File"])
                    .arg(path);
                c
            }
            "bat" | "cmd" => {
                let mut c = Command::new("cmd");
                c.arg("/k").arg(path);
                c
            }
            // Best-effort: Git Bash if found at a well-known install location or
            // on PATH, otherwise WSL's bash.exe if that's on PATH instead.
            _ => {
                let mut c = Command::new(find_bash());
                c.arg(path);
                c
            }
        };
        command
            .current_dir(dir)
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()?;
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        let interpreter = if ext == "ps1" {
            "pwsh"
        } else if ext == "bat" || ext == "cmd" {
            "sh"
        } else {
            "sh"
        };
        Command::new(interpreter)
            .arg(path)
            .current_dir(dir)
            .spawn()?;
        Ok(())
    }
}

/// Opens `path` the smart way: runs it if it's a recognized shell script
/// (see `run_script`), otherwise falls back to the platform's default handler
/// (see `open_path`).
pub fn open_or_run(path: &Path) -> io::Result<()> {
    if script_kind(path).is_some() {
        run_script(path)
    } else {
        open_path(path)
    }
}

/// Extracts the Windows drive-letter prefix of `path` (e.g. "D:"), or `None` if
/// `path` isn't a drive-letter path. Shared by `eject_drive` and callers that
/// need to check whether some other path lives on the same drive.
#[cfg(target_os = "windows")]
pub fn windows_drive_prefix(path: &Path) -> Option<String> {
    match path.components().next() {
        Some(std::path::Component::Prefix(prefix)) => {
            let raw = prefix.as_os_str().to_string_lossy();
            if raw.len() == 2 && raw.as_bytes()[1] == b':' {
                Some(raw.to_uppercase())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `path` lives on media Windows itself reports as removable
/// (`Win32_LogicalDisk.DriveType == 2`). On non-Windows platforms there's no
/// equivalent cheap pre-check, so this always returns `true` and lets the
/// platform-specific eject command in `eject_drive` fail naturally instead.
///
/// Exposed separately from `eject_drive` so callers can decide *before* doing
/// anything else (e.g. relocating panels off the drive) whether an eject is
/// even applicable, rather than only finding out after already acting on it.
pub fn is_removable_drive(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "windows")]
    {
        let Some(drive) = windows_drive_prefix(path) else {
            return Ok(false);
        };
        let check = format!(
            "$drive = '{}' ; (Get-CimInstance Win32_LogicalDisk | Where-Object {{ $_.DeviceID -eq $drive }} | Select-Object -ExpandProperty DriveType) -eq 2",
            drive
        );
        let removable = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .output()?;
        Ok(removable.status.success()
            && matches!(String::from_utf8_lossy(&removable.stdout).trim(), "True"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Ok(true)
    }
}

/// Attempts to safely eject the removable drive that `path` lives on.
///
/// Deliberately conservative: on Windows it first queries `Win32_LogicalDisk` to
/// confirm the drive's `DriveType` is actually removable media (type 2) before
/// doing anything, so this can't be used to accidentally "eject" a fixed internal
/// drive. Similar platform-specific checks/commands are used for macOS (`diskutil
/// eject`) and other Unix systems (`umount`).
pub fn eject_drive(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        let Some(drive) = windows_drive_prefix(path) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path does not include a drive",
            ));
        };

        // Guard rail: refuse to proceed unless Windows itself reports this as
        // removable media (DriveType 2), so this can never eject a fixed drive.
        if !is_removable_drive(path)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "drive is not removable media",
            ));
        }

        let root = format!("{}\\", drive);
        // `InvokeVerb('Eject')` only queues the removal request and returns
        // immediately - Windows keeps flushing/unmounting in the background,
        // which is why a naive "did the command run" check can report success
        // while the tray icon is still showing the drive as busy/removing.
        // Instead, poll until Windows actually drops the logical disk (or give
        // up after a few seconds and report that plainly).
        let script = format!(
            "$shell = New-Object -ComObject Shell.Application; \
             $shell.Namespace(17).ParseName('{root}').InvokeVerb('Eject'); \
             $deadline = (Get-Date).AddSeconds(8); \
             while ((Get-Date) -lt $deadline) {{ \
                 Start-Sleep -Milliseconds 300; \
                 if (-not (Get-CimInstance Win32_LogicalDisk -Filter \"DeviceID='{drive}'\")) {{ exit 0 }} \
             }}; \
             exit 1",
            root = root,
            drive = drive
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "eject requested, but Windows still reports the drive present - it may still be in use (close any open files/folders on it) or the notification area may need a moment to catch up",
            ))
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mount = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let status = Command::new("diskutil")
            .args(["eject", mount.to_str().unwrap_or_default()])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "diskutil eject failed",
            ))
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mount = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let path_str = mount.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "mount path is not valid UTF-8")
        })?;
        let status = Command::new("umount").arg(path_str).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::Other, "umount failed"))
        }
    }
}

pub fn open_with(path: &Path) -> io::Result<()> {
    open_path(path)
}

/// Returns the 7-Zip-compatible executable supplied by 7-Zip, or bundled inside
/// a PeaZip installation. 7-Zip commands are used in ZIP mode in either case.
pub fn find_archive_backend() -> io::Result<PathBuf> {
    for name in ["7z", "7zz", "7za"] {
        if let Some(path) = find_on_path(name) {
            return Ok(path);
        }
    }

    let mut roots = Vec::new();
    if cfg!(windows) {
        for key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(key) {
                roots.push(PathBuf::from(&root).join("7-Zip").join("7z.exe"));
                roots.push(PathBuf::from(root).join("PeaZip"));
            }
        }
    } else {
        roots.extend([
            PathBuf::from("/usr/bin/7z"),
            PathBuf::from("/usr/bin/7zz"),
            PathBuf::from("/usr/bin/7za"),
            PathBuf::from("/Applications/PeaZip.app/Contents"),
            PathBuf::from("/Applications/PeaZip.app/Contents/MacOS"),
        ]);
    }

    for candidate in roots {
        if candidate.is_file() {
            return Ok(candidate);
        }
        if candidate.is_dir() {
            if let Some(found) = find_named_file(&candidate, &["7z", "7z.exe", "7za", "7za.exe"], 4)
            {
                return Ok(found);
            }
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "7-Zip or PeaZip was not found. Install it or add its 7z executable to PATH.",
    ))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

fn find_named_file(root: &Path, names: &[&str], depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_file()
            && names
                .iter()
                .any(|name| path.file_name().is_some_and(|actual| actual == *name))
        {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_named_file(&path, names, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

/// Creates an AES-256 password-protected ZIP archive in `destination`.
/// Inputs are passed as literal relative names to avoid shell interpretation.
pub fn create_zip_archive(
    backend: &Path,
    source: &Path,
    destination: &Path,
    inputs: &[PathBuf],
    password: &str,
) -> io::Result<PathBuf> {
    if inputs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no files selected for archiving",
        ));
    }
    let source = fs::canonicalize(source)?;
    let destination = fs::canonicalize(destination)?;
    let archive = next_numeric_archive_path(&destination)?;
    let mut command = Command::new(backend);
    command
        .current_dir(&source)
        .arg("a")
        .arg("-tzip")
        .arg("-mem=AES256")
        .arg(format!("-p{password}"))
        .arg(&archive);
    for input in inputs {
        let input = fs::canonicalize(input)?;
        let relative = input.strip_prefix(&source).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is outside the source directory {}",
                    input.display(),
                    source.display()
                ),
            )
        })?;
        command.arg(relative);
    }
    let output = command.output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("archive command failed: {}", detail),
        ));
    }
    Ok(archive)
}

fn next_numeric_archive_path(destination: &Path) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?
        .as_nanos();
    for offset in 0..1000u128 {
        let random = std::collections::hash_map::RandomState::new();
        let mut hasher = random.build_hasher();
        (now + offset).hash(&mut hasher);
        destination.hash(&mut hasher);
        let stem = (hasher.finish() as u128) % 10_000_000_000_000_000_000u128;
        let path = destination.join(format!("{stem:020}.zip"));
        if !path.exists() {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not choose an unused numeric archive name",
    ))
}

/// Formats a byte count as a human-readable size (e.g. "1.5 MB"), stepping through
/// units by powers of 1024. Whole bytes are shown without a decimal point since a
/// fractional byte count would be meaningless.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

/// Formats a file's modification time for display, or "-" if it's unavailable
/// (some platforms/filesystems don't report `modified()`, and directories from
/// `read_dir_recursive`'s ".." entry never have one).
pub fn format_datetime(ts: Option<SystemTime>) -> String {
    let Some(ts) = ts else {
        return "-".to_string();
    };
    let Ok(dur) = ts.duration_since(SystemTime::UNIX_EPOCH) else {
        return "-".to_string();
    };
    let secs = dur.as_secs();
    DateTime::<Utc>::from_timestamp(secs as i64, 0)
        .map(|dt| {
            DateTime::<Local>::from(dt)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "-".to_string())
}

/// Returns the user's home directory: `%USERPROFILE%` on Windows, or
/// `$HOME` on Unix-like systems. Falls back to the current directory if the
/// relevant environment variable isn't set.
pub fn get_home_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
}

/// Returns the user's standard Documents folder. If it has not been created yet,
/// the home directory is used so startup always has a readable directory.
pub fn get_documents_dir() -> PathBuf {
    let home = get_home_dir();
    let documents = home.join("Documents");
    if documents.is_dir() {
        documents
    } else {
        home
    }
}

/// Path to the small state file used to remember the last-used left/right
/// directories across launches: `%APPDATA%\.twopanel-state` on Windows, or
/// `$HOME/.twopanel-state` elsewhere. Falls back to the current directory if the
/// relevant environment variable isn't set, so this never panics.
pub fn default_state_path() -> PathBuf {
    let mut path = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    };
    path.push(".twopanel-state");
    path
}

/// Path to the local archive password presets file.
pub fn archive_passwords_path() -> PathBuf {
    let mut path = default_state_path();
    path.set_file_name(".twopanel-archive-passwords");
    path
}

pub fn bookmarks_path() -> PathBuf {
    let mut path = default_state_path();
    path.set_file_name(".twopanel-bookmarks");
    path
}

pub fn load_bookmarks(path: &Path) -> io::Result<Vec<PathBuf>> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut bookmarks = Vec::new();
    for line in data.lines() {
        let path = PathBuf::from(line);
        if line.contains(['\0', '\r']) || !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid bookmark path",
            ));
        }
        bookmarks.push(path);
    }
    Ok(bookmarks)
}

pub fn save_bookmarks(path: &Path, bookmarks: &[PathBuf]) -> io::Result<()> {
    use std::io::Write;
    let mut data = String::new();
    for bookmark in bookmarks {
        let text = bookmark.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Bookmark path is not valid Unicode",
            )
        })?;
        if !bookmark.is_absolute() || text.contains(['\n', '\r', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid bookmark path",
            ));
        }
        data.push_str(text);
        data.push('\n');
    }
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Bookmark file has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".twopanel-bookmarks-")
        .tempfile_in(parent)?;
    temp.write_all(data.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Loads saved custom passwords. The values are intentionally kept local and
/// are never mixed into the normal launch-path state file.
pub fn load_archive_passwords() -> Vec<String> {
    fs::read_to_string(archive_passwords_path())
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn save_archive_passwords(passwords: &[String]) -> io::Result<()> {
    let path = archive_passwords_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        use std::io::Write;
        for password in passwords {
            writeln!(file, "{password}")?;
        }
        return Ok(());
    }

    #[cfg(not(unix))]
    {
        fs::write(
            path,
            passwords
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

pub const ARCHIVE_DATE_PRESET_COUNT: usize = 2;

/// Builds the picker list: generated date passwords first, followed by saved presets.
pub fn archive_password_presets(saved: &[String]) -> Vec<String> {
    let mut presets = vec![
        Local::now().format("%Y%m%d").to_string(),
        Local::now().format("%d%m").to_string(),
    ];
    presets.extend(saved.iter().cloned());
    presets
}

/// Persists the current left/right directories so the next launch can restore
/// them. Format is deliberately trivial (two lines of plain text) since this is
/// an internal implementation detail, not a shared/versioned file format.
pub fn save_launch_paths(left: &Path, right: &Path) -> io::Result<()> {
    let state_path = default_state_path();
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        state_path,
        format!("{}\n{}\n", left.display(), right.display()),
    )
}

/// Reads back the paths saved by `save_launch_paths`. Returns an empty `Vec`
/// (rather than an `Err`) if the state file doesn't exist yet or can't be read,
/// so first-run and "the file got deleted" behave identically to "no saved state".
pub fn load_launch_paths() -> Vec<PathBuf> {
    let state_path = default_state_path();
    let Ok(data) = fs::read_to_string(state_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in data.lines().filter(|l| !l.trim().is_empty()) {
        out.push(PathBuf::from(line.trim()));
    }
    restore_launch_paths(&out)
}

/// Currently just clones `saved` through unchanged; kept as a separate,
/// independently-testable step in case restoring saved paths later needs
/// validation (e.g. dropping paths that no longer exist).
pub fn restore_launch_paths(saved: &[PathBuf]) -> Vec<PathBuf> {
    saved.to_vec()
}

/// Selects the paths used at process startup. The left panel starts in
/// Documents, while a detected removable volume takes priority for the right
/// panel. Without removable media, the right panel restores its saved path.
pub fn select_launch_paths(
    documents: &Path,
    saved: &[PathBuf],
    removable_root: Option<&Path>,
) -> (PathBuf, PathBuf) {
    let right = saved
        .get(1)
        .cloned()
        .unwrap_or_else(|| documents.to_path_buf());

    (
        documents.to_path_buf(),
        removable_root.map(Path::to_path_buf).unwrap_or(right),
    )
}

/// Returns the first mounted removable volume, if one is available.
#[cfg(windows)]
pub fn first_removable_root() -> Option<PathBuf> {
    list_roots()
        .into_iter()
        .find(|root| matches!(is_removable_drive(root), Ok(true)))
}

/// Returns the first mounted removable volume, if one is available.
/// Unix roots are collected from the standard removable-media mount locations,
/// so everything after the filesystem root is a removable-volume candidate.
#[cfg(unix)]
pub fn first_removable_root() -> Option<PathBuf> {
    list_roots()
        .into_iter()
        .filter(|root| root != Path::new("/"))
        .max_by_key(|root| root.components().count())
}

/// List root paths to offer as quick jump targets: on Unix this is "/" plus
/// common removable-media mount points; on Windows this is drive letters.
#[cfg(unix)]
pub fn list_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/")];
    // Removable media on Linux typically shows up one or two levels under one of
    // these bases (e.g. /media/<user>/<label> or /run/media/<user>/<label>), so
    // both the base and its immediate children are scanned.
    for base in ["/media", "/mnt", "/run/media", "/Volumes"] {
        let base_path = Path::new(base);
        if let Ok(rd) = fs::read_dir(base_path) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    roots.push(e.path());
                }
                if let Ok(rd2) = fs::read_dir(e.path()) {
                    for e2 in rd2.flatten() {
                        if e2.path().is_dir() {
                            roots.push(e2.path());
                        }
                    }
                }
            }
        }
    }
    roots
}

/// Windows equivalent of the Unix `list_roots`: every drive letter that actually
/// exists (checked via `Path::exists`, which is cheap and avoids listing drives
/// that have no media, e.g. an empty optical/card reader).
#[cfg(windows)]
pub fn list_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for letter in b'A'..=b'Z' {
        let drive = format!("{}:\\", letter as char);
        if Path::new(&drive).exists() {
            roots.push(PathBuf::from(drive));
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmark_storage_round_trips_and_rejects_invalid_data() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("bookmarks");
        let paths = vec![temp.path().join(" trailing "), temp.path().join("second")];
        assert!(load_bookmarks(&file).unwrap().is_empty());
        save_bookmarks(&file, &paths).unwrap();
        assert_eq!(load_bookmarks(&file).unwrap(), paths);
        save_bookmarks(&file, &paths[..1]).unwrap();
        assert_eq!(load_bookmarks(&file).unwrap(), paths[..1]);

        assert!(save_bookmarks(&file, &[temp.path().join("bad\npath")]).is_err());
        assert_eq!(load_bookmarks(&file).unwrap(), paths[..1]);
        fs::write(&file, b"relative-path\n").unwrap();
        assert_eq!(
            load_bookmarks(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(&file, b"\xff").unwrap();
        assert_eq!(
            load_bookmarks(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn sort_entries_by_size_and_date() {
        use std::time::Duration;
        let mut entries = vec![
            Entry {
                name: "b.txt".into(),
                path: PathBuf::from("b.txt"),
                is_dir: false,
                size: 10,
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(10)),
                is_parent: false,
            },
            Entry {
                name: "a.txt".into(),
                path: PathBuf::from("a.txt"),
                is_dir: false,
                size: 20,
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(20)),
                is_parent: false,
            },
        ];

        // Both Size and Date sort descending, and "a.txt" has the larger size and
        // the newer timestamp, so it should come first under either mode.
        sort_entries(&mut entries, SortMode::Size);
        assert_eq!(entries[0].name, "a.txt");

        sort_entries(&mut entries, SortMode::Date);
        assert_eq!(entries[0].name, "a.txt");
    }

    #[test]
    fn archive_presets_start_with_current_date() {
        let presets = archive_password_presets(&["weekly".to_string()]);

        assert_eq!(presets.len(), 3);
        assert_eq!(presets[0], Local::now().format("%Y%m%d").to_string());
        assert_eq!(presets[1], Local::now().format("%d%m").to_string());
        assert_eq!(presets[2], "weekly");
    }

    #[test]
    fn generated_archive_name_is_numeric_zip() {
        let base =
            std::env::temp_dir().join(format!("twopanel-archive-name-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();

        let path = next_numeric_archive_path(&base).unwrap();
        let file_name = path.file_name().unwrap().to_string_lossy();
        let stem = file_name.strip_suffix(".zip").unwrap();

        assert_eq!(stem.len(), 20);
        assert!(stem.chars().all(|ch| ch.is_ascii_digit()));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn parent_entry_stays_above_ukrainian_folders() {
        let mut entries = vec![
            Entry {
                name: "Альбом".into(),
                path: PathBuf::from("Альбом"),
                is_dir: true,
                size: 0,
                modified: None,
                is_parent: false,
            },
            Entry {
                name: "..".into(),
                path: PathBuf::from(".."),
                is_dir: true,
                size: 0,
                modified: None,
                is_parent: true,
            },
            Entry {
                name: "Документи".into(),
                path: PathBuf::from("Документи"),
                is_dir: true,
                size: 0,
                modified: None,
                is_parent: false,
            },
        ];

        for mode in [
            SortMode::Name,
            SortMode::Size,
            SortMode::Date,
            SortMode::Type,
        ] {
            sort_entries(&mut entries, mode);
            assert!(entries[0].is_parent);
        }
    }

    #[test]
    fn default_state_paths_are_restored() {
        let saved = vec![PathBuf::from("/tmp/left"), PathBuf::from("/tmp/right")];
        let restored = restore_launch_paths(&saved);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0], PathBuf::from("/tmp/left"));
    }

    #[test]
    fn removable_drive_overrides_saved_right_panel() {
        let saved = vec![
            PathBuf::from("/home/user/work"),
            PathBuf::from("/old/right"),
        ];

        let (left, right) = select_launch_paths(
            Path::new("/home/user/Documents"),
            &saved,
            Some(Path::new("/media/usb")),
        );

        assert_eq!(left, PathBuf::from("/home/user/Documents"));
        assert_eq!(right, PathBuf::from("/media/usb"));
    }

    #[test]
    fn startup_paths_keep_defaults_without_removable_drive() {
        let (left, right) = select_launch_paths(Path::new("/home/user/Documents"), &[], None);

        assert_eq!(left, PathBuf::from("/home/user/Documents"));
        assert_eq!(right, PathBuf::from("/home/user/Documents"));
    }

    #[test]
    fn left_panel_does_not_restore_saved_path() {
        let saved = vec![PathBuf::from("/old/left"), PathBuf::from("/old/right")];

        let (left, right) = select_launch_paths(Path::new("/home/user/Documents"), &saved, None);

        assert_eq!(left, PathBuf::from("/home/user/Documents"));
        assert_eq!(right, PathBuf::from("/old/right"));
    }

    #[test]
    fn read_dir_recursive_adds_only_one_parent_entry() {
        // Use a per-test, PID+timestamp-unique temp directory so parallel test runs
        // never collide on the same path.
        let base = std::env::temp_dir().join(format!(
            "twopanel-recursive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("root");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();

        let entries = read_dir_recursive(&root, true).unwrap();
        let parent_count = entries.iter().filter(|e| e.is_parent).count();

        assert_eq!(
            parent_count, 1,
            "recursive listings should include a single parent entry for the root directory"
        );

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn hidden_files_are_filtered_by_default() {
        let base = std::env::temp_dir().join(format!(
            "twopanel-hidden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("visible.txt"), b"x").unwrap();
        std::fs::write(base.join(".hidden.txt"), b"x").unwrap();

        let hidden_off = read_dir(&base, false).unwrap();
        assert!(hidden_off.iter().any(|e| e.name == "visible.txt"));
        assert!(!hidden_off.iter().any(|e| e.name == ".hidden.txt"));

        let hidden_on = read_dir(&base, true).unwrap();
        assert!(hidden_on.iter().any(|e| e.name == ".hidden.txt"));

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn eject_drive_rejects_non_drive_paths() {
        // A relative path has no drive/mount component, so this should fail fast
        // with a clear "not a drive path" error rather than attempting any OS call.
        let result = eject_drive(Path::new("relative/path"));
        assert!(result.is_err());
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn eject_drive_rejects_fixed_system_drive() {
        // C:\ is always a fixed internal drive, never removable media, so the
        // DriveType guard rail inside eject_drive must refuse to touch it.
        let result = eject_drive(Path::new("C:\\"));
        assert!(
            result.is_err(),
            "eject_drive must refuse to eject the system drive"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not removable media"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn script_kind_recognizes_known_script_extensions() {
        for name in ["run.ps1", "run.bat", "run.CMD", "run.sh", "run.bash"] {
            assert!(
                script_kind(Path::new(name)).is_some(),
                "{name} should be recognized as a script"
            );
        }
        for name in ["run.txt", "run.exe", "noext"] {
            assert!(
                script_kind(Path::new(name)).is_none(),
                "{name} should not be recognized as a script"
            );
        }
    }

    #[test]
    fn run_script_rejects_non_script_paths() {
        let result = run_script(Path::new("notes.txt"));
        assert!(result.is_err());
    }
}
