//! Internal filesystem/S3 object API and pinned read-only socket metadata adapter.
use anyhow::{Context, ensure};
use object_store::{GetOptions, GetRange, ObjectStore, PutMode, PutOptions, UpdateVersion};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const VERIFY_BUFFER_BYTES: usize = 64 * 1024;
pub(super) const MAX_OBJECT: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(crate) enum Storage {
    Filesystem(PathBuf),
    Pool(Arc<super::pool::PoolStorage>),
    S3(Arc<S3>),
    OpenDal(Arc<super::opendal_store::Remote>),
    Http(Arc<super::http::Http>),
    Mirrors(Arc<super::mirrors::Mirrors>),
    Metadata(Arc<MetadataStorage>),
}

/// Internal read-only adapter; neither arbitrary keys nor mutations reach its client.
pub(crate) struct MetadataStorage {
    client: Arc<super::CacheClient>,
    handle: String,
    prefix: String,
}

impl MetadataStorage {
    fn read(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        limit: usize,
    ) -> anyhow::Result<Option<StoredObject>> {
        let name = key
            .strip_prefix(&self.prefix)
            .context("metadata key belongs to another handle")?;
        ensure!(
            super::portable::metadata_object_name(name),
            "invalid metadata object name"
        );
        let (offset, length) = if let Some(range) = range {
            ensure!(
                range.end > range.start && range.end - range.start <= super::MAX_READ as u64,
                "invalid metadata range"
            );
            (range.start, (range.end - range.start) as u32)
        } else {
            ensure!(
                matches!(
                    name,
                    "COMMIT.json" | "manifest.json" | "config.json" | "root.bin"
                ),
                "whole binary metadata reads are forbidden"
            );
            (0, limit.min(super::portable::MAX_CONTROL) as u32)
        };
        let (response, bytes) = match self.client.request(super::Request::Metadata {
            handle: self.handle.clone(),
            object_name: name.into(),
            offset,
            length,
        }) {
            Ok(result) => result,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let super::Response::Data {
            length: received,
            sha256,
        } = response
        else {
            anyhow::bail!("expected metadata data response");
        };
        ensure!(
            received <= length && bytes.len() == received as usize && super::hash(&bytes) == sha256,
            "invalid metadata data body"
        );
        // No CAS token is available or needed: this adapter rejects every write.
        Ok(Some(StoredObject {
            bytes,
            version: UpdateVersion {
                e_tag: None,
                version: None,
            },
        }))
    }
}

impl Storage {
    pub(super) fn mirrors(locations: &[String]) -> anyhow::Result<Self> {
        Ok(Self::Mirrors(Arc::new(super::mirrors::Mirrors::new(
            locations,
        )?)))
    }

