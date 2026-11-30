//! Rootless, per-instance VM lifecycle for the Docker command profile.
//!
//! Storage is private to the current user. Each launch has a separate supervisor
//! and VMM subprocess; no global listener or privileged daemon is required.
#![deny(missing_docs)]
use anyhow::{Context, bail, ensure};
use fs2::FileExt;
use pvisor_guest::api::{
    self as control, GuestFrameRead, GuestFrameWrite, GuestSignal, Reply, Request,
};
use pvisor_overlaynet::api::{EgressControl, VmNetworkConfiguration, VmNetworkRuntime};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::{
    fs::{MetadataExt, OpenOptionsExt},
    net::UnixStream,
    process::{CommandExt, ExitStatusExt},
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub use crate::image::oci::PullProgress;
pub use crate::image::oci::RegistryCredentials;

/// VM-isolated Dockerfile builds and OCI image publication.
pub mod build;
mod catalog_view;
/// Validated, image-based Compose projects and project-scoped lifecycle.
pub mod compose;
mod copy;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod early_image;
mod file_bind;
/// Owner-supervised, generation-scoped container health checks.
pub mod health;
mod images;
mod lifecycle;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod live_fork;
mod metadata;
mod session;
pub use session::ContainerProfile;
/// Opt-in host-only native controls for cooperative memory scheduling.
pub mod managed;
mod retirement;
mod staging;
mod startup_deadline;
use startup_deadline::StartupDeadline;
mod volumes;
pub use lifecycle::RestartPolicy;
pub use staging::StagedMount;
pub use volumes::Volume;
/// Persistent Docker-style network management and IPAM.
pub mod network;
pub use network::{Network, NetworkCreate};

fn native_platform() -> String {
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    format!("linux/{architecture}")
}

fn canonical_platform(platform: &str) -> anyhow::Result<&'static str> {
    match platform {
        "linux/amd64" => Ok("linux/amd64"),
        "linux/arm64" | "linux/arm64/v8" => Ok("linux/arm64"),
        _ => bail!("unsupported platform {platform}; expected linux/amd64 or linux/arm64"),
    }
}

fn require_native_platform(platform: &str) -> anyhow::Result<()> {
    let platform = canonical_platform(platform)?;
    let native = native_platform();
    ensure!(
        platform == native,
        "cannot run {platform} on a {native} VM: cross-architecture emulation is not implemented; --platform selects an image, not a CPU emulator"
    );
    Ok(())
}

/// Parse an integer Docker memory size in bytes or binary k/m/g units, optionally
/// followed by `b` (case-insensitive). Round up to MiB; reject overflow and
/// budgets below 16 MiB. This is guest RAM, not a host cgroup quota.
pub fn parse_memory_limit(value: &str) -> anyhow::Result<u32> {
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let number: u64 = value[..split].parse().context("invalid memory size")?;
    let scale = match value[split..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        _ => bail!("unsupported memory suffix"),
    };
    let bytes = number.checked_mul(scale).context("memory size overflow")?;
    let mib = bytes.div_ceil(1024 * 1024);
    ensure!(mib >= 16, "guest memory must be at least 16 MiB");
    u32::try_from(mib).context("memory size overflow")
}

/// Parse short TCP publishing syntax: GUEST, HOST:GUEST or IPv4:HOST:GUEST,
/// optionally suffixed `/tcp`. Omitted address is 0.0.0.0; empty/omitted/zero
/// host port requests an ephemeral port. Reject non-TCP protocols, ranges,
/// IPv6 and guest port zero. Parsing opens no listener.
pub fn parse_port_mapping(value: &str) -> anyhow::Result<Port> {
    let value = value.strip_suffix("/tcp").unwrap_or(value);
    ensure!(
        !value.contains('/'),
        "only TCP port publishing is supported"
    );
    let parts: Vec<_> = value.split(':').collect();
    let (address, host, guest) = match parts.as_slice() {
        [guest] => ("0.0.0.0", "0", *guest),
        [host, guest] => ("0.0.0.0", if host.is_empty() { "0" } else { host }, *guest),
        [address, host, guest] => (*address, if host.is_empty() { "0" } else { host }, *guest),
        _ => bail!("invalid port mapping"),
    };
    let guest = guest.parse()?;
    ensure!(guest != 0, "guest port must be nonzero");
    Ok(Port {
        address: address.parse()?,
        host: host.parse()?,
        guest,
    })
}

/// Persistent image identity and launch defaults. Published records require a
/// V2 binding; the backing parameter also models private, unpublished build stages.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Image<Backing = CachedImage> {
    /// User-visible image reference, including its tag or digest selector.
    pub reference: String,
    /// OCI configuration digest, used as the Docker image ID.
    pub id: String,
    /// Selected platform-specific manifest digest.
    pub digest: String,
    /// Canonical OCI platform (`linux/amd64` or `linux/arm64`).
    pub platform: String,
    /// Immutable V2 binding for published images; private builds use a distinct backing type.
    pub cache: Backing,
    /// Image environment. Host environment is never implicitly inherited.
    pub env: BTreeMap<String, String>,
    /// Executable prefix from image configuration.
    pub entrypoint: Vec<String>,
    /// Default arguments from image configuration.
    pub cmd: Vec<String>,
    /// Absolute guest working directory.
    pub cwd: PathBuf,
    /// Guest user name or UID, optionally with a group.
    pub user: String,
    /// Image stop signal; validated before a launch is admitted.
    pub stop_signal: i32,
    /// Declared image volume destinations.
    pub volumes: Vec<PathBuf>,
    /// Catalog publication time in Unix milliseconds.
    pub created_ms: u64,
}

/// The worker owns this import directory and decides whether it will publish from it.
#[derive(Clone, Copy)]
struct ColdImport<'a> {
    directory: &'a Path,
    ephemeral: bool,
}

// Keep both the private unpacked tree and the reference lock until publication finishes.
struct PreparedPull {
    image: Image<()>,
    cached: Option<CachedImage>,
    rootfs: PathBuf,
    source: crate::image::oci::ImageStore,
    config: Vec<u8>,
    #[cfg(target_os = "linux")]
    prefix_view: Option<crate::image::oci::PrefixView>,
    _staging: Option<crate::image::store::ImportDirectory>,
    _pull: File,
}

impl<Backing> Image<Backing> {
    fn map_cache<T>(self, map: impl FnOnce(Backing) -> T) -> Image<T> {
        Image {
            reference: self.reference,
            id: self.id,
            digest: self.digest,
            platform: self.platform,
            env: self.env,
            entrypoint: self.entrypoint,
            cmd: self.cmd,
            cwd: self.cwd,
            user: self.user,
            stop_signal: self.stop_signal,
            volumes: self.volumes,
            created_ms: self.created_ms,
            cache: map(self.cache),
        }
    }
}

/// A fixed cache revision; tags and later pulls cannot change its contents.
/// The host-only pool location must remain available while any image or stopped
/// container references it. Removing a catalog tag does not delete pool objects.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachedImage {
    /// Absolute local pool directory, shared by images in this Docker store.
    /// For remote bindings this is a reserved local pool path, never a read fallback.
    pub location: PathBuf,
    /// Immutable published revision, or an instance-private verified cold import.
    pub handle: String,
    /// Optional immutable repository URL: file, S3, GCS or HTTP(S).
    /// Credentials belong to the host. Repository failures never fall back to the local pool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Ordered fallback roots for the same hash-named publication as `repository`.
    /// Empty for single-source images. At most seven distinct repository
    /// fallbacks are allowed. Every immutable object/frame is verified before
    /// accepting a source; failover never resolves a different tag or revision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
}

/// One explicitly trusted repository, in caller-defined priority order.
/// Authentication remains in the host configuration, never these records.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageRegistry {
    /// Unique safe local name, 1..=128 ASCII alphanumeric/`-_.`, not leading `.`.
    pub name: String,
    /// Repository URL containing `refs/` and immutable publication roots.
    pub location: String,
    /// Whether this registry may resolve mutable image names. Defaults to true.
    /// False means download-only: supply verified bytes, never choose a version.
    #[serde(default = "registry_resolve_default")]
    pub resolve: bool,
}

fn registry_resolve_default() -> bool {
    true
}

/// Resolved immutable publication with ordered sources; later name/configuration
/// changes cannot retarget this result or its installed images.
pub struct ResolvedImageRepository {
    /// SHA-256 of the portable template, without a `sha256:` prefix.
    pub publication: String,
    /// Configured roots with that same publication appended, in download order.
    pub repositories: Vec<String>,
    /// Authenticated bounded portable launch JSON. The caller owns decoding and
    /// admission checks; successful resolution does not imply VM support.
    pub template: Vec<u8>,
}

/// Owns a usable root directory and its lazy backend through file/VM access.
/// Dropping it removes the published image's temporary projection.
pub struct ImageRoot {
    _import_lease: Option<File>,
    root: PathBuf,
    _owner: Option<crate::image::cache::DirectImage>,
}
impl ImageRoot {
    /// Root accepted by OverlayCore/VM filesystem adapters. Pooled files must be
    /// accessed through those adapters; ordinary host reads see placeholders.
    pub fn rootfs(&self) -> &Path {
        &self.root
    }
}

/// One independently mounted host directory; sources are resolved at creation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mount {
    /// Existing canonical host directory, managed volume directory, or ordinary
    /// bind file. File binds require link permission on the store's filesystem;
    /// each launch pins the current file inode without exposing its parent.
    pub source: PathBuf,
    /// Absolute guest destination, excluding guest system/control directories.
    pub target: PathBuf,
    /// Whether guest writes must fail at the mount boundary.
    pub read_only: bool,
    /// Explicit copy-on-write bind stage. Defaults to false for existing records.
    /// Linux only; incompatible with read-only, managed volumes and auto-remove.
    #[serde(default)]
    pub staged: bool,
    /// Named or anonymous managed volume; bind mounts use `None`.
    pub volume: Option<String>,
}

/// A published IPv4 TCP endpoint. Port zero requests an ephemeral host port.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Port {
    /// Host bind address. Docker-compatible omission means `0.0.0.0`.
    pub address: std::net::Ipv4Addr,
    /// Host port; resolved before the VM starts.
    pub host: u16,
    /// Guest service port, always nonzero.
    pub guest: u16,
}

/// Fully resolved launch request; validated before instance publication.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Create {
    /// Optional unique container name.
    pub name: Option<String>,
    /// Image reference or local image ID.
    pub image: String,
    /// Optional OCI platform assertion. Only the native Linux platform can run;
    /// unsupported or foreign platforms fail before pulling or publication.
    #[serde(default)]
    pub platform: Option<String>,
    /// CLI command overrides CMD; ENTRYPOINT is retained unless overridden.
    pub command: Vec<String>,
    /// `Some(empty)` explicitly clears the image entrypoint.
    pub entrypoint: Option<String>,
    /// Explicit environment overrides.
    pub env: BTreeMap<String, String>,
    /// Names explicitly unset by CLI environment forwarding.
    #[serde(default)]
    pub unset_env: Vec<String>,
    /// Optional absolute working-directory override.
    pub cwd: Option<PathBuf>,
    /// Optional guest identity override.
    pub user: Option<String>,
    /// Extra mounts.
    pub mounts: Vec<Mount>,
    /// Published TCP endpoints.
    pub ports: Vec<Port>,
    /// Guest vCPU count, not a host CPU quota.
    pub cpus: u8,
    /// Total guest RAM budget in MiB.
    pub memory_mib: u32,
    /// Optional same-user daemon pool socket, canonicalized at creation and
    /// reused on start. Linux negotiates physical/sealed storage; Apple Silicon
    /// uses experimental live-pool cold compression. An unavailable pool fails
    /// startup. On macOS pool loss terminates dependent VMs; no reconnect occurs.
    #[serde(default)]
    pub memory_pool: Option<PathBuf>,
    /// Opt in to host-only native offload/resume and private raw RAM backing.
    /// Linux x86-64 only; incompatible with memory pools/shared kernel RAM.
    /// A cooperative owner must gate all guest requests through its scheduler.
    /// False preserves ordinary launch behavior; this does not enable a timer.
    #[serde(default)]
    pub managed_memory: bool,
    /// Optional private shared boot-kernel directory on Apple Silicon macOS.
    /// Equal firmware bytes map one read-only inode with private COW writes.
    /// Canonicalized at creation, retained across start, and excluded from guest
    /// rootfs/mounts. This shares initial kernel RAM, not application pages.
    /// May accompany memory_pool; its immutable pages are excluded from the
    /// cold pager. The directory/files must not be modified by the caller.
    #[serde(default)]
    pub shared_kernel_base: Option<PathBuf>,
    /// Automatically remove the instance and its anonymous volumes on exit.
    pub auto_remove: bool,
    /// Keep guest stdin open for input attachment.
    pub interactive: bool,
    /// Optional initial guest terminal dimensions, rows then columns.
    /// A terminal defaults TERM to xterm; image/explicit values and unsets win.
    pub tty: Option<[u16; 2]>,
    /// Install the current public IPv4 TCP/DNS egress profile.
    pub network: bool,
    /// Docker network selector. None retains the isolated SDK/build link;
    /// the CLI selects bridge by default. Resolved to an exact name at creation.
    #[serde(default)]
    pub network_name: Option<String>,
    /// Requested static IPv4; supported only on user-defined networks. Automatic
    /// allocation is retained in peers until container removal, including stops.
    #[serde(default)]
    pub ipv4_address: Option<std::net::Ipv4Addr>,
    /// Optional same-host packet network. Requires network=true; all members
    /// explicitly trust each other for IPv4 TCP, UDP and ICMP.
    #[serde(default)]
    pub peers: Option<crate::PeerNetworkSettings>,
    /// Explicit label overrides at admission; published instances hold effective
    /// image labels plus these overrides. Keys must be nonempty, keys/values
    /// NUL-free. Labels never authorize resource adoption, stop or deletion.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Owner-supervised workload restart policy. Auto-removal and staged mounts
    /// require No. Owner/host death is not automatically recovered.
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Optional Linux stop signal override; omission inherits the pinned image.
    #[serde(default)]
    pub stop_signal: Option<i32>,
    /// Default stop grace in milliseconds. Explicit stop/restart timeouts win.
    #[serde(default = "lifecycle::default_stop_timeout")]
    pub stop_timeout_ms: u64,
    /// Effective owner-supervised check. None inherits image defaults for an
    /// ordinary container admission; Compose supplies its resolved override.
    #[serde(default)]
    pub healthcheck: Option<health::Healthcheck>,
    /// Explicitly disable an image check for ordinary container admission.
    #[serde(default)]
    pub no_healthcheck: bool,
    /// Enable live, same-host copy-on-write forks on Linux x86-64.
    #[serde(default)]
    pub branchable: bool,
}

/// Read-only compatibility snapshot of a container-profile Session. This value
/// is not a second durable lifecycle record; runtime mutation rereads/fences the
/// authoritative Session before writing it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance<Backing = CachedImage> {
    /// Compatibility-view version (1), not the durable Session schema.
    pub schema: u32,
    /// Full 64-hex container ID.
    pub id: String,
    /// Unique user-visible name.
    pub name: String,
    /// Image pinned at creation; tag updates never change this instance.
    pub image: Image<Backing>,
    /// Effective launch options.
    pub config: Create,
    /// Effective argv after entrypoint/CMD resolution.
    pub argv: Vec<String>,
    /// Effective launch environment.
    pub env: BTreeMap<String, String>,
    /// Effective guest working directory.
    pub cwd: PathBuf,
    /// Effective guest identity.
    pub user: String,
    /// `created`, `starting`, `running`, `restarting` (owner-held backoff), or `exited`.
    pub state: String,
    /// Unique launch generation; prevents stale control requests after restart.
    pub generation: String,
    /// Continuous Session supervisor admission, retained through automatic
    /// Execution retries and replaced by an explicit start.
    #[serde(default)]
    pub owner_epoch: String,
    /// Launch admission time, used only to reconcile abandoned startup records.
    #[serde(default)]
    pub started_ms: u64,
    /// Most recent process/VM exit status.
    pub exit_code: Option<i32>,
    /// Creation time in Unix milliseconds.
    pub created_ms: u64,
    /// Compose ownership, absent for ordinary containers and older records.
    /// Names alone never grant Compose permission to stop or remove a container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<compose::Membership>,
    /// Automatic restarts since the last explicit start; manual restart resets it.
    #[serde(default)]
    pub restart_count: u32,
}

#[derive(Serialize, Deserialize)]
struct Completion {
    generation: String,
    code: i32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    log_end: Option<LogEnd>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct LogEnd {
    stdout: u64,
    stderr: u64,
}

/// Open log descriptors surviving automatic container removal.
pub struct Output {
    stdout: File,
    stderr: File,
    store: Store,
    id: String,
    directory: PathBuf,
    auto_remove: bool,
}
impl Output {
    /// Drain output until this exact generation has completed, then return its
    /// exit code. Polling never interprets a previous generation as completion.
    /// Automatic removal must finish before returning, so its name can be reused.
    /// A committed result survives owner exit; incomplete removal reports the
    /// container ID after thirty seconds.
    pub fn follow(
        mut self,
        generation: &str,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> anyhow::Result<i32> {
        let mut completed = None;
        loop {
            // Sample lengths before checking the generation. A successor publishes
            // its own generation before appending to the shared logs.
            let active = lease_active(&self.directory.join("owner.lock"))?
                || lease_active(&self.directory.join("vm.lock"))?;
            let limit = if let Some((_, _, limit)) = completed {
                limit
            } else {
                let available = self.available()?;
                let current = self.selected(generation);
                if let Some(receipt) = self.store.completion_for(&self.id, generation)? {
                    let limit = if let Some(end) = receipt.log_end {
                        end
                    } else {
                        let end = self.available()?;
                        ensure!(
                            self.selected(generation)?,
                            "container completion does not record its log boundary"
                        );
                        end
                    };
                    completed = Some((receipt.code, Instant::now(), limit));
                    limit
                } else if current? {
                    available
                } else {
                    ensure!(
                        !active,
                        "container execution changed without a completion receipt"
                    );
                    return Ok(137);
                }
            };
            Self::drain(&mut self.stdout, limit.stdout, stdout)?;
            Self::drain(&mut self.stderr, limit.stderr, stderr)?;
            if let Some((code, observed, _)) = completed {
                let catalogued = self.auto_remove && self.directory.try_exists()?;
                let retired = self.auto_remove
                    && !catalogued
                    && self.store.retired_directory(&self.id).try_exists()?;
                if !catalogued && !retired {
                    return Ok(code);
                }
                if observed.elapsed() >= Duration::from_secs(30) {
                    if retired {
                        bail!(
                            "automatic removal incomplete; retry pvisor rm --retired {}",
                            self.id
                        );
                    }
                    bail!(
                        "automatic removal incomplete; inspect container {}",
                        self.id
                    );
                }
            } else if !active {
                return Ok(137);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn available(&self) -> io::Result<LogEnd> {
        Ok(LogEnd {
            stdout: self.stdout.metadata()?.len(),
            stderr: self.stderr.metadata()?.len(),
        })
    }

    fn selected(&self, generation: &str) -> anyhow::Result<bool> {
        Ok(self
            .store
            .read_session::<CachedImage>(&self.id)?
            .is_some_and(|session| session.active_execution() == generation))
    }

    fn drain(file: &mut File, end: u64, output: &mut impl Write) -> anyhow::Result<()> {
        let remaining = end
            .checked_sub(file.stream_position()?)
            .context("container log boundary precedes the read offset")?;
        let copied = io::copy(&mut file.take(remaining), output)?;
        ensure!(
            copied == remaining,
            "container log ends before its recorded boundary"
        );
        output.flush()?;
        Ok(())
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct PreparedStart {
    expected: [u8; 32],
    starting: Instance,
    file: crate::util::PreparedRunWrite,
}

struct PreparedCreate {
    config: Create,
    membership: Option<compose::Membership>,
    image: Image,
    argv: Vec<String>,
    cwd: PathBuf,
}

#[derive(Clone)]
struct AllocationMember {
    id: String,
    name: String,
    peers: Option<crate::PeerNetworkSettings>,
}

impl From<&Instance> for AllocationMember {
    fn from(instance: &Instance) -> Self {
        Self {
            id: instance.id.clone(),
            name: instance.name.clone(),
            peers: instance.config.peers.clone(),
        }
    }
}

struct CreateAdmission<'a> {
    store: &'a Store,
    _guard: File,
    members: Option<Vec<AllocationMember>>,
}

impl CreateAdmission<'_> {
    fn admit(&mut self, request: PreparedCreate) -> anyhow::Result<Instance> {
        let store = self.store;
        self.admit_reading(request, || store.all_allocation_members())
    }

    fn admit_reading(
        &mut self,
        request: PreparedCreate,
        read_members: impl FnOnce() -> anyhow::Result<Vec<AllocationMember>>,
    ) -> anyhow::Result<Instance> {
        self.store
            .admit_create(request, &mut self.members, read_members)
    }
}

/// User-private catalog and storage facade. No VM runs in this object.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    images: crate::image::store::LocalStore,
    registry_credentials: Option<crate::image::oci::RegistryCredentials>,
}

fn private_directory(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        let mut builder = fs::DirBuilder::new();
        use std::os::unix::fs::DirBuilderExt;
        builder.recursive(true).mode(0o700).create(path)?;
    }
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "container storage must be an owned private directory: {}",
        path.display()
    );
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const RETIRED_IMAGES: &str = "image-removal.json";

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredImages {
    collect_cold_imports: bool,
    projections: Vec<live_fork::ProjectionRemoval>,
}

fn valid_container_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn uuid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

impl Store {
    /// Open user-private container state and the common local image store.
    /// `PVISOR_DOCKER_HOME` selects container state; images use `PVISOR_IMAGE_STORE`,
    /// then that explicit Docker home's `images`, then the user data directory.
    /// Both roots must be owned private directories.
    pub fn discover() -> anyhow::Result<Self> {
        Self::discover_with_deadline(StartupDeadline::default())
    }

    /// Discover container state within the caller's optional OCI startup budget.
    pub fn discover_for_start() -> anyhow::Result<Self> {
        Self::discover_with_deadline(StartupDeadline::from_env()?)
    }

    fn discover_with_deadline(deadline: StartupDeadline) -> anyhow::Result<Self> {
        let root = crate::env::os(crate::env::cache::DOCKER_HOME_ENV)
            .map(PathBuf::from)
            .unwrap_or(
                dirs::data_local_dir()
                    .context("no user data directory")?
                    .join("pvisor/docker"),
            );
        private_directory(&root)?;
        Self::open_with_images(
            root,
            crate::image::store::LocalStore::discover(None)?,
            deadline,
        )
    }
    /// Open isolated storage for this UID, including images beneath `root/images`.
    /// Environment image defaults do not affect this explicit root. Symlink roots
    /// and shared permissions fail. Published records require V2 bindings.
    pub fn open(root: PathBuf) -> anyhow::Result<Self> {
        private_directory(&root)?;
        let images = crate::image::store::LocalStore::open(root.join("images"))?;
        Self::open_with_images(root, images, StartupDeadline::default())
    }

    fn open_with_images(
        root: PathBuf,
        images: crate::image::store::LocalStore,
        deadline: StartupDeadline,
    ) -> anyhow::Result<Self> {
        private_directory(&root)?;
        let root = root.canonicalize()?;
        for name in ["instances", "volumes", "images", "results"] {
            private_directory(&root.join(name))?;
        }
        let store = Self {
            root,
            images,
            registry_credentials: None,
        };
        store.initialize_networks(deadline)?;
        Ok(store)
    }

    /// Credentials applied to every subsequent authenticated pull.
    pub fn set_registry_credentials(
        &mut self,
        credentials: crate::image::oci::RegistryCredentials,
    ) {
        self.registry_credentials = Some(credentials);
    }

    /// Fill registry credentials from Docker's config when none were supplied.
    pub fn use_docker_config_credentials(&mut self, image: &str) -> anyhow::Result<bool> {
        if self.registry_credentials.is_some() {
            return Ok(false);
        }
        if let Some(credentials) = crate::image::oci::docker_config_credentials(image)? {
            self.registry_credentials = Some(credentials);
            return Ok(true);
        }
        Ok(false)
    }
    fn lock(&self) -> anyhow::Result<File> {
        self.lock_for_start(StartupDeadline::default())
    }

    fn lock_for_start(&self, deadline: StartupDeadline) -> anyhow::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join("catalog.lock"))?;
        deadline.lock_exclusive(&file)?;
        Ok(file)
    }
    fn catalog(&self) -> anyhow::Result<BTreeMap<String, Image>> {
        let path = self.root.join("images.json");
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let records: Vec<Image> = serde_json::from_reader(File::open(path)?)?;
        let mut images = BTreeMap::new();
        for image in records {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            ensure!(
                !image.cache.handle.starts_with(early_image::PREFIX),
                "unpublished image in catalog"
            );
            let key = image_reference_key(&image.reference)?;
            ensure!(
                images.insert(key.clone(), image).is_none(),
                "duplicate canonical image reference: {key}"
            );
        }
        Ok(images)
    }
    fn save_catalog(&self, images: &BTreeMap<String, Image>) -> anyhow::Result<()> {
        crate::util::write_private_json(
            &self.root.join("images.json"),
            &images.values().collect::<Vec<_>>(),
        )
    }
    fn local_image(&self, selector: &str) -> anyhow::Result<Option<Image>> {
        let _guard = self.lock()?;
        let images = self.catalog()?;
        if let Some(image) = images.get(&image_reference_key(selector)?) {
            return Ok(Some(image.clone()));
        }
        let mut candidates = images
            .values()
            .filter(|image| image_matches(&image.id, selector));
        let selected = candidates.next();
        ensure!(
            candidates.all(|image| selected.is_some_and(|first| first.id == image.id)),
            "ambiguous image ID: {selector}"
        );
        Ok(selected.cloned())
    }
    fn directory(&self, id: &str) -> PathBuf {
        self.root.join("instances").join(id)
    }
    fn retired_root(&self) -> PathBuf {
        self.root.join("instances/.retired")
    }

