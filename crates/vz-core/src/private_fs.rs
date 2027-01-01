//! Owner-only creation for WAL diagnostics.
use std::{fs::File, io, path::Path};

pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // statvfs field widths differ between Unix targets.
pub fn free_space(dir: &Path) -> anyhow::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut data = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is terminated and statvfs initializes the output on success.
    if unsafe { libc::statvfs(path.as_ptr(), data.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let data = unsafe { data.assume_init() };
    Ok((data.f_frsize as u64).saturating_mul(data.f_bavail as u64))
}

#[cfg(not(unix))]
pub fn free_space(_: &Path) -> anyhow::Result<u64> {
    anyhow::bail!("Cannot check free disk space")
}

pub fn require_space(dir: &Path, needed: u64) -> anyhow::Result<()> {
    anyhow::ensure!(free_space(dir)? >= needed, "insufficient_disk_space");
    Ok(())
}
