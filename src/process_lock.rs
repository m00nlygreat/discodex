use anyhow::{Result, bail};
use std::hash::{Hash, Hasher};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex};

pub struct ProcessLock {
    handle: HANDLE,
}

pub fn acquire(project_root: &Path) -> Result<ProcessLock> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project_root
        .to_string_lossy()
        .to_lowercase()
        .hash(&mut hasher);
    let name = format!("Local\\Discodex_{:016x}", hasher.finish());
    let wide_name = std::ffi::OsStr::new(&name)
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let handle = unsafe { CreateMutexW(null(), 1, wide_name.as_ptr()) };
    if handle.is_null() {
        bail!("could not create the central discodex single-instance mutex");
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        bail!("another discodex process is already running for this user data directory");
    }
    Ok(ProcessLock { handle })
}

impl Drop for ProcessLock {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                ReleaseMutex(self.handle);
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::acquire;
    use std::fs;
    use uuid::Uuid;

    #[test]
    fn rejects_a_second_lock_for_the_same_project() {
        let root = std::env::temp_dir().join(format!("discodex-lock-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create temporary project root");

        let first = acquire(&root).expect("acquire first project lock");
        let second = acquire(&root).err().expect("reject duplicate project lock");
        assert!(second.to_string().contains("another discodex process"));

        drop(first);
        let after_release = acquire(&root).expect("acquire released project lock");
        drop(after_release);
        fs::remove_dir_all(root).expect("remove temporary project root");
    }
}