    fn retired_directory(&self, id: &str) -> PathBuf {
        self.retired_root().join(id)
    }

    fn save<Backing: Serialize + Clone>(&self, instance: &Instance<Backing>) -> anyhow::Result<()> {
        self.save_session(instance)
    }
    fn all(&self) -> anyhow::Result<Vec<Instance>> {
        let mut instances =
            self.scan_catalog(|id| self.project_loaded(self.read_catalog_record(id)?))?;
        instances.sort_by_key(|instance| std::cmp::Reverse(instance.created_ms));
        Ok(instances)
    }

    fn scan_catalog<T>(
        &self,
        mut read: impl FnMut(&str) -> anyhow::Result<Option<T>>,
    ) -> anyhow::Result<Vec<T>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(self.root.join("instances"))? {
            let id = entry?
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid Session name"))?;
            if let Some(record) = read(&id)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    fn all_allocation_members(&self) -> anyhow::Result<Vec<AllocationMember>> {
        self.scan_catalog(|id| {
            Ok(self
                .project_loaded(self.read_catalog_record(id)?)?
                .as_ref()
                .map(AllocationMember::from))
        })
    }

    fn read_catalog_record(&self, id: &str) -> anyhow::Result<Option<Instance>> {
        if self.catalog_record_exists(id)? {
            return self.load_instance::<CachedImage>(id);
        }
        Ok(None)
    }

    fn catalog_record_exists(&self, id: &str) -> anyhow::Result<bool> {
        let directory = self.directory(id);
        if directory.join("instance.json").try_exists()? {
            bail!("legacy container record requires its owning binary; recreate it as a Session");
        }
        Ok(directory
            .join(crate::runtime::session_execution::STATE)
            .is_file())
    }

    fn project_instance(&self, id: &str) -> anyhow::Result<Option<Instance>> {
        // Unlocked startup observers may scan while another owner
        // auto-removes its own record. Only disappearance is benign;
        // malformed records and other I/O failures remain errors.
        self.project_loaded(self.load_instance::<CachedImage>(id)?)
    }

    fn project_loaded(&self, loaded: Option<Instance>) -> anyhow::Result<Option<Instance>> {
        let Some(mut instance) = loaded else {
            return Ok(None);
        };
        ensure!(
            instance.schema == 1 && valid_container_id(&instance.id),
            "unknown container record"
        );
        if (matches!(instance.state.as_str(), "running" | "restarting")
            || instance.state == "starting"
                && crate::unix_now_ms().saturating_sub(instance.started_ms) > 30_000)
            && !self.active(&instance)?
        {
            instance.state = "exited".into();
            // An unlocked observer can read the old running projection
            // just before orderly completion releases the owner lease.
            // Prefer that generation's committed receipt to a crash guess.
            instance.exit_code = Some(
                self.completion(&instance)?
                    .map_or(137, |completion| completion.code),
            );
        }
        Ok(Some(instance))
    }

    fn active(&self, instance: &Instance) -> anyhow::Result<bool> {
        if !self.directory(&instance.id).exists() {
            return Ok(false);
        }
        Ok(
            lease_active(&self.directory(&instance.id).join("owner.lock"))?
                || lease_active(&self.directory(&instance.id).join("vm.lock"))?,
        )
    }
    /// Reclaim interrupted local image imports created with staging leases.
    /// Active imports, legacy staging and published images are preserved.
    pub fn prune_image_staging(&self) -> anyhow::Result<usize> {
        self.images.prune_staging()
    }

    /// List catalog images without contacting a registry.
    pub fn images(&self) -> anyhow::Result<Vec<Image>> {
        let _guard = self.lock()?;
        Ok(self.catalog()?.into_values().collect())
    }
    /// Resolve a native OCI image and refresh its reference. Publication is atomic.
    pub fn pull(&self, reference: &str) -> anyhow::Result<Image> {
        self.pull_with_progress(reference, &mut |_| {})
    }
    /// Pull with synchronous progress observations. The callback must return
    /// promptly and must not panic or reenter this store. Completion is reported
    /// by the result only; on failure the previous catalog entry is preserved.
    /// Terminal rendering belongs to the caller, and silent `pull` is unchanged.
    pub fn pull_with_progress(
        &self,
        reference: &str,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<Image> {
        self.pull_for_platform_with_progress(reference, &native_platform(), progress)
    }
    /// Pull `linux/amd64`, `linux/arm64`, or its `linux/arm64/v8` alias.
    /// A foreign image can be downloaded but cannot run without emulation,
    /// which this runtime does not provide. Invalid platforms fail before I/O.
    /// One platform is catalogued per reference: success replaces that reference
    /// atomically; existing instances retain their pinned images. Failure and
    /// callback contracts match `pull_with_progress`.
    pub fn pull_for_platform_with_progress(
        &self,
        reference: &str,
        platform: &str,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<Image> {
        let prepared = self.prepare_pull(reference, platform, progress, None)?;
        self.publish_pull(prepared)
    }

    fn prepare_pull(
        &self,
        reference: &str,
        platform: &str,
        progress: &mut dyn FnMut(PullProgress),
        cold_import: Option<ColdImport<'_>>,
    ) -> anyhow::Result<PreparedPull> {
        let platform = canonical_platform(platform)?;
        let arch = platform.strip_prefix("linux/").unwrap();
        let reference = normalize_reference(reference);
        let reference = reference.as_str();
        progress(PullProgress::Waiting);
        let _pull = self.image_pull_lock(reference, arch)?;
        let staging = if cold_import.is_none() {
            Some(self.images.staging()?)
        } else {
            None
        };
        let root = cold_import
            .map(|import| import.directory)
            .or_else(|| staging.as_ref().map(|s| s.path()))
            .context("missing import directory")?;
        let mut store = crate::image::oci::ImageStore::new(Some(root.into()))?;
        if let Some(credentials) = &self.registry_credentials {
            store.set_registry_credentials(credentials.clone());
        }
        let resolved = store.resolve_with_progress(reference, arch, progress)?;
        let cached =
            match crate::image::cache::published_local_image(&self.images.pool(), reference, arch)?
            {
                Some(crate::image::cache::Response::Prepared {
                    digest,
                    image_handle,
                    ..
                }) if digest == resolved.prepared.digest => Some(CachedImage {
                    location: self.images.pool(),
                    handle: image_handle,
                    repository: None,
                    mirrors: vec![],
                }),
                _ => None,
            };
        let prefix_view = if cached.is_some() {
            resolved.report_cached(progress);
            None
        } else {
            let retire_downloads = cold_import.is_some_and(|import| import.ephemeral);
            store.extract_resolved(
                &resolved,
                progress,
                retire_downloads,
                cold_import.map(|_| &self.images),
            )?
        };
        #[cfg(target_os = "linux")]
        if prefix_view.is_some() {
            store.prefix_view_digest = Some(resolved.prepared.digest.clone());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = prefix_view;
        let id = resolved.config_digest;
        let prepared = resolved.prepared;
        ensure!(
            id.starts_with("sha256:")
                && id.len() == 71
                && id[7..].bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid image config digest"
        );
        let config_bytes = fs::read(store.root.join("blobs/sha256").join(&id[7..]))?;
        let config: serde_json::Value = serde_json::from_slice(&config_bytes)?;
        let config = &config["config"];
        let cwd = config["WorkingDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("/");
        let image = Image {
            reference: reference.into(),
            id,
            digest: prepared.digest,
            platform: platform.into(),
            cache: (),
            env: prepared.env,
            entrypoint: prepared.entrypoint,
            cmd: prepared.cmd,
            cwd: cwd.into(),
            user: config["User"].as_str().unwrap_or("").into(),
            stop_signal: GuestSignal::parse_signal(
                config["StopSignal"].as_str().unwrap_or("SIGTERM"),
            )?,
            volumes: config["Volumes"]
                .as_object()
                .map(|v| v.keys().map(PathBuf::from).collect())
                .unwrap_or_default(),
            created_ms: crate::unix_now_ms(),
        };
        Ok(PreparedPull {
            image,
            cached,
            rootfs: prepared.rootfs,
            source: store,
            config: config_bytes,
            #[cfg(target_os = "linux")]
            prefix_view,
            _staging: staging,
            _pull,
        })
    }

    fn publish_pull(&self, prepared: PreparedPull) -> anyhow::Result<Image> {
        let image = if let Some(cache) = prepared.cached {
            self.images
                .retain_config(&prepared.image.id, &prepared.config)?;
            prepared.image.map_cache(|()| cache)
        } else {
            self.pool_image(
                prepared.image,
                &prepared.rootfs,
                &prepared.source,
                &prepared.config,
            )?
        };
        let _guard = self.lock()?;
        let mut images = self.catalog()?;
        images.insert(image_reference_key(&image.reference)?, image.clone());
        self.save_catalog(&images)?;
        Ok(image)
    }
    /// Remove a local image reference. Images used by any instance are refused.
    /// Shared pool objects are not deleted here; existing
    /// containers retain their pinned revision even after forced tag removal.
    pub fn rmi(&self, selector: &str, force: bool) -> anyhow::Result<Vec<String>> {
        let _guard = self.lock()?;
        let mut images = self.catalog()?;
        let key = image_reference_key(selector)?;
        let by_reference = images.contains_key(&key);
        let selected: Vec<_> = images
            .iter()
            .filter(|(identity, image)| {
                if by_reference {
                    *identity == &key
                } else {
                    image_matches(&image.id, selector)
                }
            })
            .collect();
        ensure!(!selected.is_empty(), "No such image: {selector}");
        let ids: std::collections::BTreeSet<_> =
            selected.iter().map(|(_, image)| &image.id).collect();
        ensure!(
            by_reference || ids.len() == 1,
            "ambiguous image ID: {selector}"
        );
        let used = self
            .all()?
            .iter()
            .any(|instance| ids.contains(&instance.image.id));
        ensure!(force || !used, "image is used by an existing container");
        ensure!(
            by_reference || force || selected.len() == 1,
            "image has multiple tags; remove a tag or use --force"
        );
        let removed: Vec<_> = selected
            .iter()
            .map(|(_, image)| image.reference.clone())
            .collect();
        let keys: Vec<_> = selected.into_iter().map(|(key, _)| key.clone()).collect();
        for key in keys {
            images.remove(&key);
        }
        self.save_catalog(&images)?;
        Ok(removed)
    }
    /// List containers, reconciling vanished owners without signaling saved PIDs.
    pub fn instances(&self, all: bool) -> anyhow::Result<Vec<Instance>> {
        let _guard = self.lock()?;
        Ok(self
            .all()?
            .into_iter()
            .filter(|i| all || matches!(i.state.as_str(), "running" | "restarting"))
            .collect())
    }
    /// Resolve an exact name, full ID, or unambiguous ID prefix.
    pub fn resolve(&self, selector: &str) -> anyhow::Result<Instance> {
        self.find(selector)?
            .with_context(|| format!("No such container: {selector}"))
    }
    /// Find a Session/container without treating a missing selector as an error.
    /// Exact names/IDs precede prefixes. Ambiguity, corrupt records and unsupported
    /// schemas remain errors; callers must not fall back to another backend then.
    pub fn find(&self, selector: &str) -> anyhow::Result<Option<Instance>> {
        Ok(Self::find_in(&self.all()?, selector)?.cloned())
    }

    fn find_in<'a>(
        instances: &'a [Instance],
        selector: &str,
    ) -> anyhow::Result<Option<&'a Instance>> {
        if let Some(exact) = instances
            .iter()
            .find(|i| i.id == selector)
            .or_else(|| instances.iter().find(|i| i.name == selector))
        {
            return Ok(Some(exact));
        }
        let mut found = instances
            .iter()
            .filter(|i| !selector.is_empty() && i.id.starts_with(selector));
        let first = found.next();
        ensure!(found.next().is_none(), "ambiguous container: {selector}");
        Ok(first)
    }
    /// Create a stopped instance. A missing image is pulled before publication.
    pub fn create(&self, config: Create) -> anyhow::Result<Instance> {
        self.create_with_progress(config, &mut |_| {})
    }
    /// Create an instance, observing preparation if its image must be pulled.
    /// Local images emit no events. Callback and failure contracts match
    /// `pull_with_progress`; no owner or VM is started by this operation.
    pub fn create_with_progress(
        &self,
        config: Create,
        progress: &mut dyn FnMut(PullProgress),
    ) -> anyhow::Result<Instance> {
        self.create_member(config, progress, None)
    }

    fn create_member(
        &self,
        config: Create,
        progress: &mut dyn FnMut(PullProgress),
        membership: Option<compose::Membership>,
    ) -> anyhow::Result<Instance> {
        self.create_pinned_member(config, progress, membership, None)
    }

    fn create_pinned_member(
        &self,
        config: Create,
        progress: &mut dyn FnMut(PullProgress),
        membership: Option<compose::Membership>,
        pinned: Option<Image>,
    ) -> anyhow::Result<Instance> {
        self.create_resolving(config, membership, |reference| {
            if let Some(image) = pinned {
                Ok(image)
            } else if let Some(image) = self.local_image(reference)? {
                Ok(image)
            } else {
                self.pull_with_progress(reference, progress)
            }
        })
    }

    fn create_resolving(
        &self,
        config: Create,
        membership: Option<compose::Membership>,
        resolve: impl FnOnce(&str) -> anyhow::Result<Image>,
    ) -> anyhow::Result<Instance> {
        let prepared = self.prepare_create(config, membership, resolve)?;
        self.begin_creation()?.admit(prepared)
    }

    fn begin_creation(&self) -> anyhow::Result<CreateAdmission<'_>> {
        Ok(CreateAdmission {
            store: self,
            _guard: self.lock()?,
            members: None,
        })
    }

    fn prepare_create(
        &self,
        mut config: Create,
        membership: Option<compose::Membership>,
        resolve: impl FnOnce(&str) -> anyhow::Result<Image>,
    ) -> anyhow::Result<PreparedCreate> {
        lifecycle::validate(&config)?;
        managed::validate_config(&config)?;
        staging::validate_mounts(&mut config)?;
        if let Some(platform) = &config.platform {
            require_native_platform(platform)?;
        }
        ensure!(
            config.cpus > 0 && config.memory_mib >= 16,
            "invalid VM CPU/memory budget"
        );
        ensure!(
            config.network || config.ports.is_empty(),
            "port publishing with --network none is unsupported"
        );
        if let Some(path) = &config.memory_pool {
            use std::os::unix::fs::FileTypeExt;
            ensure!(
                cfg!(any(
                    all(target_os = "macos", target_arch = "aarch64"),
                    all(target_os = "linux", target_arch = "x86_64")
                )),
                "memory pool requires Apple Silicon macOS or Linux x86-64"
            );
            let path = path.canonicalize().context("resolve memory pool socket")?;
            let parent = path.parent().context("memory pool parent missing")?;
            let owner = fs::symlink_metadata(parent)?;
            ensure!(
                owner.is_dir()
                    && owner.uid() == unsafe { libc::geteuid() }
                    && owner.mode() & 0o077 == 0,
                "memory pool directory must be private and owned by this user"
            );
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() },
                "memory pool must be a same-user Unix socket"
            );
            config.memory_pool = Some(path);
        }
        if let Some(path) = &config.shared_kernel_base {
            ensure!(
                cfg!(all(target_os = "macos", target_arch = "aarch64")),
                "shared kernel baseline requires Apple Silicon macOS"
            );
            let owner = fs::symlink_metadata(path)?;
            ensure!(
                path.is_absolute()
                    && owner.is_dir()
                    && owner.uid() == unsafe { libc::geteuid() }
                    && owner.mode() & 0o077 == 0,
                "shared kernel directory must be absolute, owned and private"
            );
            config.shared_kernel_base = Some(path.canonicalize()?);
        }
        if let Some(name) = &config.name {
            ensure!(valid_name(name), "invalid container name");
        }
        if let Some(selector) = &config.network_name {
            ensure!(config.peers.is_none(), "conflicting network settings");
            self.inspect_network(selector)?;
        } else {
            ensure!(
                config.ipv4_address.is_none(),
                "--ip requires a user-defined network"
            );
        }
        let image = resolve(&config.image)?;
        require_native_platform(&image.platform)?;
        if membership.is_none() {
            if config.no_healthcheck {
                config.healthcheck = None;
            } else if config.healthcheck.is_none() {
                config.healthcheck = health::image_default(self, &image)?;
            }
        }
        if config.memory_pool.is_some() || config.shared_kernel_base.is_some() {
            let image_root = self.open_image(&image)?;
            let rootfs = image_root.rootfs().canonicalize()?;
            if let Some(pool) = &config.memory_pool {
                let private = pool.parent().context("memory pool parent missing")?;
                ensure!(
                    !rootfs.starts_with(private) && !private.starts_with(&rootfs),
                    "image rootfs overlaps private memory pool authority"
                );
            }
            if let Some(base) = &config.shared_kernel_base {
                ensure!(
                    !rootfs.starts_with(base) && !base.starts_with(&rootfs),
                    "image rootfs overlaps shared kernel authority"
                );
            }
        }
        let argv = resolve_command(&image, &config);
        ensure!(
            !argv.is_empty() && !argv[0].is_empty(),
            "No command specified"
        );
        let cwd = config.cwd.clone().unwrap_or_else(|| image.cwd.clone());
        ensure!(cwd.is_absolute(), "working directory must be absolute");
        for mount in &config.mounts {
            ensure!(
                mount.source.is_absolute()
                    && (mount.source.is_dir()
                        || mount.volume.is_none() && !mount.staged && mount.source.is_file()),
                "mount source must be an existing absolute directory or ordinary file"
            );
            if mount.source.is_file() {
                // Probe the same pinning operation used at VM launch before
                // publishing a candidate or stopping an old Compose service.
                let _pin = file_bind::Share::new(&self.root, &mount.source)?;
            }
            validate_target(&mount.target)?;
            ensure!(
                !(mount.volume.is_some()
                    && mount.read_only
                    && fs::read_dir(&mount.source)?.next().is_none()),
                "initialize an empty managed volume with a writable mount before read-only use"
            );
            let source = mount.source.canonicalize()?;
            if let Some(base) = &config.shared_kernel_base {
                ensure!(
                    !source.starts_with(base) && !base.starts_with(&source),
                    "mount overlaps shared kernel authority"
                );
            }
            if let Some(pool) = &config.memory_pool {
                let private = pool.parent().context("memory pool parent missing")?;
                ensure!(
                    !source.starts_with(private) && !private.starts_with(&source),
                    "mount overlaps private memory pool authority"
                );
            }
            let authority = crate::host_transport::host_authority_root()?;
            let sockets = socket_directory()?;
            ensure!(
                !source.starts_with(&authority)
                    && !authority.starts_with(&source)
                    && !source.starts_with(&sockets)
                    && !sockets.starts_with(&source),
                "mount overlaps private control authority"
            );
            ensure!(
                !source.starts_with(&self.root) && !self.root.starts_with(&source)
                    || mount.volume.is_some() && source.starts_with(self.root.join("volumes")),
                "mount overlaps private container storage"
            );
            ensure!(
                !source.starts_with(&self.images.root) && !self.images.root.starts_with(&source),
                "mount overlaps private image storage"
            );
            ensure!(
                !source.starts_with(&image.cache.location)
                    && !image.cache.location.starts_with(&source),
                "mount overlaps pinned image storage"
            );
        }
        for port in &config.ports {
            ensure!(port.guest != 0, "guest port must be nonzero");
        }
        if let Some(peers) = &config.peers {
            peers.validate()?;
            ensure!(
                config.network,
                "peer networking conflicts with --network none"
            );
        }
        Ok(PreparedCreate {
            config,
            membership,
            image,
            argv,
            cwd,
        })
    }

