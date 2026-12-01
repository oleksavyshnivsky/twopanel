use crate::fsops::{self, Entry};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use zip::ZipArchive;

fn open(path: &Path) -> io::Result<ZipArchive<File>> {
    ZipArchive::new(File::open(path)?).map_err(io::Error::other)
}

pub fn is_zip(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn safe_name(name: &str) -> io::Result<PathBuf> {
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsafe ZIP entry path",
        ));
    }
    let path = PathBuf::from(trimmed);
    if !path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsafe ZIP entry path",
        ));
    }
    Ok(path)
}

pub fn list(path: &Path, directory: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut zip = open(path)?;
    let mut entries = BTreeMap::<PathBuf, Entry>::new();
    for index in 0..zip.len() {
        let file = zip.by_index_raw(index).map_err(io::Error::other)?;
        let name = safe_name(file.name())?;
        let Ok(relative) = name.strip_prefix(directory) else {
            continue;
        };
        let mut components = relative.components();
        let Some(Component::Normal(first)) = components.next() else {
            continue;
        };
        let child = directory.join(first);
        let child_name = first.to_string_lossy().to_string();
        if !show_hidden && fsops::is_hidden_name(&child_name) {
            continue;
        }
        let is_dir = components.next().is_some() || file.is_dir();
        let entry = entries.entry(child.clone()).or_insert_with(|| Entry {
            name: child_name,
            path: path.join(&child),
            is_dir,
            size: file.size(),
            modified: None,
            is_parent: false,
        });
        if is_dir {
            entry.is_dir = true;
            entry.size = 0;
        }
    }
    let mut result = vec![Entry {
        name: "..".to_string(),
        path: path.join(directory).parent().unwrap_or(path).to_path_buf(),
        is_dir: true,
        size: 0,
        modified: None,
        is_parent: true,
    }];
    result.extend(entries.into_values());
    Ok(result)
}

fn selected(name: &Path, selections: &[PathBuf]) -> bool {
    selections
        .iter()
        .any(|entry| name == entry || name.starts_with(entry))
}

pub fn needs_password(path: &Path, selections: &[PathBuf]) -> io::Result<bool> {
    let mut zip = open(path)?;
    let mut encrypted = false;
    for index in 0..zip.len() {
        let file = zip.by_index_raw(index).map_err(io::Error::other)?;
        let name = safe_name(file.name())?;
        if selected(&name, selections) && file.encrypted() {
            encrypted = true;
        }
    }
    Ok(encrypted)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn from_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AddItem {
    source: PathBuf,
    name: String,
    is_dir: bool,
    skip: bool,
    stamp: FileStamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddPlan {
    archive: PathBuf,
    directory: PathBuf,
    sources: Vec<PathBuf>,
    archive_stamp: FileStamp,
    items: Vec<AddItem>,
    pub conflicts: Vec<String>,
    pub encrypted: bool,
}

fn zip_name(path: &Path) -> io::Result<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid ZIP destination",
            ));
        };
        let name = name.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "File name is not valid UTF-8")
        })?;
        parts.push(name);
    }
    let name = parts.join("/");
    safe_name(&name)?;
    Ok(name)
}

fn collect_add_items(
    source: &Path,
    name: &Path,
    archive: &Path,
    items: &mut Vec<AddItem>,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse = metadata.file_type().is_symlink();
    if reparse {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cannot add symbolic link: {}", source.display()),
        ));
    }
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unsupported source: {}", source.display()),
        ));
    }
    if metadata.is_file() && fs::canonicalize(source)? == archive {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot add the destination ZIP to itself",
        ));
    }
    items.push(AddItem {
        source: source.to_path_buf(),
        name: zip_name(name)?,
        is_dir: metadata.is_dir(),
        skip: false,
        stamp: FileStamp::from_metadata(&metadata)?,
    });
    if metadata.is_dir() {
        let mut children = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            collect_add_items(&child.path(), &name.join(child.file_name()), archive, items)?;
        }
    }
    Ok(())
}

