//! Keep the build workspace leased across the RUN VMM's fork and exec.
use super::*;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::process::Child;

pub(super) fn spawn(mut command: Command, lease: &File) -> io::Result<Child> {
    // The duplicate is above stdio and remains close-on-exec in the frontend.
    let inherited = lease.try_clone()?;
    let fd = inherited.as_raw_fd();
    command.arg(fd.to_string());
    unsafe {
        command.pre_exec(move || {
            // fcntl is async-signal-safe. Only this child inherits the open description.
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

pub(super) fn receive(private: &Path, descriptor: &OsStr) -> anyhow::Result<File> {
    let fd: RawFd = descriptor
        .to_str()
        .context("invalid build lease")?
        .parse()?;
    ensure!(
        fd > 2 && unsafe { libc::fcntl(fd, libc::F_GETFD) } == 0,
        "build lease was not inherited"
    );
    // The private Store is <home>/builds/workspaces-v1/build-*/store. Validate the
    // inherited descriptor before taking ownership or letting Store::open create state.
    let home = private
        .ancestors()
        .nth(4)
        .context("invalid build workspace")?;
    let expected = fs::symlink_metadata(home.join("build-cache-v1/lease"))?;
    let mut stat = std::mem::MaybeUninit::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let stat = unsafe { stat.assume_init() };
    ensure!(
        expected.is_file()
            && i128::from(stat.st_dev) == i128::from(expected.dev())
            && i128::from(stat.st_ino) == i128::from(expected.ino()),
        "build lease does not match the cache"
    );
    // Private dispatch runs before threads or helper commands. Only the build VMM
    // received ownership of this non-stdio descriptor from the frontend at exec.
    let lease = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    FileExt::try_lock_shared(&lease).context("cannot hold the build-cache lease")?;
    ensure!(
        fs::symlink_metadata(private)?.is_dir(),
        "build store disappeared"
    );
    Ok(lease)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};

    #[test]
    fn run_holds_the_lease_from_exec_through_exit() -> anyhow::Result<()> {
        const PRIVATE: &str = "PVISOR_TEST_BUILD_LEASE_STORE";
        if let Some(private) = std::env::var_os(PRIVATE) {
            let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
            // Pause before the private dispatcher to exercise frontend death at exec.
            control.write_all(b"E")?;
            control.read_exact(&mut [0])?;
            let descriptor = std::env::args_os().next_back().unwrap();
            let lease = receive(Path::new(&private), &descriptor)?;
            assert_eq!(
                unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
                libc::FD_CLOEXEC
            );
            control.write_all(b"L")?;
            control.read_exact(&mut [0])?;
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        let private = root.path().join("builds/workspaces-v1/build-test/store");
        fs::create_dir_all(&private)?;
        let cache = root.path().join("build-cache-v1");
        fs::create_dir(&cache)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(cache.join("lease"))?;
        FileExt::lock_shared(&lease)?;
        let collector = File::open(cache.join("lease"))?;
        let (mut control, child_control) = UnixStream::pair()?;
        control.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "docker::build::child_lease::tests::run_holds_the_lease_from_exec_through_exit",
            ])
            // The test harness accepts the private descriptor argument as a skip filter.
            .arg("--skip")
            .env(PRIVATE, private)
            .stdin(Stdio::from(OwnedFd::from(child_control)))
            .stdout(Stdio::null());
        let mut child = ChildGuard(spawn(command, &lease)?);
        assert_eq!(
            unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) },
            libc::FD_CLOEXEC
        );
        drop(lease);
        for &marker in b"EL" {
            let mut actual = [0];
            control.read_exact(&mut actual)?;
            assert_eq!(actual, [marker]);
            assert_eq!(
                FileExt::try_lock_exclusive(&collector).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            control.write_all(b"+")?;
        }
        assert!(child.wait()?.success());
        FileExt::try_lock_exclusive(&collector)?;
        Ok(())
    }
    #[test]
    fn wrong_lease_cannot_recreate_a_build_store() -> anyhow::Result<()> {
        const PRIVATE: &str = "PVISOR_TEST_INVALID_BUILD_LEASE_STORE";
        if let Some(private) = std::env::var_os(PRIVATE) {
            let descriptor = std::env::args_os().next_back().unwrap();
            let result = super::super::run_internal(
                Path::new(&private),
                &"1".repeat(64),
                "generation",
                &descriptor,
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("lease does not match")
            );
            return Ok(());
        }

        let root = tempfile::tempdir()?;
        let private = root.path().join("builds/workspaces-v1/build-removed/store");
        let cache = root.path().join("build-cache-v1");
        fs::create_dir(&cache)?;
        File::create(cache.join("lease"))?;
        let unrelated = File::create(root.path().join("unrelated"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "docker::build::child_lease::tests::wrong_lease_cannot_recreate_a_build_store",
                "--skip",
            ])
            .env(PRIVATE, &private)
            .stdout(Stdio::null());
        assert!(spawn(command, &unrelated)?.wait()?.success());
        assert!(!private.try_exists()?);
        Ok(())
    }
}
