//! Local Image Pack pool usage, mark-and-sweep reclamation and verification.
use super::{
    Handle, PortableCache, Storage, format::Format, format::Version, is_legacy_format_marker,
};
use anyhow::{Context, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Options for local image pool reclamation.
#[derive(Clone, Debug, Default)]
pub struct PoolPruneOptions {
    /// Delete every unreferenced revision and data object, regardless of age.
    /// Requires that no pull, import or build is writing the pool.
    pub all: bool,
    /// Keep unreferenced revisions and objects younger than this duration.
    /// Ignored when `all` is set. The default is 24 hours.
    pub until: Option<Duration>,
    /// Stop deleting unreferenced objects once the pool is at most this size.
    /// Referenced objects are never deleted to satisfy this target.
    pub keep_storage: Option<u64>,
    /// Compute the report without deleting anything.
    pub dry_run: bool,
}

/// Pool bytes and object counts observed before or after reclamation.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PoolUsage {
    /// Local pool format family, absent before the first publication.
    pub format: Option<String>,
    /// Revision directories under `meta/`.
    pub revisions: usize,
    /// Mutable tag HEAD records.
    pub heads: usize,
    /// Content objects under `data/`.
    pub objects: usize,
    /// Bytes occupied by metadata objects and HEAD records.
    pub metadata_bytes: u64,
    /// Bytes occupied by content objects.
    pub data_bytes: u64,
    /// Total bytes occupied by the local pool, including the format marker.
    pub total_bytes: u64,
    /// Catalog and container references supplied to the sweep.
    pub roots: usize,
    /// Files in obsolete writable projections.
    pub projection_files: usize,
    /// Bytes in obsolete writable projections.
    pub projection_bytes: u64,
}

/// Result of a local pool sweep.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PoolPruneReport {
    /// Whether the sweep only computed candidates.
    pub dry_run: bool,
    /// Revision directories inspected.
    pub scanned_revisions: usize,
    /// Revisions kept because a catalog/container root or age protected them.
    pub retained_revisions: usize,
    /// Revision directories eligible for deletion.
    pub candidate_revisions: usize,
    /// Revision directories deleted.
    pub removed_revisions: usize,
    /// HEAD records deleted.
    pub removed_heads: usize,
    /// Interrupted import staging directories reclaimed by the caller.
    pub removed_staging: usize,
    /// Stale writable projection directories reclaimed by the caller.
    pub removed_projections: usize,
    /// Content objects inspected.
    pub scanned_objects: usize,
    /// Content objects deleted.
    pub removed_objects: usize,
    /// Pool bytes before the sweep.
    pub bytes_before: u64,
    /// Pool bytes after the sweep.
    pub bytes_after: u64,
    /// Bytes reclaimed by this sweep, or reclaimable bytes in a dry run.
    pub bytes_removed: u64,
    /// True when referenced data alone exceeds `keep_storage`.
    pub over_quota: bool,
}

/// Result of verifying every reachable object for the supplied roots.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PoolVerifyReport {
    /// Immutable revisions verified.
    pub revisions: usize,
    /// Content objects read and checked.
    pub objects: usize,
    /// Total content bytes read.
    pub bytes: u64,
}

struct Revision {
    handle: Handle,
    path: PathBuf,
    modified: SystemTime,
    bytes: u64,
}

struct Candidate {
    revision: Revision,
    key: (String, String, String),
}

struct Closure {
    data: BTreeMap<String, u64>,
}

fn cache(pool: &Path) -> anyhow::Result<PortableCache> {
    let storage = Storage::Pool(Arc::new(super::super::pool::PoolStorage::open(
        pool.to_owned(),
        false,
    )?));
    Ok(PortableCache::new(storage, None, true))
}

/// Whether the local pool contains the revision named by an immutable handle.
pub(crate) fn contains_handle(pool: &Path, handle: &str) -> anyhow::Result<bool> {
    let handle = Handle::parse(handle)?;
    Ok(pool.join(handle.prefix()).is_dir())
}

