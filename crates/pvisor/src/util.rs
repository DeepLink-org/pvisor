//! Shared helpers for pVisor.

pub use pvisor_core::unix_now_ms;
#[cfg(test)]
use std::fs;
use std::path::Path;

use pvisor_journal::api::{DurableFiles, Persistence};

/// Publish owner-only JSON using the same durable replacement as Run records.
pub fn write_private_json(path: &Path, value: &impl serde::Serialize) -> anyhow::Result<()> {
    write_json_observed(path, value, None)
}

fn write_json_observed(
    path: &Path,
    value: &impl serde::Serialize,
    mut observe: Option<&mut dyn FnMut(&'static str, std::time::Duration, bool)>,
) -> anyhow::Result<()> {
    let body = if let Some(observer) = observe.as_mut() {
        let start = std::time::Instant::now();
        let result = serde_json::to_vec_pretty(value);
        observer("serialize", start.elapsed(), result.is_ok());
        result?
    } else {
        serde_json::to_vec_pretty(value)?
    };
    atomic_write(path, &body, |phase, elapsed, success| {
        if let Some(observer) = observe.as_mut() {
            observer(phase, elapsed, success);
        }
    })
}

#[derive(Debug, thiserror::Error)]
#[error("atomic publication (published={published})")]
pub(crate) struct PublicationError {
    pub(crate) published: bool,
}

fn atomic_write(
    path: &Path,
    body: &[u8],
    mut observe: impl FnMut(&'static str, std::time::Duration, bool),
) -> anyhow::Result<()> {
    #[cfg(test)]
    publication_fault::check(path, body, false)?;
    let mut published = false;
    let result = Persistence::atomic_write_observed(path, body, 0o600, |phase, elapsed, ok| {
        published |= phase == "rename" && ok;
        observe(phase, elapsed, ok);
    });
    result.map_err(|source| source.context(PublicationError { published }))?;
    #[cfg(test)]
    publication_fault::check(path, body, true)?;
    Ok(())
}

// Path-scoped acknowledgement faults compose the real persistence protocol
// tests with async runtime completion, without process-global environment flags.
#[cfg(test)]
pub(crate) mod publication_fault {
    use super::*;
    use std::{collections::HashMap, path::PathBuf, sync::Mutex};
    static FAULTS: std::sync::LazyLock<Mutex<HashMap<PathBuf, (bool, usize)>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) struct Guard(PathBuf);
    impl Guard {
        pub(crate) fn install(path: PathBuf, published: bool) -> Self {
            assert!(
                FAULTS
                    .lock()
                    .unwrap()
                    .insert(path.clone(), (published, 0))
                    .is_none()
            );
            Self(path)
        }
        pub(crate) fn hits(&self) -> usize {
            FAULTS.lock().unwrap()[&self.0].1
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            FAULTS.lock().unwrap().remove(&self.0);
        }
    }
    pub(super) fn check(path: &Path, body: &[u8], published: bool) -> anyhow::Result<()> {
        let mut faults = FAULTS.lock().unwrap();
        let Some((at, hits)) = faults.get_mut(path) else {
            return Ok(());
        };
        let value: serde_json::Value = serde_json::from_slice(body)?;
        // Run projections are also written during startup; fault only completion.
        if *at == published
            && (value.get("result").is_some()
                || value["state"] == "completed"
                || value["state"] == "failed")
        {
            *hits += 1;
            return Err(
                anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EIO))
                    .context(PublicationError { published }),
            );
        }
        Ok(())
    }
}

