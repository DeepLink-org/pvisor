//! V2 compressed directory radix indexes and content-only seekable blobs.
use super::storage::{MAX_OBJECT, Storage, StoredObject};
use super::{ImageTotals, MAX_READ, Request, Response, hash};
use anyhow::{Context, bail, ensure};
use lru::LruCache;
use pvisor_journal::api::{DurableFiles, Persistence};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
mod aggregate;
mod binary;
mod content;
mod format;
mod frames;
mod gc;
#[cfg(test)]
mod measurement;
mod publish;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use publish::supports_extracted_run;
#[cfg(test)]
mod tests;
use binary::LoadedImage;
pub(super) use binary::name_order;
pub(crate) use gc::contains_handle as pool_contains_handle;
pub use gc::{PoolPruneOptions, PoolPruneReport, PoolUsage, PoolVerifyReport};
pub(crate) use gc::{prune as prune_pool, usage as pool_usage, verify as verify_pool};
#[cfg(test)]
pub(super) fn root_offset_for_test(bytes: &[u8]) -> usize {
    frames::decode::<binary::Record>(bytes)
        .unwrap()
        .directory
        .unwrap()
        .offset as usize
}
const MAX_ENTRIES: usize = 1_000_000;
const MAX_SPANS: usize = 2_000_000;
const CHUNK_BYTES: u32 = 1024 * 1024;
pub(super) const MAX_CONTROL: usize = 1024 * 1024;
const BINARY_NAMES: [&str; 2] = ["index.bin", "objects.bin"];
use format::{Format, Version};

fn metadata_limit(name: &str) -> usize {
    if BINARY_NAMES.contains(&name) {
        MAX_OBJECT
    } else {
        MAX_CONTROL
    }
}

pub(super) fn immutable_handle(value: &str) -> bool {
    Handle::parse(value).is_ok()
}

pub(crate) fn legacy_handle(value: &str) -> bool {
    Handle::parse(value).is_ok_and(|handle| handle.version == Version::LegacyV2)
}

#[cfg(test)]
use format::Packing;

pub(super) fn is_legacy_format_marker(bytes: &[u8]) -> anyhow::Result<bool> {
    Ok(Format::decode(bytes)? == Format::LegacyV2)
}
/// Exact immutable metadata basenames accepted by services and pinned proxies.
pub(super) fn metadata_object_name(name: &str) -> bool {
    matches!(
        name,
        "COMMIT.json" | "manifest.json" | "config.json" | "root.bin" | "index.bin" | "objects.bin"
    )
}

pub(super) fn metadata_prefix(handle: &str) -> anyhow::Result<String> {
    Ok(Handle::parse(handle)?.prefix())
}

