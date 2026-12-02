//! File and directory identities used by both the CLI and desktop when exporting a run.

use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(not(windows))]
use same_file::Handle;

use super::{output::StagedOutput, scenario};

pub(crate) struct ScenarioFile {
    pub(crate) path: PathBuf,
    resolved_path: PathBuf,
    handle: Handle,
}

/// Pins the file observed before a desktop replacement prompt without reading its contents.
#[allow(dead_code)] // The CLI does not ask for replacement consent.
pub(crate) struct FileVersion {
    handle: Handle,
    len: u64,
    modified: SystemTime,
}

#[allow(dead_code)] // Also compiled by the CLI's shared file helpers.
impl FileVersion {
    pub(crate) fn capture(path: &Path) -> Result<Option<Self>, String> {
        let io_error = |error| format!("{}: {error}", path.display());
        let mut options = File::options();
        #[cfg(windows)]
        options.access_mode(0);
        #[cfg(not(windows))]
        options.read(true);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        options.custom_flags(libc::O_PATH);
        #[cfg(target_vendor = "apple")]
        options.custom_flags(libc::O_EVTONLY);
        let opened = options.open(path);
        // macOS event-only opens still require one allowed access mode.
        #[cfg(target_vendor = "apple")]
        let opened = opened.or_else(|error| {
            if error.kind() == io::ErrorKind::PermissionDenied {
                options.read(false).write(true).open(path)
            } else {
                Err(error)
            }
        });
        let file = match opened {
            Ok(file) => file,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(io_error(error)),
        };
        let metadata = file.metadata().map_err(io_error)?;
        if !metadata.is_file() {
            return Err(format!("{}: output must be a regular file", path.display()));
        }
        Ok(Some(Self {
            len: metadata.len(),
            modified: metadata.modified().map_err(io_error)?,
            handle: Handle::from_file(file).map_err(io_error)?,
        }))
    }

    pub(crate) fn matches(&self, path: &Path) -> Result<bool, String> {
        let Some(current) = Self::capture(path)? else {
            return Ok(false);
        };
        #[cfg(windows)]
        if self.handle.identity
            != Handle::read_identity(&self.handle.file)
                .map_err(|error| format!("{}: {error}", path.display()))?
        {
            return Ok(false);
        }
        Ok(self.handle == current.handle
            && self.len == current.len
            && self.modified == current.modified)
    }
}

fn absolute_file_path(path: &Path) -> io::Result<PathBuf> {
    // Path components can discard a trailing separator or `/.` before lookup.
    let ending = path
        .as_os_str()
        .as_encoded_bytes()
        .rsplit(|&byte| std::path::is_separator(char::from(byte)))
        .next()
        .unwrap_or_default();

    if matches!(ending, b"" | b"." | b"..") || path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must end in a filename",
        ));
    }

    std::path::absolute(path)
}

impl ScenarioFile {
    pub(crate) fn open(path: &Path) -> Result<(Self, scenario::RailScenario), String> {
        let io_error = |e| format!("{}: I/O: {e}", path.display());
        let chosen = absolute_file_path(path).map_err(io_error)?;
        let resolved_path = fs::canonicalize(&chosen).map_err(io_error)?;
        let reader = File::open(&resolved_path).map_err(io_error)?;
        let json = io::read_to_string(&reader).map_err(io_error)?;
        #[cfg(windows)]
        let reader = pin_for_identity(reader).map_err(io_error)?;
        let handle = Handle::from_file(reader).map_err(io_error)?;
        let rail = scenario::parse(path, &json)
            .and_then(|input| input.into_rail(path))
            .map_err(|e| e.to_string())?;

        Ok((
            Self {
                path: chosen,
                resolved_path,
                handle,
            },
            rail,
        ))
    }

    fn matches_file(&self, existing: &FileId) -> Result<bool, String> {
        #[cfg(unix)]
        let matches_opened = (self.handle.dev(), self.handle.ino()) == *existing;
        #[cfg(windows)]
        let matches_opened = Handle::read_identity(&self.handle.file)
            .map_err(|e| format!("{}: {e}", self.path.display()))?
            == existing.identity;
        #[cfg(not(any(unix, windows)))]
        let matches_opened = self.handle == *existing;

        if matches_opened {
            return Ok(true);
        }

        for name in [&self.path, &self.resolved_path] {
            if file_id(name)?.as_ref() == Some(existing) {
                return Ok(true);
            }
        }

        Ok(false)
    }
}