    pub(super) fn verified(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        limit: usize,
        mut valid: impl FnMut(&[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<u8>> {
        validate_key(key)?;
        if let Some(range) = &range {
            ensure!(
                range.end > range.start && range.end - range.start <= limit as u64,
                "invalid verified range"
            );
        }
        if let Self::Mirrors(mirrors) = self {
            return Ok(mirrors.read(key, range, limit, valid)?.bytes);
        }
        let object = self
            .read(key, range, limit)?
            .context("missing verified repository object")?;
        valid(&object.bytes)?;
        Ok(object.bytes)
    }

    pub(super) fn read_timed(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        limit: usize,
        budget: std::time::Duration,
    ) -> anyhow::Result<Option<StoredObject>> {
        validate_key(key)?;
        if let Some(range) = &range {
            ensure!(
                range.end > range.start && range.end - range.start <= limit as u64,
                "invalid timed range"
            );
        }
        match self {
            Self::Http(http) => http.read_timed(key, range, limit, budget),
            Self::OpenDal(remote) => remote.read(key, range, limit, Some(budget)),
            Self::S3(s3) => s3.request_timed(
                key,
                if range.is_none() && limit != MAX_OBJECT {
                    Operation::GetBounded(limit)
                } else {
                    Operation::Get(range)
                },
                budget,
            ),
            _ => self.read(key, range, limit),
        }
    }
    /// Pin an immutable revision without I/O. Only whitelisted metadata reads
    /// are supported; valid writes and CAS fail with PermissionDenied.
    pub(super) fn metadata(
        client: Arc<super::CacheClient>,
        handle: String,
    ) -> anyhow::Result<Self> {
        let prefix = format!("{}/", super::portable::metadata_prefix(&handle)?);
        Ok(Self::Metadata(Arc::new(MetadataStorage {
            client,
            handle,
            prefix,
        })))
    }
    pub(crate) fn filesystem(root: PathBuf, create: bool) -> anyhow::Result<Self> {
        ensure!(
            root.is_absolute(),
            "filesystem cache location must be absolute"
        );
        if create {
            let mut missing = Vec::new();
            for directory in root.ancestors() {
                if directory.try_exists()? {
                    break;
                }
                missing.push(directory);
            }
            fs::create_dir_all(&root)?;
            for directory in missing {
                let parent = directory.parent().context("cache root has no parent")?;
                fs::File::open(parent)?.sync_all()?;
            }
        }
        let root = root.canonicalize()?;
        Ok(Self::Filesystem(root))
    }
    pub(crate) fn s3(location: &str) -> anyhow::Result<Self> {
        let (bucket, prefix) = s3_location(location)?;
        let store = object_store::aws::AmazonS3Builder::from_env()
            .with_bucket_name(bucket)
            .with_retry(object_store::RetryConfig {
                max_retries: 1,
                retry_timeout: std::time::Duration::from_secs(30),
                ..Default::default()
            })
            .with_config(
                object_store::aws::AmazonS3ConfigKey::Client(
                    object_store::ClientConfigKey::Timeout,
                ),
                "30s",
            )
            .with_config(
                object_store::aws::AmazonS3ConfigKey::Client(
                    object_store::ClientConfigKey::ConnectTimeout,
                ),
                "5s",
            )
            .build()
            .context("configure S3 cache")?;
        Ok(Self::S3(Arc::new(S3::new(Arc::new(store), prefix.into())?)))
    }

    pub(super) fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.get_versioned(key)?.map(|object| object.bytes))
    }

    /// Reuse only exact existing bytes. Read back create conflicts or a lost
    /// acknowledgement; immutable repository data is never overwritten.
    pub(super) fn put_verified(&self, key: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        if self.is_local() {
            self.put(key, bytes.clone(), true)?;
            ensure!(
                self.matches_bytes(key, &bytes)?,
                "immutable repository object differs: {key}"
            );
            return Ok(());
        }
        if let Some(existing) = self.read(key, None, bytes.len())? {
            ensure!(
                existing.bytes == bytes,
                "immutable repository object differs: {key}"
            );
            return Ok(());
        }
        match self.write(key, bytes.clone(), PutMode::Create) {
            Ok(()) => Ok(()),
            Err(error) => {
                if self
                    .read(key, None, bytes.len())?
                    .as_ref()
                    .map(|v| v.bytes.as_slice())
                    == Some(bytes.as_slice())
                {
                    Ok(())
                } else {
                    Err(error.context("immutable publication was not confirmed"))
                }
            }
        }
    }
    pub(super) fn is_local(&self) -> bool {
        matches!(self, Self::Pool(_) | Self::Filesystem(_))
    }

    pub(super) fn matches_bytes(&self, key: &str, expected: &[u8]) -> anyhow::Result<bool> {
        let Some(found) = self.read(key, None, MAX_OBJECT)? else {
            return Ok(false);
        };
        Ok(found.bytes == expected)
    }

    pub(super) fn get_versioned(&self, key: &str) -> anyhow::Result<Option<StoredObject>> {
        self.read_versioned(key, None, MAX_OBJECT)
    }

    /// Read an object with a conditional-write token. Content reads never need
    /// one, so only this path hashes local bytes; remote backends keep the
    /// token returned by the service.
    pub(super) fn read_versioned(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        limit: usize,
    ) -> anyhow::Result<Option<StoredObject>> {
        validate_key(key)?;
        if let Some(range) = &range {
            ensure!(
                range.end > range.start && range.end - range.start <= limit as u64,
                "invalid versioned range"
            );
        }
        match self {
            Self::Filesystem(_) | Self::Pool(_) => {
                let Some(mut object) = self.read(key, range, limit)? else {
                    return Ok(None);
                };
                if object.version.e_tag.is_none() {
                    object.version.e_tag = Some(super::hash(&object.bytes));
                }
                Ok(Some(object))
            }
            Self::Mirrors(mirrors) => mirrors.read_versioned(key, range, limit),
            _ => self.read(key, range, limit),
        }
    }

    pub(super) fn range(&self, key: &str, range: Range<u64>) -> anyhow::Result<Vec<u8>> {
        ensure!(
            range.end > range.start && range.end - range.start <= MAX_OBJECT as u64,
            "invalid cache range"
        );
        let expected = (range.end - range.start) as usize;
        let object = self
            .read(key, Some(range), MAX_OBJECT)?
            .context("missing cache object")?;
        ensure!(object.bytes.len() == expected, "truncated cache range");
        Ok(object.bytes)
    }
    pub(super) fn read(
        &self,
        key: &str,
        range: Option<Range<u64>>,
        limit: usize,
    ) -> anyhow::Result<Option<StoredObject>> {
        validate_key(key)?;
        match self {
            Self::Pool(pool) => pool.read(key, range, limit),
            Self::Mirrors(mirrors) => Ok(Some(mirrors.read(key, range, limit, |_| Ok(()))?)),
            Self::Http(http) => http.read(key, range, limit),
            Self::Metadata(metadata) => metadata.read(key, range, limit),
            Self::OpenDal(remote) => remote.read(key, range, limit, None),
            Self::S3(s3) => s3.request(
                key,
                if range.is_none() && limit != MAX_OBJECT {
                    Operation::GetBounded(limit)
                } else {
                    Operation::Get(range)
                },
            ),
            Self::Filesystem(root) => {
                let path = confined(root, key, false)?;
                let mut file = match OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&path)
                {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error.into()),
                };
                ensure!(
                    file.metadata()?.is_file(),
                    "cache object is not a regular file"
                );
                let length = if let Some(range) = range {
                    ensure!(range.end <= file.metadata()?.len(), "truncated cache range");
                    file.seek(SeekFrom::Start(range.start))?;
                    range.end - range.start
                } else {
                    file.metadata()?.len()
                };
                ensure!(length <= limit as u64, "cache object exceeds size limit");
                let mut bytes = Vec::with_capacity(length as usize);
                file.take(length).read_to_end(&mut bytes)?;
                // A range read must not include the following byte.
                bytes.truncate(length as usize);
                ensure!(bytes.len() == length as usize, "truncated cache object");
                Ok(Some(StoredObject {
                    bytes,
                    version: UpdateVersion {
                        e_tag: None,
                        version: None,
                    },
                }))
            }
        }
    }
    pub(super) fn put(&self, key: &str, bytes: Vec<u8>, immutable: bool) -> anyhow::Result<()> {
        let result = self.write(
            key,
            bytes,
            if immutable {
                PutMode::Create
            } else {
                PutMode::Overwrite
            },
        );
        match result {
            Err(error) if immutable && is_conflict(&error) => Ok(()),
            result => result,
        }
    }
    /// Verify the installed content even if another publisher wins creation.
    pub(super) fn put_local_blob(
        &self,
        key: &str,
        length: u64,
        digest: &[u8; 32],
        directories: Option<&std::sync::Mutex<std::collections::BTreeSet<PathBuf>>>,
        stage: impl FnOnce(&mut fs::File) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use sha2::{Digest as _, Sha256};
        validate_key(key)?;
        ensure!(
            length <= MAX_OBJECT as u64,
            "cache object exceeds size limit"
        );
        let Self::Filesystem(root) = self else {
            anyhow::bail!("streaming publication requires filesystem storage");
        };
        let target = confined(root, key, true)?;
        match write_immutable(root, &target, directories, stage) {
            Err(error) if is_conflict(&error) => (),
            result => result?,
        }
        let file = open_regular(&confined(root, key, false)?)?;
        let mut hash = Sha256::new();
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::with_capacity(VERIFY_BUFFER_BYTES, file.take(length + 1));
        let mut count = 0;
        loop {
            let bytes = reader.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            hash.update(bytes);
            let chunk = bytes.len();
            reader.consume(chunk);
            count += chunk as u64;
        }
        ensure!(
            count == length && <[u8; 32]>::from(hash.finalize()) == *digest,
            "immutable cache object digest mismatch; repair requires administrative action"
        );
        Ok(())
    }

