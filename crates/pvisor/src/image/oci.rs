//! Minimal OCI Distribution client and content-addressed rootfs store.
//!
//! This deliberately owns the small public-image path instead of shelling out
//! to Docker, Podman, or Buildah. The on-disk layout is private to pVisor; OCI
//! digests remain the source of truth for blobs and prepared root filesystems.

#[cfg(target_os = "linux")]
mod prefix;
#[cfg(target_os = "linux")]
mod prefix_view;
#[cfg(target_os = "linux")]
pub(crate) use prefix_view::PrefixView;
#[cfg(not(target_os = "linux"))]
pub(crate) type PrefixView = ();

use anyhow::{Context, bail};
use flate2::read::GzDecoder;
use fs2::FileExt;
use pvisor_journal::api::{DurableFiles, Persistence};
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, AUTHORIZATION, RETRY_AFTER, WWW_AUTHENTICATE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MANIFEST_ACCEPT: &str = concat!(
    "application/vnd.oci.image.index.v1+json, ",
    "application/vnd.docker.distribution.manifest.list.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json, ",
    "application/vnd.docker.distribution.manifest.v2+json"
);
const MAX_REDIRECTS: usize = 12;
/// Explicit host[:port] allowlist for plaintext blob redirects. Empty denies
/// every HTTP redirect; HTTPS redirects do not need an entry.
const INSECURE_BLOB_HOSTS_ENV: &str = "PVISOR_OCI_INSECURE_BLOB_HOSTS";

fn insecure_blob_hosts() -> Vec<String> {
    std::env::var(INSECURE_BLOB_HOSTS_ENV)
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

fn host_entry_matches(entry: &str, host: &str, port: Option<u16>) -> bool {
    let entry = entry.trim().trim_end_matches('/').to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    if let Some(rest) = entry.strip_prefix('[') {
        let Some((entry_host, suffix)) = rest.split_once(']') else {
            return false;
        };
        let entry_port = match suffix {
            "" => None,
            suffix => match suffix
                .strip_prefix(':')
                .and_then(|port| port.parse::<u16>().ok())
            {
                Some(port) => Some(port),
                None => return false,
            },
        };
        return entry_host == host && entry_port.is_none_or(|entry_port| Some(entry_port) == port);
    }
    if let Some((entry_host, entry_port)) = entry.rsplit_once(':')
        && !entry_host.is_empty()
    {
        return entry_host == host && entry_port.parse::<u16>().ok() == port;
    }
    entry == host
}

/// Build the registry HTTP client. `relaxed_redirects` selects the blob-only
/// client; every other request keeps the strict HTTPS-only client.
fn registry_client(relaxed_redirects: bool, insecure_hosts: &[String]) -> anyhow::Result<Client> {
    let mut client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // Blocking reqwest bounds response-body reads as well as requests;
        // retries restart a failed blob with a fresh file and hasher.
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("pvisor/", env!("CARGO_PKG_VERSION")));
    client = if relaxed_redirects {
        client.redirect(registry_redirect_policy(insecure_hosts.to_vec()))
    } else {
        client.https_only(true)
    };
    if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
        let pem = fs::read(path).context("read registry SSL_CERT_FILE")?;
        let certificates =
            reqwest::Certificate::from_pem_bundle(&pem).context("parse registry SSL_CERT_FILE")?;
        anyhow::ensure!(
            !certificates.is_empty(),
            "registry SSL_CERT_FILE contains no certificates"
        );
        for certificate in certificates {
            client = client.add_root_certificate(certificate);
        }
    }
    client.build().context("build OCI registry client")
}

/// Blob storage backends may redirect downloads to a plain-HTTP endpoint.
/// Only blob downloads may leave HTTPS, the target must use a different host
/// or port so the HTTP client drops credentials, the target must be in the
/// explicit allowlist, and the bytes remain digest-verified. Every other
/// redirect must stay on HTTPS.
fn registry_redirect_policy(insecure_hosts: Vec<String>) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let hops = attempt.previous().len().saturating_sub(1);
        let allowed = attempt.previous().first().is_some_and(|origin| {
            hops < MAX_REDIRECTS && redirect_target_allowed(origin, attempt.url(), &insecure_hosts)
        });
        if allowed {
            if attempt.url().scheme() == "http" {
                tracing::warn!(
                    host = attempt.url().host_str().unwrap_or(""),
                    "OCI registry blob redirect uses allowlisted plain HTTP"
                );
            }
            attempt.follow()
        } else if attempt.url().scheme() == "http" {
            attempt.error(
                "OCI registry plaintext blob redirect is not allowlisted; \
                 set PVISOR_OCI_INSECURE_BLOB_HOSTS",
            )
        } else {
            attempt.error("OCI registry redirect is not allowed")
        }
    })
}

fn redirect_target_allowed(
    origin: &reqwest::Url,
    target: &reqwest::Url,
    insecure_hosts: &[String],
) -> bool {
    match target.scheme() {
        "https" => true,
        "http" => {
            let blob = origin.scheme() == "https" && origin.path().contains("/blobs/");
            let same_endpoint = target.host_str() == origin.host_str()
                && target.port_or_known_default() == origin.port_or_known_default();
            let allowlisted = target.host_str().is_some_and(|host| {
                insecure_hosts
                    .iter()
                    .any(|entry| host_entry_matches(entry, host, target.port_or_known_default()))
            });
            blob && !same_endpoint && allowlisted
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageReference {
    registry: String,
    repository: String,
    reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedImage {
    #[serde(skip)]
    pub rootfs: PathBuf,
    pub digest: String,
    pub env: BTreeMap<String, String>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
}

pub(crate) struct LayerBlobCache {
    blobs: PathBuf,
    bytes: u64,
    capacity: u64,
    compressed: lru::LruCache<String, u64>,
    enabled: bool,
}

pub(crate) fn storage_pressure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        })
    })
}

impl LayerBlobCache {
    pub(crate) fn new(blobs: PathBuf) -> Self {
        Self {
            blobs,
            bytes: 0,
            capacity: 0,
            compressed: lru::LruCache::unbounded(),
            enabled: true,
        }
    }

    fn observe_image(&mut self, layers: &[Descriptor]) {
        let mut seen = std::collections::BTreeSet::new();
        let bytes = layers
            .iter()
            .filter(|layer| seen.insert(&layer.digest))
            .try_fold(0u64, |total, layer| total.checked_add(layer.size?));
        if let Some(bytes) = bytes {
            self.capacity = self.capacity.max(bytes);
        }
    }

    fn fetch(
        &mut self,
        store: &ImageStore,
        registry: &mut RegistryClient<'_>,
        layer: &Descriptor,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<PathBuf> {
        if self.compressed.get(&layer.digest).is_some() {
            return store.fetch_blob_in(registry, layer, progress, &self.blobs);
        }
        let Some(bytes) = layer.size.filter(|bytes| *bytes <= self.capacity) else {
            return store.fetch_blob(registry, layer, progress);
        };
        while self.bytes > self.capacity - bytes {
            let (id, size) = self
                .compressed
                .pop_lru()
                .context("layer scope accounting drift")?;
            self.bytes -= size;
            fs::remove_file(self.blobs.join(digest_hex(&id)?))?;
        }
        let blob = store.fetch_blob_in(registry, layer, progress, &self.blobs)?;
        self.compressed.put(layer.digest.clone(), bytes);
        self.bytes += bytes;
        Ok(blob)
    }

    fn release(&mut self) -> anyhow::Result<()> {
        self.enabled = false;
        while let Some((id, size)) = self.compressed.pop_lru() {
            self.bytes -= size;
            fs::remove_file(self.blobs.join(digest_hex(&id)?))?;
        }
        Ok(())
    }
}

/// A resolved manifest/config; layer contents need not be downloaded yet.
pub(crate) struct ResolvedImage {
    pub(crate) prepared: PreparedImage,
    pub(crate) config_digest: String,
    reference: String,
    image_ref: ImageReference,
    #[cfg(target_os = "linux")]
    platform: String,
    layers: Vec<Descriptor>,
}
impl ResolvedImage {
    pub(crate) fn report_cached(&self, progress: &mut dyn FnMut(PullProgress)) {
        for layer in &self.layers {
            progress(PullProgress::LayerReady {
                digest: layer.digest.clone(),
                cached: true,
            });
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageStore {
    pub(crate) root: PathBuf,
    client: Client,
    /// Blob downloads only: follows storage-backend redirects, including a
    /// plain-HTTP one to another host or port. Every other request uses the
    /// strict client above.
    blob_client: Client,
    credentials: Option<RegistryCredentials>,
    #[cfg(target_os = "linux")]
    pub(crate) prefix_view_digest: Option<String>,
    seeded_blobs: Option<PathBuf>,
}

/// Registry credentials for authenticated pulls; held in memory only.
#[derive(Clone)]
pub struct RegistryCredentials {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for RegistryCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistryCredentials")
            .field("username", &self.username)
            .field("password", &"«redacted»")
            .finish()
    }
}

#[derive(Deserialize)]
struct DockerConfigFile {
    #[serde(default)]
    auths: BTreeMap<String, DockerAuthEntry>,
}

#[derive(Deserialize)]
struct DockerAuthEntry {
    auth: Option<String>,
    username: Option<String>,
    password: Option<String>,
}

fn docker_config_path() -> Option<PathBuf> {
    std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .map(|directory| directory.join("config.json"))
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".docker").join("config.json"))
        })
}

fn docker_config_keys(registry: &str) -> Vec<String> {
    let mut keys = vec![
        registry.to_owned(),
        format!("https://{registry}"),
        format!("http://{registry}"),
        format!("https://{registry}/v1/"),
    ];
    if matches!(
        registry,
        "docker.io" | "index.docker.io" | "registry-1.docker.io"
    ) {
        keys.push("https://index.docker.io/v1/".into());
        keys.push("index.docker.io".into());
    }
    keys
}

fn docker_config_credentials_at(
    path: &Path,
    registry: &str,
) -> anyhow::Result<Option<RegistryCredentials>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let config: DockerConfigFile = serde_json::from_slice(&bytes).context("parse Docker config")?;
    let keys = docker_config_keys(registry);
    let entry = keys
        .iter()
        .find_map(|key| config.auths.get(key))
        .or_else(|| {
            config.auths.iter().find_map(|(key, entry)| {
                keys.iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                    .then_some(entry)
            })
        });
    let Some(entry) = entry else {
        return Ok(None);
    };
    if let (Some(username), Some(password)) = (&entry.username, &entry.password)
        && !username.is_empty()
    {
        return Ok(Some(RegistryCredentials {
            username: username.clone(),
            password: password.clone(),
        }));
    }
    let Some(auth) = entry.auth.as_deref().filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(auth)
        .context("decode Docker config auth")?;
    let decoded = String::from_utf8(decoded).context("Docker config auth is not UTF-8")?;
    let (username, password) = decoded
        .split_once(':')
        .context("Docker config auth has no username/password separator")?;
    if username.is_empty() {
        return Ok(None);
    }
    Ok(Some(RegistryCredentials {
        username: username.to_owned(),
        password: password.to_owned(),
    }))
}