fn distinct(path: &Path) -> String {
    format!(
        "{}: output must be distinct from the scenario",
        path.display()
    )
}

/// Follows a live output link and only treats a genuinely absent entry as a new file.
pub(crate) fn output_path(path: &Path, inputs: &[&ScenarioFile]) -> Result<PathBuf, String> {
    inspect_output(path, inputs).map(|(resolved, _)| resolved)
}

fn inspect_output(
    path: &Path,
    inputs: &[&ScenarioFile],
) -> Result<(PathBuf, Option<FileId>), String> {
    let io_error = |e| format!("{}: {e}", path.display());
    let chosen = absolute_file_path(path).map_err(io_error)?;

    if inputs
        .iter()
        .any(|input| input.path == chosen || input.resolved_path == chosen)
    {
        return Err(distinct(path));
    }

    let resolved = match fs::symlink_metadata(&chosen) {
        Ok(entry) => {
            let resolved = fs::canonicalize(&chosen).map_err(|e| {
                if entry.is_symlink() {
                    format!(
                        "{}: cannot resolve output symbolic link: {e}",
                        path.display()
                    )
                } else {
                    io_error(e)
                }
            })?;

            if !fs::metadata(&resolved).map_err(io_error)?.is_file() {
                return Err(format!("{}: output must be a regular file", path.display()));
            }

            resolved
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let name = chosen
                .file_name()
                .ok_or_else(|| format!("{}: expected an output filename", path.display()))?;

            fs::canonicalize(chosen.parent().unwrap())
                .map_err(io_error)?
                .join(name)
        }
        Err(e) => return Err(io_error(e)),
    };

    let existing = file_id(&resolved)?;

    for input in inputs {
        if input.resolved_path == resolved
            || matches!(&existing, Some(id) if input.matches_file(id)?)
        {
            return Err(distinct(path));
        }
    }

    Ok((resolved, existing))
}

/// Rechecks the chosen destination, opened inputs, and reserved names before publication.
pub(crate) fn check_destination(
    staged: &mut StagedOutput,
    chosen: &Path,
    destination: &Path,
    inputs: &[&ScenarioFile],
) -> Result<(), String> {
    let (current, existing) = inspect_output(chosen, inputs)?;

    if current != destination {
        return Err(format!(
            "{}: output target changed during saving",
            chosen.display()
        ));
    }

    let parent = destination.parent().unwrap();
    let parent_id = file_id(parent)?
        .ok_or_else(|| format!("{}: output directory is missing", parent.display()))?;

    for input in inputs {
        for name in [&input.path, &input.resolved_path] {
            let input_parent = file_id(name.parent().unwrap());

            if matches!(&input_parent, Ok(id) if id.as_ref() != Some(&parent_id)) {
                continue;
            }

            // A live input can serve as the name probe if it stays in place across the lookup.
            if existing.is_none()
                && let Ok(Some(before)) = file_id(name)
                && file_id(destination)?.is_none()
                && file_id(name).is_ok_and(|after| after == Some(before))
            {
                continue;
            }

            if staged.has_filename(destination, name)? && input_parent?.is_some() {
                return Err(distinct(destination));
            }
        }
    }

    Ok(())
}

pub(crate) fn same_file(left: &Path, right: &Path) -> Result<bool, String> {
    if left == right {
        return Ok(true);
    }

    let Some(left_id) = file_id(left)? else {
        return Ok(false);
    };

    Ok(file_id(right)?.as_ref() == Some(&left_id))
}