/// Export only the pinned revision and its declared encoded dependencies.
pub(crate) fn export_pool(
    location: &std::path::Path,
    handle: &str,
    destination: &std::path::Path,
) -> anyhow::Result<()> {
    let storage = Storage::Pool(Arc::new(super::pool::PoolStorage::open(
        location.into(),
        false,
    )?));
    let cache = PortableCache::new(storage.clone(), None, true);
    let handle = Handle::parse(handle)?;
    let loaded = cache.load(&handle)?;
    let format = Format::from_commit(&loaded.commit)?;
    let (reachable, legacy) = match format {
        Format::V1(_) => (Some(loaded.reachable_blobs()?), None),
        Format::LegacyV2 => (None, Some(loaded.legacy_dependencies(&cache)?)),
    };
    let prefix = handle.prefix();
    let commit_bytes = cache.immutable(
        &format!("{prefix}/COMMIT.json"),
        &format!("sha256:{}", handle.revision),
        None,
        MAX_CONTROL,
    )?;
    let commit: Commit = serde_json::from_slice(&commit_bytes)?;
    ensure!(!destination.exists(), "export destination already exists");
    let target = Storage::filesystem(destination.into(), true)?;
    target.put("format.json", format.encode()?, true)?;
    target.put(&format!("{prefix}/COMMIT.json"), commit_bytes, true)?;
    for (name, descriptor) in &commit.metadata {
        let key = format!("{prefix}/{name}");
        let bytes =
            cache.immutable(&key, &descriptor.sha256, Some(descriptor.bytes), MAX_OBJECT)?;
        if name == "objects.bin" {
            let (objects, used): (Vec<(String, u64)>, usize) = bincode::decode_from_slice(
                &bytes,
                bincode::config::standard().with_limit::<MAX_OBJECT>(),
            )?;
            ensure!(
                used == bytes.len() && objects.len() <= MAX_SPANS,
                "invalid object inventory"
            );
            if let Some(reachable) = &reachable {
                ensure!(
                    objects
                        .iter()
                        .map(|(key, length)| (key.as_str(), *length))
                        .eq(reachable.inventory()),
                    "export inventory disagrees with reachable blobs"
                );
            }
            if let Some(legacy) = &legacy {
                ensure!(
                    objects.iter().map(|(key, _)| key).eq(legacy.keys()),
                    "export inventory disagrees with reachable legacy objects"
                );
            }
            for (object, length) in objects {
                let data = storage
                    .get(&object)?
                    .context("missing content dependency")?;
                ensure!(
                    data.len() as u64 == length,
                    "content dependency length mismatch"
                );
                if let Some(reachable) = &reachable {
                    reachable.verify(&object, &data)?;
                }
                if let Some(legacy) = &legacy {
                    legacy[&object].verify(&data)?;
                }
                target.put(&object, data, true)?;
            }
        }
        target.put(&key, bytes, true)?;
    }
    Ok(())
}

/// A lazy socket metadata reader pinned to one immutable revision. Its client
/// owns only the transport, never this reader, so retaining the client is acyclic.
pub(super) struct MetadataReader {
    handle: Handle,
    cache: PortableCache,
}

impl MetadataReader {
    /// Validate the handle without connecting or touching the optional cache.
    pub(super) fn new(
        client: Arc<super::CacheClient>,
        handle: String,
        cache: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let storage = Storage::metadata(client, handle.clone())?;
        Ok(Self {
            handle: Handle::parse(&handle)?,
            cache: PortableCache::new(storage, None, true).with_local_objects(cache),
        })
    }

