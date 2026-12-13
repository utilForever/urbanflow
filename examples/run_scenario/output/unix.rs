use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
use std::path::Path;

pub(super) fn preserve(destination: &Path, _staged: &Path, file: &File) -> io::Result<()> {
    if !cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple"
    )) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "preserving existing file access rules is unsupported on this Unix target. Choose a new filename",
        ));
    }

    let original = fs::metadata(destination)?;
    let staged = file.metadata()?;
    let owner = (original.uid() != staged.uid()).then_some(original.uid());
    let group = (original.gid() != staged.gid()).then_some(original.gid());

    if owner.is_some() || group.is_some() {
        fchown(file, owner, group)?;
    }

    file.set_permissions(Permissions::from_mode(original.mode() & 0o777))?;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    copy_acl(destination, file)?;
    #[cfg(target_vendor = "apple")]
    apple_acl::apply(Some(destination), file)?;

    Ok(())
}

#[cfg(all(
    test,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
#[test]
fn unsupported_unix_can_create_but_cannot_replace_an_output() {
    use super::{NameProbe, StagedOutput};

    let directory = NameProbe::new(&std::env::temp_dir().join("result.json"), None).unwrap();
    let path = &directory.0;
    StagedOutput::new(path, "previous result", None)
        .unwrap()
        .replace(path, false, |_| Ok(()))
        .unwrap();

    assert!(
        StagedOutput::new(path, "replacement", None)
            .err()
            .unwrap()
            .contains("unsupported on this Unix target")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "previous result");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_acl(destination: &Path, file: &File) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let path = CString::new(destination.as_os_str().as_bytes())?;
    // NFSv4 can expose its own ACL even when POSIX ACL lookup reports no data or support.
    let native_size = unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"system.nfs4_acl".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    check_native_acl(if native_size < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    })?;

    let name = c"system.posix_acl_access".as_ptr();
    let mut acl = vec![0u8; 65536]; // Linux's maximum size for an extended attribute.
    // Both names are NUL-terminated and the buffer is valid for its full length.
    let len = unsafe { libc::getxattr(path.as_ptr(), name, acl.as_mut_ptr().cast(), acl.len()) };

    if len >= 0 {
        let result = unsafe {
            libc::fsetxattr(file.as_raw_fd(), name, acl.as_ptr().cast(), len as usize, 0)
        };

        return if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
    }

    let error = io::Error::last_os_error();

    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP) => return Ok(()),
        Some(libc::ENODATA) => {}
        _ => return Err(error),
    }

    // Remove any access ACL inherited by the staging file.
    if unsafe { libc::fremovexattr(file.as_raw_fd(), name) } != 0 {
        let e = io::Error::last_os_error();

        if !matches!(e.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) {
            return Err(e);
        }
    }

    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn check_native_acl(lookup: io::Result<()>) -> io::Result<()> {
    match lookup {
        Ok(()) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "existing file uses an NFSv4 ACL that cannot be preserved. Choose a new filename",
        )),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP)) => {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
#[test]
fn native_acl_must_be_absent_before_replacing_a_file() {
    let error = check_native_acl(Ok(())).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);

    for code in [libc::ENODATA, libc::EOPNOTSUPP] {
        assert!(check_native_acl(Err(io::Error::from_raw_os_error(code))).is_ok());
    }

    let error = check_native_acl(Err(io::Error::from_raw_os_error(libc::EACCES))).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EACCES));
}

#[cfg(target_vendor = "apple")]
pub(super) fn private_directory(directory: &Path) -> io::Result<()> {
    // An inherited macOS ACL can grant traversal even on a mode-0700 directory.
    apple_acl::apply(None, &File::open(directory)?)
}

#[cfg(target_vendor = "apple")]
mod apple_acl {
    use super::*;
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    // Darwin's <sys/acl.h>. These calls read security metadata even on a write-only file.
    unsafe extern "C" {
        fn acl_get_file(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_set_fd(fd: c_int, acl: *mut c_void) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    const ACL_TYPE_EXTENDED: c_int = 0x100;

    pub(super) fn apply(source: Option<&Path>, file: &File) -> io::Result<()> {
        let mut acl = std::ptr::null_mut();

        if let Some(source) = source {
            let path = CString::new(source.as_os_str().as_bytes())?;

            acl = unsafe { acl_get_file(path.as_ptr(), ACL_TYPE_EXTENDED) };

            if acl.is_null() {
                let error = io::Error::last_os_error();

                match error.kind() {
                    io::ErrorKind::NotFound => {}
                    io::ErrorKind::Unsupported => return Ok(()),
                    _ => return Err(error),
                }
            }
        }

        let empty = acl.is_null();

        if empty {
            acl = unsafe { acl_init(0) };

            if acl.is_null() {
                return Err(io::Error::last_os_error());
            }
        }

        // An empty source ACL clears any inherited entries.
        let result = unsafe { acl_set_fd(file.as_raw_fd(), acl) };
        let error = (result != 0).then(io::Error::last_os_error);

        unsafe { acl_free(acl) };

        match error {
            Some(e) if empty && e.kind() == io::ErrorKind::Unsupported => Ok(()),
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