    pub(crate) fn compare_and_swap(
        &self,
        key: &str,
        bytes: Vec<u8>,
        expected: Option<UpdateVersion>,
    ) -> anyhow::Result<()> {
        self.write(
            key,
            bytes,
            expected.map(PutMode::Update).unwrap_or(PutMode::Create),
        )
    }
    pub(super) fn write(&self, key: &str, bytes: Vec<u8>, mode: PutMode) -> anyhow::Result<()> {
        validate_key(key)?;
        ensure!(bytes.len() <= MAX_OBJECT, "cache object exceeds size limit");
        match self {
            Self::Pool(pool) => return pool.write(key, bytes, mode),
            Self::Metadata(_) | Self::Http(_) | Self::Mirrors(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "immutable remote storage is read-only",
                )
                .into());
            }
            Self::S3(s3) => {
                s3.request(key, Operation::Put(bytes, mode))?;
            }
            Self::OpenDal(remote) => remote.write(key, bytes, mode)?,
            Self::Filesystem(root) => {
                let target = confined(root, key, true)?;
                let parent = target.parent().context("object requires parent")?;
                if mode == PutMode::Create {
                    return write_immutable(
                        root,
                        &target,
                        None,
                        |file| Ok(file.write_all(&bytes)?),
                    );
                }

                // Keep the lock file permanently: unlinking it would allow two
                // processes to lock different inodes for the same HEAD.
                let lock = OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(parent.join(format!(
                        ".{}.lock",
                        target.file_name().unwrap().to_string_lossy()
                    )))?;
                ensure!(
                    lock.metadata()?.is_file(),
                    "cache lock is not a regular file"
                );
                fs2::FileExt::lock_exclusive(&lock)?;
                match &mode {
                    PutMode::Create => {
                        if fs::symlink_metadata(&target).is_ok() {
                            return Err(conflict());
                        }
                    }
                    PutMode::Update(version) => {
                        let current = self.get_versioned(key)?;
                        if current.as_ref().map(|v| &v.version) != Some(version) {
                            return Err(conflict());
                        }
                    }
                    PutMode::Overwrite => {}
                }
                let mut staging = tempfile::NamedTempFile::new_in(parent)?;
                staging.write_all(&bytes)?;
                staging.as_file().sync_all()?;
                staging.persist(&target).map_err(|e| e.error)?;
                object_directory_barrier(root, parent, None)?;
            }
        }
        Ok(())
    }
}

