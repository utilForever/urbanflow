use std::fs::File;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;
use std::slice;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, LocalFree};
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    ACL, ACL_SIZE_INFORMATION, ATTRIBUTE_SECURITY_INFORMATION, AclSizeInformation,
    DACL_SECURITY_INFORMATION, EqualSid, GROUP_SECURITY_INFORMATION, GetAce, GetAclInformation,
    GetLengthSid, GetSecurityDescriptorControl, INHERIT_ONLY_ACE, IsWellKnownSid,
    LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SCOPE_SECURITY_INFORMATION, SE_DACL_PROTECTED,
    SYSTEM_MANDATORY_LABEL_ACE, SetKernelObjectSecurity, UNPROTECTED_DACL_SECURITY_INFORMATION,
    WinMediumLabelSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ENCRYPTED, FILE_READ_ATTRIBUTES, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};

struct Descriptor {
    raw: PSECURITY_DESCRIPTOR,
    owner: PSID,
    group: PSID,
    dacl: *mut ACL,
    label: *mut ACL,
}

impl Descriptor {
    fn read(file: &File) -> io::Result<Self> {
        reject_extended_policies(file)?;
        let (mut raw, mut owner, mut group, mut dacl, mut label) =
            (null_mut(), null_mut(), null_mut(), null_mut(), null_mut());
        // The descriptor owns the SIDs and ACL returned by GetSecurityInfo.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | LABEL_SECURITY_INFORMATION,
                &mut owner,
                &mut group,
                &mut dacl,
                &mut label,
                &mut raw,
            )
        };

        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }

        Ok(Self {
            raw,
            owner,
            group,
            dacl,
            label,
        })
    }

    fn integrity(&self) -> io::Result<Option<(u32, &[u8])>> {
        if self.label.is_null() || unsafe { (*self.label).AceCount } == 0 {
            return Ok(None);
        }

        if unsafe { (*self.label).AceCount } != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "multiple mandatory integrity labels cannot be preserved",
            ));
        }

        let mut entry = null_mut();
        if unsafe { GetAce(self.label, 0, &mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }

        // LABEL_SECURITY_INFORMATION returns only mandatory label entries.
        let label = unsafe { &*entry.cast::<SYSTEM_MANDATORY_LABEL_ACE>() };
        let sid = (&raw const label.SidStart).cast_mut().cast();

        // An absent label means Medium with NO_WRITE_UP (WinNT.h value 1).
        if u32::from(label.Header.AceFlags) & INHERIT_ONLY_ACE != 0
            || (label.Mask == 1 && unsafe { IsWellKnownSid(sid, WinMediumLabelSid) } != 0)
        {
            return Ok(None);
        }

        Ok(Some((label.Mask, unsafe {
            slice::from_raw_parts(sid.cast(), GetLengthSid(sid) as usize)
        })))
    }

    fn entries(&self) -> io::Result<Option<&[u8]>> {
        if self.dacl.is_null() {
            return Ok(None); // A null DACL and an empty DACL have different access rules.
        }

        let mut size = ACL_SIZE_INFORMATION::default();

        if unsafe {
            GetAclInformation(
                self.dacl,
                (&raw mut size).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        // Compare the ordered entries, excluding the ACL header and unused allocation space.
        let bytes = size.AclBytesInUse as usize - size_of::<ACL>();

        Ok(Some(unsafe {
            slice::from_raw_parts(self.dacl.add(1).cast(), bytes)
        }))
    }

    fn protected(&self) -> io::Result<bool> {
        let (mut control, mut revision) = (0, 0);

        if unsafe { GetSecurityDescriptorControl(self.raw, &mut control, &mut revision) } == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(control & SE_DACL_PROTECTED != 0)
    }

    fn changes_from(&self, other: &Self) -> io::Result<u32> {
        if self.integrity()? != other.integrity()? {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "replacement would change the file's mandatory integrity policy",
            ));
        }

        let protected = self.protected()?;
        let mut parts = 0;

        if protected != other.protected()? || self.entries()? != other.entries()? {
            parts = DACL_SECURITY_INFORMATION
                | if protected {
                    PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    UNPROTECTED_DACL_SECURITY_INFORMATION
                };
        }

        let same_sid = |a: PSID, b: PSID| {
            a == b || (!a.is_null() && !b.is_null() && unsafe { EqualSid(a, b) } != 0)
        };

        if !same_sid(self.owner, other.owner) {
            parts |= OWNER_SECURITY_INFORMATION;
        }

        if !same_sid(self.group, other.group) {
            parts |= GROUP_SECURITY_INFORMATION;
        }

        Ok(parts)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.raw) };
    }
}

fn reject_extended_policies(file: &File) -> io::Result<()> {
    let (mut raw, mut policies) = (null_mut(), null_mut());
    // These SACL subsets need only READ_CONTROL and remain separate from integrity labels.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            SCOPE_SECURITY_INFORMATION | ATTRIBUTE_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut policies,
            &mut raw,
        )
    };

    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let result = check_extended_policies(policies);
    unsafe { LocalFree(raw) };
    result
}