fn pool_format(pool: &Path) -> anyhow::Result<Option<(Format, Version)>> {
    let path = pool.join("format.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let marker = fs::read(path).context("read image pool format")?;
    let format = Format::decode(&marker)?;
    let version = if is_legacy_format_marker(&marker)? {
        Version::LegacyV2
    } else {
        Version::ImagePackV1
    };
    Ok(Some((format, version)))
}

fn check_component(value: &str, label: &str) -> anyhow::Result<()> {
    ensure!(
        !value.is_empty()
            && value != "."
            && value != ".."
            && !value.contains('/')
            && value.as_bytes().iter().all(|b| b.is_ascii()),
        "invalid {label} component"
    );
    Ok(())
}

fn check_hex(value: &str, label: &str) -> anyhow::Result<()> {
    ensure!(
        value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid {label}"
    );
    Ok(())
}

fn modified(path: &Path) -> SystemTime {
    fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn entries(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut output = Vec::new();
    for entry in fs::read_dir(path)? {
        output.push(entry?.path());
    }
    output.sort();
    Ok(output)
}

fn tree_bytes(path: &Path) -> anyhow::Result<u64> {
    let mut bytes: u64 = 0;
    walk_files(path, |_, _, metadata| {
        bytes = bytes.saturating_add(metadata.len());
        Ok(())
    })?;
    Ok(bytes)
}

fn revisions(pool: &Path, version: Version) -> anyhow::Result<Vec<Revision>> {
    let mut output = Vec::new();
    for image in entries(&pool.join("meta"))? {
        let image_key = image
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid pool image key")?
            .to_owned();
        check_hex(&image_key, "pool image key")?;
        ensure!(
            fs::symlink_metadata(&image)?.is_dir(),
            "invalid pool image entry"
        );
        for platform in entries(&image.join("platforms"))? {
            let platform_name = platform
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid pool platform")?
                .to_owned();
            check_component(&platform_name, "pool platform")?;
            ensure!(
                fs::symlink_metadata(&platform)?.is_dir(),
                "invalid pool platform entry"
            );
            for revision in entries(&platform.join("revisions"))? {
                let revision_name = revision
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("invalid pool revision")?
                    .to_owned();
                check_hex(&revision_name, "pool revision")?;
                ensure!(
                    fs::symlink_metadata(&revision)?.is_dir(),
                    "invalid pool revision entry"
                );
                ensure!(
                    fs::symlink_metadata(revision.join("COMMIT.json"))?.is_file(),
                    "pool revision has no COMMIT"
                );
                output.push(Revision {
                    bytes: tree_bytes(&revision)?,
                    handle: Handle {
                        version,
                        image_key: image_key.clone(),
                        platform: platform_name.clone(),
                        revision: revision_name,
                    },
                    modified: modified(&revision),
                    path: revision,
                });
            }
        }
    }
    Ok(output)
}

fn closure(cache: &PortableCache, handle: &Handle) -> anyhow::Result<Closure> {
    let image = cache.load(handle)?;
    let data = match Format::from_commit(&image.commit)? {
        Format::V1(_) => image
            .reachable_blobs()?
            .inventory()
            .map(|(key, length)| (key.to_owned(), length))
            .collect(),
        Format::LegacyV2 => image
            .legacy_dependencies(cache)?
            .into_keys()
            .map(|key| (key, 0))
            .collect(),
    };
    Ok(Closure { data })
}

fn walk_files(
    root: &Path,
    mut visit: impl FnMut(&Path, &Path, fs::Metadata) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let child = entry.path();
            let metadata = fs::symlink_metadata(&child)?;
            if metadata.is_dir() {
                pending.push(child);
            } else {
                ensure!(metadata.is_file(), "pool contains a non-file object");
                let relative = child
                    .strip_prefix(root)?
                    .to_str()
                    .context("non-UTF-8 pool object path")?
                    .to_owned();
                visit(&child, Path::new(&relative), metadata)?;
            }
        }
    }
    Ok(())
}