#[cfg(windows)]
fn pin_for_identity(reader: File) -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
    };

    // Reopen the same object, even across a rename, without keeping a read-data share.
    let handle = unsafe {
        ReOpenFile(
            reader.as_raw_handle(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // ReOpenFile transferred ownership of a new handle to us.
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = Handle;

#[cfg(windows)]
#[derive(Debug)]
struct Handle {
    // Keep the opened object available after its paths move.
    file: File,
    identity: (u64, [u8; 16]),
}

#[cfg(windows)]
impl Handle {
    fn from_file(file: File) -> io::Result<Self> {
        let identity = Self::read_identity(&file)?;
        Ok(Self { file, identity })
    }

    // FAT IDs can change on rename, so retained inputs must query the handle again.
    fn read_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
        };

        let mut info = FILE_ID_INFO::default();

        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            let error = io::Error::last_os_error();

            if !matches!(
                error.raw_os_error().map(|code| code as u32),
                Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
            ) {
                return Err(error);
            }

            let mut filesystem = [0u16; 260];

            if unsafe {
                GetVolumeInformationByHandleW(
                    file.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    filesystem.as_mut_ptr(),
                    filesystem.len() as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }

            let end = filesystem
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(filesystem.len());
            if end == 0 || String::from_utf16_lossy(&filesystem[..end]).eq_ignore_ascii_case("ReFS")
            {
                return Err(error);
            }

            // Older filesystems can expose only the legacy ID; ReFS requires all 128 bits.
            let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut legacy) } == 0 {
                return Err(io::Error::last_os_error());
            }
            info.VolumeSerialNumber = u64::from(legacy.dwVolumeSerialNumber);
            let index = (u64::from(legacy.nFileIndexHigh) << 32) | u64::from(legacy.nFileIndexLow);
            info.FileId.Identifier = [0; 16];
            info.FileId.Identifier[..8].copy_from_slice(&index.to_le_bytes());
        }

        Ok((info.VolumeSerialNumber, info.FileId.Identifier))
    }
}

#[cfg(windows)]
impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

#[cfg(windows)]
impl Eq for Handle {}

fn file_id(path: &Path) -> Result<Option<FileId>, String> {
    #[cfg(unix)]
    let id = fs::metadata(path).map(|file| (file.dev(), file.ino()));
    // Zero desired access lets Windows query identity without requesting file data.
    #[cfg(windows)]
    let id = File::options()
        .access_mode(0)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .and_then(Handle::from_file);
    #[cfg(not(any(unix, windows)))]
    let id = Handle::from_path(path);

    match id {
        Ok(id) => Ok(Some(id)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        #[cfg(windows)]
        Err(e)
            if e.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_CANT_RESOLVE_FILENAME as i32) =>
        {
            Ok(None)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_identity_compares_the_volume_and_all_identifier_bytes() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };

    let mut attempt = 0u64;
    let directory = loop {
        let path = std::env::temp_dir().join(format!(
            "urbanflow-identity-{}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => break path,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Err(e) => panic!("{}: {e}", path.display()),
        }
    };
    let path = directory.join("a.json");
    let mut original = Handle::from_file(File::create_new(&path).unwrap()).unwrap();
    let mut other = file_id(&path).unwrap().unwrap();
    assert_eq!(original, other);
    let mut info = FILE_ID_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            original.file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0
    {
        assert_eq!(
            original.identity,
            (info.VolumeSerialNumber, info.FileId.Identifier)
        );
    } else {
        let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
        assert_ne!(
            unsafe { GetFileInformationByHandle(original.file.as_raw_handle(), &mut legacy) },
            0
        );
        let index = (u64::from(legacy.nFileIndexHigh) << 32) | u64::from(legacy.nFileIndexLow);
        let mut identifier = [0; 16];
        identifier[..8].copy_from_slice(&index.to_le_bytes());
        assert_eq!(
            original.identity,
            (u64::from(legacy.dwVolumeSerialNumber), identifier)
        );
    }

    // ReFS IDs can differ only in the upper half that the legacy API does not return.
    other.identity.1[15] ^= 1;
    assert_ne!(original, other);
    other.identity.1[15] ^= 1;
    other.identity.0 ^= 1u64 << 63;
    assert_ne!(original, other);

    drop(other);

    let renamed = directory.join("a-much-longer-scenario-name.json");
    fs::rename(&path, &renamed).unwrap();
    // Model a stale pre-rename FAT ID even when the test volume keeps IDs stable.
    original.identity.1[0] ^= 1;
    let input = ScenarioFile {
        path: path.clone(),
        resolved_path: path,
        handle: original,
    };
    assert!(
        output_path(&renamed, &[&input])
            .unwrap_err()
            .contains("distinct")
    );

    drop(input);
    fs::remove_dir_all(directory).unwrap();
}