/// Credentials for `image` from Docker's config `auths` map, when present.
pub(crate) fn docker_config_credentials(
    image: &str,
) -> anyhow::Result<Option<RegistryCredentials>> {
    let reference = ImageReference::parse(image)?;
    let Some(path) = docker_config_path() else {
        return Ok(None);
    };
    docker_config_credentials_at(&path, &reference.registry)
}

/// Synchronous observations of OCI image preparation. Byte counts represent
/// compressed blob bytes actually received, not extracted filesystem size.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PullProgress {
    /// Waiting for another preparation to release its image lock.
    Waiting,
    /// Resolving manifests, authentication and image configuration.
    Resolving,
    /// Downloading one layer; completion still requires verification/extraction.
    Downloading {
        /// Content digest identifying the layer.
        digest: String,
        /// Bytes received so far; zero is emitted before contacting the registry.
        downloaded: u64,
        /// Expected compressed size, if known from the manifest or HTTP response.
        total: Option<u64>,
    },
    /// Checking downloaded or already cached bytes against their digest.
    Verifying {
        /// Content digest being checked.
        digest: String,
    },
    /// Applying a verified layer, including its whiteouts, in manifest order.
    Extracting {
        /// Content digest being applied.
        digest: String,
    },
    /// A layer has been applied, or belongs to an already prepared rootfs.
    LayerReady {
        /// Content digest of the completed layer.
        digest: String,
        /// True when the existing prepared rootfs made extraction unnecessary.
        cached: bool,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct Descriptor {
    #[serde(rename = "mediaType", default)]
    media_type: String,
    digest: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    platform: Option<Platform>,
}

#[derive(Debug, Clone, Deserialize)]
struct Platform {
    architecture: String,
    os: String,
    #[serde(default)]
    variant: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImageIndex {
    manifests: Vec<Descriptor>,
}

#[derive(Debug, Deserialize)]
struct ImageManifest {
    config: Descriptor,
    layers: Vec<Descriptor>,
}

#[derive(Debug, Default, Deserialize)]
struct ImageConfiguration {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    config: RuntimeConfiguration,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RuntimeConfiguration {
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    entrypoint: Option<Vec<String>>,
    #[serde(default)]
    cmd: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(default)]
    token: String,
    #[serde(default)]
    access_token: String,
}

#[derive(Debug, Serialize)]
struct RootfsMetadata<'a> {
    image: &'a str,
    manifest_digest: &'a str,
}

const TAG_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Serialize, Deserialize)]
struct PreparedRecord {
    checked_at: u64,
    prepared: PreparedImage,
}

impl ImageStore {
    pub fn new(root: Option<PathBuf>) -> anyhow::Result<Self> {
        let root = match root {
            Some(root) => root,
            None => default_store_dir()?,
        };
        fs::create_dir_all(root.join("blobs/sha256"))?;
        fs::create_dir_all(root.join("rootfs-v3/sha256"))?;
        fs::create_dir_all(root.join("metadata/sha256"))?;
        fs::create_dir_all(root.join("locks"))?;
        let client = registry_client(false, &[])?;
        let blob_client = registry_client(true, &insecure_blob_hosts())?;
        Ok(Self {
            root,
            client,
            blob_client,
            credentials: None,
            #[cfg(target_os = "linux")]
            prefix_view_digest: None,
            seeded_blobs: None,
        })
    }

    /// Credentials for authenticated pulls; apply before the first fetch.
    pub fn set_registry_credentials(&mut self, credentials: RegistryCredentials) {
        self.credentials = Some(credentials);
    }

    pub(crate) fn with_seeded_blobs(mut self, blobs: Option<&Path>) -> Self {
        self.seeded_blobs = blobs.map(Path::to_owned);
        self
    }

    pub fn prepare(&self, image: &str) -> anyhow::Result<PreparedImage> {
        self.prepare_for_architecture(image, host_architecture()?)
    }

    pub(crate) fn prepare_for_architecture(
        &self,
        image: &str,
        architecture: &str,
    ) -> anyhow::Result<PreparedImage> {
        self.prepare_with_refresh(image, architecture, false)
    }

    pub(crate) fn prepare_with_refresh(
        &self,
        image: &str,
        architecture: &str,
        refresh: bool,
    ) -> anyhow::Result<PreparedImage> {
        self.prepare_with_progress(image, architecture, refresh, &mut |_| {})
    }