/// Persistence diagnostics carry durations, not additional startup checkpoints.
pub(crate) fn persistence_log(
    run_id: &str,
    object: &str,
    phase: &str,
    elapsed: std::time::Duration,
    success: bool,
) {
    if !startup_logging_enabled() {
        return;
    }
    #[cfg(target_os = "linux")]
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u64;
    #[cfg(target_os = "macos")]
    let tid = {
        let mut tid = 0;
        unsafe { libc::pthread_threadid_np(libc::pthread_self(), &mut tid) };
        tid
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let tid = 0_u64;
    crate::diagnostics::diagnostic(format_args!(
        "pvisor-persistence level=info timestamp_ms={} pid={} tid={} run_id={} object={} phase={} duration_us={} outcome={}",
        unix_now_ms(),
        std::process::id(),
        tid,
        serde_json::to_string(run_id).unwrap_or_default(),
        object,
        phase,
        elapsed.as_micros(),
        if success { "ok" } else { "error" }
    ));
}

pub(crate) fn persistence_step<T, E>(
    run_id: &str,
    object: &str,
    phase: &str,
    operation: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let start = std::time::Instant::now();
    let result = operation();
    persistence_log(run_id, object, phase, start.elapsed(), result.is_ok());
    result
}

pub(crate) fn write_run_json(
    path: &Path,
    value: &impl serde::Serialize,
    run_id: &str,
    object: &str,
) -> anyhow::Result<()> {
    if !startup_logging_enabled() {
        return write_private_json(path, value);
    }
    write_json_observed(
        path,
        value,
        Some(&mut |phase, elapsed, success| {
            persistence_log(run_id, object, phase, elapsed, success);
        }),
    )
}

pub(crate) fn write_run_bytes(
    path: &Path,
    body: &[u8],
    run_id: &str,
    object: &str,
) -> anyhow::Result<()> {
    atomic_write(path, body, |phase, elapsed, success| {
        persistence_log(run_id, object, phase, elapsed, success);
    })
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) struct PreparedRunWrite {
    write: pvisor_journal::api::PreparedAtomicWrite,
    run_id: String,
    object: &'static str,
    #[cfg(test)]
    path: std::path::PathBuf,
    #[cfg(test)]
    body: Vec<u8>,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl PreparedRunWrite {
    pub(crate) fn commit(self) -> anyhow::Result<()> {
        #[cfg(test)]
        publication_fault::check(&self.path, &self.body, false)?;
        let mut published = false;
        let result = self.write.commit_observed(|phase, elapsed, success| {
            published |= phase == "rename" && success;
            persistence_log(&self.run_id, self.object, phase, elapsed, success);
        });
        result.map_err(|source| source.context(PublicationError { published }))?;
        #[cfg(test)]
        publication_fault::check(&self.path, &self.body, true)?;
        Ok(())
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) fn prepare_run_bytes(
    path: &Path,
    body: Vec<u8>,
    run_id: &str,
    object: &'static str,
) -> anyhow::Result<PreparedRunWrite> {
    let write = Persistence::prepare_atomic_write_observed(
        path,
        &body,
        0o600,
        |phase, elapsed, success| {
            persistence_log(run_id, object, phase, elapsed, success);
        },
    )
    .map_err(|source| source.context(PublicationError { published: false }))?;
    Ok(PreparedRunWrite {
        write,
        run_id: run_id.to_owned(),
        object,
        #[cfg(test)]
        path: path.to_owned(),
        #[cfg(test)]
        body,
    })
}

fn startup_logging_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("PVISOR_STARTUP_TIMING").as_deref() == Ok("1"))
}

/// Routine host checkpoints; guest clocks have a different epoch.
/// Disabled by default; set `PVISOR_STARTUP_TIMING=1` to enable diagnostic output.
pub fn startup_mark(stage: &str) {
    startup_checkpoint(stage, None);
}

pub fn startup_mark_run(stage: &str, run_id: &str) {
    startup_checkpoint(stage, Some(run_id));
}

/// Host work counters accompanying startup/lifecycle timing, without guest data.
#[cfg(target_os = "linux")]
pub(crate) fn startup_detail_run(stage: &str, run_id: &str, fields: std::fmt::Arguments<'_>) {
    if startup_logging_enabled() {
        crate::diagnostics::diagnostic(format_args!(
            "pvisor-startup-detail level=info pid={} run_id={} stage={} {}",
            std::process::id(),
            serde_json::to_string(run_id).unwrap_or_default(),
            stage,
            fields,
        ));
    }
}

fn startup_checkpoint(stage: &str, run_id: Option<&str>) {
    #[cfg(unix)]
    {
        use std::sync::OnceLock;
        use std::time::Instant;
        static START: OnceLock<Instant> = OnceLock::new();
        let start = START.get_or_init(Instant::now);
        if !startup_logging_enabled() {
            return;
        }
        if let Some(timestamp) = host_monotonic_ns() {
            crate::diagnostics::diagnostic(format_args!(
                "pvisor-startup level=info timestamp_ms={} pid={} ppid={} run_id={} stage={} monotonic_us={} process_elapsed_us={}",
                unix_now_ms(),
                std::process::id(),
                unsafe { libc::getppid() },
                serde_json::to_string(run_id.unwrap_or("-")).unwrap_or_default(),
                stage,
                timestamp / 1_000,
                start.elapsed().as_micros()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (stage, run_id);
}

#[cfg(unix)]
pub(crate) fn host_monotonic_ns() -> Option<u64> {
    let mut timestamp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut timestamp) } != 0 {
        return None;
    }
    u64::try_from(timestamp.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(timestamp.tv_nsec).ok()?)
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {

    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn prepared_run_write_preserves_publication_failure_context() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.json");
        for published in [false, true] {
            let old = br#"{"state":"running"}"#;
            let new = br#"{"state":"completed"}"#;
            std::fs::write(&path, old).unwrap();
            let fault = publication_fault::Guard::install(path.clone(), published);
            let prepared = prepare_run_bytes(&path, new.to_vec(), "fixture", "session").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), old);
            let error = prepared.commit().unwrap_err();
            assert_eq!(
                error.downcast_ref::<PublicationError>().unwrap().published,
                published
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                if published { &new[..] } else { &old[..] }
            );
            assert_eq!(directory.path().read_dir().unwrap().count(), 1);
            drop(fault);
        }
    }

    use super::*;
    use rstest::rstest;
    use std::os::unix::fs::PermissionsExt;

    #[rstest]
    fn observed_json_reports_serialization_and_durable_publication_in_order() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("receipt.json");
        let mut phases = Vec::new();
        write_json_observed(
            &path,
            &serde_json::json!({"receipt": true}),
            Some(&mut |phase, _, success| phases.push((phase, success))),
        )
        .unwrap();
        assert_eq!(
            phases,
            [
                ("serialize", true),
                ("directory_prepare", true),
                ("directory_prepare_sync", true),
                ("file_write", true),
                ("file_sync", true),
                ("rename", true),
                ("directory_sync", true),
            ]
        );
        assert_eq!(fs::read(&path).unwrap(), b"{\n  \"receipt\": true\n}");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[rstest]
    #[case::serialization(false)]
    #[case::rename(true)]
    fn observed_json_failure_retains_attempted_phase_and_original_destination(
        #[case] rename: bool,
    ) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("receipt.json");
        if rename {
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, b"original").unwrap();
        }
        let mut phases = Vec::new();
        let mut observer = |phase, _, success| phases.push((phase, success));
        let error = if rename {
            write_json_observed(&path, &true, Some(&mut observer)).unwrap_err()
        } else {
            let invalid = std::collections::BTreeMap::from([(vec![1, 2], "invalid JSON key")]);
            write_json_observed(&path, &invalid, Some(&mut observer)).unwrap_err()
        };
        if rename {
            assert_eq!(
                phases,
                [
                    ("serialize", true),
                    ("directory_prepare", true),
                    ("directory_prepare_sync", true),
                    ("file_write", true),
                    ("file_sync", true),
                    ("rename", false),
                ]
            );
            assert!(!error.downcast_ref::<PublicationError>().unwrap().published);
            assert!(error.downcast_ref::<std::io::Error>().is_some());
            assert!(path.is_dir());
        } else {
            assert_eq!(phases, [("serialize", false)]);
            assert!(error.downcast_ref::<serde_json::Error>().is_some());
            assert_eq!(fs::read(&path).unwrap(), b"original");
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn startup_clock_is_monotonic() {
        let before = host_monotonic_ns().expect("host monotonic clock");
        let after = host_monotonic_ns().expect("host monotonic clock");
        assert!(after >= before);
    }

    #[test]
    fn atomic_write_replaces_private_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("record.json");
        Persistence::atomic_write(&path, b"first", 0o600).unwrap();
        Persistence::atomic_write(&path, b"second", 0o600).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn private_json_preserves_previous_contents_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("nested/result.json");
        write_private_json(&path, &serde_json::json!({"state": "completed"})).unwrap();
        let original = fs::read(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let invalid = std::collections::BTreeMap::from([(vec![1, 2], "invalid JSON key")]);
        assert!(write_private_json(&path, &invalid).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);

        let directory = temp.path().join("existing-directory");
        fs::create_dir(&directory).unwrap();
        assert!(write_private_json(&directory, &true).is_err());
        assert!(directory.is_dir());
        assert_eq!(
            fs::read_dir(temp.path()).unwrap().count(),
            2,
            "temporary file leaked"
        );
    }

    #[test]
    fn durable_directory_creation_handles_nested_paths() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("one/two/three");

        Persistence::create_dir_all_durable(&path).unwrap();
        assert!(path.is_dir());
    }
}