// The batch owns this set until all writers have joined. No drop-time commit:
// errors leave unreachable objects but cannot advance an image HEAD.
fn object_directory_barrier(
    root: &Path,
    parent: &Path,
    directories: Option<&std::sync::Mutex<std::collections::BTreeSet<PathBuf>>>,
) -> anyhow::Result<()> {
    ensure!(parent.starts_with(root), "object escaped pool root");
    // Persist all newly linkable directory entries before publishing a dependent HEAD.
    let paths = parent
        .ancestors()
        .take_while(|path| path.starts_with(root))
        .chain(root.parent());
    if let Some(directories) = directories {
        directories
            .lock()
            .unwrap()
            .extend(paths.map(Path::to_owned));
    } else {
        #[cfg(test)]
        if FAIL_OBJECT_DIRECTORY_SYNC.with(|fail| fail.replace(false)) {
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        for path in paths {
            fs::File::open(path)?.sync_all()?;
        }
    }
    Ok(())
}

fn open_regular(path: &Path) -> anyhow::Result<fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "cache object is not a regular file"
    );
    Ok(file)
}

fn write_immutable(
    root: &Path,
    target: &Path,
    directories: Option<&std::sync::Mutex<std::collections::BTreeSet<PathBuf>>>,
    stage: impl FnOnce(&mut fs::File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let parent = target.parent().context("object requires parent")?;
    let open_existing = || -> anyhow::Result<()> {
        let existing = open_regular(target)?;
        existing.sync_all()?;
        object_directory_barrier(root, parent, directories)
    };
    match fs::symlink_metadata(target) {
        Ok(_) => {
            open_existing()?;
            return Err(conflict());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Keep the open errno visible to the publisher's descriptor-pressure retry.
    let mut staging = tempfile::Builder::new()
        .make_in(parent, |path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        })
        .with_context(|| format!("cannot stage immutable object in {}", parent.display()))?;
    stage(staging.as_file_mut())?;
    staging.as_file().sync_all()?;
    match staging.persist_noclobber(target) {
        Ok(_) => object_directory_barrier(root, parent, directories),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Independently drain a racing winner before a dependent HEAD commits.
            open_existing()?;
            Err(conflict())
        }
        Err(e) => Err(e.error.into()),
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_BATCH_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_OBJECT_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn flush_object_directories(
    directories: &std::sync::Mutex<std::collections::BTreeSet<PathBuf>>,
) -> anyhow::Result<usize> {
    #[cfg(test)]
    if FAIL_BATCH_DIRECTORY_SYNC.with(|fail| fail.get()) {
        return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
    }
    let directories = directories.lock().unwrap();
    let mut paths = directories.iter().collect::<Vec<_>>();
    paths.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for path in &paths {
        fs::File::open(path)?.sync_all()?;
    }
    Ok(paths.len())
}

pub(crate) fn s3_location(location: &str) -> anyhow::Result<(&str, &str)> {
    let remainder = location
        .strip_prefix("s3://")
        .context("expected s3://BUCKET/PREFIX")?;
    let (bucket, prefix) = remainder.split_once('/').unwrap_or((remainder, ""));
    ensure!(
        !bucket.is_empty()
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
            && !bucket.starts_with('.')
            && !bucket.ends_with('.'),
        "invalid S3 bucket"
    );
    let prefix = prefix.trim_end_matches('/');
    if !prefix.is_empty() {
        validate_key(prefix)?;
    }
    Ok((bucket, prefix))
}

pub(crate) fn validate_key(key: &str) -> anyhow::Result<()> {
    ensure!(
        !key.is_empty()
            && key.split('/').all(|part| !part.is_empty()
                && part != "."
                && part != ".."
                && !part.contains(['\\', '\0', '?', '#', '%'])),
        "invalid cache object key"
    );
    Ok(())
}
fn confined(root: &Path, key: &str, create: bool) -> anyhow::Result<PathBuf> {
    let mut path = root.to_path_buf();
    let parts: Vec<_> = key.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        path.push(part);
        if create {
            match fs::create_dir(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "cache object parent is not a directory"
            ),
            Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(path.join(parts[parts.len() - 1]));
            }
            Err(error) => return Err(error.into()),
        }
    }
    path.push(parts[parts.len() - 1]);
    Ok(path)
}

// Own the async runtime on a separate host thread. Blocking cache callers may
// already be in a Tokio context; creating/dropping or block_on there would panic.
pub(super) struct StoredObject {
    pub(super) bytes: Vec<u8>,
    pub(super) version: UpdateVersion,
}
pub(super) enum Operation {
    Get(Option<Range<u64>>),
    GetBounded(usize),
    Put(Vec<u8>, PutMode),
}
#[derive(Debug, thiserror::Error)]
#[error("cache publication conflict: HEAD changed or object already exists")]
struct Conflict;
pub(super) fn conflict() -> anyhow::Error {
    Conflict.into()
}
pub(crate) fn is_conflict(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Conflict>().is_some()
}
pub(crate) struct S3 {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    runtime: Arc<super::s3_runtime::Runtime>,
}
impl S3 {
    pub(crate) fn new(store: Arc<dyn ObjectStore>, prefix: String) -> anyhow::Result<Self> {
        Ok(Self {
            store,
            prefix,
            runtime: super::s3_runtime::Runtime::shared()?,
        })
    }
    fn request(&self, key: &str, operation: Operation) -> anyhow::Result<Option<StoredObject>> {
        self.request_timed(key, operation, std::time::Duration::from_secs(35))
    }
    fn request_timed(
        &self,
        key: &str,
        operation: Operation,
        budget: std::time::Duration,
    ) -> anyhow::Result<Option<StoredObject>> {
        let key = if self.prefix.is_empty() {
            key.into()
        } else {
            format!("{}/{key}", self.prefix)
        };
        self.runtime
            .request_timed(self.store.clone(), key, operation, budget)
    }
}

pub(super) async fn s3_operation(
    store: &dyn ObjectStore,
    key: &str,
    operation: Operation,
) -> anyhow::Result<Option<StoredObject>> {
    let path = object_store::path::Path::from(key);
    match operation {
        Operation::Put(bytes, mode) => {
            let options = PutOptions {
                mode,
                ..Default::default()
            };
            match store.put_opts(&path, bytes.into(), options).await {
                Ok(_) => Ok(None),
                Err(
                    object_store::Error::AlreadyExists { .. }
                    | object_store::Error::Precondition { .. },
                ) => Err(conflict()),
                Err(error) => Err(error.into()),
            }
        }
        get @ (Operation::Get(_) | Operation::GetBounded(_)) => {
            let (range, limit) = match get {
                Operation::Get(range) => (range, MAX_OBJECT),
                Operation::GetBounded(limit) => (None, limit),
                _ => unreachable!(),
            };
            let expected = range.as_ref().map(|r| (r.end - r.start) as usize);
            let requested_range = range.clone();
            let options = GetOptions {
                range: range.map(GetRange::Bounded),
                ..Default::default()
            };
            match store.get_opts(&path, options).await {
                Ok(result) => {
                    ensure!(
                        expected.is_some() || result.meta.size <= limit as u64,
                        "cache object exceeds size limit"
                    );
                    let version = UpdateVersion {
                        e_tag: result.meta.e_tag.clone(),
                        version: result.meta.version.clone(),
                    };
                    if let Some(range) = requested_range {
                        ensure!(result.range == range, "S3 returned an incorrect range");
                    }
                    let bound = expected.unwrap_or(limit).min(limit);
                    let mut stream = result.into_stream();
                    let mut bytes = Vec::new();
                    while let Some(chunk) =
                        std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
                    {
                        let chunk = chunk?;
                        ensure!(
                            chunk.len() <= bound.saturating_sub(bytes.len()),
                            "oversized S3 cache body"
                        );
                        bytes.extend_from_slice(&chunk);
                    }
                    ensure!(
                        expected.is_none_or(|len| bytes.len() == len),
                        "truncated S3 cache range"
                    );
                    Ok(Some(StoredObject { bytes, version }))
                }
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(error) => Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_staging_preserves_the_open_errno() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing/object");
        let error = write_immutable(root.path(), &target, None, |_| unreachable!()).unwrap_err();
        let cause = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.raw_os_error(), Some(libc::ENOENT));
    }

    #[test]
    fn immutable_publication_reuses_only_verified_identical_objects() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::filesystem(temp.path().join("pool"), true).unwrap();
        storage
            .put_verified("meta/object", b"original".to_vec())
            .unwrap();
        storage
            .put_verified("meta/object", b"original".to_vec())
            .unwrap();
        assert!(
            storage
                .put_verified("meta/object", b"corrupt!".to_vec())
                .is_err()
        );
        assert_eq!(storage.get("meta/object").unwrap().unwrap(), b"original");
    }
    #[test]
    fn many_layer_clients_share_one_io_thread_without_merging_stores_or_namespaces() {
        let endpoints: [Arc<dyn ObjectStore>; 2] = [
            Arc::new(object_store::memory::InMemory::new()),
            Arc::new(object_store::memory::InMemory::new()),
        ];
        let clients: Vec<_> = (0..64)
            .map(|i| {
                Arc::new(
                    S3::new(endpoints[i / 32].clone(), format!("team/layer-{}", i % 32)).unwrap(),
                )
            })
            .collect();
        let runtime = Arc::downgrade(&clients[0].runtime);
        assert!(
            clients
                .iter()
                .all(|client| Arc::ptr_eq(&clients[0].runtime, &client.runtime))
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .ok()
                        .and_then(|entry| std::fs::read_to_string(entry.path().join("comm")).ok())
                        .is_some_and(|name| name.trim() == "pvisor-cache-s3")
                })
                .count(),
            1
        );
        let ready = Arc::new(std::sync::Barrier::new(clients.len()));
        let producers: Vec<_> = clients
            .iter()
            .enumerate()
            .map(|(i, client)| {
                let client = client.clone();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    ready.wait();
                    let storage = Storage::S3(client);
                    let value = format!("endpoint-specific layer {i}").into_bytes();
                    storage.put("v1/chunk", value.clone(), true).unwrap();
                    assert_eq!(storage.get("v1/chunk").unwrap().unwrap(), value);
                    assert_eq!(storage.range("v1/chunk", 0..8).unwrap(), b"endpoint");
                })
            })
            .collect();
        for producer in producers {
            producer.join().unwrap();
        }
        // Check the same keys again after every endpoint's writers finish.
        for (i, client) in clients.iter().enumerate() {
            assert_eq!(
                Storage::S3(client.clone())
                    .get("v1/chunk")
                    .unwrap()
                    .unwrap(),
                format!("endpoint-specific layer {i}").as_bytes()
            );
        }
        drop(clients);
        assert!(
            runtime.upgrade().is_none(),
            "idle clients must release the shared runtime"
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn s3_runtime_can_be_owned_and_dropped_from_an_existing_tokio_context() {
        let storage = Storage::S3(Arc::new(
            S3::new(
                Arc::new(object_store::memory::InMemory::new()),
                "team".into(),
            )
            .unwrap(),
        ));
        storage.put("v1/test", b"value".to_vec(), true).unwrap();
        storage.put("v1/test", b"other".to_vec(), true).unwrap();
        assert_eq!(storage.get("v1/test").unwrap().unwrap(), b"value");
        drop(storage);
    }
    #[test]
    fn existing_immutable_object_does_not_create_a_temporary_duplicate() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("objects");
        let storage = Storage::filesystem(root.clone(), true).unwrap();
        storage
            .put("data/blob", vec![7; 1024 * 1024], true)
            .unwrap();
        let parent = root.join("data");
        let before = fs::metadata(&parent).unwrap();
        let inode = fs::metadata(parent.join("blob")).unwrap().ino();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let error = storage
            .write("data/blob", vec![9; 1024 * 1024], PutMode::Create)
            .unwrap_err();
        assert!(is_conflict(&error));
        assert_eq!(
            storage.get("data/blob").unwrap().unwrap(),
            vec![7; 1024 * 1024]
        );
        assert_eq!(fs::metadata(parent.join("blob")).unwrap().ino(), inode);
        let after = fs::metadata(&parent).unwrap();
        assert_eq!(
            (before.mtime(), before.mtime_nsec()),
            (after.mtime(), after.mtime_nsec()),
            "reuse must not create/unlink a temporary duplicate"
        );
    }

    #[test]
    fn filesystem_objects_reject_symlinks_and_non_regular_files() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::filesystem(temp.path().join("objects"), true).unwrap();
        let root = temp.path().join("objects");
        std::os::unix::fs::symlink(temp.path(), root.join("outside")).unwrap();
        assert!(storage.put("outside/escaped", vec![1], false).is_err());
        assert!(storage.get("outside/escaped").is_err());
        std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
        assert!(storage.get("link").is_err());
        assert!(storage.get("../outside").is_err());
    }
}