    pub(crate) fn prepare_with_progress(
        &self,
        image: &str,
        architecture: &str,
        refresh: bool,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<PreparedImage> {
        anyhow::ensure!(
            matches!(architecture, "arm64" | "amd64"),
            "unsupported image architecture {architecture}"
        );
        let image_ref = ImageReference::parse(image)?;
        progress(PullProgress::Waiting);
        self.with_prepared_cache(image_ref.clone(), architecture, refresh, || {
            self.resolve_and_prepare(image, architecture, progress)
        })
    }

    fn with_prepared_cache(
        &self,
        image_ref: ImageReference,
        architecture: &str,
        refresh: bool,
        prepare: impl FnOnce() -> anyhow::Result<PreparedImage>,
    ) -> anyhow::Result<PreparedImage> {
        let record = self.prepared_record_path(&image_ref, architecture)?;
        // Lock before contacting the registry, then recheck the record. Separate
        // processes preparing the same reference share the completed result too.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join("locks").join(format!(
                "prepare-{}.lock",
                record.file_stem().unwrap().to_string_lossy()
            )))?;
        lock.lock_exclusive()?;
        if !refresh
            && let Some(prepared) =
                self.cached_prepared(&record, &image_ref.reference, SystemTime::now())
        {
            return Ok(prepared);
        }
        let prepared = prepare()?;
        let record_data = PreparedRecord {
            checked_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            prepared: prepared.clone(),
        };
        let bytes = serde_json::to_vec(&record_data)?;
        fs::create_dir_all(record.parent().unwrap())?;
        Persistence::atomic_write(&record, &bytes, 0o600)?;
        // Also make the returned platform digest immediately usable offline.
        let pinned = ImageReference {
            reference: prepared.digest.clone(),
            ..image_ref
        };
        Persistence::atomic_write(
            &self.prepared_record_path(&pinned, architecture)?,
            &bytes,
            0o600,
        )?;
        Ok(prepared)
    }

    fn prepared_record_path(
        &self,
        image: &ImageReference,
        architecture: &str,
    ) -> anyhow::Result<PathBuf> {
        let key = serde_json::to_vec(&(
            &image.registry,
            &image.repository,
            &image.reference,
            architecture,
        ))?;
        Ok(self.root.join("metadata/prepared-v1").join(format!(
            "{}.json",
            crate::util::encode_hex(&Sha256::digest(&key))
        )))
    }

    fn cached_prepared(
        &self,
        path: &Path,
        reference: &str,
        now: SystemTime,
    ) -> Option<PreparedImage> {
        let mut record: PreparedRecord = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        if !reference.starts_with("sha256:") {
            let checked = UNIX_EPOCH.checked_add(Duration::from_secs(record.checked_at))?;
            if now.duration_since(checked).ok()? >= TAG_CACHE_TTL {
                return None;
            }
        }
        record.prepared.rootfs = self
            .root
            .join("rootfs-v3/sha256")
            .join(digest_hex(&record.prepared.digest).ok()?);
        fs::symlink_metadata(&record.prepared.rootfs)
            .ok()?
            .is_dir()
            .then_some(record.prepared)
    }

    fn resolve_and_prepare(
        &self,
        image: &str,
        architecture: &str,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<PreparedImage> {
        let resolved = self.resolve_with_progress(image, architecture, progress)?;
        self.extract_resolved(&resolved, progress, false, None, None)?;
        Ok(resolved.prepared)
    }

    pub(crate) fn resolve_with_progress(
        &self,
        image: &str,
        architecture: &str,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<ResolvedImage> {
        let image_ref = ImageReference::parse(image)?;
        progress(PullProgress::Resolving);
        let mut registry = RegistryClient::new(
            &self.client,
            &self.blob_client,
            image_ref.clone(),
            self.credentials.as_ref(),
        );
        let (mut body, mut manifest_digest) = registry.fetch_manifest(&image_ref.reference)?;
        let value: serde_json::Value = serde_json::from_slice(&body)
            .with_context(|| format!("decode OCI manifest for {image}"))?;
        if value.get("manifests").is_some() {
            let index: ImageIndex = serde_json::from_value(value)?;
            let descriptor = select_platform(&index.manifests, architecture)?;
            let fetched = registry.fetch_manifest(&descriptor.digest)?;
            body = fetched.0;
            manifest_digest = fetched.1;
            verify_digest(&descriptor.digest, &body)?;
        }
        let manifest: ImageManifest = serde_json::from_slice(&body)
            .with_context(|| format!("decode image manifest for {image}"))?;
        let manifest_dir = self.root.join("metadata/manifests-v1");
        fs::create_dir_all(&manifest_dir)?;
        Persistence::atomic_write(
            &manifest_dir.join(format!("{}.json", digest_hex(&manifest_digest)?)),
            &body,
            0o600,
        )?;
        let config_path = self.fetch_blob(&mut registry, &manifest.config, &mut |_| {})?;
        let config: ImageConfiguration = serde_json::from_reader(File::open(config_path)?)
            .with_context(|| format!("decode image configuration for {image}"))?;

        anyhow::ensure!(
            config.os == "linux" && config.architecture == architecture,
            "image platform is {}/{}, expected linux/{architecture}",
            config.os,
            config.architecture
        );
        Ok(ResolvedImage {
            prepared: PreparedImage {
                rootfs: self
                    .root
                    .join("rootfs-v3/sha256")
                    .join(digest_hex(&manifest_digest)?),
                digest: manifest_digest,
                env: parse_env(config.config.env.unwrap_or_default()),
                entrypoint: config.config.entrypoint.unwrap_or_default(),
                cmd: config.config.cmd.unwrap_or_default(),
            },
            config_digest: manifest.config.digest,
            reference: image.into(),
            image_ref,
            #[cfg(target_os = "linux")]
            platform: format!("linux/{architecture}"),
            layers: manifest.layers,
        })
    }

    pub(crate) fn extract_resolved(
        &self,
        resolved: &ResolvedImage,
        progress: &mut dyn FnMut(PullProgress),
        retire_downloads: bool,
        prefix_store: Option<&super::store::LocalStore>,
        layer_reuse: Option<&mut LayerBlobCache>,
    ) -> anyhow::Result<Option<PrefixView>> {
        let Some(cache) = layer_reuse.filter(|cache| cache.enabled) else {
            return self.extract_resolved_inner(
                resolved,
                progress,
                retire_downloads,
                prefix_store,
                None,
            );
        };
        anyhow::ensure!(
            !retire_downloads && prefix_store.is_none(),
            "shared compressed layers require durable Compose preparation"
        );
        cache.observe_image(&resolved.layers);
        let outcome = self.extract_resolved_inner(resolved, progress, false, None, Some(cache));
        if outcome.as_ref().is_err_and(storage_pressure)
            && cache.bytes != 0
            && !resolved.prepared.rootfs.try_exists()?
        {
            // Retry from the original layer sequence after freeing the shared blobs.
            cache
                .release()
                .context("release shared layers before storage retry")?;
            return self.extract_resolved_inner(resolved, progress, false, None, None);
        }
        outcome
    }

    fn extract_resolved_inner(
        &self,
        resolved: &ResolvedImage,
        progress: &mut dyn FnMut(PullProgress),
        retire_downloads: bool,
        prefix_store: Option<&super::store::LocalStore>,
        mut layer_reuse: Option<&mut LayerBlobCache>,
    ) -> anyhow::Result<Option<PrefixView>> {
        let scoped = layer_reuse.is_some();
        #[cfg(not(target_os = "linux"))]
        let _ = prefix_store;
        let manifest_digest = &resolved.prepared.digest;
        let image = resolved.reference.as_str();
        let mut registry = RegistryClient::new(
            &self.client,
            &self.blob_client,
            resolved.image_ref.clone(),
            self.credentials.as_ref(),
        );
        let manifest_hex = digest_hex(manifest_digest)?;
        let rootfs = self.root.join("rootfs-v3/sha256").join(manifest_hex);
        let lock_path = self.root.join("locks").join(format!("{manifest_hex}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        progress(PullProgress::Waiting);
        lock.lock_exclusive()?;
        if rootfs.is_dir() {
            resolved.report_cached(progress);
            return Ok(None);
        }
        let disposable = retire_downloads && self.seeded_blobs.is_none();
        let mut last_use = BTreeMap::new();
        if disposable {
            for (index, layer) in resolved.layers.iter().enumerate() {
                if layer.digest != resolved.config_digest {
                    last_use.insert(layer.digest.as_str(), index);
                }
            }
        }
        let release_input = |index: usize| -> anyhow::Result<()> {
            let digest = &resolved.layers[index].digest;
            if last_use.get(digest.as_str()) == Some(&index) {
                let path = self.root.join("blobs/sha256").join(digest_hex(digest)?);
                fs::remove_file(&path)
                    .with_context(|| format!("release private OCI layer {}", path.display()))?;
            }
            Ok(())
        };
        let mut apply = |indices: std::ops::Range<usize>,
                         destination: &Path,
                         final_pass: bool,
                         progress: &mut dyn FnMut(PullProgress)|
         -> anyhow::Result<()> {
            for index in indices {
                let layer = &resolved.layers[index];
                let blob = match layer_reuse.as_deref_mut() {
                    Some(cache) => cache.fetch(self, &mut registry, layer, progress)?,
                    None => self.fetch_blob(&mut registry, layer, progress)?,
                };
                progress(PullProgress::Extracting {
                    digest: layer.digest.clone(),
                });
                let archive = open_layer(&blob, &layer.media_type, disposable)?;
                if disposable && final_pass {
                    release_input(index)?;
                }
                unpack_layer(archive, destination)?;
                progress(PullProgress::LayerReady {
                    digest: layer.digest.clone(),
                    cached: false,
                });
            }
            Ok(())
        };
        #[cfg(target_os = "linux")]
        let prefix_started = std::time::Instant::now();
        #[cfg(target_os = "linux")]
        let mut reported_prefix = 0;
        #[cfg(not(target_os = "linux"))]
        let reported_prefix = 0;
        #[cfg(target_os = "linux")]
        let view = if let Some(store) = prefix_store
            && crate::env::cache::experiment_setting(
                "PVISOR_OCI_PREFIX_REUSE",
                crate::env::os("PVISOR_OCI_PREFIX_REUSE").as_deref(),
            )?
            && prefix_view::available()?
            && let Some(base) = prefix::acquire(
                store,
                &resolved.platform,
                &resolved.layers,
                |destination, layers| {
                    apply(0..layers.len(), destination, false, progress)?;
                    reported_prefix = layers.len();
                    prefix_view::index_hardlinks(destination)
                },
            )?
            && let Some(view) = prefix_view::mount(&base.root, &self.root, &rootfs)?
        {
            let suffix_started = std::time::Instant::now();
            if base.reused {
                for layer in &resolved.layers[..base.len] {
                    progress(PullProgress::LayerReady {
                        digest: layer.digest.clone(),
                        cached: true,
                    });
                }
            } else if disposable {
                // The mounted prefix commits this import to the suffix path.
                for index in 0..reported_prefix {
                    release_input(index)?;
                }
            }
            apply(base.len..resolved.layers.len(), &rootfs, true, progress)?;
            crate::util::write_private_json(
                &self.root.join("prefix-import.json"),
                &serde_json::json!({
                    "key": base.key,
                    "layers": base.len,
                    "reused": base.reused,
                    "acquire_and_mount_ms": (suffix_started - prefix_started).as_millis(),
                    "suffix_apply_ms": suffix_started.elapsed().as_millis(),
                }),
            )?;
            Some(view)
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let view = None;
        if view.is_none() {
            let partial = self
                .root
                .join("rootfs-v3/sha256")
                .join(format!(".{manifest_hex}.partial-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&partial)?;
            // A freshly built prefix may prove ineligible for a shared mount.
            // Repeat its extraction into the flat root without reporting its layers twice.
            if let Err(error) = apply(0..reported_prefix, &partial, true, &mut |_| {})
                .and_then(|()| {
                    apply(
                        reported_prefix..resolved.layers.len(),
                        &partial,
                        true,
                        progress,
                    )
                })
                .and_then(|()| fs::rename(&partial, &rootfs).map_err(Into::into))
            {
                let cleanup = super::store::remove_import(&partial);
                if scoped {
                    cleanup.context("clean failed scoped image preparation")?;
                }
                return Err(error);
            }
        }
        let metadata = RootfsMetadata {
            image,
            manifest_digest,
        };
        fs::write(
            self.root
                .join("metadata/sha256")
                .join(format!("{manifest_hex}.json")),
            serde_json::to_vec_pretty(&metadata)?,
        )?;
        lock.unlock()?;

        Ok(view)
    }

    fn fetch_blob(
        &self,
        registry: &mut RegistryClient<'_>,
        descriptor: &Descriptor,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<PathBuf> {
        self.fetch_blob_in(
            registry,
            descriptor,
            progress,
            &self.root.join("blobs/sha256"),
        )
    }

    fn fetch_blob_in(
        &self,
        registry: &mut RegistryClient<'_>,
        descriptor: &Descriptor,
        progress: &mut dyn FnMut(PullProgress),
        blobs: &Path,
    ) -> anyhow::Result<PathBuf> {
        let digest_hex = digest_hex(&descriptor.digest)?;
        if let Some(blobs) = &self.seeded_blobs {
            let path = blobs.join(digest_hex);
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("read seeded OCI blob {}", descriptor.digest))?;
            anyhow::ensure!(
                metadata.is_file() && descriptor.size.is_none_or(|size| metadata.len() == size),
                "invalid seeded OCI blob {}",
                descriptor.digest
            );
            progress(PullProgress::Verifying {
                digest: descriptor.digest.clone(),
            });
            verify_file_digest(&descriptor.digest, &path)?;
            return Ok(path);
        }
        let destination = blobs.join(digest_hex);
        if destination.is_file() {
            progress(PullProgress::Verifying {
                digest: descriptor.digest.clone(),
            });
            verify_file_digest(&descriptor.digest, &destination)?;
            if let Some(size) = descriptor.size {
                anyhow::ensure!(
                    fs::metadata(&destination)?.len() == size,
                    "OCI blob size mismatch for {}",
                    descriptor.digest
                );
            }
            return Ok(destination);
        }
        retry_blob_transfer(|| {
            progress(PullProgress::Downloading {
                digest: descriptor.digest.clone(),
                downloaded: 0,
                total: descriptor.size,
            });
            let mut response = registry.get_blob(&format!(
                "/v2/{}/blobs/{}",
                registry.image.repository, descriptor.digest
            ))?;
            let total = descriptor.size.or(response.content_length());
            // Each execution owns its temporary file and hasher. Failed partial
            // bytes are discarded; only a complete verified blob is published.
            Self::save_blob_in(&mut response, descriptor, total, progress, blobs)
        })
    }

    #[cfg(test)]
    fn save_blob(
        &self,
        reader: &mut impl Read,
        descriptor: &Descriptor,
        total: Option<u64>,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<PathBuf> {
        Self::save_blob_in(
            reader,
            descriptor,
            total,
            progress,
            &self.root.join("blobs/sha256"),
        )
    }

    fn save_blob_in(
        reader: &mut impl Read,
        descriptor: &Descriptor,
        total: Option<u64>,
        progress: &mut dyn FnMut(PullProgress),
        blobs: &Path,
    ) -> anyhow::Result<PathBuf> {
        let destination = blobs.join(digest_hex(&descriptor.digest)?);
        let mut temporary = tempfile::NamedTempFile::new_in(blobs)?;
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            temporary.write_all(&buffer[..read])?;
            size += read as u64;
            progress(PullProgress::Downloading {
                digest: descriptor.digest.clone(),
                downloaded: size,
                total,
            });
        }
        progress(PullProgress::Verifying {
            digest: descriptor.digest.clone(),
        });
        let actual = format!("sha256:{}", crate::util::encode_hex(&hasher.finalize()));
        anyhow::ensure!(
            actual == descriptor.digest,
            "OCI blob digest mismatch: expected {}, got {actual}",
            descriptor.digest
        );
        if let Some(expected) = descriptor.size {
            anyhow::ensure!(
                expected == size,
                "OCI blob size mismatch for {}: expected {expected}, got {size}",
                descriptor.digest
            );
        }
        match temporary.persist_noclobber(&destination) {
            Ok(_) => {}
            Err(error) if destination.is_file() => drop(error),
            Err(error) => return Err(error.error.into()),
        }
        Ok(destination)
    }
}

fn retry_blob_transfer<T>(mut transfer: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match transfer() {
        Err(error) if transient_transfer_error(&error) => {
            std::thread::sleep(Duration::from_millis(100));
            transfer().context("OCI blob transfer failed after one transient-error retry")
        }
        result => result,
    }
}

fn transient_transfer_error(error: &anyhow::Error) -> bool {
    fn transient_http(error: &reqwest::Error) -> bool {
        error.is_timeout() || error.is_connect() || error.is_body()
    }
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(transient_http)
            || cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
                // Response::read wraps the concrete reqwest error. io::Error's
                // source skips its identity; inspect get_ref without text matching.
                // A bare storage timeout/reset is not a network retry signal.
                error
                    .get_ref()
                    .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
                    .is_some_and(transient_http)
            })
    })
}

fn registry_retry_delay(response: &Response, now: SystemTime) -> Option<Duration> {
    if !matches!(
        response.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE
    ) {
        return None;
    }
    let delay = match response.headers().get(RETRY_AFTER) {
        None => Duration::from_secs(1),
        Some(value) => {
            let value = value.to_str().ok()?.trim();
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                Duration::from_secs(value.parse::<u64>().ok()?)
            } else {
                httpdate::parse_http_date(value)
                    .ok()?
                    .duration_since(now)
                    .unwrap_or(Duration::ZERO)
            }
        }
    };
    // Never retry earlier than the server requests, or turn an untrusted header
    // into an unbounded sleep. Long/malformed delays return the original status.
    (delay <= Duration::from_secs(10)).then_some(delay)
}

fn retry_throttled_registry_get(
    mut request: impl FnMut() -> anyhow::Result<Response>,
    mut wait: impl FnMut(Duration),
) -> anyhow::Result<Response> {
    let response = request()?;
    if let Some(delay) = registry_retry_delay(&response, SystemTime::now()) {
        drop(response);
        wait(delay);
        request().context("OCI registry request failed after one rate-limit retry")
    } else {
        Ok(response)
    }
}

struct RegistryClient<'a> {
    client: &'a Client,
    blobs: &'a Client,
    image: ImageReference,
    credentials: Option<&'a RegistryCredentials>,
    token: Option<String>,
}