fn check_duplicate_entries(path: &Path, zip: &ZipArchive<File>) -> io::Result<()> {
    // ZipArchive indexes duplicate names as one entry; rewriting such a ZIP would lose entries.
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(zip.central_directory_start()))?;
    for index in 0..=zip.len() {
        let mut signature = [0; 4];
        file.read_exact(&mut signature)?;
        if signature != *b"PK\x01\x02" {
            if index == zip.len() {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid ZIP directory",
            ));
        }
        if index == zip.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP contains duplicate entry names",
            ));
        }
        let mut header = [0; 42];
        file.read_exact(&mut header)?;
        let field_length =
            |offset: usize| u16::from_le_bytes([header[offset], header[offset + 1]]) as i64;
        file.seek(SeekFrom::Current(
            field_length(24) + field_length(26) + field_length(28),
        ))?;
    }
    unreachable!()
}

pub fn prepare_add(path: &Path, directory: &Path, sources: &[PathBuf]) -> io::Result<AddPlan> {
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "No files selected",
        ));
    }
    let archive_path = fs::canonicalize(path)?;
    let mut zip = open(&archive_path)?;
    check_duplicate_entries(&archive_path, &zip)?;
    let archive_stamp = FileStamp::from_metadata(&fs::metadata(&archive_path)?)?;
    let mut existing = BTreeMap::<PathBuf, bool>::new();
    let mut encrypted = false;
    for index in 0..zip.len() {
        let file = zip.by_index_raw(index).map_err(io::Error::other)?;
        let name = safe_name(file.name())?;
        encrypted |= file.encrypted();
        for ancestor in name
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
        {
            if existing.insert(ancestor.to_path_buf(), true) == Some(false) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ZIP contains a file used as a directory",
                ));
            }
        }
        if let Some(previous) = existing.insert(name, file.is_dir()) {
            if previous != file.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ZIP contains conflicting file and directory names",
                ));
            }
        }
    }
    if !directory.as_os_str().is_empty() && existing.get(directory) != Some(&true) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "ZIP destination folder no longer exists",
        ));
    }
    let mut items = Vec::new();
    for source in sources {
        let name = source.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Source has no file name")
        })?;
        collect_add_items(source, &directory.join(name), &archive_path, &mut items)?;
    }
    let mut seen = BTreeMap::new();
    let mut conflicts = Vec::new();
    for item in &mut items {
        let path = PathBuf::from(&item.name);
        if seen.insert(path.clone(), item.is_dir).is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Duplicate source destination: {}", item.name),
            ));
        }
        if let Some(is_dir) = existing.get(&path) {
            if *is_dir != item.is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("File/folder conflict: {}", item.name),
                ));
            }
            if !item.is_dir {
                conflicts.push(item.name.clone());
            } else {
                item.skip = true;
            }
        }
    }
    conflicts.sort();
    Ok(AddPlan {
        archive: archive_path,
        directory: directory.to_path_buf(),
        sources: sources.to_vec(),
        archive_stamp,
        items,
        conflicts,
        encrypted,
    })
}

