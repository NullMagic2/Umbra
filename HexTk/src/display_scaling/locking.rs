//! Module: hex_toolkit.display_scaling.locking
//! Purpose: Serialize policy edits and retain publisher exclusion across process failures.
//! Created: 2026-11-27
//! Architecture: A private Rust boundary calls the host's flock service. Stable sibling files
//! are never unlinked; kernel descriptor ownership releases locks on exit, including crashes.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

const EXCLUSIVE: std::ffi::c_int = 2;
const NONBLOCKING: std::ffi::c_int = 4;
const RETRY: Duration = Duration::from_millis(10);
const TIMEOUT: Duration = Duration::from_secs(5);
const PRIVATE_LOCK_MODE: u32 = 0o600;
#[cfg(target_os = "linux")]
const NO_FOLLOW: std::ffi::c_int = 0x20000;

unsafe extern "C" {
    fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
}

#[derive(Debug)]
pub(crate) struct PolicyFileLock(File);

impl PolicyFileLock {
    pub(crate) fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing policy lock directory"))?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(super::PRIVATE_DIRECTORY_MODE)
            .create(parent)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(PRIVATE_LOCK_MODE);
        #[cfg(target_os = "linux")]
        {
            options.custom_flags(NO_FOLLOW);
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("policy lock is not a regular file"));
        }
        let lock = Self(file);
        if lock.try_lock()? {
            Ok(Some(lock))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
        let start = Instant::now();
        loop {
            if let Some(lock) = Self::try_acquire(path)? {
                return Ok(lock);
            }
            if start.elapsed() >= TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "policy file is busy",
                ));
            }
            std::thread::sleep(RETRY);
        }
    }

    fn try_lock(&self) -> io::Result<bool> {
        // The descriptor remains owned for the entire call and for this guard's lifetime.
        if unsafe { flock(self.0.as_raw_fd(), EXCLUSIVE | NONBLOCKING) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            Ok(false)
        } else if error.kind() == io::ErrorKind::Interrupted {
            self.try_lock()
        } else {
            Err(error)
        }
    }
}