/// Compute local pool usage without changing it.
pub(crate) fn usage(pool: &Path, roots: usize) -> anyhow::Result<PoolUsage> {
    let mut usage = PoolUsage {
        roots,
        ..PoolUsage::default()
    };
    if !pool.try_exists()? {
        return Ok(usage);
    }
    let Some((_, version)) = pool_format(pool)? else {
        return Ok(usage);
    };
    usage.format = Some(
        if version.record() == Version::ImagePackV1.record() {
            "image-pack-v1"
        } else {
            "pvisor-v2"
        }
        .into(),
    );
    usage.revisions = revisions(pool, version)?.len();
    walk_files(&pool.join("meta"), |path, _, metadata| {
        if path.file_name().and_then(|name| name.to_str()) == Some("HEAD.json") {
            usage.heads += 1;
        }
        usage.metadata_bytes = usage.metadata_bytes.saturating_add(metadata.len());
        Ok(())
    })?;
    walk_files(&pool.join("data"), |_, _, metadata| {
        usage.objects += 1;
        usage.data_bytes = usage.data_bytes.saturating_add(metadata.len());
        Ok(())
    })?;
    usage.total_bytes = tree_bytes(pool)?;
    Ok(usage)
}

fn referenced(
    roots: &[String],
    version: Version,
    revisions: &[Revision],
) -> anyhow::Result<BTreeSet<(String, String, String)>> {
    let available: BTreeSet<_> = revisions
        .iter()
        .map(|revision| {
            (
                revision.handle.image_key.clone(),
                revision.handle.platform.clone(),
                revision.handle.revision.clone(),
            )
        })
        .collect();
    let mut marked = BTreeSet::new();
    for root in roots {
        let handle = Handle::parse(root)?;
        if handle.version.record() != version.record() {
            continue;
        }
        ensure!(
            available.contains(&(
                handle.image_key.clone(),
                handle.platform.clone(),
                handle.revision.clone()
            )),
            "referenced revision is missing from the local pool: {root}"
        );
        marked.insert((handle.image_key, handle.platform, handle.revision));
    }
    Ok(marked)
}

fn remove_file_tracking(path: &Path, report: &mut PoolPruneReport) -> anyhow::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    fs::remove_file(path)?;
    report.bytes_removed = report.bytes_removed.saturating_add(metadata.len());
    Ok(())
}

fn remove_revision_tracking(path: &Path, report: &mut PoolPruneReport) -> anyhow::Result<()> {
    let bytes = tree_bytes(path)?;
    fs::remove_dir_all(path)?;
    report.bytes_removed = report.bytes_removed.saturating_add(bytes);
    Ok(())
}