pub fn add(plan: &AddPlan, password: Option<&str>) -> io::Result<()> {
    use chrono::{Datelike, Local, Timelike};
    use zip::write::SimpleFileOptions;

    if prepare_add(&plan.archive, &plan.directory, &plan.sources)? != *plan {
        return Err(io::Error::other(
            "ZIP or source files changed; start the copy again",
        ));
    }
    let metadata = fs::metadata(&plan.archive)?;
    if metadata.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "ZIP is read-only",
        ));
    }
    let password = if plan.encrypted {
        Some(password.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "ZIP password is required")
        })?)
    } else {
        None
    };
    let mut original = open(&plan.archive)?;
    if let Some(password) = password {
        for index in 0..original.len() {
            let encrypted = original
                .by_index_raw(index)
                .map_err(io::Error::other)?
                .encrypted();
            if encrypted {
                let mut file = original
                    .by_index_decrypt(index, password.as_bytes())
                    .map_err(io::Error::other)?;
                io::copy(&mut file, &mut io::sink())?;
            }
        }
    }
    drop(original);

    let parent = plan.archive.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "ZIP has no parent directory")
    })?;
    let mut staged = tempfile::Builder::new()
        .prefix(".twopanel-zip-add-")
        .tempfile_in(parent)?;
    let mut output = tempfile::Builder::new()
        .prefix(".twopanel-zip-update-")
        .tempfile_in(parent)?;
    #[cfg(windows)]
    {
        protect_temp_dir(staged.path())?;
        protect_temp_dir(output.path())?;
    }
    let mut incoming = zip::ZipWriter::new(staged.as_file_mut());
    for item in &plan.items {
        if item.skip {
            continue;
        }
        let modified = chrono::DateTime::<Local>::from(item.stamp.modified);
        let parts = if modified.year() < 1980 {
            (1980, 1, 1, 0, 0, 0)
        } else if modified.year() > 2107 {
            (2107, 12, 31, 23, 59, 58)
        } else {
            (
                modified.year() as u16,
                modified.month() as u8,
                modified.day() as u8,
                modified.hour() as u8,
                modified.minute() as u8,
                modified.second() as u8,
            )
        };
        let date =
            zip::DateTime::from_date_and_time(parts.0, parts.1, parts.2, parts.3, parts.4, parts.5)
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "ZIP cannot represent timestamp for {}",
                            item.source.display()
                        ),
                    )
                })?;
        let mut options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(date)
            .large_file(item.stamp.length >= u32::MAX as u64 - 16 * 1024 * 1024);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            options = options.unix_permissions(fs::metadata(&item.source)?.permissions().mode());
        }
        if item.is_dir {
            incoming
                .add_directory(format!("{}/", item.name), options)
                .map_err(io::Error::other)?;
        } else {
            if let Some(password) = password {
                options = options.with_aes_encryption(zip::AesMode::Aes256, password);
            }
            incoming
                .start_file(&item.name, options)
                .map_err(io::Error::other)?;
            io::copy(&mut File::open(&item.source)?, &mut incoming)?;
        }
    }
    let incoming = incoming.finish_into_readable().map_err(io::Error::other)?;
    io::copy(&mut File::open(&plan.archive)?, output.as_file_mut())?;
    output.as_file_mut().rewind()?;
    let mut writer = zip::ZipWriter::new_append(output.as_file_mut()).map_err(io::Error::other)?;
    writer.merge_archive(incoming).map_err(io::Error::other)?;
    let file = writer.finish().map_err(io::Error::other)?;
    let length = file.stream_position()?;
    file.set_len(length)?;
    file.sync_all()?;
    if prepare_add(&plan.archive, &plan.directory, &plan.sources)? != *plan {
        return Err(io::Error::other(
            "ZIP or source files changed while copying",
        ));
    }
    #[cfg(not(windows))]
    fs::set_permissions(output.path(), metadata.permissions())?;
    replace_archive(output.into_temp_path(), &plan.archive)
}

#[cfg(not(windows))]
fn replace_archive(temp: tempfile::TempPath, destination: &Path) -> io::Result<()> {
    temp.persist(destination).map_err(|error| error.error)
}

