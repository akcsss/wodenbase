//! Restrict the still-empty temporary file before writing sensitive data.
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::{io, path::Path};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        SetKernelObjectSecurity, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    },
};

pub(super) fn restrict(path: &Path) -> io::Result<()> {
    const WRITE_DAC: u32 = 0x00040000;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .access_mode(WRITE_DAC)
        .open(path)?;
    let descriptor: Vec<u16> = "D:P(A;;FA;;;OW)\0".encode_utf16().collect();
    let mut security = std::ptr::null_mut();
    // SAFETY: The descriptor is NUL terminated. Both the file and the allocated
    // security descriptor live until SetKernelObjectSecurity has returned.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor.as_ptr(),
            SDDL_REVISION_1,
            &mut security,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let ok = SetKernelObjectSecurity(
            file.as_raw_handle(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            security,
        );
        let error = io::Error::last_os_error();
        LocalFree(security);
        if ok == 0 {
            return Err(error);
        }
    }
    Ok(())
}