/// Reclaim unreferenced revisions and content objects from a local pool.
///
/// The caller supplies every live catalog/container handle in `roots`. A
/// revision absent from `roots` is deleted only when it is older than the
/// grace period (or `all` is set), so an in-flight publication is not reaped.
/// All retained references are validated before anything is deleted;
/// malformed or corrupt metadata fails closed.
pub(crate) fn prune(
    pool: &Path,
    roots: &[String],
    options: &PoolPruneOptions,
) -> anyhow::Result<PoolPruneReport> {
    let mut report = PoolPruneReport {
        dry_run: options.dry_run,
        ..PoolPruneReport::default()
    };
    if !pool.try_exists()? {
        return Ok(report);
    }
    let Some((_, version)) = pool_format(pool)? else {
        return Ok(report);
    };
    let before = usage(pool, roots.len())?;
    report.bytes_before = before.total_bytes;
    report.scanned_objects = before.objects;
    let revisions = revisions(pool, version)?;
    report.scanned_revisions = revisions.len();
    let marked = referenced(roots, version, &revisions)?;
    let grace = options.until.unwrap_or(DEFAULT_GRACE);
    let cutoff = SystemTime::now()
        .checked_sub(grace)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let old_enough = |time: SystemTime| options.all || time <= cutoff;

    let mut retained = Vec::new();
    let mut candidates = Vec::new();
    for revision in revisions {
        let key = (
            revision.handle.image_key.clone(),
            revision.handle.platform.clone(),
            revision.handle.revision.clone(),
        );
        if marked.contains(&key) || !old_enough(revision.modified) {
            retained.push(revision);
        } else {
            candidates.push(Candidate { revision, key });
        }
    }
    report.retained_revisions = retained.len();
    report.candidate_revisions = candidates.len();

    let mut selected = Vec::new();
    if let Some(keep) = options.keep_storage {
        let mut remaining = report.bytes_before;
        if remaining <= keep {
            candidates.clear();
        } else {
            candidates.sort_by_key(|candidate| candidate.revision.modified);
            for candidate in candidates.drain(..) {
                if remaining <= keep {
                    break;
                }
                remaining = remaining.saturating_sub(candidate.revision.bytes);
                selected.push(candidate);
            }
        }
    } else {
        selected = candidates;
    }
    if options.dry_run {
        selected.sort_by_key(|candidate| candidate.revision.modified);
        for candidate in &selected {
            report.bytes_removed = report
                .bytes_removed
                .saturating_add(candidate.revision.bytes);
        }
        report.removed_revisions = selected.len();
        report.bytes_after = report.bytes_before;
        return Ok(report);
    }

    // Parse every revision that will remain before mutating the pool.
    let cache = cache(pool)?;
    let mut data = BTreeMap::new();
    for revision in &retained {
        let closure = closure(&cache, &revision.handle)
            .with_context(|| format!("validate pool revision {}", revision.handle.encode()))?;
        data.extend(closure.data);
    }
    for (key, length) in &data {
        let path = pool.join(key);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("retained pool object is missing: {key}"))?;
        ensure!(
            metadata.is_file() && (*length == 0 || metadata.len() == *length),
            "retained pool object is invalid: {key}"
        );
    }

    let mut removed = BTreeSet::new();
    for Candidate { revision, key } in selected {
        remove_revision_tracking(&revision.path, &mut report)?;
        report.removed_revisions += 1;
        removed.insert(key);
    }

    let mut pending = vec![pool.join("meta")];
    while let Some(directory) = pending.pop() {
        for entry in entries(&directory)? {
            let metadata = fs::symlink_metadata(&entry)?;
            if metadata.is_dir() {
                pending.push(entry);
                continue;
            }
            if entry.file_name().and_then(|name| name.to_str()) != Some("HEAD.json") {
                continue;
            }
            let platform = entry.parent().context("HEAD has no platform")?;
            let platform_name = platform
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid HEAD platform")?;
            let image = platform
                .parent()
                .and_then(Path::parent)
                .context("HEAD has no image directory")?;
            let image_key = image
                .file_name()
                .and_then(|name| name.to_str())
                .context("invalid HEAD image")?;
            let bytes = fs::read(&entry)?;
            let head = super::decode_head(&bytes, image_key, platform_name)?;
            let revision = head
                .revision
                .strip_prefix("sha256:")
                .unwrap_or(&head.revision);
            let key = (
                image_key.to_owned(),
                platform_name.to_owned(),
                revision.to_owned(),
            );
            if removed.contains(&key) && old_enough(metadata.modified()?) {
                remove_file_tracking(&entry, &mut report)?;
                report.removed_heads += 1;
            }
        }
    }

    let mut objects = Vec::new();
    walk_files(&pool.join("data"), |path, relative, metadata| {
        objects.push((path.to_owned(), relative.to_owned(), metadata));
        Ok(())
    })?;
    for (path, relative, metadata) in objects {
        let key = format!(
            "data/{}",
            relative.to_str().context("non-UTF-8 pool object path")?
        );
        if data.contains_key(&key) || !old_enough(metadata.modified()?) {
            continue;
        }
        remove_file_tracking(&path, &mut report)?;
        report.removed_objects += 1;
    }
    report.bytes_after = usage(pool, roots.len())?.total_bytes;
    report.over_quota = options
        .keep_storage
        .is_some_and(|keep| report.bytes_after > keep);
    Ok(report)
}

