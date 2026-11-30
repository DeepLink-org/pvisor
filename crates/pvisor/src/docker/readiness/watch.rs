use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Wake the caller when the owner writes readiness. State and generation
/// checks in the caller remain authoritative and still run periodically.
pub(in crate::docker) struct ReadyWatch(File);

impl ReadyWatch {
    pub(in crate::docker) fn new(directory: &Path) -> Option<Self> {
        let name = CString::new(directory.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_ONLYDIR;
        if unsafe { libc::inotify_add_watch(fd, name.as_ptr(), mask) } < 0 {
            return None;
        }
        Some(Self(file))
    }

    pub(in crate::docker) fn wait(&mut self, ready: &Path, timeout: Duration) -> io::Result<()> {
        let end = Instant::now() + timeout;
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let millis = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128);
            match unsafe { libc::poll(&mut poll, 1, millis as i32) } {
                -1 => return Err(io::Error::last_os_error()),
                0 => break,
                _ => {
                    let _ = self.0.read(&mut [0; 4096])?;
                    if ready.is_file() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_written_before_wait_is_observed() {
        let directory = tempfile::tempdir().unwrap();
        let mut watch = ReadyWatch::new(directory.path()).unwrap();
        let ready = directory.path().join("ready-current");
        std::fs::write(&ready, b"ready").unwrap();
        let start = Instant::now();
        watch.wait(&ready, Duration::from_secs(3)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn unrelated_ready_file_does_not_skip_the_wait() {
        let directory = tempfile::tempdir().unwrap();
        let mut watch = ReadyWatch::new(directory.path()).unwrap();
        let ready = directory.path().join("ready-current");
        std::fs::write(directory.path().join("ready-old"), b"ready").unwrap();
        let interval = Duration::from_millis(20);
        let start = Instant::now();
        watch.wait(&ready, interval).unwrap();
        assert!(start.elapsed() >= interval);
    }
}