fn check_extended_policies(policies: *mut ACL) -> io::Result<()> {
    if policies.is_null() || unsafe { (*policies).AceCount } == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file uses a central access policy or resource attributes that cannot be preserved. Choose a new filename",
        ))
    }
}

pub(super) fn preserve(destination: &Path, staged: &Path, file: &File) -> io::Result<()> {
    let original = File::options()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .open(destination)?;

    // A DACL copy cannot preserve the EFS recipients or protect plaintext staged bytes.
    if original.metadata()?.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "existing file uses EFS encryption. To save an encrypted result, choose a new name in an EFS-encrypted folder",
        ));
    }

    let original = Descriptor::read(&original)?;
    let parts = original.changes_from(&Descriptor::read(file)?)?;

    if parts == 0 {
        return Ok(());
    }

    let mut rights = 0;

    if parts & DACL_SECURITY_INFORMATION != 0 {
        rights |= WRITE_DAC;
    }

    if parts & (OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION) != 0 {
        rights |= WRITE_OWNER;
    }

    // Only security access is requested, so the staged writer can keep its exclusive data share.
    let editor = File::options().access_mode(rights).open(staged)?;

    if unsafe { SetKernelObjectSecurity(editor.as_raw_handle(), parts, original.raw) } == 0 {
        return Err(io::Error::last_os_error());
    }

    if original.changes_from(&Descriptor::read(file)?)? != 0 {
        return Err(io::Error::other(
            "the staging file did not retain the destination's access rules",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::GetSecurityDescriptorSacl;

    fn descriptor(sddl: &str) -> Descriptor {
        let text: Vec<_> = sddl.encode_utf16().chain([0]).collect();
        let mut raw = null_mut();
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    text.as_ptr(),
                    SDDL_REVISION_1,
                    &mut raw,
                    null_mut(),
                )
            },
            0
        );
        let (mut present, mut defaulted, mut label) = (0, 0, null_mut());
        assert_ne!(
            unsafe { GetSecurityDescriptorSacl(raw, &mut present, &mut label, &mut defaulted) },
            0
        );
        Descriptor {
            raw,
            owner: null_mut(),
            group: null_mut(),
            dacl: null_mut(),
            label,
        }
    }

    #[test]
    fn integrity_comparison_keeps_default_medium_and_checks_policy() {
        let implicit = descriptor("D:");
        let medium = descriptor("S:(ML;;NW;;;ME)");
        let inherited_medium = descriptor("S:(ML;ID;NW;;;ME)");
        let low = descriptor("S:(ML;;NW;;;LW)");
        let restricted_medium = descriptor("S:(ML;;NWNR;;;ME)");

        assert_eq!(implicit.changes_from(&medium).unwrap(), 0);
        assert_eq!(medium.changes_from(&inherited_medium).unwrap(), 0);
        assert!(medium.changes_from(&low).is_err());
        assert!(medium.changes_from(&restricted_medium).is_err());
    }

    #[test]
    fn central_policies_and_resource_attributes_are_rejected() {
        for sddl in ["D:", "S:"] {
            assert!(check_extended_policies(descriptor(sddl).label).is_ok());
        }

        for sddl in [
            "S:(SP;;;;;S-1-17-1)",
            r#"S:(RA;;;;;WD;("Project",TS,0,"Urbanflow"))"#,
        ] {
            assert_eq!(
                check_extended_policies(descriptor(sddl).label)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
        }
    }

    fn assert_policy_rejects_staging_and_replacement(sddl: &str, parts: u32, message: &str) {
        use super::super::{NameProbe, StagedOutput};

        let directory = NameProbe::new(&std::env::temp_dir().join("result.json"), None).unwrap();
        let path = &directory.0;
        fs::write(path, "previous result").unwrap();
        let staged = StagedOutput::new(path, "replacement", None).unwrap();
        let policy = descriptor(sddl);
        let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        assert_eq!(
            unsafe {
                SetNamedSecurityInfoW(
                    name.as_ptr(),
                    SE_FILE_OBJECT,
                    parts,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    policy.label,
                )
            },
            ERROR_SUCCESS
        );

        assert!(
            staged
                .replace(path, true, |_| Ok(()))
                .unwrap_err()
                .contains(message)
        );
        assert!(
            StagedOutput::new(path, "replacement", None)
                .err()
                .unwrap()
                .contains(message)
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "previous result");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn integrity_change_rejects_staging_and_replacement() {
        assert_policy_rejects_staging_and_replacement(
            "S:(ML;;NW;;;LW)",
            LABEL_SECURITY_INFORMATION,
            "integrity policy",
        );
    }

    #[test]
    fn resource_attributes_reject_staging_and_replacement() {
        assert_policy_rejects_staging_and_replacement(
            r#"S:(RA;;;;;WD;("Project",TS,0,"Urbanflow"))"#,
            ATTRIBUTE_SECURITY_INFORMATION,
            "resource attributes",
        );
    }
}