#[cfg(test)]
mod cas_tests {
    use super::*;
    #[test]
    fn conditional_head_updates_allow_exactly_one_writer_on_both_backends() {
        let temp = tempfile::tempdir().unwrap();
        let backends = [
            Storage::filesystem(temp.path().join("fs"), true).unwrap(),
            Storage::S3(Arc::new(
                S3::new(
                    Arc::new(object_store::memory::InMemory::new()),
                    String::new(),
                )
                .unwrap(),
            )),
        ];
        for storage in backends {
            storage
                .compare_and_swap(
                    "meta/image/platforms/linux-amd64/HEAD.json",
                    b"original".to_vec(),
                    None,
                )
                .unwrap();
            let version = storage
                .get_versioned("meta/image/platforms/linux-amd64/HEAD.json")
                .unwrap()
                .unwrap()
                .version;
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let workers: Vec<_> = (0..2)
                .map(|i| {
                    let storage = storage.clone();
                    let version = version.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        storage.compare_and_swap(
                            "meta/image/platforms/linux-amd64/HEAD.json",
                            vec![i],
                            Some(version),
                        )
                    })
                })
                .collect();
            let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            assert!(
                results
                    .iter()
                    .filter_map(|r| r.as_ref().err())
                    .all(is_conflict)
            );
            assert!(
                storage
                    .compare_and_swap("meta/other/platforms/linux-amd64/HEAD.json", vec![2], None)
                    .is_ok(),
                "different images need no common publication state"
            );
        }
    }
}