#[cfg(windows)]
fn replace_archive(temp: tempfile::TempPath, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let source: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
    let success = unsafe {
        ReplaceFileW(
            destination.as_ptr(),
            source.as_ptr(),
            ptr::null(),
            0,
            ptr::null(),
            ptr::null(),
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn open_file(
    path: &Path,
    entry: &Path,
    password: Option<&str>,
    opener: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let name = entry
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ZIP entry has no file name"))?;
    let directory = entry
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "ZIP entry has no parent"))?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("twopanel-open-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let temp = builder.tempdir()?;
    #[cfg(windows)]
    protect_temp_dir(temp.path())?;
    extract(
        path,
        directory,
        &[entry.to_path_buf()],
        temp.path(),
        password,
    )?;
    let extracted = temp.path().join(name);
    if !extracted.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ZIP entry is not a file",
        ));
    }
    opener(&extracted)?;
    // The associated application can continue using the file after this process exits.
    let _kept_path = temp.keep();
    Ok(())
}

#[cfg(windows)]
fn protect_temp_dir(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use winapi::shared::sddl::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use winapi::um::securitybaseapi::SetFileSecurityW;
    use winapi::um::winbase::LocalFree;
    use winapi::um::winnt::{DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION};

    let descriptor: Vec<u16> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut security = ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1.into(),
            &mut security,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let result = if SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            security,
        ) == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        LocalFree(security);
        result
    }
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            let reparse = {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & 0x400 != 0
            };
            #[cfg(not(windows))]
            let reparse = meta.file_type().is_symlink();
            if reparse || !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Not a safe directory: {}", path.display()),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(path)?,
        Err(e) => return Err(e),
    }
    Ok(())
}