impl<'a> RegistryClient<'a> {
    fn new(
        client: &'a Client,
        blobs: &'a Client,
        image: ImageReference,
        credentials: Option<&'a RegistryCredentials>,
    ) -> Self {
        Self {
            client,
            blobs,
            image,
            credentials,
            token: None,
        }
    }

    fn fetch_manifest(&mut self, reference: &str) -> anyhow::Result<(Vec<u8>, String)> {
        let path = format!("/v2/{}/manifests/{reference}", self.image.repository);
        let mut response = self.get(&path, Some(MANIFEST_ACCEPT))?;
        let mut body = Vec::new();
        response.read_to_end(&mut body)?;
        let digest = format!("sha256:{}", crate::util::encode_hex(&Sha256::digest(&body)));
        if reference.starts_with("sha256:") {
            verify_digest(reference, &body)?;
        }
        Ok((body, digest))
    }

    fn get(&mut self, path: &str, accept: Option<&str>) -> anyhow::Result<Response> {
        self.get_with(self.client, path, accept)
    }

    fn get_blob(&mut self, path: &str) -> anyhow::Result<Response> {
        self.get_with(self.blobs, path, None)
    }

    fn get_with(
        &mut self,
        client: &Client,
        path: &str,
        accept: Option<&str>,
    ) -> anyhow::Result<Response> {
        let url = format!("https://{}{}", self.image.registry, path);
        let send = |token: Option<&str>| {
            let mut request = client.get(&url);
            if let Some(accept) = accept {
                request = request.header(ACCEPT, accept);
            }
            if let Some(token) = token {
                request = request.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            request.send()
        };
        let response = retry_throttled_registry_get(
            || {
                let mut response = send(self.token.as_deref())?;
                if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                    let challenge = response
                        .headers()
                        .get(WWW_AUTHENTICATE)
                        .and_then(|value| value.to_str().ok())
                        .context("OCI registry omitted the Bearer authentication challenge")?;
                    let token = self.fetch_token(challenge)?;
                    self.token = Some(token);
                    response = send(self.token.as_deref())?;
                }
                Ok(response)
            },
            std::thread::sleep,
        )?;
        response
            .error_for_status()
            .with_context(|| format!("request OCI registry URL {url}"))
    }

    fn fetch_token(&self, challenge: &str) -> anyhow::Result<String> {
        let request = self.token_request(challenge)?;
        let response = retry_throttled_registry_get(
            || {
                Ok(request
                    .try_clone()
                    .context("clone registry token GET")?
                    .send()?)
            },
            std::thread::sleep,
        )?;
        let response: TokenResponse = response.error_for_status()?.json()?;
        let token = if response.token.is_empty() {
            response.access_token
        } else {
            response.token
        };
        anyhow::ensure!(
            !token.is_empty(),
            "registry token response contained no token"
        );
        Ok(token)
    }

    fn token_request(&self, challenge: &str) -> anyhow::Result<reqwest::blocking::RequestBuilder> {
        let fields = parse_bearer_challenge(challenge)?;
        let realm = fields
            .get("realm")
            .context("Bearer challenge has no realm")?;
        let realm = reqwest::Url::parse(realm).context("invalid registry token realm")?;
        anyhow::ensure!(
            realm.scheme() == "https"
                && realm.host_str().is_some()
                && realm.username().is_empty()
                && realm.password().is_none()
                && realm.fragment().is_none(),
            "registry token realm must be HTTPS without credentials or fragment"
        );
        let mut request = self.client.get(realm);
        if let Some(credentials) = self.credentials {
            request = request.basic_auth(&credentials.username, Some(&credentials.password));
        }
        if let Some(service) = fields.get("service") {
            request = request.query(&[("service", service)]);
        }
        let scope = fields
            .get("scope")
            .cloned()
            .unwrap_or_else(|| format!("repository:{}:pull", self.image.repository));
        Ok(request.query(&[("scope", &scope)]))
    }
}

impl ImageReference {
    fn parse(value: &str) -> anyhow::Result<Self> {
        let value = value
            .strip_prefix("docker://")
            .or_else(|| value.strip_prefix("oci://"))
            .unwrap_or(value);
        anyhow::ensure!(!value.trim().is_empty(), "OCI image reference is empty");
        let (name, reference) = if let Some((name, digest)) = value.rsplit_once('@') {
            (name, digest.to_owned())
        } else {
            let last_slash = value.rfind('/');
            let last_colon = value.rfind(':');
            if last_colon.is_some_and(|colon| last_slash.is_none_or(|slash| colon > slash)) {
                let colon = last_colon.expect("checked above");
                (&value[..colon], value[colon + 1..].to_owned())
            } else {
                (value, "latest".to_owned())
            }
        };
        anyhow::ensure!(
            !name.is_empty() && !reference.is_empty(),
            "invalid OCI image reference `{value}`"
        );
        let mut parts = name.split('/');
        let first = parts.next().expect("non-empty above");
        let explicit_registry = first.contains('.') || first.contains(':') || first == "localhost";
        let (registry, mut repository) = if explicit_registry {
            (first.to_owned(), parts.collect::<Vec<_>>().join("/"))
        } else {
            ("registry-1.docker.io".to_owned(), name.to_owned())
        };
        anyhow::ensure!(
            !repository.is_empty(),
            "image reference `{value}` has no repository"
        );
        let registry = match registry.as_str() {
            "docker.io" | "index.docker.io" => "registry-1.docker.io".to_owned(),
            _ => registry,
        };
        if registry == "registry-1.docker.io" && !repository.contains('/') {
            repository = format!("library/{repository}");
        }
        Ok(Self {
            registry,
            repository,
            reference,
        })
    }
}

/// Canonical identity for shared cache references, using the registry parser.
pub(crate) fn cache_reference(image: &str) -> anyhow::Result<(String, bool)> {
    let reference = ImageReference::parse(image)?;
    let pinned = reference.reference.starts_with("sha256:");
    if pinned {
        digest_hex(&reference.reference)?;
    }
    Ok((
        format!(
            "{}/{}@{}",
            reference.registry, reference.repository, reference.reference
        ),
        pinned,
    ))
}

fn default_store_dir() -> anyhow::Result<PathBuf> {
    Ok(crate::image::store::LocalStore::discover(None)?.root)
}

fn host_architecture() -> anyhow::Result<&'static str> {
    Ok(match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => bail!("libkrun OCI images are unsupported on host architecture {other}"),
    })
}

fn select_platform<'a>(
    manifests: &'a [Descriptor],
    architecture: &str,
) -> anyhow::Result<&'a Descriptor> {
    manifests
        .iter()
        .find(|descriptor| {
            descriptor.platform.as_ref().is_some_and(|platform| {
                platform.os == "linux"
                    && platform.architecture == architecture
                    && (architecture != "arm64"
                        || platform
                            .variant
                            .as_deref()
                            .is_none_or(|value| value == "v8"))
            })
        })
        .with_context(|| format!("image has no linux/{architecture} manifest"))
}

fn parse_env(values: Vec<String>) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter_map(|value| {
            let (key, value) = value.split_once('=')?;
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn parse_bearer_challenge(value: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let value = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .context("OCI registry requested unsupported authentication")?;
    let mut result = BTreeMap::new();
    for field in value.split(',') {
        let (key, value) = field
            .trim()
            .split_once('=')
            .context("invalid Bearer challenge")?;
        result.insert(key.to_owned(), value.trim_matches('"').to_owned());
    }
    Ok(result)
}

pub(crate) fn digest_hex(digest: &str) -> anyhow::Result<&str> {
    let value = digest
        .strip_prefix("sha256:")
        .context("pVisor v1 only supports sha256 OCI digests")?;
    anyhow::ensure!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid sha256 digest `{digest}`"
    );
    Ok(value)
}

pub(crate) fn verify_digest(expected: &str, body: &[u8]) -> anyhow::Result<()> {
    digest_hex(expected)?;
    let actual = format!("sha256:{}", crate::util::encode_hex(&Sha256::digest(body)));
    anyhow::ensure!(
        actual == expected,
        "digest mismatch: expected {expected}, got {actual}"
    );
    Ok(())
}

fn verify_file_digest(expected: &str, path: &Path) -> anyhow::Result<()> {
    digest_hex(expected)?;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = format!("sha256:{}", crate::util::encode_hex(&hasher.finalize()));
    anyhow::ensure!(
        actual == expected,
        "cached OCI blob {} is corrupt",
        path.display()
    );
    Ok(())
}

pub(crate) fn apply_layer(blob: &Path, media_type: &str, rootfs: &Path) -> anyhow::Result<()> {
    unpack_layer(open_layer(blob, media_type, false)?, rootfs)
}

fn open_layer(blob: &Path, media_type: &str, private: bool) -> anyhow::Result<File> {
    let input = File::open(blob)?;
    let raw = media_type.ends_with(".tar")
        || media_type == "application/octet-stream"
        || media_type.is_empty();
    if raw && private {
        // The import owns the verified bytes. Its last reader may unlink the name.
        return Ok(input);
    }
    let mut output = tempfile::tempfile()?;
    if media_type.ends_with("+gzip")
        || matches!(
            media_type,
            "application/vnd.docker.image.rootfs.diff.tar.gzip"
                | "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip"
        )
    {
        std::io::copy(&mut GzDecoder::new(input), &mut output)?;
    } else if media_type.ends_with("+zstd") {
        std::io::copy(&mut zstd::stream::read::Decoder::new(input)?, &mut output)?;
    } else if raw {
        std::io::copy(&mut std::io::BufReader::new(input), &mut output)?;
    } else {
        bail!("unsupported OCI layer media type `{media_type}`");
    }
    output.rewind()?;
    Ok(output)
}

fn record_unsupported(
    unsupported: &mut BTreeMap<String, Vec<PathBuf>>,
    feature: &str,
    relative: &Path,
) {
    let paths = unsupported.entry(feature.to_owned()).or_default();
    if paths.len() < 8 {
        paths.push(relative.to_owned());
    }
}

fn audit_oci_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    relative: &Path,
    unsupported: &mut BTreeMap<String, Vec<PathBuf>>,
) -> anyhow::Result<()> {
    let kind = entry.header().entry_type();
    if kind.is_character_special() || kind.is_block_special() {
        record_unsupported(unsupported, "device node", relative);
    }
    if let Some(extensions) = entry.pax_extensions()? {
        for extension in extensions {
            let extension = extension?;
            let key = extension.key()?;
            if let Some(name) = key
                .strip_prefix("SCHILY.xattr.")
                .or_else(|| key.strip_prefix("LIBARCHIVE.xattr."))
            {
                record_unsupported(unsupported, &format!("xattr {name}"), relative);
            }
        }
    }
    Ok(())
}

