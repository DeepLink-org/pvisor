use crate::api::{DurableFiles, Persistence};
use anyhow::Context as _;
use std::{fs::OpenOptions, io::Write, os::unix::fs::PermissionsExt, path::Path};

impl DurableFiles for Persistence {
    fn sync_directory(path: &Path) -> anyhow::Result<()> {
        std::fs::File::open(path)?
            .sync_all()
            .with_context(|| format!("sync directory {}", path.display()))
    }

    /// Create a directory tree and sync every newly created directory entry.
    fn create_dir_all_durable(path: &Path) -> anyhow::Result<()> {
        create_dir_all_durable_using(path, Self::sync_directory)
    }

    /// Atomically replace a file after syncing both its contents and parent directory.
    fn atomic_write(path: &Path, contents: &[u8], mode: u32) -> anyhow::Result<()> {
        Self::atomic_write_observed(path, contents, mode, |_, _, _| {})
    }

    /// Report completed persistence steps without depending on a logging frontend.
    /// Durations exclude observer work; observers run after the write/cleanup finishes.
    /// A failed step is reported too, and the original I/O error is preserved.
    fn atomic_write_observed(
        path: &Path,
        contents: &[u8],
        mode: u32,
        mut observe: impl FnMut(&'static str, std::time::Duration, bool),
    ) -> anyhow::Result<()> {
        atomic_write_using(path, contents, mode, &mut observe, |_| Ok(()))
    }
}

type Timing = (&'static str, std::time::Duration, bool);

/// A synced temporary file waiting to replace its destination atomically.
/// Dropping the preparation clears the unpublished temporary file.
pub struct PreparedAtomicWrite {
    parent: std::path::PathBuf,
    path: std::path::PathBuf,
    temporary: std::path::PathBuf,
    owns_temporary: bool,
}

impl Drop for PreparedAtomicWrite {
    fn drop(&mut self) {
        if self.owns_temporary {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}

impl PreparedAtomicWrite {
    /// Replace the destination, sync the parent, and report attempted phases.
    pub fn commit_observed(
        self,
        mut observe: impl FnMut(&'static str, std::time::Duration, bool),
    ) -> anyhow::Result<()> {
        let mut timings = Vec::with_capacity(2);
        let result = self.commit_using(&mut timings, &mut |_| Ok(()));
        for (phase, elapsed, success) in timings {
            observe(phase, elapsed, success);
        }
        result
    }

    fn commit_using(
        mut self,
        timings: &mut Vec<Timing>,
        before: &mut impl FnMut(&'static str) -> std::io::Result<()>,
    ) -> anyhow::Result<()> {
        write_step(timings, before, "rename", || {
            std::fs::rename(&self.temporary, &self.path).with_context(|| {
                format!(
                    "replace {} with {}",
                    self.path.display(),
                    self.temporary.display()
                )
            })
        })?;
        self.owns_temporary = false;
        write_step(timings, before, "directory_sync", || {
            Persistence::sync_directory(&self.parent)
        })
    }
}

impl Persistence {
    /// Stage and sync a replacement in an existing parent, keeping the destination
    /// visible until the returned file is committed.
    pub fn prepare_atomic_write_observed(
        path: &Path,
        contents: &[u8],
        mode: u32,
        mut observe: impl FnMut(&'static str, std::time::Duration, bool),
    ) -> anyhow::Result<PreparedAtomicWrite> {
        let mut timings = Vec::with_capacity(4);
        let result =
            prepare_atomic_write_using(path, contents, mode, false, &mut timings, &mut |_| Ok(()));
        for (phase, elapsed, success) in timings {
            observe(phase, elapsed, success);
        }
        result
    }
}

fn write_step<T>(
    timings: &mut Vec<Timing>,
    before: &mut impl FnMut(&'static str) -> std::io::Result<()>,
    phase: &'static str,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let start = std::time::Instant::now();
    let result = before(phase)
        .map_err(anyhow::Error::from)
        .and_then(|()| operation());
    timings.push((phase, start.elapsed(), result.is_ok()));
    result
}

fn prepare_atomic_write_using(
    path: &Path,
    contents: &[u8],
    mode: u32,
    create_parent: bool,
    timings: &mut Vec<Timing>,
    before: &mut impl FnMut(&'static str) -> std::io::Result<()>,
) -> anyhow::Result<PreparedAtomicWrite> {
    use std::fs;
    use std::time::Instant;

    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", path.display()))?;
    // An empty parent denotes cwd but is not a path for the durability barrier.
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    if create_parent {
        let start = Instant::now();
        let mut directory_sync = std::time::Duration::ZERO;
        let prepared = create_dir_all_durable_using(parent, |directory| {
            let start = Instant::now();
            let result = Persistence::sync_directory(directory);
            directory_sync += start.elapsed();
            result
        });
        timings.push((
            "directory_prepare",
            start.elapsed().saturating_sub(directory_sync),
            prepared.is_ok(),
        ));
        timings.push(("directory_prepare_sync", directory_sync, prepared.is_ok()));
        prepared?;
    }

    let mut staged = PreparedAtomicWrite {
        parent: parent.to_owned(),
        path: path.to_owned(),
        // Keep the temporary basename independent of the destination's length.
        temporary: parent.join(format!(".pvisor.{}.tmp", uuid::Uuid::new_v4())),
        owns_temporary: false,
    };
    let file = write_step(timings, before, "file_write", || {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged.temporary)
            .with_context(|| format!("create temporary file {}", staged.temporary.display()))?;
        staged.owns_temporary = true;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(contents)?;
        Ok(file)
    })?;
    write_step(timings, before, "file_sync", || {
        file.sync_all()
            .with_context(|| format!("sync temporary file {}", staged.temporary.display()))
    })?;
    Ok(staged)
}

fn atomic_write_using(
    path: &Path,
    contents: &[u8],
    mode: u32,
    mut observe: impl FnMut(&'static str, std::time::Duration, bool),
    mut before: impl FnMut(&'static str) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let mut timings = Vec::with_capacity(6);
    let result = (|| {
        prepare_atomic_write_using(path, contents, mode, true, &mut timings, &mut before)?
            .commit_using(&mut timings, &mut before)
    })();
    for (phase, elapsed, success) in timings {
        observe(phase, elapsed, success);
    }
    result
}

fn create_dir_all_durable_using(
    path: &Path,
    mut sync: impl FnMut(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = path;
    while !cursor.exists() {
        missing.push(cursor.to_path_buf());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        cursor = parent;
    }
    std::fs::create_dir_all(path)
        .with_context(|| format!("create directory tree {}", path.display()))?;
    if let Some(first) = missing.last() {
        let parent = first
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        sync(parent)?;
    }
    // All entries exist before syncing. Each intermediate directory sync also
    // commits its child entry, so repeating it as the next parent is redundant.
    for directory in missing.iter().rev() {
        sync(directory)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn staged_write_preserves_visible_state_until_commit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("record");
        std::fs::write(&path, b"old").unwrap();
        let mut steps = Vec::new();
        let staged =
            Persistence::prepare_atomic_write_observed(&path, b"new", 0o600, |name, _, done| {
                steps.push((name, done))
            })
            .unwrap();
        assert_eq!(steps, [("file_write", true), ("file_sync", true)]);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        staged
            .commit_observed(|name, _, done| steps.push((name, done)))
            .unwrap();
        assert_eq!(steps[2..], [("rename", true), ("directory_sync", true)]);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        let discarded =
            Persistence::prepare_atomic_write_observed(&path, b"discarded", 0o600, |_, _, _| {})
                .unwrap();
        drop(discarded);
        assert_eq!(root.path().read_dir().unwrap().count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn abandoned_parent_is_not_recreated_during_staging() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("removed");
        let result = Persistence::prepare_atomic_write_observed(
            &parent.join("record"),
            b"new",
            0o600,
            |_, _, _| {},
        );
        assert!(result.is_err());
        assert!(!parent.exists());
    }

    use super::*;
    #[test]
    fn atomic_publication_faults_preserve_old_or_complete_new_bytes() {
        for phase in ["file_sync", "rename", "directory_sync"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("record");
            Persistence::atomic_write(&path, b"old", 0o600).unwrap();
            let mut observed = Vec::new();
            let mut hits = 0;
            let error = atomic_write_using(
                &path,
                b"new",
                0o600,
                |step, _, ok| observed.push((step, ok)),
                |step| {
                    if step == phase {
                        hits += 1;
                        Err(std::io::Error::from_raw_os_error(libc::EIO))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
            assert_eq!(hits, 1);
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EIO)
            );
            assert_eq!(observed.last(), Some(&(phase, false)));
            assert_eq!(
                std::fs::read(&path).unwrap(),
                if phase == "directory_sync" {
                    b"new"
                } else {
                    b"old"
                }
            );
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
            Persistence::atomic_write(&path, b"new", 0o600).unwrap();
            assert_eq!(std::fs::read(path).unwrap(), b"new");
        }
    }

    #[test]
    fn observed_atomic_write_reports_steps_and_failed_rename_without_leaking_tempfiles() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("new/record.json");
        let mut steps = Vec::new();
        Persistence::atomic_write_observed(&path, b"record", 0o600, |phase, _, ok| {
            steps.push((phase, ok))
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"record");
        assert_eq!(
            steps,
            vec![
                ("directory_prepare", true),
                ("directory_prepare_sync", true),
                ("file_write", true),
                ("file_sync", true),
                ("rename", true),
                ("directory_sync", true)
            ]
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let directory = root.path().join("destination");
        std::fs::create_dir(&directory).unwrap();
        steps.clear();
        assert!(
            Persistence::atomic_write_observed(&directory, b"record", 0o600, |phase, _, ok| steps
                .push((phase, ok)))
            .is_err()
        );
        assert_eq!(steps.last(), Some(&("rename", false)));
        assert!(std::fs::read_dir(root.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn directory_barriers_cover_each_entry_once_and_propagate_failure() {
        let root = tempfile::tempdir().unwrap();
        let leaf = root.path().join("a/b/c");
        let mut synced = Vec::new();
        create_dir_all_durable_using(&leaf, |path| {
            synced.push(path.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(leaf.is_dir());
        assert_eq!(
            synced,
            vec![
                root.path().to_path_buf(),
                root.path().join("a"),
                root.path().join("a/b"),
                leaf.clone()
            ]
        );
        synced.clear();
        create_dir_all_durable_using(&leaf, |path| {
            synced.push(path.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(synced.is_empty());
        let mut calls = 0;
        assert!(
            create_dir_all_durable_using(&root.path().join("other/child"), |_| {
                calls += 1;
                anyhow::bail!("injected directory sync failure")
            })
            .is_err()
        );
        assert_eq!(calls, 1);
    }
}