fn check_target(destination: &Path, relative: &Path, is_dir: bool) -> io::Result<()> {
    let mut target = destination.to_path_buf();
    let count = relative.components().count();
    for (index, component) in relative.components().enumerate() {
        target.push(component.as_os_str());
        match fs::symlink_metadata(&target) {
            Ok(_) if index + 1 == count && !is_dir => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Destination already exists: {}", target.display()),
                ));
            }
            Ok(_) => ensure_directory(&target)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use zip::write::SimpleFileOptions;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "twopanel-zip-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn make_zip(path: &Path, files: &[(&str, &str, bool)]) {
        let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, content, encrypted) in files {
            let mut options =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            if *encrypted {
                options = options.with_aes_encryption(zip::AesMode::Aes256, "secret");
            }
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    #[cfg(windows)]
    fn assert_protected_directory(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use winapi::um::securitybaseapi::{
            GetFileSecurityW, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        };
        use winapi::um::winnt::{DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED};

        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut size = 0;
        unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                0,
                &mut size,
            );
            assert!(size > 0);
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let descriptor = buffer.as_mut_ptr().cast();
            assert_ne!(
                GetFileSecurityW(
                    name.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor,
                    size,
                    &mut size
                ),
                0
            );
            let mut control = 0;
            let mut revision = 0;
            assert_ne!(
                GetSecurityDescriptorControl(descriptor, &mut control, &mut revision),
                0
            );
            assert_ne!(control & SE_DACL_PROTECTED, 0);
            let mut present = 0;
            let mut defaulted = 0;
            let mut acl = ptr::null_mut();
            assert_ne!(
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted),
                0
            );
            assert_ne!(present, 0);
            assert!(!acl.is_null());
            assert_eq!((*acl).AceCount, 2);
        }
    }

    #[cfg(windows)]
    fn file_dacl(path: &Path) -> String {
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;
        use winapi::shared::sddl::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1,
        };
        use winapi::um::securitybaseapi::GetFileSecurityW;
        use winapi::um::winbase::LocalFree;
        use winapi::um::winnt::DACL_SECURITY_INFORMATION;

        let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut size = 0;
        unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                0,
                &mut size,
            );
            assert!(size > 0);
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let descriptor = buffer.as_mut_ptr().cast();
            assert_ne!(
                GetFileSecurityW(
                    name.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor,
                    size,
                    &mut size
                ),
                0
            );
            let mut text = ptr::null_mut();
            let mut length = 0;
            assert_ne!(
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    descriptor,
                    SDDL_REVISION_1.into(),
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    &mut length
                ),
                0
            );
            let value = String::from_utf16_lossy(std::slice::from_raw_parts(text, length as usize));
            LocalFree(text.cast());
            value
        }
    }

    #[test]
    fn lists_implicit_directories_and_extracts_selection_relative_to_current_directory() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        fs::create_dir(&dest).unwrap();
        make_zip(
            &zip,
            &[
                ("folder/nested/a.txt", "a", false),
                ("folder/b.txt", "b", false),
            ],
        );
        let root = list(&zip, Path::new(""), false).unwrap();
        assert_eq!(root.len(), 2);
        assert_eq!(root[1].name, "folder");
        assert!(root[1].is_dir);
        let inner = list(&zip, Path::new("folder"), false).unwrap();
        assert!(inner
            .iter()
            .any(|entry| entry.name == "nested" && entry.is_dir));
        extract(
            &zip,
            Path::new("folder"),
            &[PathBuf::from("folder/nested")],
            &dest,
            None,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("nested").join("a.txt")).unwrap(),
            "a"
        );
        assert!(!dest.join("b.txt").exists());
    }

    #[test]
    fn encrypted_extraction_checks_password_before_writing() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        fs::create_dir(&dest).unwrap();
        make_zip(
            &zip,
            &[
                ("plain.txt", "plain", false),
                ("secret.txt", "secret", true),
            ],
        );
        let selections = vec![PathBuf::from("plain.txt"), PathBuf::from("secret.txt")];
        assert!(needs_password(&zip, &selections).unwrap());
        assert!(extract(&zip, Path::new(""), &selections, &dest, Some("wrong")).is_err());
        assert!(!dest.join("plain.txt").exists());
        extract(&zip, Path::new(""), &selections, &dest, Some("secret")).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("secret.txt")).unwrap(),
            "secret"
        );
    }

    #[test]
    fn refuses_unsafe_names_and_existing_destination_files() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        fs::create_dir(&dest).unwrap();
        make_zip(&zip, &[("../escape.txt", "bad", false)]);
        assert!(list(&zip, Path::new(""), false).is_err());
        assert!(extract(
            &zip,
            Path::new(""),
            &[PathBuf::from("escape.txt")],
            &dest,
            None
        )
        .is_err());
        make_zip(
            &zip,
            &[("first.txt", "first", false), ("exists.txt", "new", false)],
        );
        fs::write(dest.join("exists.txt"), "old").unwrap();
        let selected = vec![PathBuf::from("first.txt"), PathBuf::from("exists.txt")];
        assert!(extract(&zip, Path::new(""), &selected, &dest, None).is_err());
        assert!(!dest.join("first.txt").exists());
        assert_eq!(fs::read_to_string(dest.join("exists.txt")).unwrap(), "old");
    }

    #[test]
    fn refuses_conflicting_extraction_entries_before_writing() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        fs::create_dir(&dest).unwrap();
        for entries in [
            [
                ("folder", "file", false),
                ("folder/child.txt", "child", false),
            ],
            [
                ("folder/child.txt", "child", false),
                ("folder", "file", false),
            ],
            [("folder/", "", false), ("folder", "file", false)],
        ] {
            make_zip(&zip, &entries);
            assert!(extract(&zip, Path::new(""), &[PathBuf::from("folder")], &dest, None).is_err());
            assert!(!dest.join("folder").exists());
        }
        make_zip(
            &zip,
            &[("folder/child.txt", "child", false), ("folder/", "", false)],
        );
        extract(&zip, Path::new(""), &[PathBuf::from("folder")], &dest, None).unwrap();
        assert_eq!(
            fs::read(dest.join("folder").join("child.txt")).unwrap(),
            b"child"
        );
    }

    #[test]
    fn adds_files_with_timestamps_outside_zip_range() {
        use std::time::Duration;
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("existing.txt", "existing", false)]);
        let old = temp.0.join("old.txt");
        let future = temp.0.join("future.txt");
        fs::write(&old, "old").unwrap();
        fs::write(&future, "future").unwrap();
        for (path, seconds) in [(&old, 0), (&future, 7_258_118_400)] {
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
                )
                .unwrap();
        }
        let plan = prepare_add(&zip, Path::new(""), &[old, future]).unwrap();
        add(&plan, None).unwrap();
        let mut zip = open(&zip).unwrap();
        assert_eq!(
            zip.by_name("old.txt")
                .unwrap()
                .last_modified()
                .unwrap()
                .year(),
            1980
        );
        assert_eq!(
            zip.by_name("future.txt")
                .unwrap()
                .last_modified()
                .unwrap()
                .year(),
            2107
        );
    }

    #[test]
    fn refuses_zip_symbolic_links() {
        let temp = TestDir::new();
        let zip_path = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let mut writer = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        writer
            .add_symlink("link", "../outside", SimpleFileOptions::default())
            .unwrap();
        writer.finish().unwrap();
        assert!(extract(
            &zip_path,
            Path::new(""),
            &[PathBuf::from("link")],
            &dest,
            None
        )
        .is_err());
        assert!(!dest.join("link").exists());
    }

    #[test]
    fn adds_files_and_directories_to_existing_zip_folder() {
        let temp = TestDir::new();
        let zip_path = temp.0.join("test.zip");
        let folder = temp.0.join("source");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(folder.join("empty")).unwrap();
        fs::write(folder.join("new.txt"), "new").unwrap();
        let mut writer = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        writer.set_comment("keep this comment");
        writer
            .start_file("inside/existing.txt", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"existing").unwrap();
        writer.finish().unwrap();
        #[cfg(windows)]
        let original_dacl = file_dacl(&zip_path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&zip_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let plan = prepare_add(&zip_path, Path::new("inside"), &[folder]).unwrap();
        assert!(plan.conflicts.is_empty());
        add(&plan, None).unwrap();
        #[cfg(windows)]
        assert_eq!(file_dacl(&zip_path), original_dacl);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&zip_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut zip = open(&zip_path).unwrap();
        assert_eq!(zip.comment(), b"keep this comment");
        let mut data = String::new();
        use std::io::Read;
        zip.by_name("inside/source/new.txt")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "new");
        assert!(zip.by_name("inside/source/empty/").unwrap().is_dir());
        data.clear();
        zip.by_name("inside/existing.txt")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "existing");
    }

    #[test]
    fn adds_and_replaces_files_in_encrypted_zip_only_with_correct_password() {
        let temp = TestDir::new();
        let zip_path = temp.0.join("test.zip");
        make_zip(
            &zip_path,
            &[("secret.txt", "old", true), ("keep.txt", "keep", true)],
        );
        let source = temp.0.join("secret.txt");
        fs::write(&source, "replacement").unwrap();
        let plan = prepare_add(&zip_path, Path::new(""), &[source]).unwrap();
        assert!(plan.encrypted);
        assert_eq!(plan.conflicts, ["secret.txt"]);
        let original = fs::read(&zip_path).unwrap();
        assert!(add(&plan, Some("wrong")).is_err());
        assert_eq!(fs::read(&zip_path).unwrap(), original);
        add(&plan, Some("secret")).unwrap();

        let mut zip = open(&zip_path).unwrap();
        assert!(zip
            .by_name_decrypt("secret.txt", b"secret")
            .unwrap()
            .encrypted());
        use std::io::Read;
        let mut data = String::new();
        zip.by_name_decrypt("secret.txt", b"secret")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "replacement");
        data.clear();
        zip.by_name_decrypt("keep.txt", b"secret")
            .unwrap()
            .read_to_string(&mut data)
            .unwrap();
        assert_eq!(data, "keep");
    }

    #[test]
    fn refuses_zip_with_different_passwords_without_changes() {
        let temp = TestDir::new();
        let zip_path = temp.0.join("test.zip");
        let mut writer = zip::ZipWriter::new(File::create(&zip_path).unwrap());
        for (name, password) in [("a.txt", "first"), ("b.txt", "second")] {
            writer
                .start_file(
                    name,
                    SimpleFileOptions::default()
                        .with_aes_encryption(zip::AesMode::Aes256, password),
                )
                .unwrap();
            writer.write_all(b"data").unwrap();
        }
        writer.finish().unwrap();
        let source = temp.0.join("new.txt");
        fs::write(&source, "new").unwrap();
        let original = fs::read(&zip_path).unwrap();
        let plan = prepare_add(&zip_path, Path::new(""), &[source]).unwrap();
        assert!(add(&plan, Some("first")).is_err());
        assert_eq!(fs::read(zip_path).unwrap(), original);
    }

    #[test]
    fn rejects_changed_sources_and_adding_the_zip_to_itself() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("old.txt", "old", false)]);
        assert!(prepare_add(&zip, Path::new(""), std::slice::from_ref(&zip)).is_err());
        assert!(prepare_add(&zip, Path::new(""), std::slice::from_ref(&temp.0)).is_err());
        let source = temp.0.join("new.txt");
        fs::write(&source, "one").unwrap();
        let plan = prepare_add(&zip, Path::new(""), &[source.clone()]).unwrap();
        let original = fs::read(&zip).unwrap();
        fs::write(source, "changed").unwrap();
        assert!(add(&plan, None).is_err());
        assert_eq!(fs::read(zip).unwrap(), original);
    }

    #[test]
    fn refuses_file_folder_conflicts_and_changes_to_the_zip() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("folder/file.txt", "old", false)]);
        let source = temp.0.join("folder");
        fs::write(&source, "a file, not a folder").unwrap();
        assert!(prepare_add(&zip, Path::new(""), std::slice::from_ref(&source)).is_err());
        fs::remove_file(&source).unwrap();
        fs::create_dir(&source).unwrap();
        fs::write(source.join("new.txt"), "new").unwrap();
        let plan = prepare_add(&zip, Path::new(""), &[source]).unwrap();
        let mut bytes = fs::read(&zip).unwrap();
        bytes.push(0);
        fs::write(&zip, &bytes).unwrap();
        assert!(add(&plan, None).is_err());
        assert_eq!(fs::read(&zip).unwrap(), bytes);
    }

    #[test]
    fn refuses_zip_with_duplicate_names_without_changing_it() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("a.txt", "a", false), ("b.txt", "b", false)]);
        let mut bytes = fs::read(&zip).unwrap();
        let mut replacements = 0;
        for index in 0..bytes.len().saturating_sub(4) {
            if &bytes[index..index + 5] == b"b.txt" {
                bytes[index] = b'a';
                replacements += 1;
            }
        }
        assert_eq!(replacements, 2);
        fs::write(&zip, &bytes).unwrap();
        let source = temp.0.join("new.txt");
        fs::write(&source, "new").unwrap();
        let error = prepare_add(&zip, Path::new(""), &[source]).unwrap_err();
        assert!(error.to_string().contains("duplicate"));
        assert_eq!(fs::read(&zip).unwrap(), bytes);
    }

    #[test]
    fn opens_a_private_copy_and_keeps_it_after_the_opener_returns() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("folder/file.txt", "contents", false)]);
        let mut opened = PathBuf::new();
        open_file(&zip, Path::new("folder/file.txt"), None, |path| {
            assert_eq!(fs::read(path)?, b"contents");
            #[cfg(windows)]
            assert_protected_directory(path.parent().unwrap());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(path.parent().unwrap())?.permissions().mode() & 0o777,
                    0o700
                );
            }
            opened = path.to_path_buf();
            Ok(())
        })
        .unwrap();
        assert_eq!(opened.file_name().unwrap(), "file.txt");
        assert_eq!(fs::read(&opened).unwrap(), b"contents");
        fs::remove_dir_all(opened.parent().unwrap()).unwrap();
    }

    #[test]
    fn encrypted_open_and_opener_failure_clean_up_temporary_files() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        make_zip(&zip, &[("secret.txt", "secret", true)]);
        assert!(
            open_file(&zip, Path::new("secret.txt"), Some("wrong"), |_| {
                panic!("wrong password must not open the file")
            })
            .is_err()
        );
        let mut extracted = PathBuf::new();
        assert!(
            open_file(&zip, Path::new("secret.txt"), Some("secret"), |path| {
                assert_eq!(fs::read(path)?, b"secret");
                extracted = path.to_path_buf();
                Err(io::Error::other("opener failed"))
            })
            .is_err()
        );
        assert!(!extracted.exists());
        assert!(!extracted.parent().unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_destination_subdirectories() {
        let temp = TestDir::new();
        let zip = temp.0.join("test.zip");
        let dest = temp.0.join("dest");
        let outside = temp.0.join("outside");
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("folder")).unwrap();
        make_zip(&zip, &[("folder/file.txt", "data", false)]);
        assert!(extract(&zip, Path::new(""), &[PathBuf::from("folder")], &dest, None).is_err());
        assert!(!outside.join("file.txt").exists());
    }
}