fn unpack_layer(mut file: File, rootfs: &Path) -> anyhow::Result<()> {
    let mut archive = tar::Archive::new(&mut file);
    let mut unsupported = BTreeMap::new();
    let mut whiteouts = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let relative = clean_relative(&entry.path()?)?;
        audit_oci_entry(&mut entry, &relative, &mut unsupported)?;
        if let Some(whiteout) = whiteout(&relative)? {
            whiteouts.push(whiteout);
        }
    }
    if !unsupported.is_empty() {
        let mut message = String::from("OCI image uses features Image Pack V1 cannot preserve:");
        for (feature, paths) in &unsupported {
            let sample = paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            message.push_str(&format!("\n  {feature}: {sample}"));
        }
        bail!("{message}");
    }
    for whiteout in whiteouts {
        match whiteout {
            Whiteout::Remove(path) => remove_relative(rootfs, &path)?,
            Whiteout::Opaque(path) => clear_relative_directory(rootfs, &path)?,
        }
    }

    file.rewind()?;
    let mut archive = tar::Archive::new(file);
    archive.set_preserve_permissions(true);
    #[cfg(unix)]
    let mut deferred_directory_modes = BTreeMap::new();
    let mut directory_mtimes = BTreeMap::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let relative = clean_relative(&entry.path()?)?;
        if whiteout(&relative)?.is_some() {
            continue;
        }
        #[cfg(unix)]
        make_ancestor_directories_writable(rootfs, &relative, &mut deferred_directory_modes)?;
        // A rootless extractor cannot preserve an OCI entry's uid/gid. On
        // Linux, retaining setuid/setgid would therefore grant the host
        // user's identity inside the guest instead of the image owner. pVisor
        // VM workloads currently start as guest root, so stripping the bits
        // preserves execution while avoiding that incorrect privilege shift.
        #[cfg(target_os = "linux")]
        let sanitized_mode = entry.header().mode()? & !0o6000;
        #[cfg(unix)]
        let directory_mode = if entry.header().entry_type().is_dir() {
            Some({
                #[cfg(target_os = "linux")]
                {
                    sanitized_mode
                }
                #[cfg(not(target_os = "linux"))]
                {
                    entry.header().mode()?
                }
            })
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let linux_owner = (
            entry.header().uid().unwrap_or(0),
            entry.header().gid().unwrap_or(0),
        );
        if entry.header().entry_type().is_hard_link() {
            let source = entry.link_name()?.context("OCI hard link has no source")?;
            prepare_hard_link(rootfs, &relative, &source)?;
        }
        let unpacked = entry.unpack_in(rootfs)?;
        anyhow::ensure!(
            unpacked,
            "OCI layer entry escaped rootfs: {}",
            relative.display()
        );
        #[cfg(target_os = "linux")]
        if !entry.header().entry_type().is_dir() && !entry.header().entry_type().is_symlink() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                rootfs.join(&relative),
                fs::Permissions::from_mode(sanitized_mode),
            )?;
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let path = rootfs.join(&relative);
            let metadata = fs::symlink_metadata(&path)?;
            let mode = metadata.mode();
            let temporarily_writable = !metadata.file_type().is_symlink() && mode & 0o200 == 0;
            if temporarily_writable {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode | 0o200))?;
            }
            let override_stat = format!("{}:{}:0{:o}", linux_owner.0, linux_owner.1, mode);
            let xattr_result = pvisor_overlay_core::sys::set_xattr(
                &path,
                std::ffi::OsStr::new("user.containers.override_stat"),
                override_stat.as_bytes(),
                0,
            );
            if temporarily_writable {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            }
            xattr_result?;
        }
        #[cfg(unix)]
        if let Some(mode) = directory_mode {
            use std::os::unix::fs::PermissionsExt;
            directory_mtimes.insert(
                relative.clone(),
                UNIX_EPOCH
                    .checked_add(Duration::from_secs(entry.header().mtime()?))
                    .context("OCI directory mtime overflow")?,
            );
            deferred_directory_modes.insert(relative.clone(), mode);
            fs::set_permissions(
                rootfs.join(&relative),
                fs::Permissions::from_mode(mode | 0o700),
            )?;
        }
    }
    #[cfg(unix)]
    restore_directory_modes(rootfs, deferred_directory_modes, directory_mtimes)?;
    Ok(())
}

#[cfg(unix)]
fn make_ancestor_directories_writable(
    rootfs: &Path,
    relative: &Path,
    deferred_modes: &mut BTreeMap<PathBuf, u32>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut relative_directory = PathBuf::new();
    for component in relative
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
    {
        relative_directory.push(component.as_os_str());
        let directory = rootfs.join(&relative_directory);
        let metadata = match fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "OCI layer entry traverses non-directory {}",
            directory.display()
        );
        let mode = metadata.permissions().mode() & 0o7777;
        deferred_modes
            .entry(relative_directory.clone())
            .or_insert(mode);
        if mode & 0o700 != 0o700 {
            fs::set_permissions(&directory, fs::Permissions::from_mode(mode | 0o700))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn restore_directory_modes(
    rootfs: &Path,
    deferred_modes: BTreeMap<PathBuf, u32>,
    directory_mtimes: BTreeMap<PathBuf, SystemTime>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut directories = deferred_modes.into_iter().collect::<Vec<_>>();
    directories.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (relative, mode) in directories {
        let directory = rootfs.join(&relative);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                // Entry::unpack_in skips root headers and defers no directory
                // timestamps. Restore them after children so scoped reimports
                // preserve OCI metadata instead of the extraction wall clock.
                if let Some(mtime) = directory_mtimes.get(&relative) {
                    use std::os::unix::fs::OpenOptionsExt;
                    OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(&directory)?
                        .set_times(fs::FileTimes::new().set_modified(*mtime))?;
                }
                fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

enum Whiteout {
    Remove(PathBuf),
    Opaque(PathBuf),
}

fn whiteout(path: &Path) -> anyhow::Result<Option<Whiteout>> {
    use std::os::unix::ffi::OsStrExt;
    let Some(name) = path.file_name() else {
        return Ok(None);
    };
    let name = name.as_bytes();
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if name == b".wh..wh..opq" {
        return Ok(Some(Whiteout::Opaque(parent.to_path_buf())));
    }
    let Some(target) = name.strip_prefix(b".wh.") else {
        return Ok(None);
    };
    anyhow::ensure!(
        !target.is_empty() && target != b"." && target != b".." && !target.contains(&0),
        "unsafe OCI whiteout {}",
        path.display()
    );
    Ok(Some(Whiteout::Remove(
        parent.join(std::ffi::OsStr::from_bytes(target)),
    )))
}

fn clean_relative(path: &Path) -> anyhow::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => clean.push(value),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("unsafe OCI layer path {}", path.display())
            }
        }
    }
    Ok(clean)
}

// tar overwrites regular files and symlinks, but hard_link returns EEXIST.
// OCI layer entries must also replace a hard link's existing destination.
fn prepare_hard_link(root: &Path, target: &Path, source: &Path) -> anyhow::Result<()> {
    let source = clean_relative(source)?;
    anyhow::ensure!(
        !source.as_os_str().is_empty() && !source.starts_with(target),
        "OCI hard link source overlaps destination"
    );
    // Validate the source before removing anything. In particular, a broken
    // or escaping source must not destroy a valid lower-layer destination.
    let resolved = root.join(&source).canonicalize()?;
    anyhow::ensure!(
        resolved.starts_with(root.canonicalize()?),
        "OCI hard link source escaped rootfs"
    );
    anyhow::ensure!(
        fs::metadata(&resolved)?.is_file(),
        "OCI hard link source is not a file"
    );
    anyhow::ensure!(
        !resolved.starts_with(root.join(target)),
        "OCI hard link source overlaps destination"
    );
    remove_relative(root, target)
}

