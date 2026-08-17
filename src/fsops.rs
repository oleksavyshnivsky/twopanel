use chrono::{DateTime, Utc};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortMode {
    Name,
    Size,
    Date,
}

/// One entry in a directory listing (a file, folder, or the ".." parent link).
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub is_parent: bool,
}

pub fn sort_entries(entries: &mut [Entry], mode: SortMode) {
    entries.sort_by(|a, b| {
        match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Equal,
        }
        .then_with(|| match mode {
            SortMode::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortMode::Size => b.size.cmp(&a.size).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            SortMode::Date => {
                let a_time = a.modified.unwrap_or(SystemTime::UNIX_EPOCH).duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
                let b_time = b.modified.unwrap_or(SystemTime::UNIX_EPOCH).duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
                b_time.cmp(&a_time).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }
        })
    });
}

pub fn read_dir(path: &Path) -> io::Result<Vec<Entry>> {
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

pub fn read_dir_recursive(path: &Path) -> io::Result<Vec<Entry>> {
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
    collect_recursive(path, &mut out)?;
    sort_entries(&mut out, SortMode::Name);
    Ok(out)
}

fn collect_recursive(path: &Path, out: &mut Vec<Entry>) -> io::Result<()> {
    for res in fs::read_dir(path)? {
        let dent = res?;
        let meta = dent.metadata()?;
        let entry = Entry {
            name: dent.file_name().to_string_lossy().to_string(),
            path: dent.path(),
            is_dir: meta.is_dir(),
            size: meta.len(),
            modified: meta.modified().ok(),
            is_parent: false,
        };
        out.push(entry.clone());
        if entry.is_dir {
            collect_recursive(&entry.path, out)?;
        }
    }
    Ok(())
}

/// Copy a file or directory (recursively) into `dest_dir`.
pub fn copy_entry(src: &Path, dest_dir: &Path) -> io::Result<()> {
    let file_name = src.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no file name")
    })?;
    let dest = dest_dir.join(file_name);
    if src.is_dir() {
        copy_dir_recursive(src, &dest)
    } else {
        fs::copy(src, &dest).map(|_| ())
    }
}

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
/// if the rename fails (e.g. moving across drives, common with flash disks).
pub fn move_entry(src: &Path, dest_dir: &Path) -> io::Result<()> {
    let file_name = src.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no file name")
    })?;
    let dest = dest_dir.join(file_name);
    match fs::rename(src, &dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_entry(src, dest_dir)?;
            delete_entry(src)
        }
    }
}

fn move_to_trash(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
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
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        let trash = home.join(".Trash");
        let file_name = path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "path does not have a file name")
        })?;
        let target = trash.join(file_name);
        if !target.exists() && fs::rename(path, &target).is_ok() {
            return Ok(());
        }
        let unique = trash.join(format!("{}_{}", file_name.to_string_lossy(), std::process::id()));
        if fs::rename(path, &unique).is_ok() {
            return Ok(());
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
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

    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "trash is not available on this platform",
    ))
}

/// Delete a file or directory (recursively), moving it to the system trash if available.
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

pub fn rename_entry(path: &Path, new_name: &str) -> io::Result<()> {
    let dest = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(new_name);
    fs::rename(path, dest)
}

pub fn open_path(path: &Path) -> io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        let path_str = path.to_string_lossy().replace("'", "''");
        let script = format!("Start-Process -FilePath '{}'", path_str);
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(path).status()?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(path).status()?;
        Ok(())
    }
}

pub fn open_with(path: &Path) -> io::Result<()> {
    open_path(path)
}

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

pub fn format_datetime(ts: Option<SystemTime>) -> String {
    let Some(ts) = ts else {
        return "-".to_string();
    };
    let Ok(dur) = ts.duration_since(SystemTime::UNIX_EPOCH) else {
        return "-".to_string();
    };
    let secs = dur.as_secs();
    DateTime::<Utc>::from_timestamp(secs as i64, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub fn default_state_path() -> PathBuf {
    let mut path = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    } else {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    };
    path.push(".twopanel-state");
    path
}

pub fn save_launch_paths(left: &Path, right: &Path) -> io::Result<()> {
    let state_path = default_state_path();
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(state_path, format!("{}\n{}\n", left.display(), right.display()))
}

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

pub fn restore_launch_paths(saved: &[PathBuf]) -> Vec<PathBuf> {
    saved.to_vec()
}

/// List root paths to offer as quick jump targets: on Unix this is "/" plus
/// common removable-media mount points; on Windows this is drive letters.
#[cfg(unix)]
pub fn list_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/")];
    for base in ["/media", "/mnt", "/run/media"] {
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
    fn sort_entries_by_size_and_date() {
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

        sort_entries(&mut entries, SortMode::Size);
        assert_eq!(entries[0].name, "a.txt");

        sort_entries(&mut entries, SortMode::Date);
        assert_eq!(entries[0].name, "a.txt");
    }

    #[test]
    fn default_state_paths_are_restored() {
        let saved = vec![PathBuf::from("/tmp/left"), PathBuf::from("/tmp/right")];
        let restored = restore_launch_paths(&saved);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored[0], PathBuf::from("/tmp/left"));
    }

    #[test]
    fn read_dir_recursive_adds_only_one_parent_entry() {
        let base = std::env::temp_dir().join(format!("twopanel-recursive-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let root = base.join("root");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();

        let entries = read_dir_recursive(&root).unwrap();
        let parent_count = entries.iter().filter(|e| e.is_parent).count();

        assert_eq!(parent_count, 1, "recursive listings should include a single parent entry for the root directory");

        let _ = std::fs::remove_dir_all(base);
    }
}