#[cfg(test)]
mod directory_batch_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    fn put(
        store: &Storage,
        key: &str,
        bytes: &[u8],
        directories: &Mutex<BTreeSet<PathBuf>>,
    ) -> anyhow::Result<()> {
        use sha2::Digest as _;
        store.put_local_blob(
            key,
            bytes.len() as u64,
            &sha2::Sha256::digest(bytes).into(),
            Some(directories),
            |file| Ok(file.write_all(bytes)?),
        )
    }

    #[test]
    fn failed_staging_leaves_no_immutable_object_and_allows_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Storage::filesystem(tmp.path().join("objects"), true).unwrap();
        let error = store
            .put_local_blob("data/blob", 9, &[0; 32], None, |file| {
                file.write_all(b"partial")?;
                anyhow::bail!("failed staging")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "failed staging");
        assert!(store.get("data/blob").unwrap().is_none());
        put(&store, "data/blob", b"recovered", &Mutex::default()).unwrap();
    }

    #[test]
    fn batch_coalesces_ancestors_and_preserves_existing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("objects");
        let store = Storage::filesystem(root.clone(), true).unwrap();
        let directories = Mutex::new(BTreeSet::new());
        for i in 0..20 {
            put(
                &store,
                &format!("data/sha256/object{i}"),
                b"content",
                &directories,
            )
            .unwrap();
        }
        put(&store, "data/sha256/object0", b"different", &directories).unwrap_err();
        assert_eq!(
            store.get("data/sha256/object0").unwrap().unwrap(),
            b"content"
        );
        assert_eq!(flush_object_directories(&directories).unwrap(), 4);
        assert!(directories.lock().unwrap().contains(&root));
    }
    #[test]
    fn failed_directory_drain_is_reported_and_retryable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("objects");
        let store = Storage::filesystem(root.clone(), true).unwrap();
        let directories = Mutex::new(BTreeSet::new());
        put(&store, "data/blob", b"content", &directories).unwrap();
        FAIL_BATCH_DIRECTORY_SYNC.with(|fail| fail.set(true));
        let result = flush_object_directories(&directories);
        FAIL_BATCH_DIRECTORY_SYNC.with(|fail| fail.set(false));
        assert!(result.is_err());
        assert_eq!(flush_object_directories(&directories).unwrap(), 3);
    }
    #[test]
    fn deferred_conflicting_writers_preserve_one_complete_object() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Storage::filesystem(tmp.path().join("objects"), true).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let successes = std::thread::scope(|scope| {
            let writers = [1, 2].map(|byte| {
                let store = &store;
                let barrier = &barrier;
                scope.spawn(move || {
                    let directories = Mutex::new(BTreeSet::new());
                    barrier.wait();
                    let result = put(store, "data/blob", &vec![byte; 1024 * 1024], &directories);
                    flush_object_directories(&directories).unwrap();
                    result
                })
            });
            writers
                .into_iter()
                .map(|writer| writer.join().unwrap())
                .filter(Result::is_ok)
                .count()
        });
        assert_eq!(successes, 1);
        let bytes = store.get("data/blob").unwrap().unwrap();
        assert_eq!(bytes.len(), 1024 * 1024);
        assert!(bytes.iter().all(|b| *b == bytes[0]));
    }
}