fn ensure_no_symlink_ancestors(root: &Path, relative: &Path) -> anyhow::Result<()> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                bail!("OCI whiteout traverses symlink {}", current.display())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn remove_relative(root: &Path, relative: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "unsafe OCI deletion {}",
        relative.display()
    );
    ensure_no_symlink_ancestors(root, relative.parent().unwrap_or_else(|| Path::new("")))?;
    let target = root.join(relative);
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir_all(target)?
        }
        Ok(_) => fs::remove_file(target)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn clear_relative_directory(root: &Path, relative: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_))),
        "unsafe OCI opaque path {}",
        relative.display()
    );
    ensure_no_symlink_ancestors(root, relative)?;
    let target = root.join(relative);
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            for entry in fs::read_dir(target)? {
                let path = entry?.path();
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    fs::remove_dir_all(path)?;
                } else {
                    fs::remove_file(path)?;
                }
            }
        }
        Ok(_) => bail!(
            "opaque OCI whiteout targets a non-directory: {}",
            target.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn layer_cache_budget_counts_distinct_blobs_once() {
        let mut cache = LayerBlobCache::new(PathBuf::new());
        let layer = |digest: &str, size| Descriptor {
            media_type: String::new(),
            digest: digest.into(),
            size,
            platform: None,
        };
        let a = layer("sha256:a", Some(3));
        let b = layer("sha256:b", Some(5));
        cache.observe_image(&[a.clone(), a.clone(), b]);
        assert_eq!(cache.capacity, 8);
        cache.observe_image(&[a, layer("sha256:c", None)]);
        assert_eq!(cache.capacity, 8);
    }

    #[test]
    fn scoped_storage_retry_recognizes_wrapped_capacity_errors() {
        for kind in [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::QuotaExceeded,
        ] {
            let error =
                anyhow::Error::new(std::io::Error::from(kind)).context("copy layer contents");
            assert!(storage_pressure(&error));
        }
        let error = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("copy layer contents");
        assert!(!storage_pressure(&error));
    }

    fn registry_response(status: u16, retry_after: Option<&str>) -> Response {
        let mut response = axum::http::Response::builder().status(status);
        if let Some(value) = retry_after {
            response = response.header(RETRY_AFTER, value);
        }
        response.body(Vec::<u8>::new()).unwrap().into()
    }

    #[test]
    fn registry_retry_after_is_respected_and_bounded() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            registry_retry_delay(&registry_response(429, None), now),
            Some(Duration::from_secs(1))
        );
        for (header, expected) in [
            ("0", Some(0)),
            ("10", Some(10)),
            (" 2 ", Some(2)),
            ("11", None),
            ("-1", None),
            ("+1", None),
            ("18446744073709551616", None),
            ("garbage", None),
        ] {
            assert_eq!(
                registry_retry_delay(&registry_response(429, Some(header)), now),
                expected.map(Duration::from_secs),
                "{header}"
            );
        }
        for seconds in [3, 11] {
            let date = httpdate::fmt_http_date(now + Duration::from_secs(seconds));
            assert_eq!(
                registry_retry_delay(&registry_response(503, Some(&date)), now),
                if seconds <= 10 {
                    Some(Duration::from_secs(seconds))
                } else {
                    None
                }
            );
        }
        let past = httpdate::fmt_http_date(now - Duration::from_secs(1));
        assert_eq!(
            registry_retry_delay(&registry_response(429, Some(&past)), now),
            Some(Duration::ZERO)
        );
        for status in [200, 401, 403, 404, 500] {
            assert_eq!(
                registry_retry_delay(&registry_response(status, Some("1")), now),
                None
            );
        }
    }

    #[test]
    fn registry_throttling_retries_once_without_hiding_persistent_errors() {
        for status in [429, 503] {
            let mut calls = 0;
            let mut waits = Vec::new();
            let response = retry_throttled_registry_get(
                || {
                    calls += 1;
                    Ok(registry_response(
                        if calls == 1 { status } else { 200 },
                        Some("0"),
                    ))
                },
                |delay| waits.push(delay),
            )
            .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(calls, 2);
            assert_eq!(waits, [Duration::ZERO]);
        }
        let mut calls = 0;
        let response = retry_throttled_registry_get(
            || {
                calls += 1;
                Ok(registry_response(429, Some("0")))
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert!(response.error_for_status().is_err());
        calls = 0;
        let response = retry_throttled_registry_get(
            || {
                calls += 1;
                Ok(registry_response(404, None))
            },
            |_| panic!("must not wait for a missing image"),
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert!(response.error_for_status().is_err());
    }

    #[test]
    fn stalled_http_body_retries_once_with_fresh_bytes_and_hash() {
        use std::io::BufRead;
        use std::net::{TcpListener, TcpStream};
        use std::time::Instant;
        let temp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(temp.path().into())).unwrap();
        let payload = vec![19_u8; 100_000];
        let descriptor = Descriptor {
            media_type: String::new(),
            digest: format!(
                "sha256:{}",
                crate::util::encode_hex(&Sha256::digest(&payload))
            ),
            size: Some(payload.len() as u64),
            platform: None,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let body = payload.clone();
        let server = std::thread::spawn(move || {
            let accept = || -> TcpStream {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            // Accepted sockets inherit nonblocking mode on macOS.
                            socket.set_nonblocking(false).unwrap();
                            return socket;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing retry connection");
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            };
            let consume_request = |socket: &mut TcpStream| {
                socket
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
            };
            let mut first = accept();
            consume_request(&mut first);
            write!(
                first,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            first.write_all(&body[..32]).unwrap();
            let stalled = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(750));
                drop(first);
            });
            let mut second = accept();
            consume_request(&mut second);
            write!(
                second,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            second.write_all(&body).unwrap();
            drop(second);
            stalled.join().unwrap();
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let mut executions = 0;
        let path = retry_blob_transfer(|| {
            executions += 1;
            let mut response = client.get(format!("http://{address}/blob")).send()?;
            store.save_blob(&mut response, &descriptor, descriptor.size, &mut |_| {})
        })
        .unwrap();
        server.join().unwrap();
        assert_eq!(executions, 2);
        assert_eq!(fs::read(path).unwrap(), payload);
        assert_eq!(
            fs::read_dir(temp.path().join("blobs/sha256"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn blob_integrity_and_permanent_storage_errors_are_never_retried() {
        let temp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(temp.path().into())).unwrap();
        let payload = b"verified";
        let descriptor = Descriptor {
            media_type: String::new(),
            digest: format!(
                "sha256:{}",
                crate::util::encode_hex(&Sha256::digest(payload))
            ),
            size: Some(payload.len() as u64),
            platform: None,
        };
        let mut executions = 0;
        assert!(
            retry_blob_transfer(|| {
                executions += 1;
                store.save_blob(
                    &mut std::io::Cursor::new(b"wrong"),
                    &descriptor,
                    descriptor.size,
                    &mut |_| {},
                )
            })
            .is_err()
        );
        assert_eq!(executions, 1);
        let mut wrong_size = descriptor;
        wrong_size.size = Some(payload.len() as u64 + 1);
        executions = 0;
        assert!(
            retry_blob_transfer(|| {
                executions += 1;
                store.save_blob(
                    &mut std::io::Cursor::new(payload),
                    &wrong_size,
                    wrong_size.size,
                    &mut |_| {},
                )
            })
            .is_err()
        );
        assert_eq!(executions, 1);
        assert_eq!(
            fs::read_dir(temp.path().join("blobs/sha256"))
                .unwrap()
                .count(),
            0
        );
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::ConnectionReset,
        ] {
            executions = 0;
            let failure = retry_blob_transfer::<()>(|| {
                executions += 1;
                Err(std::io::Error::from(kind).into())
            });
            assert!(failure.is_err());
            assert_eq!(executions, 1);
        }
    }

    #[test]
    fn persistent_transfer_failures_stop_after_one_retry() {
        // Keep this port bound but not listening: connection refusal is local,
        // deterministic and cannot reach an unrelated server or the Internet.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let client = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let mut executions = 0;
        let failure = retry_blob_transfer::<()>(|| {
            executions += 1;
            client.get(format!("http://{address}/blob")).send()?;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(executions, 2);
        assert!(
            failure
                .to_string()
                .contains("after one transient-error retry")
        );
    }

    #[test]
    fn blob_progress_counts_received_bytes_and_cached_reads_transfer_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(temp.path().into())).unwrap();
        let payload = vec![7; 150_000];
        let descriptor = Descriptor {
            media_type: String::new(),
            digest: format!(
                "sha256:{}",
                crate::util::encode_hex(&Sha256::digest(&payload))
            ),
            size: Some(payload.len() as u64),
            platform: None,
        };
        let mut events = Vec::new();
        let path = store
            .save_blob(
                &mut std::io::Cursor::new(&payload),
                &descriptor,
                descriptor.size,
                &mut |event| events.push(event),
            )
            .unwrap();
        let counts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                PullProgress::Downloading {
                    downloaded, total, ..
                } => {
                    assert_eq!(*total, descriptor.size);
                    Some(*downloaded)
                }
                _ => None,
            })
            .collect();
        assert!(counts.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(counts.last(), Some(&(payload.len() as u64)));
        assert_eq!(fs::read(&path).unwrap(), payload);
        let mut registry = RegistryClient::new(
            &store.client,
            &store.blob_client,
            ImageReference::parse("example.invalid/repo:tag").unwrap(),
            None,
        );
        events.clear();
        assert_eq!(
            store
                .fetch_blob(&mut registry, &descriptor, &mut |event| events.push(event))
                .unwrap(),
            path
        );
        assert_eq!(
            events,
            [PullProgress::Verifying {
                digest: descriptor.digest.clone()
            }]
        );
        fs::write(path, b"corrupt").unwrap();
        assert!(
            store
                .fetch_blob(&mut registry, &descriptor, &mut |_| {})
                .is_err()
        );
    }

    #[test]
    fn progress_never_publishes_bad_or_incomplete_blobs() {
        let temp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(temp.path().into())).unwrap();
        let payload = b"layer";
        let descriptor = Descriptor {
            media_type: String::new(),
            digest: format!(
                "sha256:{}",
                crate::util::encode_hex(&Sha256::digest(payload))
            ),
            size: Some(payload.len() as u64 + 1),
            platform: None,
        };
        let mut events = Vec::new();
        assert!(
            store
                .save_blob(
                    &mut &payload[..],
                    &descriptor,
                    descriptor.size,
                    &mut |event| events.push(event)
                )
                .is_err()
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, PullProgress::LayerReady { .. }))
        );
        let mut valid_size = descriptor.clone();
        valid_size.size = Some(3);
        assert!(
            store
                .save_blob(&mut &b"bad"[..], &valid_size, valid_size.size, &mut |_| {})
                .is_err()
        );
        struct Interrupted;
        impl Read for Interrupted {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }
        assert!(
            store
                .save_blob(&mut Interrupted, &descriptor, descriptor.size, &mut |_| {})
                .is_err()
        );
        assert_eq!(
            fs::read_dir(temp.path().join("blobs/sha256"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn whiteout_navigation_is_rejected_at_parse_and_delete_boundaries() {
        for path in [".wh.", ".wh..", ".wh..."] {
            assert!(whiteout(Path::new(path)).is_err());
        }
        assert!(
            matches!(whiteout(Path::new("dir/.wh.file")).unwrap(), Some(Whiteout::Remove(path)) if path == Path::new("dir/file"))
        );
        assert!(
            matches!(whiteout(Path::new(".wh..wh..opq")).unwrap(), Some(Whiteout::Opaque(path)) if path.as_os_str().is_empty())
        );
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(temp.path().join("sentinel"), b"keep").unwrap();
        for path in ["", "..", "../sentinel"] {
            assert!(remove_relative(&root, Path::new(path)).is_err());
        }
        assert!(clear_relative_directory(&root, Path::new("..")).is_err());
        assert_eq!(fs::read(temp.path().join("sentinel")).unwrap(), b"keep");
    }
    use super::*;

    #[rstest::rstest]
    #[case::https_target(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "https://storage.example/x",
        true
    )]
    #[case::blob_to_other_host_over_http(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "http://ssd1.example:8060/x",
        true
    )]
    #[case::blob_to_other_port_over_http(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "http://registry.example:8060/x",
        true
    )]
    #[case::manifest_to_other_host_over_http(
        "https://registry.example/v2/app/manifests/v1",
        "http://ssd1.example/x",
        false
    )]
    #[case::blob_downgrade_on_same_endpoint(
        "https://registry.example:5000/v2/app/blobs/sha256:aa",
        "http://registry.example:5000/x",
        false
    )]
    #[case::blob_http_origin(
        "http://registry.example/v2/app/blobs/sha256:aa",
        "http://storage.example/x",
        false
    )]
    #[case::unsupported_scheme(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "ftp://storage.example/x",
        false
    )]
    fn registry_redirect_targets(#[case] origin: &str, #[case] target: &str, #[case] follow: bool) {
        let origin = reqwest::Url::parse(origin).unwrap();
        let target = reqwest::Url::parse(target).unwrap();
        let insecure = [
            "ssd1.example:8060".to_string(),
            "registry.example:8060".to_string(),
        ];
        assert_eq!(redirect_target_allowed(&origin, &target, &insecure), follow);
    }

    #[rstest::rstest]
    #[case::unlisted_http_blob(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "http://other.example:8060/x",
        false
    )]
    #[case::listed_http_blob_wrong_port(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "http://ssd1.example:9999/x",
        false
    )]
    #[case::https_blob_is_not_restricted(
        "https://registry.example/v2/app/blobs/sha256:aa",
        "https://other.example/x",
        true
    )]
    fn unlisted_plaintext_redirects_are_rejected(
        #[case] origin: &str,
        #[case] target: &str,
        #[case] follow: bool,
    ) {
        let origin = reqwest::Url::parse(origin).unwrap();
        let target = reqwest::Url::parse(target).unwrap();
        let insecure = ["ssd1.example:8060".to_string()];
        assert_eq!(redirect_target_allowed(&origin, &target, &insecure), follow);
    }

    #[test]
    fn insecure_blob_host_entries_match_host_and_optional_port() {
        assert!(host_entry_matches(
            "ssd1.example:8060",
            "ssd1.example",
            Some(8060)
        ));
        assert!(!host_entry_matches(
            "ssd1.example:8060",
            "ssd1.example",
            Some(80)
        ));
        assert!(host_entry_matches("ssd1.example", "ssd1.example", Some(80)));
        assert!(host_entry_matches("[::1]:8060", "::1", Some(8060)));
        assert!(host_entry_matches("[::1]", "::1", Some(80)));
        assert!(!host_entry_matches("[::1]:8060", "::1", Some(80)));
        assert!(!host_entry_matches(
            "ssd1.example",
            "other.example",
            Some(80)
        ));
    }

    #[test]
    fn docker_config_auths_supply_registry_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        fs::write(
            &path,
            r#"{"auths":{"registry.example":{"auth":"dXNlcjpwYXNz"}}}"#,
        )
        .unwrap();
        let credentials = docker_config_credentials_at(&path, "registry.example")
            .unwrap()
            .unwrap();
        assert_eq!(credentials.username, "user");
        assert_eq!(credentials.password, "pass");

        fs::write(
            &path,
            r#"{"auths":{"registry.example":{"username":"u","password":"p"}}}"#,
        )
        .unwrap();
        let credentials = docker_config_credentials_at(&path, "registry.example")
            .unwrap()
            .unwrap();
        assert_eq!(
            (credentials.username.as_str(), credentials.password.as_str()),
            ("u", "p")
        );

        fs::write(&path, r#"{"auths":{}}"#).unwrap();
        assert!(
            docker_config_credentials_at(&path, "registry.example")
                .unwrap()
                .is_none()
        );

        fs::write(
            &path,
            r#"{"auths":{"https://index.docker.io/v1/":{"auth":"dXNlcjpwYXNz"}}}"#,
        )
        .unwrap();
        assert!(
            docker_config_credentials_at(&path, "registry-1.docker.io")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn prepared_cache_coalesces_requests_and_honors_refresh_expiry_and_architecture() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let temp = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(temp.path().into())).unwrap();
        let image = ImageReference::parse("ubuntu:latest").unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let root = store.root.join("rootfs-v3/sha256").join(&digest[7..]);
        fs::create_dir(&root).unwrap();
        let calls = AtomicUsize::new(0);
        let prepare = || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(PreparedImage {
                rootfs: root.clone(),
                digest: digest.clone(),
                env: BTreeMap::new(),
                entrypoint: vec![],
                cmd: vec!["bash".into()],
            })
        };
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    let result = store
                        .with_prepared_cache(image.clone(), "arm64", false, prepare)
                        .unwrap();
                    assert_eq!(result.digest, digest);
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // The public entry point and a fresh store instance reuse the disk record.
        let reopened = ImageStore::new(Some(temp.path().into())).unwrap();
        assert_eq!(
            reopened
                .prepare_for_architecture("docker.io/library/ubuntu:latest", "arm64")
                .unwrap()
                .cmd,
            ["bash"]
        );
        store
            .with_prepared_cache(image.clone(), "arm64", true, prepare)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let record = store.prepared_record_path(&image, "arm64").unwrap();
        let bytes = fs::read(&record).unwrap();
        let saved: PreparedRecord = serde_json::from_slice(&bytes).unwrap();
        let checked = UNIX_EPOCH + Duration::from_secs(saved.checked_at);
        assert!(
            store
                .cached_prepared(&record, "latest", checked + TAG_CACHE_TTL)
                .is_none()
        );
        let pinned = ImageReference {
            reference: digest.clone(),
            ..image.clone()
        };
        let pin_record = store.prepared_record_path(&pinned, "arm64").unwrap();
        assert!(
            store
                .cached_prepared(&pin_record, &digest, checked + TAG_CACHE_TTL * 100)
                .is_some()
        );
        assert_ne!(record, store.prepared_record_path(&image, "amd64").unwrap());
        // Failed refreshes preserve the last successful record, but return errors.
        assert!(
            store
                .with_prepared_cache(image.clone(), "arm64", true, || anyhow::bail!("offline"))
                .is_err()
        );
        assert_eq!(fs::read(&record).unwrap(), bytes);
        fs::write(&record, b"corrupt").unwrap();
        store
            .with_prepared_cache(image, "arm64", false, prepare)
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        fs::remove_dir(&root).unwrap();
        assert!(
            store
                .cached_prepared(&pin_record, &digest, checked)
                .is_none()
        );
    }

    #[test]
    fn parses_docker_style_references() {
        assert_eq!(
            ImageReference::parse("ubuntu").unwrap(),
            ImageReference {
                registry: "registry-1.docker.io".into(),
                repository: "library/ubuntu".into(),
                reference: "latest".into(),
            }
        );
        assert_eq!(
            ImageReference::parse("ghcr.io/acme/agent:v1").unwrap(),
            ImageReference {
                registry: "ghcr.io".into(),
                repository: "acme/agent".into(),
                reference: "v1".into(),
            }
        );
        assert_eq!(
            ImageReference::parse("docker.io/ubuntu:24.04")
                .unwrap()
                .registry,
            "registry-1.docker.io"
        );
    }

    #[test]
    fn platform_selection_uses_client_architecture() {
        let descriptors: Vec<Descriptor> = serde_json::from_value(serde_json::json!([
            {"digest": "amd", "platform": {"architecture": "amd64", "os": "linux"}},
            {"digest": "arm", "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}}
        ]))
        .unwrap();
        assert_eq!(
            select_platform(&descriptors, "amd64").unwrap().digest,
            "amd"
        );
        assert_eq!(
            select_platform(&descriptors, "arm64").unwrap().digest,
            "arm"
        );
        assert!(select_platform(&descriptors, "riscv64").is_err());
    }

    #[test]
    fn nullable_docker_runtime_fields_decode_as_empty() {
        let config: ImageConfiguration =
            serde_json::from_str(r#"{"config":{"Env":null,"Entrypoint":null,"Cmd":null}}"#)
                .unwrap();
        assert!(config.config.env.is_none());
        assert!(config.config.entrypoint.is_none());
        assert!(config.config.cmd.is_none());
    }

    #[test]
    fn bearer_challenge_is_parsed() {
        let fields = parse_bearer_challenge(
            r#"Bearer realm="https://auth.example/token",service="registry.example",scope="repository:acme/app:pull""#,
        )
        .unwrap();
        assert_eq!(fields["service"], "registry.example");
        assert_eq!(fields["scope"], "repository:acme/app:pull");
    }

    #[test]
    fn registry_token_requests_reject_unsafe_realms_before_dispatch() {
        let root = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(root.path().into())).unwrap();
        let credentials = RegistryCredentials {
            username: "reader".into(),
            password: "secret".into(),
        };
        let registry = RegistryClient::new(
            &store.client,
            &store.blob_client,
            ImageReference::parse("example.com/team/app:tag").unwrap(),
            Some(&credentials),
        );
        for realm in [
            "http://127.0.0.1:9/token",
            "file:///token",
            "https://user:password@example.com/token",
            "https://example.com/token#secret",
        ] {
            let error = registry
                .token_request(&format!("Bearer realm=\"{realm}\""))
                .err()
                .unwrap();
            assert!(
                error.to_string().contains("must be HTTPS"),
                "{realm}: {error:#}"
            );
        }
        let request = registry
            .token_request(
                "Bearer realm=\"https://auth.example.com/token\",service=\"registry.example.com\"",
            )
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.url().scheme(), "https");
        assert_eq!(
            request.headers()[AUTHORIZATION],
            "Basic cmVhZGVyOnNlY3JldA=="
        );
        let query: BTreeMap<_, _> = request.url().query_pairs().into_owned().collect();
        assert_eq!(query["scope"], "repository:team/app:pull");
        assert_eq!(query["service"], "registry.example.com");
        let anonymous = RegistryClient::new(
            &store.client,
            &store.blob_client,
            registry.image.clone(),
            None,
        );
        assert!(
            !anonymous
                .token_request("Bearer realm=\"https://auth.example.com/token\"")
                .unwrap()
                .build()
                .unwrap()
                .headers()
                .contains_key(AUTHORIZATION)
        );
    }

    #[test]
    fn registry_client_never_connects_to_plaintext_endpoints() {
        let root = tempfile::tempdir().unwrap();
        let store = ImageStore::new(Some(root.path().into())).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}/token", listener.local_addr().unwrap());
        assert!(
            store
                .client
                .get(&address)
                .basic_auth("reader", Some("secret"))
                .send()
                .unwrap_err()
                .is_builder()
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    proptest::proptest! {
        #[test]
        fn generated_plaintext_token_realms_are_rejected(host in "[a-z]{1,16}", port in 1u16..=u16::MAX) {
            static CLIENT: std::sync::LazyLock<Client> = std::sync::LazyLock::new(|| Client::builder().https_only(true).build().unwrap());
            let credentials = RegistryCredentials { username: "reader".into(), password: "secret".into() };
            let registry = RegistryClient::new(&CLIENT, &CLIENT, ImageReference::parse("example.com/app").unwrap(), Some(&credentials));
            let result = registry.token_request(&format!("Bearer realm=\"http://{host}.example:{port}/token\""));
            proptest::prop_assert!(result.is_err());
        }
    }

    #[test]
    fn whiteouts_remove_previous_layer_entries() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("etc/sub")).unwrap();
        fs::write(root.path().join("etc/old"), b"old").unwrap();
        fs::write(root.path().join("etc/sub/old"), b"old").unwrap();
        remove_relative(root.path(), Path::new("etc/old")).unwrap();
        clear_relative_directory(root.path(), Path::new("etc/sub")).unwrap();
        assert!(!root.path().join("etc/old").exists());
        assert!(
            fs::read_dir(root.path().join("etc/sub"))
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn layer_hard_links_replace_existing_destinations_and_repeated_members() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), b"outside").unwrap();
        fs::write(root.path().join("source"), b"new").unwrap();
        fs::write(root.path().join("target"), b"old").unwrap();
        symlink(outside.path(), root.path().join("link")).unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::write(root.path().join("dir/old"), b"old").unwrap();
        let layer = tempfile::NamedTempFile::new().unwrap();
        let mut archive = tar::Builder::new(layer.reopen().unwrap());
        for name in ["target", "target", "link", "dir"] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_mode(0o644);
            header.set_size(0);
            archive.append_link(&mut header, name, "source").unwrap();
        }
        archive.finish().unwrap();
        apply_layer(
            layer.path(),
            "application/vnd.oci.image.layer.v1.tar",
            root.path(),
        )
        .unwrap();
        for name in ["target", "link", "dir"] {
            assert_eq!(fs::read(root.path().join(name)).unwrap(), b"new");
            assert_eq!(
                fs::metadata(root.path().join(name)).unwrap().ino(),
                fs::metadata(root.path().join("source")).unwrap().ino()
            );
        }
        assert_eq!(fs::read(outside.path()).unwrap(), b"outside");
    }

    #[test]
    fn unpack_rejects_xattrs_and_device_nodes_before_extraction() {
        let temp = tempfile::tempdir().unwrap();
        let rootfs = temp.path().join("rootfs");
        fs::create_dir(&rootfs).unwrap();

        let layer = temp.path().join("xattr.tar");
        {
            let mut builder = tar::Builder::new(File::create(&layer).unwrap());
            builder
                .append_pax_extensions([("SCHILY.xattr.security.capability", &b"AAAA"[..])])
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            builder
                .append_data(&mut header, "ping", &[] as &[u8])
                .unwrap();
            builder.finish().unwrap();
        }
        let error = unpack_layer(File::open(&layer).unwrap(), &rootfs).unwrap_err();
        assert!(error.to_string().contains("security.capability"));
        assert!(!rootfs.join("ping").exists());

        let layer = temp.path().join("device.tar");
        {
            let mut builder = tar::Builder::new(File::create(&layer).unwrap());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Char);
            header.set_size(0);
            header.set_mode(0o600);
            header.set_device_major(1).unwrap();
            header.set_device_minor(3).unwrap();
            header.set_cksum();
            builder
                .append_data(&mut header, "console", &[] as &[u8])
                .unwrap();
            builder.finish().unwrap();
        }
        let error = unpack_layer(File::open(&layer).unwrap(), &rootfs).unwrap_err();
        assert!(error.to_string().contains("device node"));
        assert!(!rootfs.join("console").exists());
    }

    #[test]
    fn invalid_hard_link_source_preserves_destination() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(root.path().join("target"), b"old").unwrap();
        symlink(outside.path(), root.path().join("escape")).unwrap();
        for source in ["missing", "../outside", "/outside", "target", "escape"] {
            assert!(
                prepare_hard_link(root.path(), Path::new("target"), Path::new(source)).is_err()
            );
            assert_eq!(fs::read(root.path().join("target")).unwrap(), b"old");
        }
    }

    #[test]
    fn hard_link_destination_cannot_traverse_symlink() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("target"), b"outside").unwrap();
        fs::write(root.path().join("source"), b"new").unwrap();
        symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(
            prepare_hard_link(root.path(), Path::new("escape/target"), Path::new("source"))
                .is_err()
        );
        assert_eq!(fs::read(outside.path().join("target")).unwrap(), b"outside");
    }

    #[test]
    fn scoped_imports_restore_root_and_directory_mtimes_after_children() {
        use std::os::unix::fs::MetadataExt;
        let layer = tempfile::NamedTempFile::new().unwrap();
        let mut archive = tar::Builder::new(layer.reopen().unwrap());
        for name in [".", "sub"] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_mode(0o555);
            header.set_size(0);
            header.set_mtime(12345);
            header.set_cksum();
            archive
                .append_data(&mut header, name, std::io::empty())
                .unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(1);
        header.set_mtime(42);
        header.set_cksum();
        archive
            .append_data(&mut header, "sub/file", &b"x"[..])
            .unwrap();
        archive.finish().unwrap();
        for _ in 0..2 {
            let root = tempfile::tempdir().unwrap();
            apply_layer(
                layer.path(),
                "application/vnd.oci.image.layer.v1.tar",
                root.path(),
            )
            .unwrap();
            for name in ["", "sub"] {
                let metadata = fs::metadata(root.path().join(name)).unwrap();
                assert_eq!((metadata.mtime(), metadata.mtime_nsec()), (12345, 0));
                assert_eq!(metadata.mode() & 0o777, 0o555);
            }
            assert_eq!(fs::read(root.path().join("sub/file")).unwrap(), b"x");
            use std::os::unix::fs::PermissionsExt;
            for name in ["", "sub"] {
                fs::set_permissions(root.path().join(name), fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
    }

    #[test]
    fn applies_an_uncompressed_oci_layer() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("etc")).unwrap();
        fs::write(root.path().join("etc/old"), b"old").unwrap();
        let layer = tempfile::NamedTempFile::new().unwrap();
        {
            let mut archive = tar::Builder::new(layer.reopen().unwrap());
            let mut whiteout = tar::Header::new_gnu();
            whiteout.set_mode(0o600);
            whiteout.set_size(0);
            whiteout.set_cksum();
            archive
                .append_data(&mut whiteout, "etc/.wh.old", std::io::empty())
                .unwrap();
            let body = b"new";
            let mut file = tar::Header::new_gnu();
            file.set_mode(0o644);
            file.set_size(body.len() as u64);
            file.set_cksum();
            archive
                .append_data(&mut file, "etc/new", body.as_slice())
                .unwrap();
            archive.finish().unwrap();
        }
        apply_layer(
            layer.path(),
            "application/vnd.oci.image.layer.v1.tar",
            root.path(),
        )
        .unwrap();
        assert!(!root.path().join("etc/old").exists());
        assert_eq!(fs::read(root.path().join("etc/new")).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_private_raw_layer_keeps_the_input_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer");
        let mut archive = tar::Builder::new(File::create(&path).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(1);
        header.set_cksum();
        archive
            .append_data(&mut header, "data", b"x".as_slice())
            .unwrap();
        archive.into_inner().unwrap();
        let media = "application/vnd.oci.image.layer.v1.tar";
        let owned = open_layer(&path, media, true).unwrap();
        let copied = open_layer(&path, media, false).unwrap();
        let inode = |st: fs::Metadata| (st.dev(), st.ino());
        assert_eq!(
            inode(owned.metadata().unwrap()),
            inode(fs::metadata(&path).unwrap())
        );
        assert_ne!(
            inode(copied.metadata().unwrap()),
            inode(owned.metadata().unwrap())
        );
        fs::remove_file(path).unwrap();
        unpack_layer(owned, dir.path()).unwrap();
        assert_eq!(fs::read(dir.path().join("data")).unwrap(), b"x");
    }

    #[test]
    fn applies_gzipped_oci_and_docker_layers_and_rejects_unsupported_media_types() {
        let layer = tempfile::NamedTempFile::new().unwrap();
        let body = b"gzip layer contents";
        {
            let encoder = flate2::write::GzEncoder::new(
                layer.reopen().unwrap(),
                flate2::Compression::default(),
            );
            let mut archive = tar::Builder::new(encoder);
            let mut file = tar::Header::new_gnu();
            file.set_mode(0o644);
            file.set_size(body.len() as u64);
            file.set_cksum();
            archive
                .append_data(&mut file, "etc/new", body.as_slice())
                .unwrap();
            archive.into_inner().unwrap().finish().unwrap();
        }

        for media_type in [
            "application/vnd.oci.image.layer.v1.tar+gzip",
            "application/vnd.docker.image.rootfs.diff.tar.gzip",
            "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip",
        ] {
            let root = tempfile::tempdir().unwrap();
            apply_layer(layer.path(), media_type, root.path()).unwrap();
            assert_eq!(fs::read(root.path().join("etc/new")).unwrap(), body);
        }

        for media_type in [
            "application/vnd.docker.image.rootfs.unknown.tar.gzip",
            "application/vnd.oci.image.layer.v1.tar+bzip2",
        ] {
            let root = tempfile::tempdir().unwrap();
            let error = apply_layer(layer.path(), media_type, root.path()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("unsupported OCI layer media type `{media_type}`")
            );
            assert!(fs::read_dir(root.path()).unwrap().next().is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn layer_can_populate_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let layer = tempfile::NamedTempFile::new().unwrap();
        {
            let mut archive = tar::Builder::new(layer.reopen().unwrap());
            let mut directory = tar::Header::new_gnu();
            directory.set_entry_type(tar::EntryType::Directory);
            directory.set_mode(0o555);
            directory.set_size(0);
            directory.set_cksum();
            archive
                .append_data(&mut directory, "certs", std::io::empty())
                .unwrap();

            let body = b"certificate";
            let mut file = tar::Header::new_gnu();
            file.set_mode(0o444);
            file.set_size(body.len() as u64);
            file.set_cksum();
            archive
                .append_data(&mut file, "certs/root.pem", body.as_slice())
                .unwrap();

            let mut symlink = tar::Header::new_gnu();
            symlink.set_entry_type(tar::EntryType::Symlink);
            symlink.set_mode(0o777);
            symlink.set_size(0);
            archive
                .append_link(&mut symlink, "certs/hash.0", "root.pem")
                .unwrap();
            archive.finish().unwrap();
        }

        apply_layer(
            layer.path(),
            "application/vnd.oci.image.layer.v1.tar",
            root.path(),
        )
        .unwrap();

        assert_eq!(
            fs::read_link(root.path().join("certs/hash.0")).unwrap(),
            Path::new("root.pem")
        );
        assert_eq!(
            fs::metadata(root.path().join("certs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o555
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rootless_layer_strips_setuid_and_setgid_bits() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let layer = tempfile::NamedTempFile::new().unwrap();
        {
            let mut archive = tar::Builder::new(layer.reopen().unwrap());
            let body = b"executable";
            let mut file = tar::Header::new_gnu();
            file.set_mode(0o6755);
            file.set_size(body.len() as u64);
            file.set_cksum();
            archive
                .append_data(&mut file, "bin/tool", body.as_slice())
                .unwrap();
            archive.finish().unwrap();
        }

        apply_layer(
            layer.path(),
            "application/vnd.oci.image.layer.v1.tar",
            root.path(),
        )
        .unwrap();

        assert_eq!(
            fs::metadata(root.path().join("bin/tool"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
    }

    #[test]
    fn layer_paths_cannot_escape_root() {
        assert!(clean_relative(Path::new("../../host")).is_err());
        assert_eq!(
            clean_relative(Path::new("./etc/passwd")).unwrap(),
            Path::new("etc/passwd")
        );
    }
}