    /// Only exact-handle Stat/List are accepted. Cached objects and pages are
    /// authenticated on use; loading errors propagate without RPC fallback.
    pub(super) fn request(&self, request: Request) -> anyhow::Result<Response> {
        match request {
            Request::Stat { digest, path } => {
                ensure!(
                    digest == self.handle.encode(),
                    "metadata reader handle mismatch"
                );
                validate_path(&path)?;
                Ok(self
                    .cache
                    .load_revision(&self.handle)?
                    .entry(&path)?
                    .metadata)
            }
            Request::List {
                digest,
                path,
                offset,
            } => {
                ensure!(
                    digest == self.handle.encode(),
                    "metadata reader handle mismatch"
                );
                validate_path(&path)?;
                self.cache.load_revision(&self.handle)?.list(&path, offset)
            }
            _ => bail!("metadata reader accepts only Stat/List"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    sha256: String,
    bytes: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    format_version: u32,
    image_key: String,
    reference: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    format_version: u32,
    image_key: String,
    platform: String,
    revision: String,
    manifest_digest: String,
    generation: u64,
    published_at: u64,
    publication_id: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    format_version: u32,
    image_key: String,
    platform: String,
    manifest_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    packing: Option<format::Packing>,
    metadata: BTreeMap<String, Descriptor>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format_version: u32,
    reference: String,
    platform: String,
    manifest_digest: String,
    config_digest: Option<String>,
    layer_digests: Option<Vec<String>>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    format_version: u32,
    architecture: String,
    env: BTreeMap<String, String>,
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    totals: ImageTotals,
}
#[derive(Clone, Debug)]
struct Handle {
    version: Version,
    image_key: String,
    platform: String,
    revision: String,
}
impl Handle {
    fn parse(value: &str) -> anyhow::Result<Self> {
        let (version, body) = if let Some(body) = value.strip_prefix("pvisor-image-pack:v1:") {
            (Version::ImagePackV1, body)
        } else if let Some(body) = value.strip_prefix("pvisor-v2:") {
            (Version::LegacyV2, body)
        } else {
            bail!("unsupported immutable image handle; old raw/paged V1 is retired");
        };
        let (image_key, rest) = body
            .split_once(':')
            .context("missing image handle platform")?;
        let (platform, revision) = rest
            .split_once(':')
            .context("missing image handle revision")?;
        check_hex(image_key)?;
        check_hex(revision)?;
        platform_architecture(platform)?;
        Ok(Self {
            version,
            image_key: image_key.into(),
            platform: platform.into(),
            revision: revision.into(),
        })
    }
    fn encode(&self) -> String {
        let prefix = match self.version {
            Version::ImagePackV1 => "pvisor-image-pack:v1",
            Version::LegacyV2 => "pvisor-v2",
        };
        format!(
            "{prefix}:{}:{}:{}",
            self.image_key, self.platform, self.revision
        )
    }
    fn prefix(&self) -> String {
        format!(
            "meta/{}/platforms/{}/revisions/{}",
            self.image_key, self.platform, self.revision
        )
    }
}
pub(super) struct PortableCache {
    storage: Storage,
    local_store: Option<PathBuf>,
    read_only: bool,
    local_objects: Option<PathBuf>,
    images: Mutex<LruCache<String, Arc<LoadedImage>>>,
    blobs: Mutex<content::DataCache>,
    flights: frames::Flights,
}
impl PortableCache {
    pub(super) fn published(
        &self,
        image: &str,
        architecture: &str,
    ) -> anyhow::Result<Option<Response>> {
        let (canonical, _) = crate::image::oci::cache_reference(image)?;
        self.observe(&canonical, platform(architecture)?)?
            .map(|object| {
                self.prepared_head(decode_head(
                    &object.bytes,
                    &image_key(&canonical),
                    platform(architecture)?,
                )?)
            })
            .transpose()
    }

    fn prepared_head(&self, head: Head) -> anyhow::Result<Response> {
        let handle = Handle {
            version: Version::from_record(head.format_version)?,
            image_key: head.image_key,
            platform: head.platform,
            revision: head.revision[7..].into(),
        };
        let loaded = self.load(&handle)?;
        ensure!(
            loaded.commit.manifest_digest == head.manifest_digest,
            "HEAD manifest mismatch"
        );
        Ok(loaded.prepared())
    }
    pub(super) fn publish_prepared(
        &self,
        store: &crate::image::oci::ImageStore,
        image: &crate::image::oci::PreparedImage,
        architecture: &str,
        canonical: &str,
    ) -> anyhow::Result<Response> {
        let observed = self.observe(canonical, platform(architecture)?)?;
        Ok(self
            .publish_observed(store, image, architecture, canonical, observed)?
            .0)
    }
    pub(super) fn new(storage: Storage, local_store: Option<PathBuf>, read_only: bool) -> Self {
        Self {
            storage,
            local_store,
            read_only,
            local_objects: None,
            images: Mutex::new(LruCache::new(NonZeroUsize::new(4).unwrap())),
            blobs: Mutex::new(content::DataCache::new()),
            flights: frames::Flights::default(),
        }
    }
    pub(super) fn with_local_objects(mut self, root: Option<PathBuf>) -> Self {
        self.local_objects = root;
        self
    }
    pub(super) fn request(&self, request: Request) -> anyhow::Result<(Response, Vec<u8>)> {
        match request {
            Request::Stats => bail!("cache statistics require a running cache server"),
            Request::Open {
                handle,
                architecture,
            } => {
                let handle = Handle::parse(&handle)?;
                ensure!(
                    handle.platform == platform(&architecture)?,
                    "immutable cache handle architecture mismatch"
                );
                Ok((self.load(&handle)?.prepared(), Vec::new()))
            }
            Request::Ping => {
                if let Some(object) = self.storage.read("format.json", None, MAX_CONTROL)? {
                    Format::decode(&object.bytes)?;
                }
                Ok((Response::Ready, Vec::new()))
            }
            Request::Prepare {
                image,
                architecture,
                refresh,
            } => self.prepare(&image, &architecture, refresh, None),
            Request::Metadata {
                handle,
                object_name,
                offset,
                length,
            } => self.metadata(&handle, &object_name, offset, length),
            Request::Stat { digest, path } => {
                validate_path(&path)?;
                Ok((
                    self.load(&Handle::parse(&digest)?)?.entry(&path)?.metadata,
                    Vec::new(),
                ))
            }
            Request::List {
                digest,
                path,
                offset,
            } => {
                validate_path(&path)?;
                Ok((
                    self.load(&Handle::parse(&digest)?)?.list(&path, offset)?,
                    Vec::new(),
                ))
            }
            Request::Read {
                digest,
                path,
                offset,
                length,
            } => {
                validate_path(&path)?;
                ensure!(
                    length > 0 && length <= MAX_READ,
                    "read length must be 1..={MAX_READ}"
                );
                let image = self.load(&Handle::parse(&digest)?)?;
                let entry = image.entry(&path)?;
                let Response::Metadata { kind, size, .. } = &entry.metadata else {
                    bail!("invalid file record")
                };
                ensure!(kind == "file", "only regular files can be read");
                let end = offset.saturating_add(length as u64).min(*size);
                let mut body = Vec::with_capacity(end.saturating_sub(offset) as usize);
                let mut full_slot_digest = None;
                if offset < end {
                    match entry.content.context("file lacks content")? {
                        binary::Content::Empty => bail!("nonempty file has empty content"),
                        binary::Content::Packed(packed) => {
                            let digest = entry.digest.context("file lacks digest")?;
                            let slot = self.read_packed(&packed, &digest, *size, offset, end)?;
                            body.extend_from_slice(&slot);
                            if offset == 0 && end == *size {
                                full_slot_digest = Some(digest);
                            }
                        }
                        binary::Content::PackedFrame(packed) => {
                            let digest = entry.digest.context("file lacks digest")?;
                            let slot = self.read_v1_packed(&packed, &digest, *size, offset, end)?;
                            body.extend_from_slice(&slot);
                            if offset == 0 && end == *size {
                                full_slot_digest = Some(digest);
                            }
                        }
                        binary::Content::Chunks(root) => {
                            let chunk_bytes = u64::from(CHUNK_BYTES);
                            ensure!(
                                root.count == size.div_ceil(chunk_bytes),
                                "file chunk count mismatch"
                            );
                            for ordinal in offset / chunk_bytes..=(end - 1) / chunk_bytes {
                                let chunk = image.chunk(&root, ordinal)?;
                                let len = chunk.len();
                                let position = ordinal * chunk_bytes;
                                binary::check_chunk_len(len, *size, ordinal)?;
                                let start = offset.saturating_sub(position);
                                let stop = end.min(position + len as u64) - position;
                                match chunk {
                                    binary::LocatedChunk::Legacy(digest, len) => {
                                        let bytes = self.read_chunk(
                                            &digest,
                                            len,
                                            start as usize,
                                            stop as usize,
                                        )?;
                                        body.extend_from_slice(&bytes);
                                    }
                                    binary::LocatedChunk::V1(chunk) => {
                                        let slot = self.read_v1_chunk(&chunk, start, stop)?;
                                        body.extend_from_slice(&slot);
                                    }
                                }
                            }
                        }
                    }
                }
                ensure!(
                    body.len() as u64 == end.saturating_sub(offset),
                    "incomplete cache file"
                );
                // A full-slot read is already covered by the slot digest.
                let sha256 = match full_slot_digest {
                    Some(digest) => frames::digest_string(&digest),
                    None => hash(&body),
                };
                Ok((
                    Response::Data {
                        length: body.len() as u32,
                        sha256,
                    },
                    body,
                ))
            }
        }
    }
    fn metadata(
        &self,
        handle: &str,
        object_name: &str,
        offset: u64,
        length: u32,
    ) -> anyhow::Result<(Response, Vec<u8>)> {
        ensure!(
            metadata_object_name(object_name),
            "invalid metadata object name"
        );
        ensure!(
            length > 0 && length <= MAX_READ,
            "invalid metadata read length"
        );
        let end = offset
            .checked_add(length as u64)
            .context("metadata range overflow")?;
        let handle = Handle::parse(handle)?;
        let key = format!("{}/{object_name}", handle.prefix());
        let body = if object_name == "COMMIT.json" {
            let bytes = self.immutable(
                &key,
                &format!("sha256:{}", handle.revision),
                None,
                MAX_CONTROL,
            )?;
            ensure!(offset <= bytes.len() as u64, "metadata offset beyond EOF");
            bytes[offset as usize..end.min(bytes.len() as u64) as usize].to_vec()
        } else {
            let image = self.load_revision(&handle)?;
            let descriptor = &image.commit.metadata[object_name];
            ensure!(offset <= descriptor.bytes, "metadata offset beyond EOF");
            let end = end.min(descriptor.bytes);
            if !BINARY_NAMES.contains(&object_name) {
                let bytes = self.immutable(
                    &key,
                    &descriptor.sha256,
                    Some(descriptor.bytes),
                    MAX_CONTROL,
                )?;
                bytes[offset as usize..end as usize].to_vec()
            } else if offset == end {
                Vec::new()
            } else {
                self.storage.range(&key, offset..end)?
            }
        };
        Ok((
            Response::Data {
                length: body.len() as u32,
                sha256: hash(&body),
            },
            body,
        ))
    }

    pub(super) fn prepare(
        &self,
        image: &str,
        architecture: &str,
        refresh: bool,
        seeded_blobs: Option<&Path>,
    ) -> anyhow::Result<(Response, Vec<u8>)> {
        ensure!(
            seeded_blobs.is_none()
                || (matches!(self.storage, Storage::Filesystem(_)) && !self.read_only),
            "seeded OCI preparation requires a writable filesystem cache"
        );
        let platform = platform(architecture)?;
        let local = if matches!(&self.storage, Storage::Pool(_)) && !self.read_only {
            Some(crate::image::store::LocalStore::open(
                self.local_store
                    .clone()
                    .context("writable local pool requires an image store")?,
            )?)
        } else {
            None
        };
        let _lock = local
            .as_ref()
            .map(|store| store.pull_lock(image, architecture))
            .transpose()?;
        ensure!(
            !refresh || !self.read_only,
            "read-only cache cannot refresh; refresh with a publisher"
        );
        let (canonical, pinned) = crate::image::oci::cache_reference(image)?;
        let observed = self.observe(&canonical, platform)?;
        if !refresh && let Some(object) = &observed {
            let head = decode_head(&object.bytes, &image_key(&canonical), platform)?;
            // Locally built tags need no registry counterpart. Local ownership
            // lasts until an explicit pull/refresh or another local publication.
            if self.read_only
                || local.is_some()
                || pinned
                || now().saturating_sub(head.published_at) < 300
            {
                return Ok((self.prepared_head(head)?, Vec::new()));
            }
        }
        ensure!(
            !self.read_only,
            "image absent from read-only cache; use a publisher"
        );
        Format::for_write(&self.storage)?;
        let import_store = match &local {
            Some(store) => store.clone(),
            None => crate::image::store::LocalStore::discover(self.local_store.clone())?,
        };
        let staging = import_store.staging()?;
        let store = crate::image::oci::ImageStore::new(Some(staging.path().to_owned()))?
            .with_seeded_blobs(seeded_blobs);
        let prepared =
            store.prepare_with_refresh(image, architecture, refresh || observed.is_some())?;
        if let Some(local) = local {
            local.retain_prepared_config(&store, &prepared)?;
        }
        self.publish_observed(&store, &prepared, architecture, &canonical, observed)
    }
    fn observe(&self, canonical: &str, platform: &str) -> anyhow::Result<Option<StoredObject>> {
        let object =
            self.storage
                .read_versioned(&head_key(canonical, platform), None, MAX_CONTROL)?;
        if let Some(object) = &object {
            decode_head(&object.bytes, &image_key(canonical), platform)?;
            ensure!(
                object.version.e_tag.is_some() || object.version.version.is_some(),
                "HEAD backend lacks a CAS token"
            );
        }
        Ok(object)
    }
    pub(super) fn is_cached(&self, handle: &str) -> bool {
        Handle::parse(handle)
            .is_ok_and(|handle| self.images.lock().unwrap().peek(&handle.encode()).is_some())
    }
    fn load(&self, handle: &Handle) -> anyhow::Result<Arc<LoadedImage>> {
        let key = handle.encode();
        if let Some(image) = self.images.lock().unwrap().get(&key).cloned() {
            return Ok(image);
        }
        let image = self.read_revision(handle)?;
        let marker = Format::from_commit(&image.commit)?.encode()?;
        self.immutable(
            "format.json",
            &hash(&marker),
            Some(marker.len() as u64),
            MAX_CONTROL,
        )?;
        self.images.lock().unwrap().put(key, image.clone());
        Ok(image)
    }

    // Socket readers have no access to global format.json. The pinned COMMIT,
    // root descriptor and frame references authenticate the supported schema.
    fn load_revision(&self, handle: &Handle) -> anyhow::Result<Arc<LoadedImage>> {
        if !matches!(self.storage, Storage::Metadata(_)) {
            return self.load(handle);
        }
        let key = handle.encode();
        if let Some(image) = self.images.lock().unwrap().get(&key).cloned() {
            return Ok(image);
        }
        let image = self.read_revision(handle)?;
        self.images.lock().unwrap().put(key, image.clone());
        Ok(image)
    }

    fn read_revision(&self, handle: &Handle) -> anyhow::Result<Arc<LoadedImage>> {
        let prefix = handle.prefix();
        let bytes = self.immutable(
            &format!("{prefix}/COMMIT.json"),
            &format!("sha256:{}", handle.revision),
            None,
            MAX_CONTROL,
        )?;
        let commit: Commit = serde_json::from_slice(&bytes)?;
        ensure!(
            commit.format_version == handle.version.record()
                && commit.image_key == handle.image_key
                && commit.platform == handle.platform,
            "COMMIT identity mismatch"
        );
        Format::from_commit(&commit)?;
        crate::image::oci::digest_hex(&commit.manifest_digest)?;
        let expected = [
            "manifest.json",
            "config.json",
            "root.bin",
            "index.bin",
            "objects.bin",
        ];
        ensure!(
            commit.metadata.len() == expected.len()
                && expected
                    .iter()
                    .all(|name| commit.metadata.contains_key(*name)),
            "incompatible metadata inventory"
        );
        for (name, desc) in &commit.metadata {
            crate::image::oci::digest_hex(&desc.sha256)?;
            ensure!(
                desc.bytes > 0 && desc.bytes <= metadata_limit(name) as u64,
                "metadata exceeds size limit"
            );
        }
        let get = |name: &str| -> anyhow::Result<Vec<u8>> {
            let d = &commit.metadata[name];
            self.immutable(
                &format!("{prefix}/{name}"),
                &d.sha256,
                Some(d.bytes),
                MAX_CONTROL,
            )
        };
        // Runner lower attachment loads metadata before CLONE_NEWUSER, which
        // requires kernel-level single-threadedness even after userspace joins.
        let manifest_bytes = get("manifest.json")?;
        let config_bytes = get("config.json")?;
        let root = get("root.bin")?;
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
        ensure!(
            manifest.format_version == handle.version.record()
                && image_key(&manifest.reference) == handle.image_key
                && manifest.platform == handle.platform
                && manifest.manifest_digest == commit.manifest_digest,
            "manifest provenance mismatch"
        );
        let config: Configuration = serde_json::from_slice(&config_bytes)?;
        ensure!(
            config.format_version == handle.version.record()
                && config.architecture == platform_architecture(&handle.platform)?,
            "configuration platform mismatch"
        );
        Ok(Arc::new(LoadedImage::new(
            self.storage.clone(),
            self.local_objects.clone(),
            handle.clone(),
            commit,
            config,
            &root,
        )?))
    }
    fn immutable(
        &self,
        key: &str,
        digest: &str,
        length: Option<u64>,
        limit: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let hex = crate::image::oci::digest_hex(digest)?;
        let local = self
            .local_objects
            .as_ref()
            .map(|root| root.join("immutable").join(hex));
        let valid = |bytes: &[u8]| {
            bytes.len() <= limit
                && length.is_none_or(|n| n == bytes.len() as u64)
                && hash(bytes) == digest
        };
        if let Some(path) = &local
            && let Some(bytes) = read_local(path, limit)?
            && valid(&bytes)
        {
            return Ok(bytes);
        }
        let bytes = self.storage.verified(key, None, limit, |bytes| {
            ensure!(
                valid(bytes),
                "cache object digest mismatch or invalid length"
            );
            Ok(())
        })?;
        if let Some(path) = local {
            cache_local(&path, &bytes);
        }
        Ok(bytes)
    }
}
fn read_local(path: &std::path::Path, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Ok(None);
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= limit as u64)
    {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > limit
    {
        return Ok(None);
    }
    Ok(Some(bytes))
}
fn cache_local(path: &std::path::Path, bytes: &[u8]) {
    let result = (|| -> anyhow::Result<()> {
        std::fs::create_dir_all(path.parent().context("cache object parent")?)?;
        Persistence::atomic_write(path, bytes, 0o600)?;
        Ok(())
    })();
    if let Err(e) = result {
        crate::diagnostics::diagnostic(format_args!("local cache object write: {e:#}"));
    }
}
fn platform(architecture: &str) -> anyhow::Result<&'static str> {
    match architecture {
        "amd64" => Ok("linux-amd64"),
        "arm64" => Ok("linux-arm64-v8"),
        _ => bail!("unsupported image architecture"),
    }
}
fn platform_architecture(platform: &str) -> anyhow::Result<&'static str> {
    match platform {
        "linux-amd64" => Ok("amd64"),
        "linux-arm64-v8" => Ok("arm64"),
        _ => bail!("unsupported image platform"),
    }
}
fn image_key(canonical: &str) -> String {
    hash(canonical.as_bytes())[7..].into()
}
fn head_key(canonical: &str, platform: &str) -> String {
    format!(
        "meta/{}/platforms/{platform}/HEAD.json",
        image_key(canonical)
    )
}
fn data_key(digest: &str) -> anyhow::Result<String> {
    let h = crate::image::oci::digest_hex(digest)?;
    Ok(format!("data/sha256/{}/{}/{h}", &h[..2], &h[2..4]))
}
fn check_hex(hex: &str) -> anyhow::Result<()> {
    ensure!(
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid SHA-256 hex"
    );
    Ok(())
}
fn decode_head(bytes: &[u8], key: &str, platform: &str) -> anyhow::Result<Head> {
    ensure!(bytes.len() <= MAX_CONTROL, "HEAD exceeds size limit");
    let head: Head = serde_json::from_slice(bytes)?;
    ensure!(
        matches!(head.format_version, 1 | 2)
            && head.image_key == key
            && head.platform == platform
            && head.generation > 0,
        "HEAD identity mismatch"
    );
    uuid::Uuid::parse_str(&head.publication_id).context("invalid HEAD publication ID")?;
    crate::image::oci::digest_hex(&head.revision)?;
    crate::image::oci::digest_hex(&head.manifest_digest)?;
    Ok(head)
}
fn validate_path(path: &[u8]) -> anyhow::Result<()> {
    ensure!(
        path.len() <= 16384
            && !path.contains(&0)
            && (path.is_empty()
                || path
                    .split(|c| *c == b'/')
                    .all(|p| !p.is_empty() && p != b"." && p != b".." && p.len() <= 255)),
        "cache path must be relative without dot or parent components"
    );
    Ok(())
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn not_found() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "cache path or image not found",
    )
}