pub(crate) fn verify(pool: &Path, roots: &[String]) -> anyhow::Result<PoolVerifyReport> {
    let mut report = PoolVerifyReport::default();
    if !pool.try_exists()? {
        ensure!(roots.is_empty(), "image pool is missing");
        return Ok(report);
    }
    let Some((_, version)) = pool_format(pool)? else {
        ensure!(roots.is_empty(), "image pool is not initialized");
        return Ok(report);
    };
    let revisions = revisions(pool, version)?;
    let marked = referenced(roots, version, &revisions)?;
    let cache = cache(pool)?;
    for revision in revisions {
        let key = (
            revision.handle.image_key.clone(),
            revision.handle.platform.clone(),
            revision.handle.revision.clone(),
        );
        if !marked.contains(&key) {
            continue;
        }
        let image = cache.load(&revision.handle)?;
        match Format::from_commit(&image.commit)? {
            Format::V1(_) => {
                let reachable = image.reachable_blobs()?;
                for (object, length) in reachable.inventory() {
                    let bytes = cache
                        .storage
                        .get(object)?
                        .with_context(|| format!("missing pool object {object}"))?;
                    ensure!(
                        bytes.len() as u64 == length,
                        "pool object length mismatch: {object}"
                    );
                    reachable.verify(object, &bytes)?;
                    report.objects += 1;
                    report.bytes = report.bytes.saturating_add(bytes.len() as u64);
                }
            }
            Format::LegacyV2 => {
                for (object, dependency) in image.legacy_dependencies(&cache)? {
                    let bytes = cache
                        .storage
                        .get(&object)?
                        .with_context(|| format!("missing pool object {object}"))?;
                    dependency.verify(&bytes)?;
                    report.objects += 1;
                    report.bytes = report.bytes.saturating_add(bytes.len() as u64);
                }
            }
        }
        report.revisions += 1;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::cache::publish_local_image;
    use crate::image::oci::{ImageStore, PreparedImage};
    use std::collections::BTreeMap;

    fn publish(pool: &Path, source: &ImageStore, reference: &str, byte: u8, body: &[u8]) -> String {
        let digest = format!("sha256:{}", (byte as char).to_string().repeat(64));
        let rootfs = source.root.join("rootfs-v3/sha256").join(&digest[7..]);
        fs::create_dir_all(&rootfs).unwrap();
        fs::write(rootfs.join("file"), body).unwrap();
        publish_local_image(
            pool,
            source,
            &PreparedImage {
                rootfs,
                digest,
                env: BTreeMap::new(),
                entrypoint: vec![],
                cmd: vec![],
            },
            reference,
            "amd64",
        )
        .unwrap()
    }

    fn fixture() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        ImageStore,
        String,
        String,
    ) {
        let temporary = tempfile::tempdir().unwrap();
        let source = ImageStore::new(Some(temporary.path().join("source"))).unwrap();
        let pool = temporary.path().join("pool");
        let keep = publish(&pool, &source, "example:keep", b'a', b"keep");
        let stale = publish(&pool, &source, "example:stale", b'b', b"stale");
        (temporary, pool, source, keep, stale)
    }

    #[test]
    fn sweep_removes_only_unreferenced_revisions_and_their_objects() {
        let (_temporary, pool, _source, keep, stale) = fixture();
        let before = usage(&pool, 1).unwrap();
        assert_eq!(before.format.as_deref(), Some("image-pack-v1"));
        assert_eq!(before.revisions, 2);
        assert_eq!(before.heads, 2);

        let report = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                ..PoolPruneOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.removed_revisions, 1);
        assert_eq!(report.removed_heads, 1);
        assert!(report.removed_objects >= 1);
        let after = usage(&pool, 1).unwrap();
        assert_eq!(after.revisions, 1);
        assert_eq!(after.heads, 1);
        assert!(after.total_bytes < before.total_bytes);
        verify(&pool, std::slice::from_ref(&keep)).unwrap();

        // The removed handle is no longer addressable through the pool.
        assert!(!contains_handle(&pool, &stale).unwrap());
        assert!(contains_handle(&pool, &keep).unwrap());
    }

    #[test]
    fn dry_run_and_keep_storage_do_not_delete_referenced_data() {
        let (_temporary, pool, _source, keep, stale) = fixture();
        let before = usage(&pool, 1).unwrap();
        let dry = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                dry_run: true,
                ..PoolPruneOptions::default()
            },
        )
        .unwrap();
        assert_eq!(dry.removed_revisions, 1);
        assert_eq!(usage(&pool, 1).unwrap().revisions, 2);

        let kept = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                keep_storage: Some(before.total_bytes),
                ..PoolPruneOptions::default()
            },
        )
        .unwrap();
        assert_eq!(kept.removed_revisions, 0);
        assert_eq!(usage(&pool, 1).unwrap().revisions, 2);

        let tiny = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                keep_storage: Some(0),
                ..PoolPruneOptions::default()
            },
        )
        .unwrap();
        assert!(tiny.over_quota);
        assert_eq!(tiny.removed_revisions, 1);
        assert!(!contains_handle(&pool, &stale).unwrap());
    }

    #[test]
    fn fresh_unreferenced_revisions_are_protected_by_grace() {
        let (_temporary, pool, _source, keep, stale) = fixture();
        let report = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                until: Some(Duration::from_secs(24 * 60 * 60)),
                ..PoolPruneOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.removed_revisions, 0);
        assert!(contains_handle(&pool, &stale).unwrap());
    }

    #[test]
    fn corrupt_referenced_revision_fails_before_any_deletion() {
        let (_temporary, pool, _source, keep, stale) = fixture();
        let root = pool.join(Handle::parse(&keep).unwrap().prefix());
        let data = root.join("manifest.json");
        let mut bytes = fs::read(&data).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&data, bytes).unwrap();
        let before = usage(&pool, 1).unwrap();
        let error = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                ..PoolPruneOptions::default()
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("validate pool revision"));
        assert_eq!(usage(&pool, 1).unwrap().total_bytes, before.total_bytes);
        assert!(contains_handle(&pool, &stale).unwrap());
    }

    #[test]
    fn missing_referenced_object_fails_before_any_deletion() {
        let (_temporary, pool, _source, keep, stale) = fixture();
        let cache = cache(&pool).unwrap();
        let closure = closure(&cache, &Handle::parse(&keep).unwrap()).unwrap();
        let object = closure.data.keys().next().unwrap();
        fs::remove_file(pool.join(object)).unwrap();
        let error = prune(
            &pool,
            std::slice::from_ref(&keep),
            &PoolPruneOptions {
                all: true,
                ..PoolPruneOptions::default()
            },
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("retained pool object"));
        assert!(contains_handle(&pool, &stale).unwrap());
        assert!(verify(&pool, std::slice::from_ref(&keep)).is_err());
    }

    #[test]
    fn missing_referenced_revision_fails_closed() {
        let (_temporary, pool, _source, _keep, _stale) = fixture();
        let missing = format!(
            "pvisor-image-pack:v1:{}:linux/amd64:{}",
            "c".repeat(64),
            "d".repeat(64)
        );
        assert!(prune(&pool, &[missing], &PoolPruneOptions::default()).is_err());
    }
}