    fn admit_create(
        &self,
        request: PreparedCreate,
        snapshot: &mut Option<Vec<AllocationMember>>,
        read_members: impl FnOnce() -> anyhow::Result<Vec<AllocationMember>>,
    ) -> anyhow::Result<Instance> {
        let PreparedCreate {
            mut config,
            membership,
            image,
            argv,
            cwd,
        } = request;
        // Volume removal uses this same lock. A mount resolved before admission
        // must not publish a stale reference after a concurrent down -v.
        for mount in &config.mounts {
            if let Some(volume) = &mount.volume {
                let name = volume.strip_prefix("anonymous:").unwrap_or(volume);
                ensure!(
                    valid_name(name) && mount.source == self.root.join("volumes").join(name),
                    "invalid managed volume binding"
                );
                let metadata = fs::symlink_metadata(&mount.source)?;
                ensure!(
                    metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
                    "managed volume disappeared or changed before container admission"
                );
            }
        }
        let id = format!("{}{}", uuid(), uuid());
        let name = config
            .name
            .clone()
            .unwrap_or_else(|| format!("pvisor_{}", &id[..12]));
        let members = match snapshot {
            Some(members) => members,
            None => snapshot.insert(read_members()?),
        };
        ensure!(
            !members.iter().any(|i| i.name == name),
            "container name already in use: {name}"
        );
        self.assign_network_excluding(
            &mut config,
            &name,
            membership
                .as_ref()
                .filter(|member| member.replaces.is_none())
                .map(|member| member.service.as_str()),
            &[],
            members,
        )?;
        let directory = self.directory(&id);
        private_directory(&directory)?;
        for path in ["upper", "work"] {
            private_directory(&directory.join(path))?;
        }
        for target in &image.volumes {
            if !config.mounts.iter().any(|m| &m.target == target) {
                validate_target(target)?;
                let name = uuid();
                let source = self.volume(&name)?;
                config.mounts.push(Mount {
                    source,
                    target: target.clone(),
                    read_only: false,
                    volume: Some(format!("anonymous:{name}")),
                    staged: false,
                });
            }
        }
        if config.branchable {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            live_fork::validate(&config)?;
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            bail!("live OCI fork requires Linux x86-64");
        }
        staging::validate_mounts(&mut config)?;
        config
            .mounts
            .sort_by_key(|mount| mount.target.components().count());
        let mut targets = std::collections::BTreeSet::new();
        ensure!(
            config.mounts.iter().all(|m| targets.insert(&m.target)),
            "duplicate mount destination"
        );
        let mut env = image.env.clone();
        if config.tty.is_some() {
            env.entry("TERM".into()).or_insert_with(|| "xterm".into());
        }
        for key in &config.unset_env {
            env.remove(key);
        }
        env.extend(config.env.clone());
        env.entry("PATH".into()).or_insert_with(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
        });
        let user = config.user.clone().unwrap_or_else(|| image.user.clone());
        let mut labels = self.image_labels(&image)?;
        labels.extend(config.labels);
        config.labels = labels;
        let instance = Instance {
            schema: 1,
            id,
            name,
            image,
            config,
            argv,
            env,
            cwd,
            user,
            state: "created".into(),
            generation: String::new(),
            owner_epoch: String::new(),
            started_ms: 0,
            exit_code: None,
            created_ms: crate::unix_now_ms(),
            compose: membership,
            restart_count: 0,
        };
        self.save(&instance)?;
        members.push(AllocationMember::from(&instance));
        Ok(instance)
    }
    /// Open/create an owned managed volume beneath the private store.
    /// Guest-controlled modes are retained; volumes survive container removal.
    pub fn volume(&self, name: &str) -> anyhow::Result<PathBuf> {
        ensure!(valid_name(name), "invalid volume name");
        let path = self.root.join("volumes").join(name);
        use std::os::unix::fs::DirBuilderExt;
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        // Guest copy-up/chmod controls the volume mode; its parent stays private.
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() },
            "managed volume must be an owned directory: {}",
            path.display()
        );
        Ok(path)
    }
    /// Launch a new generation; `start` never changes the pinned image or upper.
    /// Concurrent callers join an already-starting generation and observe its
    /// bounded readiness/completion result, without holding the catalog lock.
    /// An active automatic restart returns its current restarting projection
    /// without launching a second owner; readiness still needs observation.
    pub fn start(&self, selector: &str) -> anyhow::Result<Instance> {
        self.start_generation(|| self.resolve(selector), false)
            .map(|(instance, _)| instance)
    }

    fn start_by_id(&self, id: &str) -> anyhow::Result<Instance> {
        self.start_generation(|| self.resolve_id(id), false)
            .map(|(instance, _)| instance)
    }

    /// Start an inactive container with output positioned at the new generation.
    /// Reject active or starting containers without attaching or starting again.
    /// Keep both log descriptors open across fast exit and automatic removal.
    pub fn start_attached(&self, selector: &str) -> anyhow::Result<(Instance, Output)> {
        let (instance, output) = self.start_generation(|| self.resolve(selector), true)?;
        Ok((
            instance,
            output.context("attached start did not open logs")?,
        ))
    }

    fn mark_starting(instance: &mut Instance) {
        instance.generation = uuid();
        instance.owner_epoch = instance.generation.clone();
        instance.started_ms = crate::unix_now_ms();
        instance.state = "starting".into();
        instance.exit_code = None;
        instance.restart_count = 0;
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn start_snapshot_fingerprint(&self, instance: &Instance) -> anyhow::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let bytes = self.session_record(instance)?.record_bytes()?;
        Ok(Sha256::digest(bytes).into())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn prepare_start(
        &self,
        resolve: &impl Fn() -> anyhow::Result<Instance>,
        deadline: StartupDeadline,
    ) -> anyhow::Result<Option<PreparedStart>> {
        let snapshot = {
            let _guard = self.lock_for_start(deadline)?;
            let instance = resolve()?;
            if matches!(
                instance.state.as_str(),
                "running" | "restarting" | "starting"
            ) || self.active(&instance)?
                || instance
                    .compose
                    .as_ref()
                    .is_some_and(|member| member.replaces.is_some())
            {
                return Ok(None);
            }
            instance
        };
        let expected = self.start_snapshot_fingerprint(&snapshot)?;
        let mut starting = snapshot;
        Self::mark_starting(&mut starting);
        let file = self.session_record(&starting)?.prepare_write()?;
        Ok(Some(PreparedStart {
            expected,
            starting,
            file,
        }))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn commit_prepared_start(
        &self,
        instance: &mut Instance,
        prepared: PreparedStart,
    ) -> anyhow::Result<bool> {
        let matches = self
            .start_snapshot_fingerprint(instance)
            .is_ok_and(|snapshot| snapshot == prepared.expected);
        if !matches {
            return Ok(false);
        }
        prepared.file.commit()?;
        *instance = prepared.starting;
        Ok(true)
    }

    fn start_generation(
        &self,
        resolve: impl Fn() -> anyhow::Result<Instance>,
        attach: bool,
    ) -> anyhow::Result<(Instance, Option<Output>)> {
        let deadline = StartupDeadline::from_env()?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let mut prepared = if attach {
            None
        } else {
            self.prepare_start(&resolve, deadline).ok().flatten()
        };
        let mut instance;
        let mut output = None;
        {
            let _guard = self.lock_for_start(deadline)?;
            instance = resolve()?;
            ensure!(
                instance
                    .compose
                    .as_ref()
                    .is_none_or(|member| member.replaces.is_none()),
                "pending Compose replacements cannot be started directly; retry compose up or use compose down"
            );
            lifecycle::validate(&instance.config)?;
            staging::validate_mounts(&mut instance.config)?;
            require_native_platform(&instance.image.platform)?;
            self.validate_network_attachment(&instance)?;
            let active = self.active(&instance)?;
            ensure!(
                !attach || (!active && instance.state != "starting"),
                "attached start requires an inactive container"
            );
            if active && matches!(instance.state.as_str(), "running" | "restarting") {
                return Ok((instance, None));
            }
            if instance.state != "starting" {
                ensure!(!active, "container is already running or starting");
                ensure!(
                    !self.directory(&instance.id).join("fork.json").is_file(),
                    "a stopped live-fork child requires a new fork from its source"
                );
                let _stages = staging::lock_previous(self, &instance, false)?;
                // Claim admission while the catalog excludes another start or
                // removal. Observation briefly locks this same file; wait for
                // those probes rather than making the detached owner race them.
                // Transfer this open description through stdin across self-exec.
                let owner_lease = lease_file(&self.directory(&instance.id).join("owner.lock"))?;
                deadline.lock_exclusive(&owner_lease)?;
                if attach {
                    output = Some(self.output(&instance)?);
                }
                deadline.check()?;
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                let committed = match prepared.take() {
                    Some(prepared) => self.commit_prepared_start(&mut instance, prepared)?,
                    None => false,
                };
                #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                let committed = false;
                if !committed {
                    Self::mark_starting(&mut instance);
                    self.save(&instance)?;
                }
                let spawn = self.spawn_owner(&instance, owner_lease, None, None);
                if let Err(error) = spawn {
                    let error = match staging::failed_admission(self, &instance) {
                        Ok(()) => error,
                        Err(marker) => {
                            error.context(format!("failed to record admission failure: {marker:#}"))
                        }
                    };
                    finish_instance(self, &mut instance, 125, Some(format!("{error:#}")))?;
                    return Err(error);
                }
            }
        }
        Ok((self.wait_for_start(instance, deadline)?, output))
    }

    fn spawn_owner(
        &self,
        instance: &Instance,
        owner_lease: File,
        fork_ram: Option<&File>,
        placement: Option<&File>,
    ) -> anyhow::Result<()> {
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        live_fork::pass_ram(&mut command, fork_ram);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(file) = placement {
            use std::os::fd::AsRawFd;
            let fd = file.as_raw_fd();
            unsafe {
                command.pre_exec(move || {
                    if libc::write(fd, b"0".as_ptr().cast(), 1) != 1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let _ = placement;
        command
            .arg("--pvisor-internal-docker-owner")
            .arg(&self.root)
            .arg(&instance.id)
            .arg(&instance.generation)
            .stdin(Stdio::from(owner_lease))
            .stdout(Stdio::null())
            .stderr(Stdio::from(self.diagnostic(instance)?));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn()?;
        Ok(())
    }

    fn wait_for_start(
        &self,
        instance: Instance,
        budget: StartupDeadline,
    ) -> anyhow::Result<Instance> {
        let default_end = Instant::now() + Duration::from_secs(30);
        let deadline = budget.readiness_end(default_end);
        let mut warned = false;
        crate::util::startup_mark_run("oci.start.wait.begin", &instance.generation);
        let ready = self
            .directory(&instance.id)
            .join(format!("ready-{}", instance.generation));
        loop {
            // Completion is committed before exited state or automatic removal.
            // Capture state first so a fast completion between the observations
            // cannot be mistaken for a launch failure or a missing container.
            let current = self.load_instance::<CachedImage>(&instance.id);
            let ready_observed = ready.is_file();
            let active = match &current {
                Ok(Some(observed)) if observed.generation == instance.generation => {
                    self.generation_active(&instance)
                }
                _ => Ok(false),
            };
            let completion = self.completion(&instance)?;
            budget.check()?;
            if !warned && deadline > default_end && Instant::now() >= default_end {
                crate::util::startup_mark_run("oci.start.wait.30s", &instance.generation);
                warned = true;
            }
            if let Some(result) = completion {
                if !ready_observed && let Some(error) = result.error {
                    bail!("container failed to start: {error}");
                }
                let mut completed = current
                    .ok()
                    .flatten()
                    .filter(|observed| observed.generation == instance.generation)
                    .unwrap_or(instance);
                completed.state = "exited".into();
                completed.exit_code = Some(result.code);
                return Ok(completed);
            }
            let current = current?.context("container disappeared during startup")?;
            ensure!(
                current.generation == instance.generation,
                "container startup was superseded without a completion receipt"
            );
            let startup_expired = current.state == "starting"
                && crate::unix_now_ms().saturating_sub(current.started_ms) > 30_000;
            ensure!(
                active? || (!ready_observed && current.state != "running" && !startup_expired),
                "container owner exited without a completion receipt"
            );
            if ready_observed {
                crate::util::startup_mark_run("oci.start.ready.observed", &instance.generation);
                return Ok(current);
            }
            if current.state == "exited" {
                bail!(
                    "container failed to start: {}",
                    fs::read_to_string(self.directory(&instance.id).join("diagnostic.log"))
                        .unwrap_or_default()
                );
            }
            ensure!(
                Instant::now() < deadline,
                "container startup timed out; inspect logs before retrying"
            );
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            );
        }
    }
    fn diagnostic(&self, instance: &Instance) -> anyhow::Result<File> {
        Ok(OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(self.directory(&instance.id).join("diagnostic.log"))?)
    }
    /// Gracefully stop the selected generation, escalating through its owner.
    /// No signal is sent to a persisted host PID.
    /// An explicit signal overrides the admitted Compose service override,
    /// which otherwise takes precedence over the image's stop signal.
    /// `Duration::MAX` disables escalation and waits indefinitely for owner exit.
    /// Finite grace periods that cannot fit the monotonic clock are rejected
    /// before signal delivery. Other failures can follow accepted stop effects.
    pub fn stop(
        &self,
        selector: &str,
        timeout: Duration,
        requested_signal: Option<&str>,
    ) -> anyhow::Result<()> {
        self.stop_selected(
            || self.resolve(selector).map(Some),
            timeout,
            requested_signal,
        )
        .map(|_| ())
    }

    fn stop_selected(
        &self,
        select: impl FnOnce() -> anyhow::Result<Option<Instance>>,
        timeout: Duration,
        requested_signal: Option<&str>,
    ) -> anyhow::Result<Option<Instance>> {
        let parsed_signal = requested_signal
            .map(GuestSignal::parse_signal)
            .transpose()?;
        let deadline = if timeout == Duration::MAX {
            None
        } else {
            Some(
                Instant::now()
                    .checked_add(timeout)
                    .context("stop timeout exceeds monotonic clock range")?,
            )
        };
        let instance = {
            let _guard = self.lock()?;
            let Some(instance) = select()? else {
                return Ok(None);
            };
            if self.active(&instance)? {
                // Commit suppression under the same catalog lock as restart
                // admission. A stop during backoff must not launch a successor.
                crate::util::write_private_json(
                    &self.directory(&instance.id).join("stop-request.json"),
                    &instance.generation,
                )?;
            }
            instance
        };
        if !self.active(&instance)? {
            return Ok(Some(instance));
        }
        let request = Request::Stop {
            signal: parsed_signal
                .or(instance.config.stop_signal)
                .unwrap_or(instance.image.stop_signal),
        };
        let _ = self.request(&instance, &request);
        while self.generation_active(&instance)? {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            // Auto-removal uses the same lock; never publish into a removed instance.
            let _guard = self.lock()?;
            if !self.generation_active(&instance)? {
                return Ok(Some(instance));
            }
            crate::util::write_private_json(
                &self.directory(&instance.id).join("force-stop.json"),
                &instance.generation,
            )?;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.directory(&instance.id).exists() && self.generation_active(&instance)? {
            ensure!(
                Instant::now() < deadline,
                "owner did not confirm VM termination"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Some(instance))
    }
    /// Deliver a Linux signal to the selected main execution without a grace
    /// timer or later escalation. SIGKILL uses confirmed forced teardown and
    /// suppresses automatic restart; other signals may leave it running.
    /// Signals are routed through the owned guest generation, never a host PID.
    pub fn signal(&self, selector: &str, requested: &str) -> anyhow::Result<()> {
        let number = GuestSignal::parse_signal(requested)?;
        let instance = self.resolve(selector)?;
        ensure!(self.active(&instance)?, "Session is not running");
        if number == 9 {
            return self.stop(&instance.id, Duration::ZERO, Some(requested));
        }
        ensure!(instance.state == "running", "Session is not running");
        ensure!(
            matches!(
                self.request(&instance, &Request::Stop { signal: number })?,
                Reply::Ready
            ),
            "guest did not acknowledge signal"
        );
        Ok(())
    }

    /// Delete a stopped container. Named volumes always survive; `volumes` also
    /// removes its anonymous volumes. Force termination must be requested first.
    pub fn remove(&self, selector: &str, volumes: bool) -> anyhow::Result<()> {
        let _guard = self.lock()?;
        let instance = self.resolve(selector)?;
        self.remove_selected(&instance, volumes)
    }

    /// Stop and remove a container admitted through one selector lookup.
    /// A completed auto-removal satisfies removal of that same container.
    pub fn force_remove(&self, selector: &str, volumes: bool) -> anyhow::Result<()> {
        let admitted = self
            .stop_selected(
                || self.resolve(selector).map(Some),
                Duration::ZERO,
                Some("SIGKILL"),
            )?
            .context("forced removal did not admit a container")?;
        self.remove_after_stop(&admitted, volumes)
    }

    fn remove_after_stop(&self, admitted: &Instance, volumes: bool) -> anyhow::Result<()> {
        let _guard = self.lock()?;
        let Some(current) = self.find_id(&admitted.id)? else {
            return match self.directory(&admitted.id).symlink_metadata() {
                Ok(_) => bail!("container directory remains without a catalog record"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match self.retired_directory(&admitted.id).symlink_metadata() {
                        Ok(_) => bail!(
                            "container cleanup incomplete; retry pvisor rm --retired {}",
                            admitted.id
                        ),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(error.into()),
                    }
                }
                Err(error) => Err(error.into()),
            };
        };
        ensure!(
            current.generation == admitted.generation,
            "container execution changed during forced removal"
        );
        self.remove_selected(&current, volumes)
    }

    fn find_id(&self, id: &str) -> anyhow::Result<Option<Instance>> {
        ensure!(valid_container_id(id), "invalid container ID");
        self.project_instance(id)
    }

    // Internal operations already bound to a record must keep that identity
    // even if another container later takes its name or matches its ID.
    fn resolve_id(&self, id: &str) -> anyhow::Result<Instance> {
        self.find_id(id)?
            .with_context(|| format!("No such container: {id}"))
    }

    fn stop_recorded(
        &self,
        id: &str,
        timeout: Duration,
        signal: Option<&str>,
    ) -> anyhow::Result<()> {
        self.stop_selected(|| self.find_id(id), timeout, signal)
            .map(|_| ())
    }

    fn stop_and_remove_recorded(
        &self,
        id: &str,
        timeout: Duration,
        volumes: bool,
    ) -> anyhow::Result<()> {
        self.stop_recorded(id, timeout, None)?;
        let _guard = self.lock()?;
        if let Some(instance) = self.find_id(id)? {
            self.remove_selected(&instance, volumes)?;
        }
        Ok(())
    }

    fn remove_pending_recorded(&self, id: &str, volumes: bool) -> anyhow::Result<()> {
        let _guard = self.lock()?;
        if let Some(instance) = self.find_id(id)? {
            ensure!(
                instance.state == "created" && !self.active(&instance)?,
                "pending replacement has unexpected lifecycle; preserve it for inspection"
            );
            self.remove_selected(&instance, volumes)?;
        }
        Ok(())
    }

    fn remove_selected(&self, instance: &Instance, volumes: bool) -> anyhow::Result<()> {
        ensure!(
            !self.active(instance)? && instance.state != "starting",
            "cannot remove a running container"
        );
        let _stages = staging::lock_previous(self, instance, true)?;
        self.remove_instance_files(instance, volumes)
    }
    /// Finish an authorized directory deletion by full container ID.
    /// Repeating a completed retirement is harmless. Active records are refused.
    pub fn remove_retired(&self, id: &str) -> anyhow::Result<()> {
        ensure!(
            valid_container_id(id),
            "retired cleanup requires a full container ID"
        );
        let _guard = self.lock()?;
        match self.directory(id).symlink_metadata() {
            Ok(_) => bail!("container still has an active directory"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let retired_root = self.retired_root();
        match retired_root.symlink_metadata() {
            Ok(_) => private_directory(&retired_root)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let retired = retired_root.join(id);
        match retired.symlink_metadata() {
            Ok(metadata) => {
                ensure!(metadata.is_dir(), "invalid retired container directory");
                self.reap_retired(&retired, id)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    // Caller holds the catalog lock and has fenced the workload. A completing
    // owner retains its own lease; public removal independently refuses owners.
    fn remove_instance_files(&self, instance: &Instance, volumes: bool) -> anyhow::Result<()> {
        if volumes {
            for mount in &instance.config.mounts {
                if let Some(name) = mount
                    .volume
                    .as_deref()
                    .and_then(|n| n.strip_prefix("anonymous:"))
                    && !self.all()?.iter().any(|other| {
                        other.id != instance.id
                            && other.config.mounts.iter().any(|m| m.source == mount.source)
                    })
                {
                    let path = self.root.join("volumes").join(name);
                    if let Err(error) = fs::remove_dir_all(&path) {
                        let already_absent = error.kind() == io::ErrorKind::NotFound
                            && matches!(path.symlink_metadata(), Err(check) if check.kind() == io::ErrorKind::NotFound);
                        if !already_absent {
                            return Err(error.into());
                        }
                    }
                }
            }
        }
        let directory = self.directory(&instance.id);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        self.prepare_retired_images(instance, &directory)?;
        let retired_root = self.retired_root();
        private_directory(&retired_root)?;
        let retired = retired_root.join(&instance.id);
        match retired.symlink_metadata() {
            Ok(_) => bail!("retired container directory already exists"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let receipt = instance
            .compose
            .as_ref()
            .map(|member| self.prepare_compose_retirement(instance, member, &directory))
            .transpose()?;
        fs::rename(directory, &retired)?;
        self.reap_retired(&retired, &instance.id)?;
        if let Some(receipt) = receipt {
            self.finish_compose_retirement(&receipt)?;
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn prepare_retired_images(&self, instance: &Instance, directory: &Path) -> anyhow::Result<()> {
        use pvisor_journal::api::{DurableFiles, Persistence};

        let plan = RetiredImages {
            collect_cold_imports: instance.image.cache.handle.starts_with(early_image::PREFIX),
            projections: live_fork::unreferenced_projection_removals(self, directory)?,
        };
        Persistence::atomic_write(
            &directory.join(RETIRED_IMAGES),
            &serde_json::to_vec(&plan)?,
            0o600,
        )
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn reap_retired_images(&self, directory: &Path) -> anyhow::Result<bool> {
        use pvisor_journal::api::{DurableFiles, Persistence};

        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join(RETIRED_IMAGES))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure!(
                    fs::read_dir(directory)?.next().transpose()?.is_none(),
                    "missing image removal plan in {}",
                    directory.display()
                );
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(file.metadata()?.is_file(), "invalid image removal plan");
        let plan: RetiredImages =
            serde_json::from_reader(file).context("invalid image removal plan")?;
        // Publish the retirement before reclaiming anything outside its directory.
        Persistence::sync_directory(&self.retired_root())?;
        Persistence::sync_directory(&self.root.join("instances"))?;
        if plan.collect_cold_imports {
            early_image::collect(self)?;
        }
        live_fork::reap_projections(self, plan.projections)?;
        Ok(true)
    }

    fn reap_retired(&self, directory: &Path, id: &str) -> anyhow::Result<()> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        use pvisor_journal::api::{DurableFiles, Persistence};

        let retry = || format!("container cleanup incomplete; retry pvisor rm --retired {id}");
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            (|| -> anyhow::Result<()> {
                if self.reap_retired_images(directory)? {
                    // Keep the plan through a partial directory deletion. Once the
                    // plan is gone, only an empty retirement directory can remain.
                    let entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
                    for entry in entries {
                        if entry.file_name() == RETIRED_IMAGES {
                            continue;
                        }
                        if entry.file_type()?.is_dir() {
                            fs::remove_dir_all(entry.path())?;
                        } else {
                            fs::remove_file(entry.path())?;
                        }
                    }
                    Persistence::sync_directory(directory)?;
                    fs::remove_file(directory.join(RETIRED_IMAGES))?;
                }
                fs::remove_dir(directory)?;
                Ok(())
            })()
            .with_context(retry)
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        fs::remove_dir_all(directory).with_context(retry)
    }
    /// Reports whether this exact execution has committed its completion.
    pub fn has_completed(&self, instance: &Instance) -> anyhow::Result<bool> {
        Ok(self.completion(instance)?.is_some())
    }

    /// After transport loss for a ready instance returned by [`Self::start`],
    /// check whether this exact execution commits a completion. A live VM gets
    /// one second to release its lease; once it does, the owner gets thirty
    /// seconds to finish recording the result. Returns false if either deadline
    /// expires or the generation is no longer active without a receipt; read
    /// errors propagate. Does not signal the VM, retry the failed request, or
    /// wait for automatic removal. Do not use after an explicit guest rejection.
    pub fn wait_for_completion_after_disconnect(
        &self,
        instance: &Instance,
    ) -> anyhow::Result<bool> {
        let vm_lock = self.directory(&instance.id).join("vm.lock");
        let vm_deadline = Instant::now() + Duration::from_secs(1);
        let mut owner_deadline = None;
        loop {
            let vm_active = lease_active(&vm_lock);
            let active = self.generation_active(instance);
            // Receipt publication precedes owner lease release or replacement.
            if self.has_completed(instance)? {
                return Ok(true);
            }
            if !active? {
                return Ok(false);
            }
            if owner_deadline.is_none() && !vm_active? {
                owner_deadline = Some(Instant::now() + Duration::from_secs(30));
            }
            let remaining = owner_deadline
                .unwrap_or(vm_deadline)
                .saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    /// Open one current-generation guest control connection.
    pub fn connect(&self, instance: &Instance) -> anyhow::Result<UnixStream> {
        ensure!(self.active(instance)?, "container is not running");
        let stream = UnixStream::connect(socket(instance)?)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(stream)
    }
    fn request(&self, instance: &Instance, request: &Request) -> anyhow::Result<Reply> {
        let mut stream = self.connect(instance)?;
        GuestFrameWrite::write_frame(&mut stream, request)?;
        let reply = GuestFrameRead::read_frame(&mut stream)?;
        if let Reply::Error { message } = &reply {
            bail!("{message}");
        }
        Ok(reply)
    }
    /// Open output at the current log ends before starting a container, retaining
    /// descriptors through automatic removal.
    pub fn output(&self, instance: &Instance) -> anyhow::Result<Output> {
        let open = |name| -> anyhow::Result<File> {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(self.directory(&instance.id).join(name))?;
            file.seek(SeekFrom::End(0))?;
            Ok(file)
        };
        Ok(Output {
            stdout: open("stdout.log")?,
            stderr: open("stderr.log")?,
            directory: self.directory(&instance.id),
            auto_remove: instance.config.auto_remove,
            store: self.clone(),
            id: instance.id.clone(),
        })
    }
    /// Stream the current or previous launch's stdout/stderr. The caller owns
    /// terminal rendering; following ends after owner teardown and a final drain.
    pub fn logs(
        &self,
        selector: &str,
        follow: bool,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) -> anyhow::Result<i32> {
        self.logs_until(selector, follow, stdout, stderr, &|| false)
    }

    /// Stream logs as in [`Self::logs`], checking cancellation before each drain
    /// and at most every 20 ms while idle. Cancellation returns zero without
    /// stopping the container or claiming its exit status. Writers can block;
    /// the callback does not interrupt an in-progress write. Errors may follow
    /// partial output. Useful for cancelling sibling service log readers.
    pub fn logs_until(
        &self,
        selector: &str,
        follow: bool,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
        cancelled: &dyn Fn() -> bool,
    ) -> anyhow::Result<i32> {
        let instance = self.resolve(selector)?;
        let directory = self.directory(&instance.id);
        let mut out = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("stdout.log"))?;
        let mut err = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("stderr.log"))?;
        loop {
            if cancelled() {
                return Ok(0);
            }
            io::copy(&mut out, stdout)?;
            io::copy(&mut err, stderr)?;
            stdout.flush()?;
            stderr.flush()?;
            let active = directory.exists() && self.active(&instance)?;
            if !follow || !active {
                io::copy(&mut out, stdout)?;
                io::copy(&mut err, stderr)?;
                return Ok(self
                    .resolve(&instance.id)
                    .ok()
                    .and_then(|i| i.exit_code)
                    .unwrap_or(0));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn lease_file(path: &Path) -> anyhow::Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}
fn acquire_lease(path: &Path) -> anyhow::Result<File> {
    let file = lease_file(path)?;
    file.try_lock_exclusive()?;
    Ok(file)
}
fn lease_active(path: &Path) -> anyhow::Result<bool> {
    // Observation must never recreate a lock unlinked during owner teardown.
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    // Observers coexist. Only an owner's exclusive lease makes this fail;
    // another liveness observation must not impersonate a running owner.
    match FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(error) => Err(error.into()),
    }
}

fn image_reference_key(reference: &str) -> anyhow::Result<String> {
    crate::image::oci::cache_reference(reference).map(|(key, _)| key)
}

fn normalize_reference(reference: &str) -> String {
    if reference.contains('@')
        || reference
            .rsplit('/')
            .next()
            .is_some_and(|tail| tail.contains(':'))
    {
        reference.into()
    } else {
        format!("{reference}:latest")
    }
}

fn image_matches(id: &str, selector: &str) -> bool {
    let selector = selector.strip_prefix("sha256:").unwrap_or(selector);
    selector.len() >= 4
        && selector.bytes().all(|c| c.is_ascii_hexdigit())
        && id.trim_start_matches("sha256:").starts_with(selector)
}

fn resolve_command(image: &Image, config: &Create) -> Vec<String> {
    let mut argv = match &config.entrypoint {
        Some(s) if s.is_empty() => Vec::new(),
        Some(s) => vec![s.clone()],
        None => image.entrypoint.clone(),
    };
    if !config.command.is_empty() {
        argv.extend(config.command.clone());
    } else if config.entrypoint.is_none() {
        argv.extend(image.cmd.clone());
    }
    argv
}

fn validate_target(target: &Path) -> anyhow::Result<()> {
    ensure!(
        target.is_absolute()
            && target != Path::new("/")
            && !target
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        "invalid mount destination"
    );
    for reserved in ["/proc", "/sys", "/dev", "/.pvisor-guest.json"] {
        ensure!(
            !target.starts_with(reserved),
            "mount covers a guest system path"
        );
    }
    Ok(())
}

fn socket_directory() -> anyhow::Result<PathBuf> {
    let directory =
        PathBuf::from("/tmp").join(format!("pvisor-docker-{}", unsafe { libc::geteuid() }));
    private_directory(&directory)?;
    Ok(directory.canonicalize()?)
}

fn socket<Backing>(instance: &Instance<Backing>) -> anyhow::Result<PathBuf> {
    ensure!(
        instance.generation.len() == 32
            && instance.generation.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid launch generation"
    );
    Ok(socket_directory()?.join(format!(
        "{}-{}.sock",
        &instance.id[..12],
        &instance.generation[..8]
    )))
}

/// Dispatch private self-exec modes before threads, Tokio, or normal CLI parsing.
/// Normal invocations return false. Private modes validate saved identities and
/// generations; build stages use a distinct unpublished backing type.
/// A VMM mode consumes its process on normal guest exit.
pub fn internal_if_requested() -> anyhow::Result<bool> {
    let args: Vec<_> = std::env::args_os().collect();
    let Some(mode) = args.get(1).and_then(|s| s.to_str()) else {
        return Ok(false);
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if mode == "--pvisor-internal-cold-run" {
        ensure!(args.len() == 4, "invalid cold run arguments");
        let images = crate::image::store::LocalStore::open(PathBuf::from(&args[3]))?;
        let store =
            Store::open_with_images(PathBuf::from(&args[2]), images, StartupDeadline::default())?;
        early_image::worker(&store)?;
        return Ok(true);
    }
    if !matches!(
        mode,
        "--pvisor-internal-docker-owner"
            | "--pvisor-internal-docker-vm"
            | "--pvisor-internal-docker-build-vm"
    ) {
        return Ok(false);
    }
    ensure!(args.len() == 5, "invalid private container invocation");
    let store = Store::open(PathBuf::from(&args[2]))?;
    if mode == "--pvisor-internal-docker-build-vm" {
        build::run_internal(
            &store,
            args[3].to_str().context("invalid ID")?,
            args[4].to_str().context("invalid generation")?,
        )?;
        return Ok(true);
    }
    let instance = store.resolve_id(args[3].to_str().context("invalid ID")?)?;
    ensure!(
        instance.generation == args[4].to_str().context("invalid generation")?,
        "stale container generation"
    );
    if mode.ends_with("-owner") {
        owner(&store, instance)?;
    } else {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let fork = live_fork::load(&store.directory(&instance.id))?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let lower = match fork {
            Some(saved) => saved.open_image(&store, &instance.image)?,
            None => store.open_image(&instance.image)?,
        };
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let lower = store.open_image(&instance.image)?;
        run_vm(&store, instance, lower)?;
    }
    Ok(true)
}

struct ChildGuard(std::process::Child);
impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bind_published_port(port: &Port) -> anyhow::Result<std::net::TcpListener> {
    std::net::TcpListener::bind((port.address, port.host)).map_err(|error| {
        let reason = if error.kind() == io::ErrorKind::AddrInUse {
            "address already in use"
        } else {
            "bind failed"
        };
        anyhow::Error::new(error).context(format!(
            "publish TCP {}:{} -> {}: {reason}",
            port.address, port.host, port.guest
        ))
    })
}

#[derive(Default)]
struct PublishedListeners {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    workers: Vec<std::thread::JoinHandle<io::Result<()>>>,
}

impl PublishedListeners {
    fn start(
        listeners: Vec<(std::net::TcpListener, u16)>,
        endpoint: &Path,
    ) -> anyhow::Result<Self> {
        let mut publications = Self::default();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for (listener, port) in listeners {
            listener.set_nonblocking(true)?;
            let endpoint = endpoint.to_owned();
            let connections = connections.clone();
            let stop = publications.stop.clone();
            publications
                .workers
                .push(std::thread::Builder::new().spawn(move || {
                    use std::os::fd::AsRawFd;
                    use std::sync::atomic::Ordering;
                    while !stop.load(Ordering::Acquire) {
                        let (client, _) = match listener.accept() {
                            Ok(client) => client,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                let mut event = libc::pollfd {
                                    fd: listener.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                };
                                if unsafe { libc::poll(&mut event, 1, 20) } < 0 {
                                    let error = io::Error::last_os_error();
                                    if error.kind() != io::ErrorKind::Interrupted {
                                        return Err(error);
                                    }
                                }
                                continue;
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) => return Err(error),
                        };
                        // Accepted-socket inheritance differs across Unix platforms.
                        if client.set_nonblocking(false).is_err() {
                            continue;
                        }
                        if connections.fetch_add(1, Ordering::AcqRel) >= 32 {
                            connections.fetch_sub(1, Ordering::AcqRel);
                            continue;
                        }
                        let endpoint = endpoint.clone();
                        let connections = connections.clone();
                        std::thread::spawn(move || {
                            let _ = forward(client, &endpoint, port);
                            connections.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Ok(())
                })?);
        }
        Ok(publications)
    }
    fn check(&mut self) -> anyhow::Result<()> {
        if let Some(index) = self.workers.iter().position(|worker| worker.is_finished()) {
            self.workers
                .swap_remove(index)
                .join()
                .map_err(|_| anyhow::anyhow!("published TCP listener panicked"))?
                .context("published TCP listener failed")?;
            bail!("published TCP listener exited unexpectedly");
        }
        Ok(())
    }
}

impl Drop for PublishedListeners {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn owner(store: &Store, mut instance: Instance) -> anyhow::Result<()> {
    use std::os::fd::FromRawFd;
    let directory = store.directory(&instance.id);
    // Private self-exec consumes fd 0, which the admitting parent has already
    // locked. Closing its copy never releases our inherited open description.
    let lock = unsafe { File::from_raw_fd(libc::STDIN_FILENO) };
    validate_owner_lease(&lock, &directory.join("owner.lock"))?;
    {
        let _guard = store.lock()?;
        let current = store.resolve_id(&instance.id)?;
        ensure!(
            current.generation == instance.generation && current.state == "starting",
            "stale owner admission"
        );
    }
    lifecycle::supervise(store, &mut instance)?;
    drop(lock);
    // Detached owners have no frontend to reap them; the OS adopts them.
    std::process::exit(0)
}

// Logs accumulate across restarts, but a startup error belongs only to the
// current generation. Keep earlier workload output for `logs`, not this error.
fn generation_stderr(path: &Path, offset: u64) -> io::Result<String> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(32 * 1024).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_owner_generation(store: &Store, instance: &mut Instance) -> anyhow::Result<Duration> {
    let directory = store.directory(&instance.id);
    let mut stages = Vec::new();
    let mut spawned = false;
    let mut running_since = None;
    let result = (|| -> anyhow::Result<i32> {
        stages = staging::prepare(store, instance)?;
        let mut listeners = Vec::new();
        for port in &mut instance.config.ports {
            let listener = bind_published_port(port)?;
            port.host = listener.local_addr()?.port();
            listeners.push((listener, port.guest));
        }
        // Admission and restart already persist the starting generation.
        // Keep the publication barrier for staged binds and save assigned host ports.
        if !instance.config.ports.is_empty() || (!instance.config.branchable && !stages.is_empty())
        {
            let _guard = store.lock()?;
            store.save(instance)?;
        }
        let stdout = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(directory.join("stdout.log"))?;
        let stderr = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(directory.join("stderr.log"))?;
        let stderr_offset = stderr.metadata()?.len();
        let mut command = Command::new(std::env::current_exe()?);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let ram = live_fork::inherited_ram(&directory)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        live_fork::pass_ram(&mut command, ram.as_ref());
        let child = command
            .arg("--pvisor-internal-docker-vm")
            .arg(&store.root)
            .arg(&instance.id)
            .arg(&instance.generation)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()?;
        let mut child = ChildGuard(child);
        spawned = true;
        let endpoint = socket(instance)?;
        // Close and join listeners before committing completion/releasing the
        // owner lease. Stop must not acknowledge while a listener is still live.
        let mut publications = PublishedListeners::start(listeners, &endpoint)?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let mut prepared_running = if ram.is_some() {
            Some(live_fork::RunningRecord::prepare(store, instance)?)
        } else {
            None
        };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let mut prepared_ordinary = if ram.is_none() {
            // The owner can sync the running record while its runner boots.
            let mut running = instance.clone();
            running.state = "running".into();
            store
                .session_record(&running)
                .and_then(|record| record.prepare_write())
                .ok()
        } else {
            None
        };
        let mut health = None;
        loop {
            publications.check()?;
            if let Some(status) = child.try_wait()? {
                ensure!(
                    directory
                        .join(format!("boot-{}", instance.generation))
                        .is_file(),
                    "VM failed to start: {}",
                    generation_stderr(&directory.join("stderr.log"), stderr_offset)
                        .unwrap_or_default()
                );
                return Ok(status.code().unwrap_or(128 + status.signal().unwrap_or(9)));
            }
            if let Some(health) = &mut health {
                health::Monitor::check(health)?;
            }
            if instance.state == "starting"
                && endpoint.exists()
                && let Ok(Reply::Ready) = store.request(instance, &Request::Ping {})
            {
                crate::util::startup_mark_run("oci.start.ping.ready", &instance.generation);
                instance.state = "running".into();
                running_since = Some(Instant::now());
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                let published = if let Some(prepared) = prepared_running.take() {
                    prepared.publish(store, &directory)?;
                    true
                } else {
                    false
                };
                #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                let published = false;
                let guard = if published {
                    None
                } else {
                    let guard = store.lock()?;
                    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                    if let Some(prepared) = prepared_ordinary.take() {
                        prepared.commit()?;
                    } else {
                        store.save(instance)?;
                    }
                    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                    store.save(instance)?;
                    Some(guard)
                };
                fs::write(
                    directory.join(format!("ready-{}", instance.generation)),
                    b"ready",
                )?;
                drop(guard);
                crate::util::startup_mark_run("oci.start.ready.published", &instance.generation);
                if let Some(check) = instance.config.healthcheck.clone() {
                    health = Some(health::Monitor::start(
                        store.clone(),
                        instance.clone(),
                        check,
                    )?);
                }
            }
            let force = directory.join("force-stop.json");
            if force.is_file()
                && serde_json::from_reader::<_, String>(File::open(&force)?)
                    .ok()
                    .as_deref()
                    == Some(&instance.generation)
            {
                child.kill()?;
                let _ = child.wait()?;
                return Ok(137);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })();
    settle_owner_generation(store, instance, &mut stages, result, spawned)?;
    Ok(running_since.map(|time| time.elapsed()).unwrap_or_default())
}

fn settle_owner_generation(
    store: &Store,
    instance: &mut Instance,
    stages: &mut [staging::Stage],
    result: anyhow::Result<i32>,
    spawned: bool,
) -> anyhow::Result<()> {
    // The native runner exits the process; Rust Drop is not its cleanup receipt.
    // Reap first, then retire only this generation's host control endpoint.
    let cleanup = if instance.config.managed_memory
        || store
            .directory(&instance.id)
            .join("pressure-managed")
            .is_file()
    {
        managed::retire(&managed::Target {
            container_id: instance.id.clone(),
            generation: instance.generation.clone(),
        })
    } else {
        Ok(())
    };
    let result = result.and_then(|code| cleanup.map(|()| code));
    // ChildGuard has reaped the VMM before sealing any Session. A seal failure is
    // an instance failure, not permission to invent an uncommitted Session receipt.
    let result = if spawned {
        result.and_then(|code| {
            staging::complete(stages, code)?;
            Ok(code)
        })
    } else {
        result.map_err(|error| match staging::failed_admission(store, instance) {
            Ok(()) => error,
            Err(marker) => error.context(format!("failed to record admission failure: {marker:#}")),
        })
    };
    let (code, error) = match result {
        Ok(code) => (code, None),
        Err(error) => {
            if let Ok(mut diagnostic) = store.diagnostic(instance) {
                let _ = writeln!(diagnostic, "{error:#}");
            }
            (125, Some(format!("{error:#}")))
        }
    };
    let _guard = store.lock()?;
    finish_instance(store, instance, code, error)?;
    let _ = fs::remove_file(socket(instance)?);
    if instance.config.branchable {
        let _ = fs::remove_file(socket(instance)?.with_extension("fork"));
        let _ = fs::remove_file(socket(instance)?.with_extension("ram"));
    }
    if instance.config.auto_remove {
        store.remove_instance_files(instance, true)?;
    }
    Ok(())
}

// Caller holds the catalog lock. This receipt describes the instance only;
// stopped Session authorization still requires each stage's own sealed receipt.
fn finish_instance(
    store: &Store,
    instance: &mut Instance,
    code: i32,
    error: Option<String>,
) -> anyhow::Result<()> {
    let directory = store.directory(&instance.id);
    let log_len = |name| match fs::metadata(directory.join(name)) {
        Ok(metadata) => Some(metadata.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    };
    let log_end = log_len("stdout.log")
        .zip(log_len("stderr.log"))
        .map(|(stdout, stderr)| LogEnd { stdout, stderr });
    let completion = Completion {
        generation: instance.generation.clone(),
        code,
        error,
        log_end,
    };
    // Keep per-generation receipts so waiters cannot lose an exit when a
    // restart quickly overwrites the current-generation projection.
    if !instance.generation.is_empty() {
        crate::util::write_private_json(
            &store
                .root
                .join("results")
                .join(format!("{}-{}.json", instance.id, instance.generation)),
            &completion,
        )?;
    }
    crate::util::write_private_json(
        &store
            .root
            .join("results")
            .join(format!("{}.json", instance.id)),
        &completion,
    )?;
    instance.state = "exited".into();
    instance.exit_code = Some(code);
    store.save(instance)
}

fn validate_owner_lease(file: &File, path: &Path) -> anyhow::Result<()> {
    let received = file.metadata()?;
    let expected = fs::symlink_metadata(path)?;
    ensure!(
        received.is_file()
            && expected.is_file()
            && received.dev() == expected.dev()
            && received.ino() == expected.ino(),
        "owner admission descriptor does not match its lease"
    );
    // This is the inherited description's existing lock, not a competing open.
    file.try_lock_exclusive()
        .context("invalid owner admission lease")?;
    Ok(())
}

fn forward(mut client: std::net::TcpStream, endpoint: &Path, port: u16) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(endpoint)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    GuestFrameWrite::write_frame(&mut stream, &Request::Connect { port })?;
    ensure!(
        matches!(
            GuestFrameRead::read_frame::<Reply>(&mut stream)?,
            Reply::Ready
        ),
        "guest connection refused"
    );
    stream.set_read_timeout(None)?;
    let mut input = client.try_clone()?;
    let mut writer = stream.try_clone()?;
    let upstream = std::thread::spawn(move || -> io::Result<()> {
        let result = (|| {
            let mut bytes = [0; 16384];
            loop {
                let size = input.read(&mut bytes)?;
                if size == 0 {
                    // An orderly half-close still allows the guest's reply.
                    return GuestFrameWrite::write_frame(&mut writer, &control::StdinFrame::Eof {});
                }
                GuestFrameWrite::write_frame(
                    &mut writer,
                    &control::StdinFrame::Data {
                        bytes: bytes[..size].to_vec(),
                    },
                )?;
            }
        })();
        if result.is_err() {
            // RST and failed input writes must wake the downstream reader now,
            // rather than occupying a publication slot until the guest times out.
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
        result
    });
    let result = (|| -> anyhow::Result<()> {
        loop {
            match GuestFrameRead::read_frame::<Reply>(&mut stream)? {
                Reply::Output { stream: 1, bytes } => client.write_all(&bytes)?,
                Reply::Exit { .. } => return Ok(()),
                _ => bail!("invalid guest TCP tunnel response"),
            }
        }
    })();
    let _ = client.shutdown(std::net::Shutdown::Both);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = upstream.join();
    result
}

fn prepare_resolver(
    rootfs: &Path,
    resolver: &Path,
    gateway: std::net::Ipv4Addr,
) -> anyhow::Result<()> {
    use pvisor_overlay_core::{backend::UnixIdentity, sys};
    use std::ffi::OsStr;

    private_directory(resolver)?;
    private_directory(&resolver.join("etc"))?;
    fs::write(
        resolver.join("etc/resolv.conf"),
        format!("nameserver {gateway}\n").as_bytes(),
    )?;
    let key = OsStr::new("user.containers.override_stat");
    // Host storage stays 0700; its guest directories retain the image's metadata.
    // Otherwise this first lower makes guest / and /etc inaccessible after setuid.
    for relative in ["", "etc"] {
        let source = rootfs.join(relative);
        // Lazy local lowers project attributes before native metadata access.
        let prepared = pvisor_overlay_core::backend::prepare_metadata(&source);
        if let Err(error) = prepared
            && (relative != "etc" || error.kind() != io::ErrorKind::NotFound)
        {
            return Err(error.into());
        }
        let identity = match fs::symlink_metadata(&source) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    "resolver parent is not an image directory: {}",
                    source.display()
                );
                if sys::list_xattrs(&source)?
                    .iter()
                    .any(|name| name == key.as_encoded_bytes())
                {
                    let value = sys::get_xattr(&source, key)?;
                    UnixIdentity::parse(&value)?;
                    value
                } else {
                    format!(
                        "{}:{}:0{:o}",
                        metadata.uid(),
                        metadata.gid(),
                        metadata.mode()
                    )
                    .into_bytes()
                }
            }
            Err(error) if relative == "etc" && error.kind() == io::ErrorKind::NotFound => {
                b"0:0:040755".to_vec()
            }
            Err(error) => return Err(error.into()),
        };
        sys::set_xattr(&resolver.join(relative), key, &identity, 0)?;
    }
    sys::set_xattr(&resolver.join("etc/resolv.conf"), key, b"0:0:0100644", 0)?;
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
fn run_vm<Backing>(
    store: &Store,
    instance: Instance<Backing>,
    image_root: ImageRoot,
) -> anyhow::Result<()> {
    use pvisor_vm::api::{
        OverlayConfig, PermissionSemantics, RuntimeSupport, VmBuilder, VmConfiguration, VmPlatform,
        VmRuntime,
    };
    require_native_platform(&instance.image.platform)?;
    if std::env::var_os("PVISOR_KRUN_LOG").is_some() {
        VmPlatform::init_logging("debug");
    }
    let _lease = acquire_lease(&store.directory(&instance.id).join("vm.lock"))?;
    let endpoint = socket(&instance)?;
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    let branch_pool: Option<PathBuf> =
        match File::open(store.directory(&instance.id).join("pressure-managed")) {
            Ok(file) => serde_json::from_reader(file)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    let pager = {
        let metrics = crate::env::os(crate::env::ram::METRICS_ENV).is_some();
        match branch_pool {
            Some(pool) => Some(crate::executor::vm::prepare_managed_pool(&pool, metrics)?),
            None => instance
                .config
                .memory_pool
                .as_deref()
                .map(|pool| crate::executor::vm::prepare_pool(pool, metrics))
                .transpose()?,
        }
    };
    // Pins must outlive the VMM and its filesystem workers.
    let mut file_shares = Vec::new();
    let mut vm = VmBuilder::new(instance.config.cpus, instance.config.memory_mib)?;
    if VmPlatform::embedded_kernel().is_none() {
        vm.set_firmware_path(VmPlatform::resolve_firmware_path(None)?)?;
    }
    if let Some(directory) = &instance.config.shared_kernel_base {
        vm.shared_kernel_base(directory.clone())?;
    }
    let directory = store.directory(&instance.id);
    managed::validate_config(&instance.config)?;
    let managed_branch = directory.join("pressure-managed").try_exists()?;
    let managed_ram = if managed_branch {
        Some(tempfile::tempfile_in(&directory)?)
    } else if instance.config.managed_memory {
        let file = tempfile::tempfile_in(&directory)?;
        vm.ram_backing(file.try_clone()?)?;
        Some(file)
    } else {
        None
    };
    let mut managed_control = managed_ram
        .as_ref()
        .map(|file| {
            managed::Endpoint::bind(
                managed::Target {
                    container_id: instance.id.clone(),
                    generation: instance.generation.clone(),
                },
                {
                    use std::os::fd::AsRawFd;
                    PathBuf::from(format!(
                        "/proc/{}/fd/{}",
                        std::process::id(),
                        file.as_raw_fd()
                    ))
                },
            )
        })
        .transpose()?;
    // HVF cold blocks require a private file backing so discarded ranges can
    // be punched out. Linux's pager instead requires private anonymous RAM.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if instance.config.memory_pool.is_some() {
        vm.ram_backing(tempfile::tempfile_in(&directory)?)?;
    }
    let mut lowers = vec![image_root.rootfs().to_owned()];
    let mut lower_mutability = vec![pvisor_overlay_core::LayerMutability::Mutable];
    if instance.config.network {
        let resolver = directory.join(format!("resolver-{}", instance.generation));
        prepare_resolver(
            image_root.rootfs(),
            &resolver,
            instance
                .config
                .peers
                .as_ref()
                .map_or(pvisor_overlaynet::api::ROUTER_IPV4, |p| p.gateway),
        )?;
        lowers.insert(0, resolver);
        // Opt-in only: this private generation is finished before VM entry and
        // retained unchanged until exit. Keep ordinary launch declarations
        // unchanged when the logical-mirror experiment is not requested.
        let resolver_mutability = if crate::env::os(crate::env::runner::LOGICAL_DIRECTORY_CACHE_ENV)
            .as_deref()
            == Some(std::ffi::OsStr::new("1"))
        {
            pvisor_overlay_core::LayerMutability::Immutable
        } else {
            pvisor_overlay_core::LayerMutability::Mutable
        };
        lower_mutability.insert(0, resolver_mutability);
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    ensure!(
        !instance.config.branchable,
        "live OCI fork requires Linux x86-64"
    );
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let mut source_endpoint = None;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let mut memory_endpoint = None;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let is_restored = if instance.config.branchable {
        live_fork::validate(&instance.config)?;
        vm.snapshot_profile()?;
        lower_mutability[0] = pvisor_overlay_core::LayerMutability::Immutable;
        if let Some(saved) = live_fork::load(&directory)? {
            let restore = saved.restore(&directory, &endpoint)?;
            if managed_branch {
                let delta = managed_ram
                    .as_ref()
                    .context("missing managed branch delta")?;
                vm.machine_restore_with_branch_offload(restore, delta.try_clone()?)?;
            } else if directory.join("offload-enabled").try_exists()? {
                let delta = tempfile::tempfile_in(&directory)?;
                vm.machine_restore_with_branch_offload(restore, delta)?;
                memory_endpoint = Some(std::os::unix::net::UnixListener::bind(
                    endpoint.with_extension("ram"),
                )?);
            } else {
                vm.machine_restore(restore)?;
            }
            true
        } else {
            let mut image_root = image_root;
            vm.ram_backing(live_fork::memory_file()?)?;
            source_endpoint = Some(live_fork::Source::new(store, &instance, &mut image_root)?);
            // Keep the attached backend in the VMM for its entire lifetime.
            source_endpoint.as_mut().unwrap().keep_image(image_root);
            false
        }
    } else {
        false
    };
    vm.overlay(
        "/dev/root",
        OverlayConfig {
            lower_mutability,
            lower_dirs: lowers,
            upper_dir: directory.join("upper"),
            work_dir: Some(directory.join("work")),
            preimage_dir: None,
            apply_target: None,
            baseline_lower: None,
            baseline_content_index: None,
            excluded_paths: Vec::new(),
            access_policy: Default::default(),
            semantics: PermissionSemantics::LinuxComplete,
        },
        0,
    )?;
    // A private pipe makes owner death terminate the VMM, without a global daemon.
    std::thread::spawn(|| {
        let mut byte = [0; 1];
        let _ = std::io::Read::read(&mut io::stdin(), &mut byte);
        unsafe {
            libc::_exit(137);
        }
    });
    let mut guest = pvisor_guest::api::GuestConfig {
        argv: instance.argv,
        env: instance.env,
        cwd: instance.cwd,
        stdio_ports: Some([false, true, true]),
        process: Some(pvisor_guest::api::ProcessConfig {
            user: Some(instance.user),
            // Docker's default bounding set is a host-side compatibility policy.
            capabilities: Some(vec![0, 1, 3, 4, 5, 6, 7, 8, 10, 13, 18, 27, 29, 31]),
            new_session: true,
            stdin: if instance.config.interactive {
                pvisor_guest::api::StdinMode::Pipe
            } else if instance.config.tty.is_some() {
                // Keep fd 0 on the selected PTY without exposing an input
                // attachment. Closed intentionally supplies /dev/null instead.
                pvisor_guest::api::StdinMode::Inherit
            } else {
                pvisor_guest::api::StdinMode::Closed
            },
            tty: instance.config.tty,
            create_workdir: true,
            // Workloads need reopenable standard descriptors: virtio-console
            // ports are exclusive-open devices, so /dev/stdout would be EBUSY.
            // The generic guest supervisor owns and drains the pipe relays.
            attached: true,
            allocator_reclaim: None,
        }),
        control: true,
        ..Default::default()
    };
    for (index, mount) in instance.config.mounts.iter().enumerate() {
        let tag = format!("pvisor-volume-{index}");
        let source_file = mount.volume.is_none() && !mount.staged && mount.source.is_file();
        let source = if source_file {
            file_shares.push(file_bind::Share::new(&directory, &mount.source)?);
            file_shares.last().unwrap().path()
        } else {
            &mount.source
        };
        if mount.staged {
            staging::attach(
                &mut vm,
                store,
                &instance.id,
                &instance.generation,
                index,
                mount,
                &tag,
            )?;
        } else if mount.volume.is_some() && cfg!(target_os = "linux") {
            vm.managed_filesystem(&tag, source, mount.read_only)?;
        } else if mount.read_only {
            vm.read_only_filesystem(&tag, source)?;
        } else {
            vm.filesystem(&tag, source, 0)?;
        }
        guest.mounts.push(pvisor_guest::api::Mount {
            tag,
            target: mount.target.clone(),
            read_only: mount.read_only,
            initialize: mount.volume.is_some(),
            source_file,
        });
    }
    let _network = if instance.config.network {
        use pvisor_overlaynet::api::{
            BandwidthRegistry, EgressContext, EgressRuntime, VmNetwork, VmNetworkConfig,
        };
        let policy = pvisor_core::network::NetworkPolicy::compile(&Default::default())?;
        let egress = if instance.config.peers.is_some() {
            EgressRuntime::for_peer_network(policy, BandwidthRegistry::default())?
        } else {
            EgressRuntime::with_bandwidth_registry(
                policy,
                std::sync::Arc::new(pvisor_core::PolicyControlController),
                BandwidthRegistry::default(),
            )
        };
        let mut config = VmNetworkConfig::new(
            egress,
            EgressContext {
                run_id: Some(instance.id.clone()),
                execution_id: Some(instance.generation.clone()),
            },
        );
        config.peer_network = instance
            .config
            .peers
            .as_ref()
            .map(crate::PeerNetworkSettings::resolve)
            .transpose()?;
        let address = config
            .peer_network
            .as_ref()
            .map_or(pvisor_overlaynet::api::GUEST_IPV4, |peer| peer.address);
        let gateway = config
            .peer_network
            .as_ref()
            .map_or(pvisor_overlaynet::api::ROUTER_IPV4, |p| p.gateway);
        let (transport, stream) = std::os::unix::net::UnixStream::pair()?;
        transport.set_nonblocking(true)?;
        let network =
            VmNetwork::start_with_io(config, move || tokio::net::UnixStream::from_std(transport))?;
        vm.network(
            stream,
            pvisor_overlaynet::api::VmNetworkConfig::guest_mac(address),
        )?;
        guest.network = Some(pvisor_guest::api::NetworkConfig {
            address: address.octets(),
            gateway: gateway.octets(),
        });
        Some(network)
    } else {
        None
    };
    vm.virtual_file(
        "/dev/root",
        pvisor_guest::api::CONFIG_PATH,
        serde_json::to_vec(&guest)?,
        0o400,
        true,
    )?;
    vm.vsock_port(control::CONTROL_PORT, endpoint, true)?;
    vm.task_stdio(-1, 1, 2)?;
    let ready = directory.join(format!("boot-{}", instance.generation));
    let managed_control = &mut managed_control;
    let on_ready = move |handle: pvisor_vm::api::VmmHandle| {
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64")
        ))]
        {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                use pvisor_vm::api::VmControl;
                if let Some(source) = source_endpoint.take() {
                    source.serve(handle.clone())?;
                }
                if is_restored {
                    handle.resume().map_err(io::Error::other)?;
                    if let Some(listener) = memory_endpoint.take() {
                        live_fork::serve_memory(listener, handle.clone())?;
                    }
                }
            }
            crate::executor::vm::start_diagnostics(&handle)?;
            if let Some(pager) = pager {
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                if !is_restored {
                    // Cold-pager registration takes its own CPU/device barrier.
                    use pvisor_vm::api::VmControl;
                    handle.resume().map_err(io::Error::other)?;
                }
                pager.start(handle.clone())?;
            }
        }
        if let Some(endpoint) = managed_control.as_mut() {
            endpoint
                .start(std::sync::Arc::new(handle))
                .map_err(io::Error::other)?;
        }
        fs::write(ready, b"ready")
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if is_restored {
        return Ok(vm.run_live_fork(on_ready)?);
    }
    vm.run(on_ready)?;
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn run_vm<Backing>(_: &Store, _: Instance<Backing>, _: ImageRoot) -> anyhow::Result<()> {
    bail!("container VMs require Apple Silicon macOS or Linux x86_64")
}

/// Shared guest protocol for CLI stream adapters.
pub use pvisor_guest::api::{
    Reply as GuestReply, Request as GuestRequest, StdinFrame as GuestStdin,
};

#[cfg(test)]
mod tests {

    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn prepared_start_cannot_replace_changed_instance_state() {
        let (_directory, store, _) = fixture();
        let original = store.create(request()).unwrap();
        let prepared = store
            .prepare_start(&|| store.resolve(&original.id), StartupDeadline::default())
            .unwrap()
            .unwrap();

        let _catalog = store.lock().unwrap();
        let mut changed = store.resolve(&original.id).unwrap();
        changed.name = "changed-in-catalog".into();
        store.save(&changed).unwrap();
        assert!(!store.commit_prepared_start(&mut changed, prepared).unwrap());

        let observed = store.resolve(&original.id).unwrap();
        assert_eq!(observed.name, "changed-in-catalog");
        assert_eq!(observed.state, "created");
        assert_eq!(observed.generation, original.generation);
    }

    use super::*;

    #[test]
    fn startup_diagnostic_excludes_previous_generations_without_truncating_logs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stderr.log");
        let previous = b"old workload\nold pool-loss failure\n\xff";
        fs::write(&path, previous).unwrap();
        let current = b"Error: Connection refused (os error 111)\n";
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(current)
            .unwrap();
        assert_eq!(
            generation_stderr(&path, previous.len() as u64)
                .unwrap()
                .as_bytes(),
            current
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            [previous.as_slice(), current].concat()
        );
        assert_eq!(
            generation_stderr(&path, fs::metadata(&path).unwrap().len()).unwrap(),
            ""
        );
    }

    #[test]
    fn docker_shared_liveness_observers_do_not_impersonate_owners() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("owner.lock");
        let observer = lease_file(&path).unwrap();
        FileExt::try_lock_shared(&observer).unwrap();
        assert!(!lease_active(&path).unwrap(), "an observer is not an owner");
        let second = lease_file(&path).unwrap();
        FileExt::try_lock_shared(&second).unwrap();
        assert!(!lease_active(&path).unwrap());
        drop(observer);
        drop(second);
        let owner = acquire_lease(&path).unwrap();
        assert!(lease_active(&path).unwrap());
        drop(owner);
        assert!(!lease_active(&path).unwrap());
    }

    #[test]
    fn docker_owner_admission_transfers_a_continuously_held_lease() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("owner.lock");
        let lease = acquire_lease(&path).unwrap();
        validate_owner_lease(&lease, &path).unwrap();
        let other = File::create(temporary.path().join("other")).unwrap();
        assert!(validate_owner_lease(&other, &path).is_err());
        let mut command = Command::new("sh");
        command
            .current_dir(temporary.path())
            .args([
                "-c",
                "printf ready > ready; while ! test -e release; do sleep 0.01; done",
            ])
            .stdin(Stdio::from(lease));
        let mut child = ChildGuard(command.spawn().unwrap());
        drop(command);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !temporary.path().join("ready").is_file() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..100 {
            assert!(lease_active(&path).unwrap());
        }
        fs::write(temporary.path().join("release"), b"release").unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!lease_active(&path).unwrap());
    }

    #[test]
    fn docker_publication_teardown_closes_listener_before_returning() {
        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let publications =
            PublishedListeners::start(vec![(listener, 8080)], &directory.path().join("guest.sock"))
                .unwrap();
        assert!(std::net::TcpListener::bind(address).is_err());
        drop(publications);
        let rebound = std::net::TcpListener::bind(address).unwrap();
        assert_eq!(rebound.local_addr().unwrap(), address);
    }
    #[test]
    fn docker_publication_worker_failure_retains_its_io_cause() {
        let worker = std::thread::spawn(|| Err(io::Error::from(io::ErrorKind::PermissionDenied)));
        while !worker.is_finished() {
            std::thread::yield_now();
        }
        let mut publications = PublishedListeners::default();
        publications.workers.push(worker);
        let error = publications.check().unwrap_err();
        assert!(error.to_string().contains("published TCP listener failed"));
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn docker_published_port_conflict_identifies_endpoint_and_retains_io_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let port = Port {
            address: "127.0.0.1".parse().unwrap(),
            host: address.port(),
            guest: 8080,
        };
        let error = bind_published_port(&port).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("publish TCP {address} -> 8080: address already in use")
        );
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::AddrInUse
        );
    }

    #[test]
    fn docker_published_tcp_reset_cancels_the_guest_tunnel() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guest.sock");
        let guest = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = guest.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            assert!(matches!(
                GuestFrameRead::read_frame::<Request>(&mut stream).unwrap(),
                Request::Connect { port: 8080 }
            ));
            GuestFrameWrite::write_frame(&mut stream, &Reply::Ready).unwrap();
            assert!(matches!(
                GuestFrameRead::read_frame::<control::StdinFrame>(&mut stream).unwrap(),
                control::StdinFrame::Data { .. }
            ));
            sent.send(()).unwrap();
            let error = GuestFrameRead::read_frame::<control::StdinFrame>(&mut stream).unwrap_err();
            // Release a broken implementation's downstream reader before asserting.
            let _ = GuestFrameWrite::write_frame(&mut stream, &Reply::Exit { code: 0 });
            error.kind()
        });
        let forwarding = std::thread::spawn(move || forward(accepted, &path, 8080));
        client.write_all(b"GET /unfinished HTTP/1.1\r\n").unwrap();
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    client.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    (&linger as *const libc::linger).cast(),
                    std::mem::size_of_val(&linger) as _,
                )
            },
            0
        );
        drop(client);
        let kind = server.join().unwrap();
        let _ = forwarding.join().unwrap();
        assert!(
            matches!(
                kind,
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ),
            "reset did not cancel tunnel: {kind:?}"
        );
    }

    #[test]
    fn resolver_preserves_guest_directory_metadata_without_exposing_host_storage() {
        use pvisor_overlay_core::{backend::UnixIdentity, sys};
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir().unwrap();
        let rootfs = temporary.path().join("rootfs");
        fs::create_dir(&rootfs).unwrap();
        fs::set_permissions(&rootfs, fs::Permissions::from_mode(0o755)).unwrap();
        let key = OsStr::new("user.containers.override_stat");
        for custom in [false, true] {
            if custom {
                fs::create_dir(rootfs.join("etc")).unwrap();
                sys::set_xattr(&rootfs, key, b"123:456:040750", 0).unwrap();
                sys::set_xattr(&rootfs.join("etc"), key, b"234:567:040710", 0).unwrap();
            }
            let resolver = temporary.path().join(format!("resolver-{custom}"));
            prepare_resolver(&rootfs, &resolver, pvisor_overlaynet::api::ROUTER_IPV4).unwrap();
            let root = UnixIdentity::parse(&sys::get_xattr(&resolver, key).unwrap()).unwrap();
            let etc =
                UnixIdentity::parse(&sys::get_xattr(&resolver.join("etc"), key).unwrap()).unwrap();
            if custom {
                assert_eq!((root.uid, root.gid, root.mode), (123, 456, 0o40750));
                assert_eq!((etc.uid, etc.gid, etc.mode), (234, 567, 0o40710));
            } else {
                let native = fs::symlink_metadata(&rootfs).unwrap();
                assert_eq!(
                    (root.uid, root.gid, root.mode),
                    (native.uid(), native.gid(), native.mode())
                );
                assert_eq!((etc.uid, etc.gid, etc.mode), (0, 0, 0o40755));
            }
            for path in [&resolver, &resolver.join("etc")] {
                assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o777, 0o700);
            }
            assert_eq!(
                fs::read(resolver.join("etc/resolv.conf")).unwrap(),
                b"nameserver 192.0.2.1\n"
            );
            let file = UnixIdentity::parse(
                &sys::get_xattr(&resolver.join("etc/resolv.conf"), key).unwrap(),
            )
            .unwrap();
            assert_eq!((file.uid, file.gid, file.mode), (0, 0, 0o100644));
        }
    }

    pub(super) fn fixture() -> (tempfile::TempDir, Store, Image) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("docker")).unwrap();
        let context = directory.path().join("context");
        fs::create_dir(&context).unwrap();
        fs::write(context.join("Dockerfile"), "FROM scratch\nENV IMAGE_ENV=image\nENTRYPOINT [\"/entry\"]\nCMD [\"default\"]\nWORKDIR /work\nUSER 1000:1000\n").unwrap();
        let image = build::build(
            &store,
            &build::BuildOptions {
                context: context.clone(),
                file: context.join("Dockerfile"),
                tags: vec!["fixture:latest".into()],
                build_args: BTreeMap::new(),
                target: None,
                platform: None,
                pull: false,
                no_cache: false,
                cpus: 1,
                memory_mib: 32,
                network: false,
                timeout: Duration::from_secs(30),
                quiet: true,
                output: None,
            },
        )
        .unwrap();
        (directory, store, image)
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_validation_is_explicit_and_precedes_pull() {
        let (_tmp, store, _) = fixture();
        let source = tempfile::tempdir().unwrap();
        let mut config = request();
        config.image = "must-not-pull.invalid/no-image".into();
        config.mounts.push(Mount {
            source: source.path().canonicalize().unwrap(),
            target: "/workspace".into(),
            read_only: false,
            staged: true,
            volume: None,
        });
        config.auto_remove = true;
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("--rm")
        );
        config.auto_remove = false;
        config.mounts[0].volume = Some("named".into());
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("explicit bind")
        );
        config.mounts[0].volume = None;
        config.mounts[0].read_only = true;
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("explicit bind")
        );
        config.mounts[0].read_only = false;
        config.mounts[0].source = "/".into();
        assert!(
            store
                .create(config)
                .unwrap_err()
                .to_string()
                .contains("cannot be '/'")
        );
        let old: Mount = serde_json::from_value(serde_json::json!({"source":source.path(),"target":"/workspace","read_only":false,"volume":null})).unwrap();
        assert!(!old.staged);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_overlap_blocks_rw_bypass_and_guest_ancestors() {
        let (_tmp, store, _) = fixture();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        fs::create_dir(a.path().join("child")).unwrap();
        let mut config = request();
        config.mounts = vec![
            Mount {
                source: a.path().canonicalize().unwrap(),
                target: "/workspace".into(),
                read_only: false,
                staged: true,
                volume: None,
            },
            Mount {
                source: a.path().join("child"),
                target: "/other".into(),
                read_only: false,
                staged: false,
                volume: None,
            },
        ];
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("overlap")
        );
        config.mounts[1].source = b.path().canonicalize().unwrap();
        config.mounts[1].target = "/workspace/child".into();
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("overlap")
        );
        config.mounts[1].target = "/other".into();
        config.mounts[1].staged = true;
        let instance = store.create(config).unwrap();
        assert_eq!(store.staged_mounts(&instance.name).unwrap().len(), 2);
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        assert!(
            store
                .staged_mount_stage(&instance.id, Some(Path::new("/other")))
                .is_err()
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_hardlink_alias_and_disjoint_direct_writes_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("original"), b"host").unwrap();
        fs::hard_link(a.join("original"), b.join("alias")).unwrap();
        let mut config = request();
        config.mounts = vec![
            Mount {
                source: a,
                target: "/workspace".into(),
                read_only: false,
                staged: true,
                volume: None,
            },
            Mount {
                source: b,
                target: "/other".into(),
                read_only: false,
                staged: false,
                volume: None,
            },
        ];
        for hardlink in [true, false] {
            if !hardlink {
                fs::remove_file(config.mounts[1].source.join("alias")).unwrap();
            }
            assert!(
                staging::validate_mounts(&mut config)
                    .unwrap_err()
                    .to_string()
                    .contains("independence")
            );
        }
        config.mounts[1].read_only = true;
        staging::validate_mounts(&mut config).unwrap();
        config.mounts[0].staged = false;
        config.mounts[1].read_only = false;
        staging::validate_mounts(&mut config).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn staged_fixture() -> (tempfile::TempDir, Store, Instance, tempfile::TempDir) {
        let (tmp, store, _) = fixture();
        let source = tempfile::tempdir().unwrap();
        let mut config = request();
        config.mounts.push(Mount {
            source: source.path().canonicalize().unwrap(),
            target: "/workspace".into(),
            read_only: false,
            staged: true,
            volume: None,
        });
        let mut instance = store.create(config).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        (tmp, store, instance, source)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_failed_prepare_and_selfexec_admission_can_retry_or_remove() {
        for partial in [false, true] {
            let (_tmp, store, mut instance, source) = staged_fixture();
            let stage = store.staged_mounts(&instance.id).unwrap()[0]
                .stage
                .clone()
                .unwrap();
            if partial {
                // Scope capture fails after the owner created the stage and lease.
                fs::remove_dir(source.path()).unwrap();
                run_owner_generation(&store, &mut instance).unwrap();
                fs::create_dir(source.path()).unwrap();
            } else {
                // Same finalization used when the parent cannot self-exec.
                staging::failed_admission(&store, &instance).unwrap();
                finish_instance(&store, &mut instance, 125, Some("spawn failed".into())).unwrap();
            }
            assert_eq!(store.resolve(&instance.id).unwrap().state, "exited");
            assert!(store.staged_mount_stage(&instance.id, None).is_err());
            assert!(staging::lock_previous(&store, &instance, false).is_ok());
            if partial {
                fs::write(
                    stage.join("apply-ledger.json"),
                    b"unknown recovery evidence",
                )
                .unwrap();
                assert!(store.remove(&instance.id, false).is_err());
                fs::remove_file(stage.join("apply-ledger.json")).unwrap();
                fs::create_dir(stage.join("upper")).unwrap();
                fs::write(stage.join("upper/unknown"), b"retain").unwrap();
                assert!(staging::lock_previous(&store, &instance, false).is_err());
                assert!(store.remove(&instance.id, false).is_err());
                fs::remove_file(stage.join("upper/unknown")).unwrap();
            }
            store.remove(&instance.id, false).unwrap();
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_pre_vm_failure_keeps_unsealed_session_unauthorized() {
        let (_tmp, store, mut instance, _source) = staged_fixture();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        settle_owner_generation(
            &store,
            &mut instance,
            &mut stages,
            Err(anyhow::anyhow!("bind failed")),
            false,
        )
        .unwrap();
        drop(stages);
        assert_eq!(instance.state, "exited");
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        assert!(staging::lock_previous(&store, &instance, false).is_ok());
        store.remove(&instance.id, false).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_admission_marker_failure_still_finalizes_instance() {
        let (_tmp, store, mut instance, _source) = staged_fixture();
        fs::create_dir(store.directory(&instance.id).join("failed-admission.json")).unwrap();
        settle_owner_generation(
            &store,
            &mut instance,
            &mut [],
            Err(anyhow::anyhow!("prepare failed")),
            false,
        )
        .unwrap();
        assert_eq!(store.resolve(&instance.id).unwrap().state, "exited");
        assert_eq!(instance.exit_code, Some(125));
        assert!(store.remove(&instance.id, false).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_seal_failure_finalizes_instance_but_retains_unknown_session() {
        let (_tmp, store, mut instance, _source) = staged_fixture();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        let stage = store.staged_mounts(&instance.id).unwrap()[0]
            .stage
            .clone()
            .unwrap();
        // Force completion publication failure without a VMM or target writes.
        fs::create_dir(stage.join("run-bundle.json")).unwrap();
        settle_owner_generation(&store, &mut instance, &mut stages, Ok(0), true).unwrap();
        drop(stages);
        assert_eq!(store.resolve(&instance.id).unwrap().state, "exited");
        assert_eq!(instance.exit_code, Some(125));
        assert!(!stage.join("completion.json").exists());
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        assert!(staging::lock_previous(&store, &instance, false).is_err());
        assert!(store.remove(&instance.id, false).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_deleted_or_replaced_source_allows_drop_and_remove_not_apply() {
        use crate::session_service::{
            ApplyCommandRequest, DropRequest, ServiceContext, SessionSelection, SessionService,
        };
        for replaced in [false, true] {
            for remove_directly in [false, true] {
                let (_tmp, store, mut instance, source) = staged_fixture();
                let mut stages = staging::prepare(&store, &instance).unwrap();
                let stage = store.staged_mounts(&instance.id).unwrap()[0]
                    .stage
                    .clone()
                    .unwrap();
                fs::write(stage.join("upper/change"), b"staged").unwrap();
                staging::complete(&mut stages, 0).unwrap();
                drop(stages);
                finish_instance(&store, &mut instance, 0, None).unwrap();
                let moved = source.path().with_extension(uuid());
                fs::rename(source.path(), &moved).unwrap();
                if replaced {
                    fs::create_dir(source.path()).unwrap();
                    fs::write(source.path().join("sentinel"), b"untouched").unwrap();
                }
                let selected = store.staged_mount_stage(&instance.id, None).unwrap();
                assert_eq!(selected, stage);
                let session = || SessionSelection {
                    selector: Some(stage.clone()),
                    storage: stage.clone(),
                };
                for dry_run in [false, true] {
                    let response = SessionService::apply_command(
                        &ServiceContext::default(),
                        ApplyCommandRequest {
                            session: session(),
                            rootfs: false,
                            selection: Default::default(),
                            all: true,
                            dry_run,
                            expected_plan: None,
                        },
                    )
                    .unwrap();
                    assert_eq!(response.status, "blocked", "{:?}", response.blockers);
                }
                if !remove_directly {
                    SessionService::drop(
                        &ServiceContext::default(),
                        DropRequest { session: session() },
                    )
                    .unwrap();
                }
                store.remove(&instance.id, false).unwrap();
                if replaced {
                    assert_eq!(
                        fs::read(source.path().join("sentinel")).unwrap(),
                        b"untouched"
                    );
                    assert!(!source.path().join("change").exists());
                } else {
                    assert!(!source.path().exists());
                }
                fs::remove_dir_all(moved).unwrap();
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_deleted_source_with_pending_ledger_blocks_drop_and_remove() {
        use crate::session_service::{
            DropRequest, ServiceContext, SessionSelection, SessionService,
        };
        let (_tmp, store, mut instance, source) = staged_fixture();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        let stage = store.staged_mounts(&instance.id).unwrap()[0]
            .stage
            .clone()
            .unwrap();
        {
            let core = pvisor_overlay_core::OverlayCore::open_existing_for_layout(
                pvisor_overlay_core::OverlayLayout::with_baseline(
                    vec![source.path().into()],
                    source.path().into(),
                    None,
                )
                .unwrap(),
                stage.join("upper"),
                Some(stage.join("work")),
                vec![],
                Some(stage.join("preimages")),
            )
            .unwrap();
            core.create_file(Path::new("change"), 0o644, libc::O_WRONLY)
                .unwrap()
                .write_all(b"staged")
                .unwrap();
        }
        staging::complete(&mut stages, 0).unwrap();
        drop(stages);
        finish_instance(&store, &mut instance, 0, None).unwrap();
        let record = crate::RunRecord::read(&stage).unwrap();
        let mut overlay = record.overlay.clone().unwrap();
        pvisor_overlay_core::apply::apply_overlay_selected(
            &mut overlay,
            &record.overlay_lowers,
            &Default::default(),
        )
        .unwrap();
        let ledger_path = stage.join("apply-ledger.json");
        let mut ledger: serde_json::Value =
            serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
        ledger["records"][0]["state"] = serde_json::json!("target_applied");
        fs::write(&ledger_path, serde_json::to_vec(&ledger).unwrap()).unwrap();
        assert!(pvisor_overlay_core::apply::has_pending_applies(&overlay).unwrap());
        fs::remove_dir_all(source.path()).unwrap();
        let before = fs::read(&ledger_path).unwrap();
        let error = SessionService::drop(
            &ServiceContext::default(),
            DropRequest {
                session: SessionSelection {
                    selector: Some(stage.clone()),
                    storage: stage.clone(),
                },
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("pending apply"), "{error:#}");
        assert!(
            store
                .remove(&instance.id, false)
                .unwrap_err()
                .to_string()
                .contains("pending apply")
        );
        assert_eq!(before, fs::read(ledger_path).unwrap());
        assert!(!source.path().exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_unknown_missing_session_and_active_failed_admission_are_retained() {
        let (_tmp, store, mut instance, _source) = staged_fixture();
        finish_instance(&store, &mut instance, 125, Some("unknown".into())).unwrap();
        assert!(staging::lock_previous(&store, &instance, false).is_err());
        assert!(store.remove(&instance.id, false).is_err());
        staging::failed_admission(&store, &instance).unwrap();
        let vm = acquire_lease(&store.directory(&instance.id).join("vm.lock")).unwrap();
        assert!(staging::lock_previous(&store, &instance, false).is_err());
        assert!(store.remove(&instance.id, false).is_err());
        drop(vm);
        store.remove(&instance.id, false).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_selector_and_apply_preview_preserve_lock_metadata() {
        use crate::runtime::SessionDirectoryLock;
        use crate::session_service::{
            ApplyCommandRequest, ServiceContext, SessionSelection, SessionService,
        };

        let (_tmp, store, mut instance, _source) = staged_fixture();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        let stage = store.staged_mounts(&instance.id).unwrap()[0]
            .stage
            .clone()
            .unwrap();
        staging::complete(&mut stages, 0).unwrap();
        drop(stages);
        finish_instance(&store, &mut instance, 0, None).unwrap();
        let snapshot = || {
            ["session.lock", "lease.lock", "run.json"].map(|name| {
                let path = stage.join(name);
                let metadata = fs::metadata(&path).unwrap();
                (
                    fs::read(path).unwrap(),
                    metadata.dev(),
                    metadata.ino(),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            })
        };
        let before = snapshot();
        std::thread::sleep(Duration::from_millis(10));
        for mount in [None, Some(Path::new("/workspace"))] {
            assert_eq!(
                store.staged_mount_stage(&instance.id, mount).unwrap(),
                stage
            );
            let response = SessionService::apply_command(
                &ServiceContext::default(),
                ApplyCommandRequest {
                    session: SessionSelection {
                        selector: Some(stage.clone()),
                        storage: stage.clone(),
                    },
                    rootfs: false,
                    selection: Default::default(),
                    all: true,
                    dry_run: true,
                    expected_plan: None,
                },
            )
            .unwrap();
            assert_eq!(response.status, "ready", "{:?}", response.blockers);
            assert_eq!(snapshot(), before);
        }

        let record = crate::RunRecord::read(&stage).unwrap();
        let directory = SessionDirectoryLock::observe_existing(&record).unwrap();
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        drop(directory);
        let (_record, lease) = record.observe_current().unwrap();
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        drop(lease);
        assert_eq!(snapshot(), before);

        // Selector resolution must not repair either missing lock inode.
        for name in ["session.lock", "lease.lock"] {
            let path = stage.join(name);
            let saved = stage.join(format!("{name}.saved"));
            fs::rename(&path, &saved).unwrap();
            assert!(store.staged_mount_stage(&instance.id, None).is_err());
            assert!(!path.exists());
            fs::rename(saved, path).unwrap();
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_owner_receipt_and_generation_locks_are_real() {
        use crate::session_service::{
            DropRequest, ServiceContext, SessionSelection, SessionService,
        };
        let (_tmp, store, _) = fixture();
        let source = tempfile::tempdir().unwrap();
        let mut config = request();
        config.mounts.push(Mount {
            source: source.path().canonicalize().unwrap(),
            target: "/workspace".into(),
            read_only: false,
            staged: true,
            volume: None,
        });
        let mut instance = store.create(config).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        let stage = store.staged_mounts(&instance.id).unwrap()[0]
            .stage
            .clone()
            .unwrap();
        let record = crate::RunRecord::read(&stage).unwrap();
        assert_eq!(record.workspace.as_deref(), Some(source.path()));
        assert!(record.lock_current().is_err());
        assert!(Store::check_bound_staged_record(&record).is_err());
        staging::complete(&mut stages, 0).unwrap();
        instance.state = "exited".into();
        store.save(&instance).unwrap();
        crate::util::write_private_json(
            &store
                .root
                .join("results")
                .join(format!("{}.json", instance.id)),
            &Completion {
                generation: instance.generation.clone(),
                code: 0,
                error: None,
                log_end: None,
            },
        )
        .unwrap();
        assert!(store.staged_mount_stage(&instance.id, None).is_err());
        drop(stages);
        assert_eq!(
            store.staged_mount_stage(&instance.name, None).unwrap(),
            stage
        );
        let record = crate::RunRecord::read(&stage).unwrap();
        let (record, lease) = record.lock_current().unwrap();
        record.require_stopped().unwrap();
        Store::check_bound_staged_record(&record).unwrap();
        assert!(staging::lock_previous(&store, &instance, false).is_err());
        assert!(store.remove(&instance.id, false).is_err());
        drop(lease);
        let bundle = crate::RunBundle::read(&stage).unwrap();
        assert!(!bundle.safety.filesystem_non_bypassable);
        assert!(staging::lock_previous(&store, &instance, false).is_ok());
        let session = SessionSelection {
            selector: Some(stage.clone()),
            storage: stage.clone(),
        };
        SessionService::drop(&ServiceContext::default(), DropRequest { session }).unwrap();
        assert!(staging::lock_previous(&store, &instance, false).is_ok());
        let mut successor = instance.clone();
        successor.generation = uuid();
        store.save(&successor).unwrap();
        assert!(
            Store::check_bound_staged_record(&record)
                .unwrap_err()
                .to_string()
                .contains("generation")
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_changes_require_acceptance_and_apply_uses_recorded_source() {
        use crate::session_service::{
            ApplyCommandRequest, ServiceContext, SessionSelection, SessionService,
        };
        let (_tmp, store, _) = fixture();
        let source = tempfile::tempdir().unwrap();
        let mut config = request();
        config.mounts.push(Mount {
            source: source.path().canonicalize().unwrap(),
            target: "/workspace".into(),
            read_only: false,
            staged: true,
            volume: None,
        });
        let mut instance = store.create(config).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        let mut stages = staging::prepare(&store, &instance).unwrap();
        let stage = store.staged_mounts(&instance.id).unwrap()[0]
            .stage
            .clone()
            .unwrap();
        let record = crate::RunRecord::read(&stage).unwrap();
        let overlay = record.overlay.as_ref().unwrap();
        {
            let core = pvisor_overlay_core::OverlayCore::open_existing_for_layout(
                pvisor_overlay_core::OverlayLayout::with_baseline(
                    vec![source.path().into()],
                    source.path().into(),
                    None,
                )
                .unwrap(),
                overlay.upper.upper_dir.clone(),
                Some(overlay.upper.work_dir.clone()),
                vec![],
                Some(stage.join("preimages")),
            )
            .unwrap();
            core.create_file(Path::new("accepted"), 0o644, libc::O_WRONLY)
                .unwrap()
                .write_all(b"guest edit")
                .unwrap();
        }
        assert!(!source.path().join("accepted").exists());
        staging::complete(&mut stages, 0).unwrap();
        drop(stages);
        instance.state = "exited".into();
        store.save(&instance).unwrap();
        crate::util::write_private_json(
            &store
                .root
                .join("results")
                .join(format!("{}.json", instance.id)),
            &Completion {
                generation: instance.generation.clone(),
                code: 0,
                error: None,
                log_end: None,
            },
        )
        .unwrap();
        assert!(
            staging::lock_previous(&store, &instance, false)
                .err()
                .unwrap()
                .to_string()
                .contains("unaccepted")
        );
        let request = |rootfs| ApplyCommandRequest {
            session: SessionSelection {
                selector: Some(stage.clone()),
                storage: stage.clone(),
            },
            rootfs,
            selection: Default::default(),
            all: true,
            dry_run: false,
            expected_plan: None,
        };
        assert_eq!(
            SessionService::apply_command(&ServiceContext::default(), request(true))
                .unwrap()
                .status,
            "blocked"
        );
        assert!(!source.path().join("accepted").exists());
        let response =
            SessionService::apply_command(&ServiceContext::default(), request(false)).unwrap();
        assert_eq!(response.status, "applied", "{:?}", response.blockers);
        assert_eq!(
            fs::read(source.path().join("accepted")).unwrap(),
            b"guest edit"
        );
        assert!(staging::lock_previous(&store, &instance, false).is_ok());
        assert!(
            !store
                .directory(&instance.id)
                .join("upper/accepted")
                .exists()
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn docker_staged_missing_receipt_is_unknown_and_not_restartable() {
        let (_tmp, store, _) = fixture();
        let source = tempfile::tempdir().unwrap();
        let mut config = request();
        config.mounts.push(Mount {
            source: source.path().canonicalize().unwrap(),
            target: "/workspace".into(),
            read_only: false,
            staged: true,
            volume: None,
        });
        let mut instance = store.create(config).unwrap();
        instance.generation = uuid();
        instance.state = "exited".into();
        store.save(&instance).unwrap();
        let stages = staging::prepare(&store, &instance).unwrap();
        drop(stages);
        assert!(staging::lock_previous(&store, &instance, false).is_err());
        assert!(store.start(&instance.id).is_err());
        assert_eq!(
            store.resolve(&instance.id).unwrap().generation,
            instance.generation
        );
    }
    pub(super) fn request() -> Create {
        Create {
            name: Some("test".into()),
            image: "fixture:latest".into(),
            platform: None,
            command: Vec::new(),
            entrypoint: None,
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            cwd: None,
            user: None,
            mounts: Vec::new(),
            ports: Vec::new(),
            cpus: 1,
            memory_mib: 128,
            memory_pool: None,
            managed_memory: false,
            shared_kernel_base: None,
            auto_remove: false,
            interactive: false,
            tty: None,
            network: false,
            network_name: None,
            ipv4_address: None,
            peers: None,
            labels: BTreeMap::new(),
            restart: RestartPolicy::No,
            stop_signal: None,
            stop_timeout_ms: 10_000,
            healthcheck: None,
            no_healthcheck: false,
            branchable: false,
        }
    }
    #[test]
    fn docker_network_addresses_are_reserved_across_stops_and_released_on_removal() {
        let (_directory, store, _) = fixture();
        let net = store
            .create_network(NetworkCreate {
                name: "dev".into(),
                subnet: Some("172.22.0.0/24".into()),
                gateway: None,
            })
            .unwrap();
        let config = |name: &str, ip: Option<&str>| {
            let mut cfg = request();
            cfg.name = Some(name.into());
            cfg.network = true;
            cfg.network_name = Some("dev".into());
            cfg.ipv4_address = ip.map(|ip| ip.parse().unwrap());
            cfg
        };
        let a = store.create(config("web", None)).unwrap();
        assert!(store.create(config("WEB", None)).is_err());
        let b = store.create(config("client", None)).unwrap();
        assert_eq!(
            a.config.peers.as_ref().unwrap().address,
            "172.22.0.2".parse::<std::net::Ipv4Addr>().unwrap()
        );
        assert_ne!(
            a.config.peers.as_ref().unwrap().address,
            b.config.peers.as_ref().unwrap().address
        );
        assert!(
            store
                .create(config("duplicate", Some("172.22.0.2")))
                .is_err()
        );
        assert!(store.create(config("outside", Some("172.23.0.2"))).is_err());
        assert!(store.create(config("router", Some("172.22.0.1"))).is_err());
        assert!(store.remove_network("dev", true).is_err());
        assert_eq!(store.network_instances(&net.id).unwrap().len(), 2);
        store.remove(&a.id, false).unwrap();
        let c = store.create(config("replacement", None)).unwrap();
        assert_eq!(
            c.config.peers.as_ref().unwrap().address,
            "172.22.0.2".parse::<std::net::Ipv4Addr>().unwrap()
        );
        store.remove(&b.id, false).unwrap();
        store.remove(&c.id, false).unwrap();
        store.remove_network("dev", false).unwrap();
    }

    #[test]
    fn docker_network_concurrent_creation_assigns_unique_addresses() {
        let (_directory, store, _) = fixture();
        store
            .create_network(NetworkCreate {
                name: "dev".into(),
                subnet: None,
                gateway: None,
            })
            .unwrap();
        let workers: Vec<_> = (0..8)
            .map(|i| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let mut cfg = request();
                    cfg.name = Some(format!("worker-{i}"));
                    cfg.network = true;
                    cfg.network_name = Some("dev".into());
                    store.create(cfg).unwrap().config.peers.unwrap().address
                })
            })
            .collect();
        let addresses: std::collections::BTreeSet<_> =
            workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(addresses.len(), 8);
    }

    #[test]
    fn docker_memory_pool_is_persisted_private_and_optional_in_requests() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, store, _) = fixture();
        let private = directory.path().join("pool");
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = private.join("pool.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let mut config = request();
        config.memory_pool = Some(socket.clone());
        let mut exposed = config.clone();
        exposed.mounts.push(Mount {
            source: directory.path().canonicalize().unwrap(),
            target: "/host".into(),
            read_only: false,
            staged: false,
            volume: None,
        });
        assert!(
            store
                .create(exposed)
                .unwrap_err()
                .to_string()
                .contains("memory pool authority")
        );
        fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("private")
        );
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        let instance = store.create(config).unwrap();
        let expected = Some(socket.canonicalize().unwrap());
        assert_eq!(instance.config.memory_pool, expected);
        assert_eq!(
            store.resolve(&instance.id).unwrap().config.memory_pool,
            expected
        );
        let mut legacy = serde_json::to_value(&instance.config).unwrap();
        legacy.as_object_mut().unwrap().remove("memory_pool");
        legacy.as_object_mut().unwrap().remove("shared_kernel_base");
        let restored: Create = serde_json::from_value(legacy).unwrap();
        assert!(restored.shared_kernel_base.is_none());
        assert!(restored.memory_pool.is_none());
        assert!(!restored.managed_memory);
    }
    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn docker_kernel_base_persists_and_cannot_be_exposed_to_guest() {
        use std::os::unix::fs::PermissionsExt;
        let (directory, store, _) = fixture();
        let bases = directory.path().join("bases");
        fs::create_dir(&bases).unwrap();
        fs::set_permissions(&bases, fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = request();
        config.shared_kernel_base = Some(bases.clone());
        let mut exposed = config.clone();
        exposed.mounts.push(Mount {
            source: directory.path().canonicalize().unwrap(),
            target: "/host".into(),
            read_only: false,
            staged: false,
            volume: None,
        });
        assert!(
            store
                .create(exposed)
                .unwrap_err()
                .to_string()
                .contains("shared kernel authority")
        );
        fs::set_permissions(&bases, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            store
                .create(config.clone())
                .unwrap_err()
                .to_string()
                .contains("private")
        );
        fs::set_permissions(&bases, fs::Permissions::from_mode(0o700)).unwrap();
        let instance = store.create(config).unwrap();
        assert_eq!(
            store
                .resolve(&instance.id)
                .unwrap()
                .config
                .shared_kernel_base,
            Some(bases.canonicalize().unwrap())
        );
    }
    #[test]
    fn docker_platform_selection_requires_explicit_platform_in_records() {
        assert_eq!(canonical_platform("linux/arm64/v8").unwrap(), "linux/arm64");
        let (_temporary, store, image) = fixture();
        let mut legacy = serde_json::to_value(&image).unwrap();
        legacy.as_object_mut().unwrap().remove("platform");
        assert!(serde_json::from_value::<Image>(legacy).is_err());
        for invalid in [
            "",
            "amd64",
            "windows/amd64",
            "linux/arm/v7",
            "linux/arm64/v9",
        ] {
            let error = store
                .pull_for_platform_with_progress("unused", invalid, &mut |_| {
                    panic!("invalid platform reached image preparation")
                })
                .unwrap_err();
            assert!(error.to_string().contains("unsupported platform"));
        }
        assert_eq!(store.images().unwrap()[0].id, image.id);
        let mut config = request();
        config.platform = Some(native_platform());
        assert_eq!(
            store.create(config).unwrap().image.platform,
            native_platform()
        );
    }
    #[test]
    fn docker_foreign_platforms_fail_before_pull_creation_or_start() {
        let (_temporary, store, mut image) = fixture();
        let foreign = if native_platform() == "linux/arm64" {
            "linux/amd64"
        } else {
            "linux/arm64"
        };
        let mut config = request();
        config.image = "missing-image".into();
        config.platform = Some(foreign.into());
        let error = store
            .create_with_progress(config, &mut |_| panic!("foreign run tried to pull"))
            .unwrap_err();
        assert!(error.to_string().contains("cross-architecture emulation"));
        assert!(store.instances(true).unwrap().is_empty());

        image.platform = foreign.into();
        store
            .save_catalog(&BTreeMap::from([(
                image_reference_key(&image.reference).unwrap(),
                image.clone(),
            )]))
            .unwrap();
        assert!(
            store
                .create(request())
                .unwrap_err()
                .to_string()
                .contains(foreign)
        );
        assert!(store.instances(true).unwrap().is_empty());

        image.platform = native_platform();
        store
            .save_catalog(&BTreeMap::from([(
                image_reference_key(&image.reference).unwrap(),
                image,
            )]))
            .unwrap();
        let mut instance = store.create(request()).unwrap();
        instance.image.platform = foreign.into();
        store.save(&instance).unwrap();
        let error = store.start(&instance.id).unwrap_err();
        assert!(error.to_string().contains("cross-architecture emulation"));
        let unchanged = store.resolve(&instance.id).unwrap();
        assert_eq!(unchanged.generation, instance.generation);
        assert_eq!(unchanged.state, instance.state);
    }
    #[test]
    fn docker_tty_defaults_preserve_image_explicit_and_unset_environment() {
        for (tty, base, explicit, unset, expected) in [
            (true, None, None, false, Some("xterm")),
            (true, Some("image-term"), None, false, Some("image-term")),
            (true, Some("image-term"), Some(""), false, Some("")),
            (true, Some("image-term"), None, true, None),
            (false, None, None, false, None),
        ] {
            let (_temporary, store, mut image) = fixture();
            if let Some(value) = base {
                image.env.insert("TERM".into(), value.into());
                store
                    .save_catalog(&BTreeMap::from([(
                        image_reference_key(&image.reference).unwrap(),
                        image,
                    )]))
                    .unwrap();
            }
            let mut config = request();
            config.tty = tty.then_some([24, 80]);
            if let Some(value) = explicit {
                config.env.insert("TERM".into(), value.into());
            }
            if unset {
                config.unset_env.push("TERM".into());
            }
            assert_eq!(
                store
                    .create(config)
                    .unwrap()
                    .env
                    .get("TERM")
                    .map(String::as_str),
                expected
            );
        }
    }
    #[test]
    fn docker_creation_pins_defaults_and_command_overrides() {
        let (_temporary, store, image) = fixture();
        let instance = store.create(request()).unwrap();
        assert_eq!(instance.argv, ["/entry", "default"]);
        assert_eq!(instance.cwd, Path::new("/work"));
        assert_eq!(instance.user, "1000:1000");
        assert_eq!(instance.image.id, image.id);
        assert!(store.instances(false).unwrap().is_empty());
        assert_eq!(store.resolve(&instance.id[..12]).unwrap().id, instance.id);
        assert!(store.create(request()).is_err());
        let mut config = request();
        config.name = Some("override".into());
        config.command = vec!["argument".into()];
        assert_eq!(
            store.create(config.clone()).unwrap().argv,
            ["/entry", "argument"]
        );
        config.name = Some("entrypoint".into());
        config.entrypoint = Some("/other".into());
        config.command.clear();
        assert_eq!(store.create(config).unwrap().argv, ["/other"]);
        let mut config = request();
        config.name = Some("unset".into());
        config.unset_env = vec!["IMAGE_ENV".into()];
        assert!(!store.create(config).unwrap().env.contains_key("IMAGE_ENV"));
    }
    #[test]
    fn docker_start_expired_wait_preserves_the_active_generation() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        let dir = store.directory(&instance.id);
        let _lease = acquire_lease(&dir.join("owner.lock")).unwrap();
        let end = crate::util::host_monotonic_ns().unwrap() + 100_000_000;
        let budget = StartupDeadline::parse(Some(&end.to_string())).unwrap();
        let error = store.wait_for_start(instance.clone(), budget).unwrap_err();
        assert!(error.to_string().contains("OCI startup deadline expired"));

        fs::write(dir.join(format!("ready-{}", instance.generation)), b"ready").unwrap();
        assert!(store.wait_for_start(instance.clone(), budget).is_err());
        let observed = store
            .wait_for_start(instance.clone(), StartupDeadline::default())
            .unwrap();
        assert_eq!(observed.generation, instance.generation);
    }

    #[test]
    #[ignore = "holds a live generation beyond the default 30-second readiness wait"]
    fn docker_start_observes_ready_after_thirty_seconds_with_shared_deadline() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        let dir = store.directory(&instance.id);
        let _lease = acquire_lease(&dir.join("owner.lock")).unwrap();
        let ready = dir.join(format!("ready-{}", instance.generation));
        let end = crate::util::host_monotonic_ns().unwrap() + 120_000_000_000;
        let budget = StartupDeadline::parse(Some(&end.to_string())).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_secs(31));
                fs::write(ready, b"ready").unwrap();
            });
            let observed = store.wait_for_start(instance.clone(), budget).unwrap();
            assert_eq!(observed.generation, instance.generation);
        });
    }

    #[test]
    fn docker_start_requires_the_original_receipt_for_a_superseded_generation() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        let admitted = instance.clone();
        fs::write(
            store
                .directory(&instance.id)
                .join(format!("ready-{}", instance.generation)),
            b"ready",
        )
        .unwrap();
        finish_instance(&store, &mut instance, 7, None).unwrap();
        let receipt = store
            .root
            .join("results")
            .join(format!("{}-{}.json", admitted.id, admitted.generation));
        let hidden = receipt.with_extension("hidden");
        fs::rename(&receipt, &hidden).unwrap();
        instance.generation = uuid();
        finish_instance(&store, &mut instance, 0, None).unwrap();

        let assert_superseded = || {
            let error = store
                .wait_for_start(admitted.clone(), StartupDeadline::default())
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("superseded without a completion receipt")
            );
        };
        assert_superseded();
        let successor_receipt =
            receipt.with_file_name(format!("{}-{}.json", instance.id, instance.generation));
        fs::copy(successor_receipt, &receipt).unwrap();
        assert_superseded();
        fs::rename(&hidden, &receipt).unwrap();

        let result = store
            .wait_for_start(admitted.clone(), StartupDeadline::default())
            .unwrap();
        assert_eq!(result.generation, admitted.generation);
        assert_eq!(result.exit_code, Some(7));
        let current = store.resolve(&instance.id).unwrap();
        assert_eq!(current.generation, instance.generation);
        assert_eq!(current.exit_code, Some(0));
        fs::write(store.directory(&instance.id).join("session.json"), b"{").unwrap();
        let result = store
            .wait_for_start(admitted, StartupDeadline::default())
            .unwrap();
        assert_eq!(result.exit_code, Some(7));
    }

    #[test]
    fn docker_start_requires_a_receipt_if_the_ready_owner_disappears() {
        let (_temporary, store, _) = fixture();
        let mut admitted = store.create(request()).unwrap();
        admitted.generation = uuid();
        admitted.state = "running".into();
        store.save(&admitted).unwrap();
        fs::write(
            store
                .directory(&admitted.id)
                .join(format!("ready-{}", admitted.generation)),
            b"ready",
        )
        .unwrap();

        let error = store
            .wait_for_start(admitted, StartupDeadline::default())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("owner exited without a completion receipt")
        );
    }

    #[test]
    fn docker_disconnect_waits_for_owner_commit_after_vm_exit() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.state = "running".into();
        store.save(&instance).unwrap();
        let directory = store.directory(&instance.id);
        let _owner = acquire_lease(&directory.join("owner.lock")).unwrap();
        let vm = acquire_lease(&directory.join("vm.lock")).unwrap();
        let catalog = store.lock().unwrap();
        drop(vm);
        assert!(!store.has_completed(&instance).unwrap());

        std::thread::scope(|scope| {
            let mut finished = instance.clone();
            let store = &store;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(1_200));
                drop(catalog);
                let _catalog = store.lock().unwrap();
                finish_instance(store, &mut finished, 37, None).unwrap();
            });
            assert!(
                store
                    .wait_for_completion_after_disconnect(&instance)
                    .unwrap()
            );
        });
    }

    #[test]
    fn docker_disconnect_cannot_use_another_generations_receipt() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        finish_instance(&store, &mut instance, 0, None).unwrap();
        instance.generation = uuid();
        instance.state = "running".into();
        instance.exit_code = None;
        store.save(&instance).unwrap();
        let directory = store.directory(&instance.id);
        let owner = acquire_lease(&directory.join("owner.lock")).unwrap();
        let vm = acquire_lease(&directory.join("vm.lock")).unwrap();
        assert!(
            !store
                .wait_for_completion_after_disconnect(&instance)
                .unwrap()
        );
        drop(vm);
        drop(owner);
        assert!(
            !store
                .wait_for_completion_after_disconnect(&instance)
                .unwrap()
        );
    }

    #[test]
    fn docker_wait_selects_aliases_before_a_container_is_removed() {
        let (_temporary, store, _) = fixture();
        let mut config = request();
        config.name = Some("first".into());
        let mut first = store.create(config).unwrap();
        let mut config = request();
        config.name = Some("second".into());
        let mut second = store.create(config).unwrap();
        for instance in [&mut first, &mut second] {
            instance.generation = uuid();
            instance.state = "starting".into();
            store.save(instance).unwrap();
        }
        let mut config = request();
        config.name = Some(second.id.clone());
        let mut decoy = store.create(config).unwrap();
        decoy.created_ms = second.created_ms + 1;
        decoy.generation = uuid();
        finish_instance(&store, &mut decoy, 31, None).unwrap();
        let selectors = [
            first.name.clone(),
            "missing".into(),
            second.name.clone(),
            second.id[..12].to_owned(),
            second.id.clone(),
            second.name.clone(),
        ];
        let results = store.wait_each(&selectors).unwrap();
        finish_instance(&store, &mut first, 7, None).unwrap();
        finish_instance(&store, &mut second, 17, None).unwrap();
        fs::remove_dir_all(store.directory(&second.id)).unwrap();

        let mut results = results.into_iter();
        assert_eq!(results.next().unwrap().unwrap(), 7);
        assert!(
            results
                .next()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
        assert_eq!(
            results.collect::<anyhow::Result<Vec<_>>>().unwrap(),
            [17, 17, 17, 17]
        );
    }

    #[test]
    fn docker_start_joins_starting_generation_and_reports_its_failure() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.owner_epoch = instance.generation.clone();
        instance.state = "starting".into();
        instance.started_ms = crate::unix_now_ms();
        store.save(&instance).unwrap();
        crate::util::write_private_json(
            &store
                .root
                .join("results")
                .join(format!("{}.json", instance.id)),
            &Completion {
                generation: instance.generation.clone(),
                code: 125,
                error: Some("original launch failed".into()),
                log_end: None,
            },
        )
        .unwrap();
        let error = store.start(&instance.id).unwrap_err();
        assert!(error.to_string().contains("original launch failed"));
        assert_eq!(
            store.resolve(&instance.id).unwrap().generation,
            instance.generation
        );
    }
    #[test]
    fn docker_start_returns_committed_fast_exit_without_starting_another_owner() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.state = "starting".into();
        instance.generation = "completed-fast-generation".into();
        instance.started_ms = crate::unix_now_ms();
        store.save(&instance).unwrap();
        crate::util::write_private_json(
            &store
                .root
                .join("results")
                .join(format!("{}.json", instance.id)),
            &Completion {
                generation: instance.generation.clone(),
                code: 17,
                error: None,
                log_end: None,
            },
        )
        .unwrap();
        let completed = store.start(&instance.id).unwrap();
        assert_eq!(completed.generation, instance.generation);
        assert_eq!(completed.state, "exited");
        assert_eq!(completed.exit_code, Some(17));
        assert!(!store.directory(&instance.id).join("owner.lock").exists());
    }
    #[test]
    fn docker_internal_identity_is_never_rebound_to_a_user_selector() {
        let (_temporary, store, _) = fixture();
        let original = store.create(request()).unwrap();
        store.remove(&original.id, false).unwrap();
        let mut config = request();
        config.name = Some(original.id.clone());
        let replacement = store.create(config).unwrap();

        assert_eq!(store.resolve(&original.id).unwrap().id, replacement.id);
        assert!(store.find_id(&original.id).unwrap().is_none());
        assert!(store.start_by_id(&original.id).is_err());
        assert_eq!(store.resolve_id(&replacement.id).unwrap().state, "created");
    }

    #[test]
    fn docker_internal_identity_validates_the_selected_record() {
        let (_temporary, store, _) = fixture();
        let healthy = store.create(request()).unwrap();
        let mut config = request();
        config.name = Some("corrupt".into());
        let corrupt = store.create(config).unwrap();
        fs::write(
            store
                .directory(&corrupt.id)
                .join(crate::runtime::session_execution::STATE),
            b"{invalid",
        )
        .unwrap();

        assert_eq!(store.resolve_id(&healthy.id).unwrap().id, healthy.id);
        assert!(store.resolve_id(&corrupt.id).is_err());
        assert!(store.resolve(&healthy.id).is_err());
    }

    #[test]
    fn catalog_admission_reserves_a_name_after_publishing_each_session() {
        let (_temporary, store, image) = fixture();
        let first = store
            .prepare_create(request(), None, |_| Ok(image.clone()))
            .unwrap();
        let duplicate = store
            .prepare_create(request(), None, |_| Ok(image))
            .unwrap();
        let mut admission = store.begin_creation().unwrap();
        let created = admission.admit(first).unwrap();
        let error = admission.admit(duplicate).unwrap_err();
        assert!(error.to_string().contains("container name already in use"));
        drop(admission);
        let remaining = store.instances(true).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, created.id);
    }

    #[test]
    fn docker_resolve_survives_concurrent_removal_of_other_records() {
        let (_temporary, store, _) = fixture();
        let kept = store.create(request()).unwrap();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for _ in 0..256 {
                    let mut config = request();
                    config.name = Some("churn".into());
                    let transient = store.create(config).unwrap();
                    store.remove(&transient.id, false).unwrap();
                }
            });
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..1000 {
                            assert_eq!(store.resolve(&kept.id).unwrap().id, kept.id);
                        }
                    })
                })
                .collect();
            writer.join().unwrap();
            for reader in readers {
                reader.join().unwrap();
            }
        });
        let invalid = store.directory(&"f".repeat(64));
        fs::create_dir(&invalid).unwrap();
        fs::write(invalid.join("instance.json"), b"not json").unwrap();
        assert!(
            store.resolve(&kept.id).is_err(),
            "corrupt records must still fail"
        );
    }
    #[test]
    fn docker_volume_reopen_preserves_guest_modes_and_rejects_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (_temporary, store, _) = fixture();
        let volume = store.volume("data").unwrap();
        fs::write(volume.join("keep"), b"retained").unwrap();
        fs::set_permissions(&volume, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(store.volume("data").unwrap(), volume);
        assert_eq!(fs::metadata(&volume).unwrap().mode() & 0o777, 0o755);
        assert_eq!(fs::read(volume.join("keep")).unwrap(), b"retained");
        assert_eq!(
            fs::metadata(volume.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        symlink(&volume, volume.parent().unwrap().join("link")).unwrap();
        assert!(store.volume("link").is_err());
        fs::write(volume.parent().unwrap().join("file"), b"retained").unwrap();
        assert!(store.volume("file").is_err());
    }

    #[test]
    fn docker_remove_refuses_live_owners_and_retains_named_volumes() {
        let (_temporary, store, _) = fixture();
        let mut config = request();
        let named = store.volume("data").unwrap();
        fs::write(named.join("keep"), b"database").unwrap();
        config.mounts.push(Mount {
            source: named.clone(),
            target: "/data".into(),
            read_only: false,
            volume: Some("data".into()),
            staged: false,
        });
        let instance = store.create(config).unwrap();
        let vm = acquire_lease(&store.directory(&instance.id).join("vm.lock")).unwrap();
        assert!(store.remove("test", true).is_err());
        drop(vm);
        assert!(store.rmi("fixture:latest", false).is_err());
        store.remove("test", true).unwrap();
        assert_eq!(fs::read(named.join("keep")).unwrap(), b"database");
        store.rmi("fixture:latest", false).unwrap();
        assert!(store.images().unwrap().is_empty());
    }
    #[test]
    fn docker_stale_generation_cannot_consume_an_old_completion() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        let mut output = store.output(&instance).unwrap();
        instance.generation = "new".into();
        instance.state = "running".into();
        store.save(&instance).unwrap();
        let receipt = store
            .root
            .join("results")
            .join(format!("{}.json", instance.id));
        fs::write(
            store.directory(&instance.id).join("stdout.log"),
            b"last output",
        )
        .unwrap();
        crate::util::write_private_json(
            &receipt,
            &Completion {
                generation: "old".into(),
                code: 0,
                error: None,
                log_end: None,
            },
        )
        .unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // Missing owners terminate the wait, but never reuse an old success.
        assert_eq!(output.follow("new", &mut stdout, &mut stderr).unwrap(), 137);
        assert_eq!(stdout, b"last output");
        output = store.output(&instance).unwrap();
        crate::util::write_private_json(
            &receipt,
            &Completion {
                generation: "new".into(),
                code: 7,
                error: None,
                log_end: None,
            },
        )
        .unwrap();
        assert_eq!(
            output
                .follow("new", &mut Vec::new(), &mut Vec::new())
                .unwrap(),
            7
        );
    }
    #[test]
    fn docker_auto_remove_follow_waits_for_removal_and_keeps_committed_exit() {
        let (_temporary, store, _) = fixture();
        let mut config = request();
        config.auto_remove = true;
        let mut instance = store.create(config).unwrap();
        let output = store.output(&instance).unwrap();
        instance.generation = uuid();
        instance.state = "starting".into();
        store.save(&instance).unwrap();
        fs::write(store.directory(&instance.id).join("stdout.log"), b"out\0").unwrap();
        fs::write(store.directory(&instance.id).join("stderr.log"), b"err\0").unwrap();
        finish_instance(&store, &mut instance, 7, None).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let generation = instance.generation.clone();
        let reader = std::thread::spawn(move || {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let code = output.follow(&generation, &mut stdout, &mut stderr);
            send.send((code, stdout, stderr)).unwrap();
        });
        let early = match receive.recv_timeout(Duration::from_millis(100)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                private_directory(&store.retired_root()).unwrap();
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                store
                    .prepare_retired_images(&instance, &store.directory(&instance.id))
                    .unwrap();
                fs::rename(
                    store.directory(&instance.id),
                    store.retired_directory(&instance.id),
                )
                .unwrap();
                receive.recv_timeout(Duration::from_millis(100))
            }
            other => other,
        };
        let returned_early = early.is_ok();
        // Always release/join the reader before asserting, even on regression.
        if store.directory(&instance.id).is_dir() {
            store.remove(&instance.id, false).unwrap();
        } else {
            store.remove_retired(&instance.id).unwrap();
        }
        let result = match early {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                receive.recv_timeout(Duration::from_secs(2)).unwrap()
            }
            Err(error) => panic!("output reader disconnected: {error}"),
        };
        reader.join().unwrap();
        assert!(
            !returned_early,
            "foreground returned before automatic removal"
        );
        assert_eq!(result.0.unwrap(), 7);
        assert_eq!(result.1, b"out\0");
        assert_eq!(result.2, b"err\0");
    }
    #[test]
    fn docker_completing_owner_removes_files_while_retaining_its_lease() {
        let (_temporary, store, _) = fixture();
        let named = store.volume("named-keep").unwrap();
        fs::write(named.join("value"), b"retained").unwrap();
        let anonymous = store.volume("anonymous-drop").unwrap();
        let mut config = request();
        config.auto_remove = true;
        config.mounts = vec![
            Mount {
                source: named.clone(),
                target: "/named".into(),
                read_only: false,
                volume: Some("named-keep".into()),
                staged: false,
            },
            Mount {
                source: anonymous.clone(),
                target: "/anonymous".into(),
                read_only: false,
                volume: Some("anonymous:anonymous-drop".into()),
                staged: false,
            },
        ];
        let instance = store.create(config).unwrap();
        let owner = acquire_lease(&store.directory(&instance.id).join("owner.lock")).unwrap();
        assert!(store.remove(&instance.id, true).is_err());
        {
            let _catalog = store.lock().unwrap();
            store.remove_instance_files(&instance, true).unwrap();
        }
        assert!(!store.directory(&instance.id).exists());
        assert!(!anonymous.exists());
        assert_eq!(fs::read(named.join("value")).unwrap(), b"retained");
        drop(owner);
    }
    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn docker_removal_keeps_the_plan_until_the_retired_directory_is_empty() {
        use std::os::unix::fs::PermissionsExt;

        let (temporary, store, _) = fixture();
        let instance = store.create(request()).unwrap();
        let directory = store.directory(&instance.id);
        assert!(store.remove_retired(&instance.id).is_err());
        store.prepare_retired_images(&instance, &directory).unwrap();
        let plan = fs::read(directory.join(RETIRED_IMAGES)).unwrap();
        let retired = store.retired_directory(&instance.id);
        private_directory(&store.retired_root()).unwrap();
        fs::rename(directory, &retired).unwrap();
        let store = Store::open(temporary.path().join("docker")).unwrap();
        assert!(store.all().unwrap().is_empty());

        let plan_path = retired.join(RETIRED_IMAGES);
        fs::remove_file(&plan_path).unwrap();
        let error = store.remove_retired(&instance.id).unwrap_err();
        assert!(format!("{error:#}").contains("missing image removal plan"));
        assert!(retired.is_dir());
        fs::write(&plan_path, b"{").unwrap();
        let error = store.remove_retired(&instance.id).unwrap_err();
        assert!(format!("{error:#}").contains("invalid image removal plan"));

        fs::write(&plan_path, &plan).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let blocked = retired.join("blocked");
            fs::create_dir(&blocked).unwrap();
            fs::write(blocked.join("file"), b"value").unwrap();
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
            let result = store.remove_retired(&instance.id);
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(result.is_err());
            assert_eq!(fs::read(&plan_path).unwrap(), plan);
        }
        store.remove_retired(&instance.id).unwrap();
        assert!(!retired.exists());
        fs::create_dir(&retired).unwrap();
        store.remove_retired(&instance.id).unwrap();
        store.remove_retired(&instance.id).unwrap();
    }

    #[test]
    fn docker_removal_retries_after_one_anonymous_volume_is_gone() {
        let (_temporary, store, _) = fixture();
        let first = store.volume("anonymous-first").unwrap();
        let second = store.volume("anonymous-second").unwrap();
        fs::write(second.join("data"), b"remove on retry").unwrap();
        let mut config = request();
        config.mounts = vec![
            Mount {
                source: first.clone(),
                target: "/first".into(),
                read_only: false,
                volume: Some("anonymous:anonymous-first".into()),
                staged: false,
            },
            Mount {
                source: second.clone(),
                target: "/second".into(),
                read_only: false,
                volume: Some("anonymous:anonymous-second".into()),
                staged: false,
            },
        ];
        let instance = store.create(config).unwrap();
        fs::remove_dir_all(first).unwrap();

        store.remove(&instance.id, true).unwrap();

        assert!(!second.exists());
        assert!(!store.directory(&instance.id).exists());
    }

    #[test]
    fn docker_force_remove_does_not_follow_a_reused_name_or_execution() {
        let (_temporary, store, _) = fixture();
        let mut config = request();
        config.name = Some("reused".into());
        let original = store.create(config.clone()).unwrap();
        let admitted = store
            .stop_selected(
                || store.resolve("reused").map(Some),
                Duration::ZERO,
                Some("SIGKILL"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(admitted.id, original.id);
        store.remove(&original.id, false).unwrap();
        let mut replacement = store.create(config).unwrap();

        store.remove_after_stop(&admitted, false).unwrap();
        assert_eq!(store.resolve("reused").unwrap().id, replacement.id);

        let before_restart = replacement.clone();
        replacement.generation = uuid();
        replacement.owner_epoch = replacement.generation.clone();
        finish_instance(&store, &mut replacement, 0, None).unwrap();
        let error = store.remove_after_stop(&before_restart, false).unwrap_err();
        assert!(error.to_string().contains("execution changed"));
        let directory = store.directory(&replacement.id);
        fs::remove_file(directory.join(crate::runtime::session_execution::STATE)).unwrap();
        let error = store.remove_after_stop(&replacement, false).unwrap_err();
        assert!(error.to_string().contains("directory remains"));
        assert!(directory.is_dir());
    }

    #[test]
    fn docker_force_remove_accepts_expired_unowned_start() {
        let (_temporary, store, _) = fixture();
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        instance.owner_epoch = instance.generation.clone();
        instance.started_ms = crate::unix_now_ms().saturating_sub(31_000);
        instance.state = "starting".into();
        store.save(&instance).unwrap();

        store.force_remove(&instance.id, false).unwrap();

        assert!(!store.directory(&instance.id).exists());
    }

    #[test]
    fn docker_removal_keeps_anonymous_volume_until_its_last_container() {
        let (_temporary, store, _) = fixture();
        let volume = store.volume("anonymous-shared").unwrap();
        fs::write(volume.join("value"), b"shared").unwrap();
        let mut config = request();
        config.mounts = vec![Mount {
            source: volume.clone(),
            target: "/data".into(),
            read_only: false,
            volume: Some("anonymous:anonymous-shared".into()),
            staged: false,
        }];
        let first = store.create(config.clone()).unwrap();
        config.name = Some("other".into());
        let second = store.create(config).unwrap();
        store.remove(&first.id, true).unwrap();
        assert_eq!(fs::read(volume.join("value")).unwrap(), b"shared");
        store.remove(&second.id, true).unwrap();
        assert!(!volume.exists());
    }

    #[test]
    fn docker_lease_observation_does_not_recreate_unlinked_locks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lease");
        let stop = std::sync::atomic::AtomicBool::new(false);
        let recreated = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    lease_active(&path).unwrap();
                }
            });
            for _ in 0..2000 {
                drop(File::create(&path).unwrap());
                fs::remove_file(&path).unwrap();
                if path.exists() {
                    recreated.store(true, std::sync::atomic::Ordering::Release);
                }
            }
            stop.store(true, std::sync::atomic::Ordering::Release);
            reader.join().unwrap();
        });
        assert!(!recreated.load(std::sync::atomic::Ordering::Acquire));
        assert!(!path.exists());
    }
    #[test]
    fn docker_storage_and_mounts_reject_authority_aliases() {
        let (temporary, store, _) = fixture();
        let alias = temporary.path().join("alias");
        std::os::unix::fs::symlink(&store.root, &alias).unwrap();
        assert!(Store::open(alias).is_err());
        let mut config = request();
        config.mounts.push(Mount {
            source: store.root.clone(),
            target: "/host".into(),
            read_only: false,
            staged: false,
            volume: None,
        });
        assert!(store.create(config).is_err());
        let mut config = request();
        config.cwd = Some("relative".into());
        assert!(store.create(config).is_err());
        let mut config = request();
        config.name = Some("../escape".into());
        assert!(store.create(config).is_err());
        assert!(validate_target(Path::new("/proc/other")).is_err());
        let mut instance = store.create(request()).unwrap();
        instance.generation = uuid();
        assert!(
            socket(&instance)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .len()
                < 100
        );
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
impl Store {
    /// Private branch offload requires Linux x86-64 and KVM.
    pub fn set_branch_offloaded(&self, _: &str, _: bool) -> anyhow::Result<()> {
        bail!("branch offload requires Linux x86-64")
    }
    /// Same-host fork with private delta backing requires Linux x86-64 and KVM.
    pub fn fork_running_with_offload(
        &self,
        _: &str,
        _: &[String],
        _: bool,
    ) -> anyhow::Result<Vec<Instance>> {
        bail!("live OCI fork requires Linux x86-64")
    }
    /// Fork into one delegated cgroup per child for daemon-managed offload.
    pub fn fork_running_with_pressure(
        &self,
        _: &str,
        _: &[String],
        _: &[PathBuf],
        _: Option<&Path>,
    ) -> anyhow::Result<Vec<Instance>> {
        bail!("pressure-managed live OCI fork requires Linux x86-64")
    }
    /// Same-host live VM fork requires Linux x86-64 and KVM.
    pub fn fork_running(&self, _: &str, _: &[String]) -> anyhow::Result<Vec<Instance>> {
        bail!("live OCI fork requires Linux x86-64")
    }
}
