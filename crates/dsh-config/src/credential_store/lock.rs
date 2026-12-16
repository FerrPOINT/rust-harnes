use std::ffi::OsString;
use std::fs::{File, remove_file};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, PersistError};

use super::{private_temp, write_error};
use crate::credentials::{CredentialError, read};

/// The current DSH wire convention is an exclusively created sibling,
/// containing a single PID and newline. Both writers take the same lock.
pub(super) struct WriterLock(PathBuf);

impl WriterLock {
    pub(super) fn acquire(
        path: &Path,
        parent: &Path,
        wait: Duration,
    ) -> Result<Self, CredentialError> {
        let lock = append(path, ".lock");
        let mut pending = lock_record(parent).map_err(|error| write_error(&lock, error))?;
        let start = Instant::now();
        let mut delay = Duration::from_millis(20);
        loop {
            match pending.persist_noclobber(&lock) {
                Ok(_) => return Ok(Self(lock)),
                Err(PersistError { error, file }) => {
                    if !contended(&error, &lock) {
                        return Err(write_error(&lock, error));
                    }
                    pending = file;
                }
            }
            if take_over_exited(&lock, parent)? {
                continue;
            }
            let remaining = wait.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(CredentialError::LockTimeout { path: lock });
            }
            std::thread::sleep(delay.min(remaining));
            delay = (delay * 2).min(Duration::from_millis(200));
        }
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        if let Err(error) = remove_file(&self.0)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "could not release credential writer lock");
        }
    }
}

fn append(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn lock_record(parent: &Path) -> io::Result<NamedTempFile<File>> {
    let mut pending = private_temp(parent)?;
    writeln!(pending, "{}", std::process::id())?;
    Ok(pending)
}

fn contended(error: &io::Error, path: &Path) -> bool {
    error.kind() == io::ErrorKind::AlreadyExists
        || (cfg!(windows)
            && error.kind() == io::ErrorKind::PermissionDenied
            && std::fs::symlink_metadata(path).is_ok())
}

fn take_over_exited(lock: &Path, parent: &Path) -> Result<bool, CredentialError> {
    let Some(record) = read(lock, true).ok().flatten() else {
        return Ok(false);
    };
    if !holder_exited(&record) {
        return Ok(false);
    }
    let fingerprint = format!("{:x}", Sha256::digest(record.as_bytes()));
    let claim = append(lock, &format!(".takeover-{}", &fingerprint[..16]));
    let pending = lock_record(parent).map_err(|error| write_error(&claim, error))?;
    match pending.persist_noclobber(&claim) {
        Ok(_) => {}
        Err(PersistError { error, .. }) if contended(&error, &claim) => return Ok(false),
        Err(PersistError { error, .. }) => return Err(write_error(&claim, error)),
    }
    let _claim = WriterLock(claim);
    // Both checks must still hold while claiming this exact record.
    if read(lock, true).ok().flatten().as_deref() != Some(record.as_str())
        || !holder_exited(&record)
    {
        return Ok(false);
    }
    match remove_file(lock) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(write_error(lock, error)),
    }
}

fn holder_exited(record: &str) -> bool {
    let Some(raw) = record.strip_suffix('\n') else {
        return false;
    };
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    raw.parse::<i32>()
        .ok()
        .filter(|&pid| pid > 0 && pid as u32 != std::process::id())
        .is_some_and(process_exited)
}

#[cfg(unix)]
fn process_exited(pid: i32) -> bool {
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};

    Pid::from_raw(pid).is_some_and(|pid| test_kill_process(pid) == Err(Errno::SRCH))
}

#[cfg(windows)]
fn process_exited(pid: i32) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

    // SAFETY: the PID is positive and the returned handle is owned here.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid as u32);
        if handle.is_null() {
            return io::Error::last_os_error().raw_os_error()
                == Some(ERROR_INVALID_PARAMETER as i32);
        }
        let _owned = OwnedHandle::from_raw_handle(handle);
        WaitForSingleObject(handle, 0) == WAIT_OBJECT_0
    }
}

#[cfg(not(any(unix, windows)))]
fn process_exited(_pid: i32) -> bool {
    false
}
