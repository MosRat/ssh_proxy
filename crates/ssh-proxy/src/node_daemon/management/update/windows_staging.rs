use std::{
    fs::OpenOptions,
    io,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr,
};

use anyhow::{Context, Result, ensure};
use ssh_proxy_platform::windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, GetVolumeInformationByHandleW,
    },
    System::WindowsProgramming::FS_PERSISTENT_ACLS,
};

pub(super) fn create_update_directory(install_dir: &Path) -> Result<PathBuf> {
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(install_dir)?;
    let mut flags = 0;
    // The parent handle identifies the staging volume. Only its capability flags are needed.
    if unsafe {
        GetVolumeInformationByHandleW(
            parent.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut flags,
            ptr::null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("read staging volume capabilities");
    }
    ensure!(
        flags & FS_PERSISTENT_ACLS != 0,
        "update staging requires persistent ACLs"
    );

    let mut random = [0u8; 16];
    getrandom::fill(&mut random)?;
    let path = install_dir.join(format!("update-{}", hex::encode(random)));
    let wide_path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // Protect the directory at creation. Files and child directories inherit these two ACEs.
    let sddl: Vec<_> = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("build update staging DACL");
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // CreateDirectoryW uses the descriptor synchronously. Capture the error before freeing it.
    let created = unsafe { CreateDirectoryW(wide_path.as_ptr(), &attributes) };
    let result = if created == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(path)
    };
    unsafe { LocalFree(descriptor) };
    result.context("create private update staging directory")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_proxy_platform::windows_sys::Win32::Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION,
    };

    #[test]
    fn staged_directory_has_protected_inheritable_system_and_admin_dacl() {
        let parent = tempfile::tempdir().unwrap();
        let path = create_update_directory(parent.path()).unwrap();
        let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut sd = ptr::null_mut();
        let mut dacl_string = ptr::null_mut();
        let mut len = 0;
        unsafe {
            assert_eq!(
                GetNamedSecurityInfoW(
                    wide.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut sd
                ),
                0
            );
            let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                1,
                DACL_SECURITY_INFORMATION,
                &mut dacl_string,
                &mut len,
            );
            LocalFree(sd);
            assert_ne!(ok, 0);
            let text =
                String::from_utf16_lossy(std::slice::from_raw_parts(dacl_string, len as usize));
            LocalFree(dacl_string.cast());
            assert_eq!(
                text.trim_end_matches('\0'),
                "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
            );
        }
    }
}