pub fn extract(
    path: &Path,
    directory: &Path,
    selections: &[PathBuf],
    destination: &Path,
    password: Option<&str>,
) -> io::Result<()> {
    let mut zip = open(path)?;
    let mut items = Vec::new();
    for index in 0..zip.len() {
        let file = zip.by_index_raw(index).map_err(io::Error::other)?;
        let name = safe_name(file.name())?;
        if !selected(&name, selections) {
            continue;
        }
        if file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP symbolic links cannot be extracted",
            ));
        }
        let relative = name
            .strip_prefix(directory)
            .map_err(io::Error::other)?
            .to_path_buf();
        items.push((index, relative, file.is_dir(), file.encrypted()));
    }
    if items.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Selected ZIP entries not found",
        ));
    }

    let mut targets = BTreeMap::<PathBuf, bool>::new();
    for (_, relative, is_dir, _) in &items {
        if relative.as_os_str().is_empty() {
            if *is_dir {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP file conflicts with the extraction directory",
            ));
        }
        for parent in relative
            .ancestors()
            .skip(1)
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if targets.insert(parent.to_path_buf(), true) == Some(false) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ZIP contains a file used as a directory",
                ));
            }
        }
        if let Some(previous_is_dir) = targets.insert(relative.clone(), *is_dir) {
            if !previous_is_dir || !*is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ZIP contains conflicting extraction paths",
                ));
            }
        }
    }

    ensure_directory(destination)?;
    for (_, relative, is_dir, _) in &items {
        check_target(destination, relative, *is_dir)?;
    }

    // Validate encrypted contents before creating any files.
    for (index, _, is_dir, encrypted) in &items {
        if !is_dir && *encrypted {
            let mut file = zip
                .by_index_decrypt(*index, password.unwrap_or_default().as_bytes())
                .map_err(io::Error::other)?;
            io::copy(&mut file, &mut io::sink())?;
        }
    }

    for (index, relative, is_dir, encrypted) in items {
        let mut target = destination.to_path_buf();
        let count = relative.components().count();
        for (position, component) in relative.components().enumerate() {
            target.push(component.as_os_str());
            if position + 1 < count || is_dir {
                ensure_directory(&target)?;
            }
        }
        if !is_dir {
            let mut file = if encrypted {
                zip.by_index_decrypt(index, password.unwrap_or_default().as_bytes())
            } else {
                zip.by_index(index)
            }
            .map_err(io::Error::other)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)?;
            io::copy(&mut file, &mut output)?;
        }
    }
    Ok(())
}
