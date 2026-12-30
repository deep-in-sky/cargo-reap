use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn acquire_exclusive(path: &Path, blocking: bool) -> io::Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        if platform::lock_exclusive(&file, blocking)? {
            Ok(Some(Self {
                file,
                path: path.to_path_buf(),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = platform::unlock(&self.file);
    }
}

/// Checks without creating files whether an existing advisory `.lock` file (such as `rustc`'s
/// `incremental/<crate>-<svh>/s-*.lock`) is actively held by a live process.
/// Note that on Windows `rustc` leaves 0-byte `s-*.lock` files behind after exiting.
pub fn is_existing_lock_held(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(_) => return true,
    };
    match platform::lock_exclusive(&file, false) {
        Ok(true) => {
            let _ = platform::unlock(&file);
            false
        }
        Ok(false) | Err(_) => true,
    }
}

pub struct ProfileLockGuard {
    _worker_lock: FileLock,
    _cargo_locks: Vec<FileLock>,
}

impl ProfileLockGuard {
    /// Acquires `.reap/worker.lock` (non-blocking if `skip_if_worker_active`) and then
    /// acquires Cargo's profile locks in deterministic order so we never race an active Cargo build.
    pub fn acquire(
        profile_dir: &Path,
        wait_for_cargo: bool,
        skip_if_worker_active: bool,
    ) -> io::Result<Option<Self>> {
        let worker_lock_path = profile_dir.join(".reap").join("worker.lock");
        let Some(worker_lock) =
            FileLock::acquire_exclusive(&worker_lock_path, !skip_if_worker_active)?
        else {
            return Ok(None);
        };

        let mut cargo_locks = Vec::with_capacity(3);
        for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
            let lock_path = profile_dir.join(name);
            if name == ".cargo-lock" || lock_path.exists() {
                match FileLock::acquire_exclusive(&lock_path, wait_for_cargo)? {
                    Some(guard) => cargo_locks.push(guard),
                    None => return Ok(None),
                }
            }
        }

        Ok(Some(Self {
            _worker_lock: worker_lock,
            _cargo_locks: cargo_locks,
        }))
    }
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;

    pub fn lock_exclusive(file: &File, blocking: bool) -> io::Result<bool> {
        let op = libc::LOCK_EX | if blocking { 0 } else { libc::LOCK_NB };
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if !blocking
                && matches!(
                    err.raw_os_error(),
                    Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
                )
            {
                return Ok(false);
            }
            return Err(err);
        }
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    pub fn lock_exclusive(file: &File, blocking: bool) -> io::Result<bool> {
        let flags = LOCKFILE_EXCLUSIVE_LOCK
            | if blocking {
                0
            } else {
                LOCKFILE_FAIL_IMMEDIATELY
            };
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                flags,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if !blocking && err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            return Ok(false);
        }
        Err(err)
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            UnlockFileEx(
                file.as_raw_handle() as HANDLE,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}
