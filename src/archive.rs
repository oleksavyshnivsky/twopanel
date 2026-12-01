use crate::fsops::{self, Entry};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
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
