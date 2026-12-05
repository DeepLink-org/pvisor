//! libkrun VM process isolation over a pVisor-provided root OverlayFS.

use crate::config::VmSettings;
use crate::env::{
    self,
    ram::POOL_ENV,
    runner::{
        CONTROL_FD_ENV, IDLE_FD_ENV, LOADER_ENV, NETWORK_FD_ENV, RAM_FD_ENV, RAW_READY_FD_ENV,
        READONLY_FLUSH_ENV, RESTORE_RAM_SERVER_ENV, RESTORE_RAM_WATCHDOG_ENV, RUNNER_SPEC_ENV,
    },
};
use crate::executor::{ExecutionContext, ExecutorOutput, RunExecutor, SessionEnd as End};
use crate::executor::{join_capture, read_limited, stdio};
use anyhow::Context as _;
use async_trait::async_trait;
use pvisor_core::{
    CapabilityDimension, CapabilityEnforcementEvidence, CapabilityEnforcementPlan, ExecutorKind,
    ExecutorObservations, ExecutorPlan, IsolationKind, ProcessOutput, ResourceLimits, RunFailure,
    RunFailureKind, RunInvocation, RunState,
};
use pvisor_guest::api::GuestValidation;
use pvisor_journal::api::{DurableFiles, Persistence};
use pvisor_overlaynet::api::VmNetworkConfiguration;
use pvisor_vm::api::{RamDedupControl, SnapshotControl, VmControl};
use pvisor_vm::api::{RuntimeSupport, VmConfiguration, VmRuntime};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const WORKSPACE_TAG: &str = "pvisor-workspace";
const NETWORK_CHILD_FD: RawFd = 198;
const CONTROL_CHILD_FD: RawFd = 199;
const RAM_CHILD_FD: RawFd = 200;
const IDLE_CHILD_FD: RawFd = 202;
const RAW_READY_CHILD_FD: RawFd = 203;
const ROOT_GATE_CHILD_FD: RawFd = 204;

pub(super) fn runner_fd(fd: RawFd) -> std::io::Result<OwnedFd> {
    // Keep every source descriptor above all fixed destinations, avoiding dup2
    // clobbering one socket when the parent's fd table happens to be crowded.
    let duplicate = unsafe {
        libc::fcntl(
            fd,
            libc::F_DUPFD_CLOEXEC,
            ROOT_GATE_CHILD_FD.max(crate::diagnostics::INHERITED_LOG_FD) + 1,
        )
    };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn needs_krun_enomem_workaround() -> bool {
    let override_value = env::required_unicode(env::runner::ENOMEM_OVERRIDE_ENV).ok();
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    krun_workaround_policy(override_value.as_deref(), release.as_deref())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn krun_workaround_policy(override_value: Option<&str>, release: Option<&str>) -> bool {
    match override_value {
        Some("1") => true,
        Some("0") => false,
        _ => release.is_none_or(kernel_release_needs_krun_workaround),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn kernel_release_needs_krun_workaround(release: &str) -> bool {
    // Upstream 916b7f42b3b3 fixes the KVM initialization race in 6.14;
    // stable b1fbf1b68bbf backports it to 6.12.44. This is version-based,
    // not proof of vendor patch contents; retain the explicit override.
    let mut fields = release.strip_suffix('\n').unwrap_or(release).split('-');
    let version = fields.next().unwrap_or_default();
    if fields.any(|suffix| {
        suffix.is_empty()
            || suffix.starts_with("rc")
            || !suffix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._+".contains(&c))
    }) {
        return true;
    }
    let mut components = version.strip_suffix('+').unwrap_or(version).split('.');
    let mut number = || {
        let text = components.next()?;
        if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>().ok()
    };
    let (Some(major), Some(minor), Some(patch)) = (number(), number(), number()) else {
        return true;
    };
    if components.next().is_some() {
        return true;
    }
    !(major > 6 || (major == 6 && (minor >= 14 || (minor == 12 && patch >= 44))))
}

#[cfg(all(target_os = "linux", target_env = "musl", not(target_arch = "x86_64")))]
compile_error!("static musl VM support currently targets x86_64 only");

fn default_idle_offload_minimum() -> std::time::Duration {
    std::time::Duration::from_secs(1)
}

#[derive(Debug, Clone)]
pub struct VmExecutor {
    settings: VmSettings,
    rootfs_base: Option<std::sync::Arc<OwnedRootfsBase>>,
    firmware_path: Option<PathBuf>,
    features: crate::features::FeatureSettings,
    private_ram: bool,
    guest_idle: bool,
    disable_proactive_compaction: bool,
    idle_offload_minimum: std::time::Duration,
    vsock_ports: BTreeMap<u32, PathBuf>,
    control_ready: Option<PathBuf>,
    root_gate: Option<RootGate>,
    #[cfg(target_os = "linux")]
    cpu_group: Option<std::sync::Arc<super::cpu_qos::CpuQosGroup>>,
    #[cfg(target_os = "linux")]
    observe_cpu: bool,
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    restore: Option<std::sync::Arc<super::checkpoint::PreparedRestore>>,
}

type RootGate = std::sync::Arc<std::sync::Mutex<Option<std::os::unix::net::UnixStream>>>;

struct OwnedRootfsBase(crate::environment_snapshot::SnapshotBase);

impl std::fmt::Debug for OwnedRootfsBase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("OwnedRootfsBase")
            .field(&self.0.root())
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum RamPager {
    Disabled,
    Local,
    Pool(PathBuf),
}

impl RamPager {
    fn requested(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    fn from_settings(settings: &VmSettings) -> Self {
        if let Some(pool) = &settings.memory_pool {
            Self::Pool(pool.clone())
        } else if settings.cold_ram_compression {
            Self::Local
        } else {
            Self::Disabled
        }
    }
}

// The caller reads the environment alias once. Resolution and validation do not
// mutate process-global environment state.
fn resolve_ram_settings(
    settings: &mut VmSettings,
    legacy_pool: Option<std::ffi::OsString>,
) -> anyhow::Result<()> {
    settings.memory_pool = settings
        .memory_pool
        .take()
        .or_else(|| legacy_pool.map(PathBuf::from));
    settings.validate_ram_dedup()
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct RunnerSpec {
    #[serde(default)]
    guest_idle: bool,
    #[serde(default)]
    disable_proactive_compaction: bool,
    #[serde(default = "default_idle_offload_minimum")]
    idle_offload_minimum: std::time::Duration,
    #[serde(default)]
    pub(super) features: crate::features::FeatureSettings,
    #[serde(default)]
    vsock_ports: BTreeMap<u32, PathBuf>,
    #[serde(default)]
    control_ready: Option<PathBuf>,
    #[serde(default)]
    pub(super) cpu_qos: Option<pvisor_core::CpuQosClass>,
    #[cfg(target_os = "linux")]
    #[serde(default)]
    cpu_group: Option<super::cpu_qos::GroupBinding>,
    #[serde(default)]
    pub(super) run_id: String,
    pub(super) setup_attestation: PathBuf,
    pub(super) root: OverlayDeviceSpec,
    pub(super) workspace: Option<OverlayDeviceSpec>,
    pub(super) workspace_target: Option<PathBuf>,
    pub(super) guest: pvisor_guest::api::GuestConfig,
    #[serde(default)]
    warm_root: bool,
    pub(super) cpus: u8,
    pub(super) memory_mib: u32,
    #[serde(default)]
    pub(super) ram_dedup: bool,
    #[serde(default)]
    pub(super) private_ram: bool,
    // Required: runner policy is explicit, never inferred from inherited environment.
    pub(super) ram_pager: RamPager,
    #[serde(default)]
    pub(super) firmware_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checkpoint: Option<super::checkpoint::LaunchBinding>,
    #[serde(default)]
    pub(super) restore: Option<super::checkpoint::RestoreLaunch>,
}

impl RunnerSpec {
    fn validate_warm_root(&self) -> anyhow::Result<()> {
        if self.warm_root {
            anyhow::ensure!(
                cfg!(all(target_os = "linux", target_arch = "x86_64"))
                    && self.workspace.is_none()
                    && !self.root.lowers.is_empty()
                    && !self.guest_idle
                    && self.checkpoint.is_none()
                    && self.restore.is_none(),
                "warm root requires a fresh Linux x86-64 VM, a private projection store and no workspace, guest-idle or checkpoint"
            );
        }
        Ok(())
    }

    fn validate_ram(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !matches!(self.ram_pager, RamPager::Local)
                || cfg!(all(target_os = "linux", target_arch = "x86_64")),
            "local cold RAM compression requires Linux x86_64"
        );
        anyhow::ensure!(
            !self.ram_pager.requested()
                || cfg!(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                )),
            "cold RAM pager is unsupported on this platform"
        );
        anyhow::ensure!(
            !self.ram_pager.requested()
                || (!self.ram_dedup && self.restore.is_none() && self.checkpoint.is_none()),
            "cold pager is incompatible with dedup, snapshot restore and snapshot capture"
        );
        Ok(())
    }
}

pub(super) use crate::GuestOverlay as OverlayDeviceSpec;

/// A host-root VM must not reach the same workspace through its original lower
/// path, or reach writable backing state through the root device.
fn protect_overlay_backing(
    root: &mut OverlayDeviceSpec,
    workspace: Option<&OverlayDeviceSpec>,
) -> anyhow::Result<()> {
    root.access_policy = root.access_policy.for_view("rootfs");
    let mut hidden = vec![root.upper.clone()];
    hidden.extend(root.work.iter().cloned());
    hidden.extend(root.preimages.iter().cloned());
    if let Some(workspace) = workspace {
        hidden.push(workspace.upper.clone());
        hidden.extend(workspace.work.iter().cloned());
        hidden.extend(workspace.preimages.iter().cloned());
        for lower in &root.lowers {
            let lower = lower.canonicalize()?;
            for source in workspace.lowers.iter().chain(
                workspace
                    .apply_target
                    .iter()
                    .filter(|target| !workspace.lowers.contains(*target)),
            ) {
                let source = source.canonicalize()?;
                if let Ok(relative) = source.strip_prefix(&lower) {
                    if relative.as_os_str().is_empty() {
                        continue;
                    }
                    let prefix = relative
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("file rule prefix must be UTF-8"))?;
                    root.access_policy
                        .extend(&workspace.access_policy.prefixed(prefix)?)?;
                }
            }
        }
    }
    for lower in &root.lowers {
        let lower = lower.canonicalize()?;
        for path in &hidden {
            let path = path.canonicalize()?;
            if let Ok(relative) = path.strip_prefix(&lower) {
                anyhow::ensure!(
                    !relative.as_os_str().is_empty(),
                    "overlay backing must not equal its lower"
                );
                root.excluded.push(relative.to_owned());
            }
        }
    }
    Ok(())
}

fn hide_ram_backing(device: &mut OverlayDeviceSpec, path: &Path) -> anyhow::Result<()> {
    let path = path.canonicalize()?;
    for lower in &device.lowers {
        let lower = lower.canonicalize()?;
        if let Ok(relative) = path.strip_prefix(lower) {
            anyhow::ensure!(
                !relative.as_os_str().is_empty(),
                "RAM backing directory cannot be the guest lower root"
            );
            device.excluded.push(relative.to_owned());
        }
    }
    Ok(())
}

/// Apply host-only exclusions to both live lowers and their guest-visible copies.
/// The latter matters for image roots and relocated checkpoint layers, whose host
/// paths no longer describe the original HOME/workspace namespace.
fn hide_host_authority(
    root: &mut OverlayDeviceSpec,
    workspace: Option<&mut OverlayDeviceSpec>,
    workspace_target: Option<&Path>,
    paths: &[PathBuf],
) -> anyhow::Result<()> {
    fn hide_view(
        device: &mut OverlayDeviceSpec,
        target: &Path,
        paths: &[PathBuf],
    ) -> anyhow::Result<()> {
        for path in paths {
            for lower in &device.lowers {
                if let Ok(relative) = path.strip_prefix(lower.canonicalize()?) {
                    anyhow::ensure!(
                        !relative.as_os_str().is_empty(),
                        "host authority directory cannot be the guest lower root"
                    );
                    if !device.excluded.contains(&relative.to_owned()) {
                        device.excluded.push(relative.to_owned());
                    }
                }
            }
            if let Ok(relative) = path.strip_prefix(target) {
                anyhow::ensure!(
                    !relative.as_os_str().is_empty(),
                    "host authority directory cannot be the guest projection root"
                );
                if !device.excluded.contains(&relative.to_owned()) {
                    device.excluded.push(relative.to_owned());
                }
            }
        }
        Ok(())
    }
    hide_view(root, Path::new("/"), paths)?;
    if let Some(workspace) = workspace {
        hide_view(
            workspace,
            workspace_target.context("workspace authority exclusion needs a guest target")?,
            paths,
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn host_authority_paths(
    metadata: &BTreeMap<String, serde_json::Value>,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<PathBuf>> {
    collect_host_authority_paths(
        crate::runtime::host_transport::host_authority_root()?,
        metadata,
        env,
    )
}

#[cfg(unix)]
fn collect_host_authority_paths(
    authority_root: PathBuf,
    metadata: &BTreeMap<String, serde_json::Value>,
    env: &BTreeMap<String, String>,
) -> anyhow::Result<Vec<PathBuf>> {
    // Always exclude siblings, even when the instance socket is custom or no
    // host endpoint is present in the guest environment.
    let mut paths = vec![authority_root];
    if let Some(directory) =
        metadata.get(crate::runtime::instance_control::INSTANCE_CONTROL_DIRECTORY_METADATA)
    {
        paths.push(serde_json::from_value::<PathBuf>(directory.clone())?.canonicalize()?);
    }
    // Stages carry discovery links, not just writable overlay backing. Resolve
    // the directory itself rather than following a locator into the socket root.
    for key in ["PVISOR_STORAGE", "PVISOR_OVERLAY_STAGE"] {
        if let Some(path) = env.get(key) {
            let path = Path::new(path);
            let absolute = std::path::absolute(path)?;
            anyhow::ensure!(
                absolute.components().all(|part| matches!(
                    part,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                )),
                "invalid host staging directory"
            );
            paths.push(absolute);
            if path.try_exists()? {
                paths.push(path.canonicalize()?);
            }
        }
    }
    if let Some(endpoint) = env.get(crate::AGENTCTL_ENDPOINT_ENV) {
        // Cooperative ExecutionContext sockets live directly in /tmp, not in a
        // dedicated authority directory. Hide only the endpoint, never its
        // arbitrary parent. Keep its guest path even if a restored socket is
        // no longer present on the host.
        let path = Path::new(endpoint);
        let absolute = std::path::absolute(path)?;
        anyhow::ensure!(
            absolute.components().all(|part| matches!(
                part,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )),
            "invalid cooperative endpoint path"
        );
        paths.push(absolute);
        if path.try_exists()? {
            paths.push(path.canonicalize()?);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

impl VmExecutor {
    /// Prove the actual executor owns an authenticated prepared rootfs; a
    /// descriptor, immutable bool or arbitrary root path is not this receipt.
    pub(crate) fn workspace_rootfs_owner(
        &self,
        workspace_store: &Path,
    ) -> anyhow::Result<(crate::environment_snapshot::SnapshotBase, PathBuf)> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        anyhow::ensure!(
            self.restore.is_none(),
            "owned workspace cannot override a restored VM"
        );
        let selected = self.settings.prepared_rootfs.as_ref().context(
            "owned workspace requires an authenticated prepared rootfs; host root and ordinary rootfs paths are unsupported",
        )?;
        let held = self
            .rootfs_base
            .as_ref()
            .context("prepared rootfs owner is missing")?;
        let store = crate::environment_snapshot::SnapshotStore::new(&selected.store)?;
        let owner = store.open_prepared_rootfs(&selected.base)?;
        anyhow::ensure!(
            held.0.root() == owner.root() && self.settings.rootfs.as_ref() == Some(&owner.root()),
            "actual VM rootfs owner differs from the prepared generation"
        );
        for path in self
            .settings
            .ram_backing
            .iter()
            .chain(self.settings.control_socket.iter())
            .chain(self.settings.snapshot_filesystem_pool.iter())
            .chain(self.vsock_ports.values())
        {
            let path = crate::session_service::paths::fork_stage_candidate(path)?;
            for store in [workspace_store, selected.store.as_path()] {
                anyhow::ensure!(
                    !path.starts_with(store) && !store.starts_with(&path),
                    "VM writable/control backing overlaps a private base store"
                );
            }
        }
        Ok((owner, selected.store.canonicalize()?))
    }

    /// Fully read the authenticated RAM view into an Execution-owned file.
    /// Default restore keeps its lazy shared baseline. CPU mappings remain
    /// private; original owners stay pinned for later incremental captures.
    pub(crate) fn materialize_restore_ram(&mut self, storage: &Path) -> anyhow::Result<()> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        {
            use std::{fs, io::Write, os::unix::fs::FileExt, sync::Arc};
            let restore = self
                .restore
                .as_mut()
                .and_then(Arc::get_mut)
                .context("eager RAM requires an unlaunched restore")?;
            let directory = storage.join("execution-restore");
            fs::create_dir_all(&directory)?;
            let mut owned = tempfile::Builder::new()
                .prefix("eager-ram-")
                .tempfile_in(directory)?;
            let bytes = restore.ram.metadata()?.len();
            let mut buffer = vec![0u8; 1024 * 1024];
            let mut offset = 0u64;
            while offset < bytes {
                let count = (bytes - offset).min(buffer.len() as u64) as usize;
                restore.ram.read_exact_at(&mut buffer[..count], offset)?;
                owned.write_all(&buffer[..count])?;
                offset += count as u64;
            }
            owned.as_file().sync_all()?;
            restore.ram = Arc::new(fs::File::open(owned.path())?);
            restore.ram_path = owned.path().to_owned();
            restore._eager_ram = Some(owned);
            Ok(())
        }
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        {
            let _ = storage;
            anyhow::bail!("native execution restore is unsupported on this platform")
        }
    }

    /// CLI continuations keep the sealed guest environment rather than inherit
    /// variables from the shell issuing resume/fork. Admission still verifies
    /// the projected configuration against the captured guest contract.
    pub(crate) fn restored_guest_environment(&self) -> Option<BTreeMap<String, String>> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        {
            self.restore
                .as_ref()
                .map(|restore| restore.guest.env.clone())
        }
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        {
            None
        }
    }
    /// Derive the actual host/build/firmware restore binding without starting a VM.
    ///
    /// Reads the complete executable and selected firmware (or immutable embedded
    /// kernel) using SHA-256, and validates the host boot identity. The independent
    /// hashes may run on one scoped host worker; the call joins it before returning
    /// on success or failure, and falls back to serial hashing if creation fails.
    /// Keep the selected firmware available and quiescent for the call. Invalid,
    /// unavailable or unreadable inputs return an error without a partial binding
    /// or retained worker. No metadata-only or cross-process digest cache is used.
    pub fn checkpoint_compatibility(
        settings: &VmSettings,
    ) -> anyhow::Result<crate::environment_snapshot::Compatibility> {
        anyhow::ensure!(
            settings.prepared_rootfs.is_none(),
            "CAPABILITY_UNSUPPORTED: prepared rootfs execution capture/restore is not supported"
        );
        #[cfg(all(target_os = "linux", target_env = "musl", target_arch = "x86_64"))]
        anyhow::ensure!(
            settings.library_dir.is_none(),
            "static musl checkpoints use the embedded kernel bundle"
        );
        let firmware = resolve_firmware(settings)?;
        super::checkpoint::compatibility(firmware.as_deref())
    }
    pub fn new(mut settings: VmSettings) -> anyhow::Result<Self> {
        // The host environment alias is consumed once, at admission. Explicit settings
        // win; the child receives only the normalized descriptor.
        resolve_ram_settings(&mut settings, env::os(POOL_ENV))?;
        anyhow::ensure!(
            settings.prepared_rootfs.is_none() || settings.snapshot_filesystem_pool.is_none(),
            "CAPABILITY_UNSUPPORTED: prepared rootfs cannot use an execution checkpoint filesystem pool"
        );
        // The shared settings contract must acquire actual ownership for SDK
        // callers too; a selector must never silently become a mutable path.
        let prepared_rootfs = if let Some(selected) = &mut settings.prepared_rootfs {
            anyhow::ensure!(
                settings.image.is_none(),
                "prepared rootfs conflicts with vm.image"
            );
            selected.store = selected
                .store
                .canonicalize()
                .context("resolve prepared rootfs store")?;
            for path in settings
                .ram_backing
                .iter()
                .chain(settings.snapshot_filesystem_pool.iter())
                .chain(settings.control_socket.iter())
            {
                let path = crate::session_service::paths::fork_stage_candidate(path)?;
                anyhow::ensure!(
                    !path.starts_with(&selected.store) && !selected.store.starts_with(&path),
                    "prepared rootfs store overlaps mutable VM backing: {}",
                    path.display()
                );
            }
            let store = crate::environment_snapshot::SnapshotStore::new(&selected.store)?;
            let base = store.open_prepared_rootfs(&selected.base)?;
            if let Some(root) = &settings.rootfs {
                anyhow::ensure!(
                    root.canonicalize()? == base.root(),
                    "prepared rootfs generation does not match vm.rootfs"
                );
            }
            settings.rootfs = Some(base.root());
            settings.rootfs_immutable = true;
            Some(base)
        } else {
            None
        };
        settings.validate_ram_dedup()?;
        anyhow::ensure!(
            settings.snapshot_filesystem_pool.is_none()
                || cfg!(all(target_os = "linux", target_arch = "x86_64"))
                    && !settings.cold_pager_requested()
                    && !settings.ram_compression
                    && settings.ram_backing.is_none(),
            "immutable snapshot pool requires the private-RAM native Linux x86-64 profile"
        );
        anyhow::ensure!(
            !settings.cold_pager_requested()
                || pvisor_vm::api::VmPlatform::capabilities().cold_ram_faults,
            "cold pager requires compiled Linux x86_64 or Apple Silicon fault support"
        );
        if let Some(path) = settings.memory_pool.as_ref() {
            settings.memory_pool = Some(
                path.canonicalize()
                    .context("resolve vm.memory_pool socket")?,
            );
        }
        anyhow::ensure!(settings.memory_mib > 0, "vm.memory_mib must be positive");
        anyhow::ensure!(settings.cpus > 0, "vm.cpus must be positive");
        anyhow::ensure!(settings.cpus <= 8, "libkrunfw supports at most 8 vCPUs");
        #[cfg(all(target_os = "linux", target_env = "musl", target_arch = "x86_64"))]
        anyhow::ensure!(
            settings.library_dir.is_none(),
            "vm.library_dir is unavailable in the static musl build; libkrun's kernel bundle is embedded"
        );
        let rootfs = settings
            .rootfs
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("vm.rootfs must be configured"))?;
        anyhow::ensure!(
            rootfs.is_dir(),
            "vm.rootfs is not a directory: {}",
            rootfs.display()
        );
        let firmware_path = resolve_firmware(&settings)?;
        let executor = Self {
            settings,
            rootfs_base: None,
            firmware_path,
            features: Default::default(),
            private_ram: false,
            guest_idle: false,
            disable_proactive_compaction: false,
            idle_offload_minimum: default_idle_offload_minimum(),
            vsock_ports: BTreeMap::new(),
            control_ready: None,
            root_gate: None,
            #[cfg(target_os = "linux")]
            cpu_group: None,
            #[cfg(target_os = "linux")]
            observe_cpu: false,
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64")
            ))]
            restore: None,
        };
        match prepared_rootfs {
            Some(base) => executor.with_rootfs_base(base),
            None => Ok(executor),
        }
    }

    /// Retain an owned immutable generation for this executor's root lower.
    ///
    /// Import the source with `SnapshotStore::import_base` before constructing
    /// the executor. The generation must exactly match `VmSettings::rootfs`
    /// after canonicalization. This method transfers its GC lease into the
    /// executor; clones retain it until the last executor/Execution is dropped.
    /// Only that physical lower is declared immutable. Writable upper storage
    /// remains mutable and the normal journal, copy-up and apply rules remain
    /// active. External modification of the private store is unsupported.
    /// Restored executors reject this override; errors leave the store intact.
    pub fn with_rootfs_base(
        mut self,
        base: crate::environment_snapshot::SnapshotBase,
    ) -> anyhow::Result<Self> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        anyhow::ensure!(
            self.restore.is_none(),
            "owned rootfs cannot override a restored VM"
        );
        let root = self.settings.rootfs.as_ref().context("missing VM rootfs")?;
        anyhow::ensure!(
            root.canonicalize()? == base.root().canonicalize()?,
            "owned rootfs generation does not match vm.rootfs"
        );
        if let Some(selected) = &self.settings.prepared_rootfs {
            anyhow::ensure!(
                selected.base == *base.reference(),
                "owned rootfs does not match the prepared selector"
            );
        }
        self.rootfs_base = Some(std::sync::Arc::new(OwnedRootfsBase(base)));
        Ok(self)
    }

    /// Enable explicitly selected runtime experiments for this VM only.
    pub fn with_features(
        mut self,
        features: crate::features::FeatureSettings,
    ) -> anyhow::Result<Self> {
        features.validate(crate::RunExecutorKind::Vm)?;
        self.features = features;
        Ok(self)
    }

    /// Publish explicit host Unix listeners connected to guest AF_VSOCK ports.
    /// The guest must supply the listening service; this never enables TSI or
    /// substitutes a host service. Live published ports cannot be checkpointed.
    pub fn with_vsock_ports(mut self, ports: BTreeMap<u32, PathBuf>) -> anyhow::Result<Self> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        anyhow::ensure!(
            self.restore.is_none(),
            "vsock publication cannot modify a restored VM"
        );
        for (port, path) in &ports {
            anyhow::ensure!(*port > 0 && path.is_absolute(), "invalid vsock publication");
            anyhow::ensure!(
                path.as_os_str().len() < 104,
                "vsock socket path is too long"
            );
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => anyhow::bail!("vsock socket path already exists"),
            }
            anyhow::ensure!(
                path.parent().is_some_and(Path::is_dir),
                "vsock socket parent is missing"
            );
        }
        let unique = ports.values().collect::<std::collections::BTreeSet<_>>();
        anyhow::ensure!(unique.len() == ports.len(), "duplicate vsock socket path");
        if let Some(path) = &self.control_ready {
            validate_control_ready(&ports, path)?;
        }
        self.vsock_ports = ports;
        Ok(self)
    }

    /// Connect the guest's one-shot control readiness notification to a
    /// pre-bound private host Unix listener. Configure `CONTROL_PORT` first.
    /// This does not enable guest networking or authenticate readiness.
    pub fn with_control_ready(mut self, path: PathBuf) -> anyhow::Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        validate_control_ready(&self.vsock_ports, &path)?;
        anyhow::ensure!(
            std::fs::symlink_metadata(&path)?.file_type().is_socket(),
            "control readiness requires an existing Unix socket"
        );
        self.control_ready = Some(path);
        Ok(self)
    }

    /// Park a native VM and consume one [`super::WarmRootAssignment`] frame on
    /// the gate after sending `[1]`. The configured root must be an exclusive
    /// projection store; only a brokered projection underneath it can be assigned.
    /// EOF, invalid frames and a 90-second wait fail launch without retry. The
    /// gate is single-use even across executor clones. Requires fresh Linux
    /// x86-64; snapshot/restore, workspaces and guest-idle are unsupported.
    pub fn with_warm_root(mut self, gate: std::os::unix::net::UnixStream) -> anyhow::Result<Self> {
        anyhow::ensure!(
            cfg!(all(target_os = "linux", target_arch = "x86_64")),
            "warm root requires Linux x86-64"
        );
        anyhow::ensure!(self.root_gate.is_none(), "warm root already configured");
        gate.set_nonblocking(false)?;
        self.root_gate = Some(std::sync::Arc::new(std::sync::Mutex::new(Some(gate))));
        Ok(self)
    }

    /// Prepare a new Execution from a sealed same-host snapshot. Pair the
    /// returned overlay with PVisorBuilder::overlay and the same storage path.
    /// The guest keeps its saved process environment; host identity is new.
    pub fn restore(
        settings: VmSettings,
        checkpoint: pvisor_core::operation::ExecutionCheckpoint,
        storage: &Path,
    ) -> anyhow::Result<(Self, crate::OverlayHint)> {
        anyhow::ensure!(
            settings.prepared_rootfs.is_none(),
            "prepared rootfs cannot override a restored VM"
        );
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        {
            let mut settings = settings;
            Persistence::create_dir_all_durable(storage)?;
            settings.rootfs = Some(storage.to_owned());
            let mut executor = Self::new(settings)?;
            let (prepared, overlay) = super::checkpoint::native::prepare_restore(
                checkpoint,
                &executor.settings,
                executor.firmware_path.as_deref(),
                storage,
            )?;
            executor.settings.rootfs = Some(
                prepared
                    .root
                    .lowers
                    .last()
                    .context("restored root has no lower")?
                    .clone(),
            );
            executor.restore = Some(std::sync::Arc::new(prepared));
            Ok((executor, overlay))
        }
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        {
            let _ = (settings, checkpoint, storage);
            anyhow::bail!("execution restore is unavailable on this architecture")
        }
    }

    /// Opt in to M1 guest idle handoff: fresh Linux/KVM, one or two vCPUs, no paging,
    /// restore or auxiliary vsock ports. Matching patched firmware is required;
    /// missing guest support never permits automatic pause. Optional automatic
    /// offload requires writable shared RAM and a still-valid claimed idle lease.
    pub fn with_guest_idle_handoff(self) -> anyhow::Result<Self> {
        self.with_guest_idle_handoff_policy(false, default_idle_offload_minimum())
    }
    /// Enable the one/two-vCPU Linux/KVM idle profile with Host-selected policy.
    /// Two vCPUs retain normal PSI/watchdog behavior and use the earliest timer
    /// from their jointly validated handoff for optional offload admission.
    /// Optionally disable guest proactive compaction at boot, retaining demand
    /// compaction. The offload minimum must be >2 ms and <=24 hours (default 1 s).
    /// Short timer budgets remain paused without reclaim; real timers, external
    /// events and controller health still wake/terminate normally. This is an
    /// admission threshold, not a writeback completion guarantee. No Agent changes.
    /// Unsupported profiles or invalid inputs fail before changing this executor.
    pub fn with_guest_idle_handoff_policy(
        mut self,
        disable_proactive_compaction: bool,
        offload_minimum: std::time::Duration,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            offload_minimum > std::time::Duration::from_millis(2)
                && offload_minimum <= std::time::Duration::from_secs(86400),
            "idle offload minimum must be >2 ms and <=24 hours"
        );
        anyhow::ensure!(
            cfg!(all(target_os = "linux", target_arch = "x86_64"))
                && (1..=2).contains(&self.settings.cpus)
                && !self.settings.cold_pager_requested()
                && !self.settings.ram_dedup
                && self.vsock_ports.is_empty(),
            "guest idle requires one/two-vCPU Linux/KVM without paging/dedup/vsock ports"
        );
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        anyhow::ensure!(self.restore.is_none(), "guest idle M1 cannot restore");
        self.guest_idle = true;
        self.disable_proactive_compaction = disable_proactive_compaction;
        self.idle_offload_minimum = offload_minimum;
        Ok(self)
    }
    pub fn settings(&self) -> &VmSettings {
        &self.settings
    }

    #[cfg(target_os = "linux")]
    pub fn with_cpu_qos_group(
        mut self,
        group: std::sync::Arc<super::cpu_qos::CpuQosGroup>,
    ) -> Self {
        self.cpu_group = Some(group);
        self
    }

    /// Start fresh RAM as private anonymous mappings, without a writable live backing.
    /// This supports a like-for-like KSM control; whole-VM offload is unavailable.
    pub fn with_private_ram(mut self) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.settings.ram_backing.is_none()
                && !self.settings.ram_compression
                && !self.settings.cold_pager_requested(),
            "private anonymous RAM requires a fresh VM without backing, compression or a cold pager"
        );
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        anyhow::ensure!(
            self.restore.is_none(),
            "private RAM mode requires a fresh VM"
        );
        self.private_ram = true;
        Ok(self)
    }

    #[cfg(target_os = "linux")]
    pub fn with_cpu_observation(mut self) -> Self {
        self.observe_cpu = true;
        self
    }

    fn ram_backing(&self) -> anyhow::Result<super::control::RamBacking> {
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(restore) = &self.restore {
            return Ok(super::control::RamBacking::restored(restore.clone()));
        }
        super::control::RamBacking::create(self.settings.ram_backing.as_deref())
    }
}

fn resolve_firmware(settings: &VmSettings) -> anyhow::Result<Option<PathBuf>> {
    if pvisor_vm::api::VmPlatform::embedded_kernel().is_some() {
        return Ok(None);
    }
    if let Some(directory) = &settings.library_dir {
        anyhow::ensure!(
            directory.is_dir(),
            "vm.library_dir is not a directory: {}",
            directory.display()
        );
    }
    pvisor_vm::api::VmPlatform::resolve_firmware_path(settings.library_dir.as_deref())
        .map(Some)
        .map_err(|error| {
            let message = format!("resolve local VM firmware: {error}");
            anyhow::Error::new(error).context(message)
        })
}

#[cfg(any(target_os = "linux", test))]
fn firmware_read_only_paths(firmware: Option<&Path>) -> Vec<PathBuf> {
    // Grant the resolved target's parent, not the directory containing a packaging
    // symlink. The exact file is also explicit in the runner's read-only policy.
    firmware
        .into_iter()
        .flat_map(|file| {
            file.parent()
                .into_iter()
                .chain(std::iter::once(file))
                .map(Path::to_owned)
        })
        .collect()
}

fn configure_runner_firmware(
    vm: &mut impl VmConfiguration,
    firmware: Option<&Path>,
) -> anyhow::Result<()> {
    if let Some(path) = firmware {
        anyhow::ensure!(
            path.is_absolute(),
            "selected VM firmware path must be absolute"
        );
        anyhow::ensure!(
            path.canonicalize()
                .context("resolve selected VM firmware file")?
                == path,
            "selected VM firmware path must be canonical"
        );
        vm.set_firmware_path(path.to_owned())
            .context("configure selected VM firmware")?;
    } else {
        anyhow::ensure!(
            pvisor_vm::api::VmPlatform::embedded_kernel().is_some(),
            "VM runner requires an explicitly selected local firmware file"
        );
    }
    Ok(())
}

fn scrub_runner_loader_environment(command: &mut Command) {
    // Firmware selection travels only in RunnerSpec, never through the host's
    // dynamic-loader search paths (including inherited values).
    for key in LOADER_ENV {
        command.env_remove(key);
    }
}

// Keep the generic VM worker's unset default unchanged. Only an authenticated
// prepared selector already rejects execution capture/restore; an SDK owner or
// Immutable declaration alone does not establish that lifecycle contract.
fn configure_prepared_rootfs_flush_environment(
    command: &mut Command,
    executor: &VmExecutor,
    runner: &RunnerSpec,
    setting: Option<&std::ffi::OsStr>,
) {
    if let Some(setting) = setting {
        // Preserve explicit 0/1 and invalid/non-UTF8 values byte-for-byte. The
        // filesystem worker still owns strict parsing and error reporting.
        command.env(READONLY_FLUSH_ENV, setting);
        return;
    }
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || runner.checkpoint.is_some()
        || runner.restore.is_some()
    {
        return;
    }
    let (Some(selected), Some(owner)) = (
        executor.settings.prepared_rootfs.as_ref(),
        executor.rootfs_base.as_ref(),
    ) else {
        return;
    };
    let root = owner.0.root();
    if selected.base != *owner.0.reference()
        || executor.settings.rootfs.as_deref() != Some(root.as_path())
        || runner.root.lowers.len() != runner.root.lower_mutability.len()
        || !runner
            .root
            .lowers
            .iter()
            .zip(&runner.root.lower_mutability)
            .any(|(lower, mutability)| {
                lower == &root && *mutability == pvisor_overlay_core::LayerMutability::Immutable
            })
    {
        return;
    }
    // This preference affects only this native child. INIT and each successful
    // OPEN retain the existing platform, peer, filesystem and handle checks.
    command.env(READONLY_FLUSH_ENV, "1");
}

// Reserved runner status, accepted only alongside a verified suspend receipt.
const SUSPEND_EXIT_CODE: i32 = 123;

#[async_trait]
impl RunExecutor for VmExecutor {
    fn continuation_settings(&self) -> Option<(VmSettings, crate::features::FeatureSettings)> {
        Some((self.settings.clone(), self.features.clone()))
    }

    fn descriptor(&self) -> ExecutorPlan {
        ExecutorPlan {
            name: "libkrun-root-overlay-v1".into(),
            kind: ExecutorKind::VirtualMachine,
            isolation: IsolationKind::VirtualMachine,
            capability_plan: CapabilityEnforcementPlan::default()
                .planned(
                    CapabilityDimension::FilesystemRead,
                    "libkrun-guest-kernel-virtiofs-root",
                )
                .planned(
                    CapabilityDimension::FilesystemWrite,
                    "libkrun-guest-kernel-virtiofs-overlay",
                ),
            supports_checkpoint: self.settings.prepared_rootfs.is_none(),
            supports_migration: false,
        }
    }

    fn supports(&self, invocation: &RunInvocation) -> bool {
        matches!(invocation, RunInvocation::Process(_))
    }

    fn supports_vm_network_attachment(&self) -> bool {
        true
    }

    fn supports_guest_workspace_overlay(&self) -> bool {
        true
    }

    fn supports_cpu_qos(&self) -> bool {
        cfg!(target_os = "linux")
    }

    async fn execute(&self, context: &ExecutionContext) -> ExecutorOutput {
        crate::util::startup_mark_run("vm.prepare_begin", context.spec().run_id.as_str());
        let root_gate = match self
            .root_gate
            .as_ref()
            .map(|gate| {
                let gate = gate
                    .lock()
                    .map_err(|_| std::io::Error::other("deferred root gate poisoned"))?
                    .take()
                    .ok_or_else(|| std::io::Error::other("deferred root gate already consumed"))?;
                runner_fd(gate.as_raw_fd())
            })
            .transpose()
        {
            Ok(gate) => gate,
            Err(error) => return failed_to_start(error.to_string()),
        };
        let mut spec = context.spec().clone();
        let mut vm_inputs = context.vm_inputs().clone();
        if self.guest_idle && (!self.vsock_ports.is_empty() || self.settings.cold_pager_requested())
        {
            return failed_to_start("guest idle M1 has incompatible devices/pager".into());
        }
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(restore) = &self.restore
            && let Some(target) = &restore.workspace_target
        {
            vm_inputs.overlay_target = Some(target.clone());
        }
        context
            .execution()
            .starting(Some(
                "starting libkrun guest over pVisor root OverlayFS".into(),
            ))
            .await;
        if !cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            return failed_to_start(
                "libkrun execution requires Linux/KVM or Apple Silicon macOS/HVF".into(),
            );
        }
        #[cfg(target_os = "linux")]
        if let Err(error) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
        {
            return failed_to_start(format!(
                "libkrun VM requires an accessible /dev/kvm: {error}"
            ));
        }

        let RunInvocation::Process(invocation) = &mut spec.invocation;
        let overlay_target = vm_inputs.overlay_target.clone();
        let root = self
            .settings
            .rootfs
            .clone()
            .expect("validated by VmExecutor::new");
        if !root.is_dir() {
            return failed_to_start(format!(
                "prepared root OverlayFS is not mounted: {}",
                root.display()
            ));
        }
        let guest_cwd = vm_inputs
            .guest_cwd
            .clone()
            .unwrap_or_else(|| PathBuf::from("/"));
        let configured_overlay = context.workspace_overlay().cloned();
        let access_policy = configured_overlay
            .as_ref()
            .map(|overlay| overlay.access_policy.clone())
            .unwrap_or_default();
        let root_mutability = if self.rootfs_base.is_some() {
            vec![pvisor_overlay_core::LayerMutability::Immutable]
        } else {
            vec![pvisor_overlay_core::LayerMutability::Mutable]
        };
        let (root_overlay, mut workspace) = if overlay_target.is_none() {
            (
                configured_overlay.unwrap_or_else(|| OverlayDeviceSpec {
                    lower_mutability: root_mutability.clone(),
                    lowers: vec![root.clone()],
                    apply_target: None,
                    baseline_lower: None,
                    upper: PathBuf::new(),
                    work: None,
                    preimages: None,
                    excluded: Vec::new(),
                    access_policy: access_policy.clone(),
                }),
                None,
            )
        } else {
            (
                OverlayDeviceSpec {
                    lower_mutability: root_mutability,
                    lowers: vec![root.clone()],
                    apply_target: None,
                    baseline_lower: None,
                    upper: PathBuf::new(),
                    work: None,
                    preimages: None,
                    excluded: Vec::new(),
                    access_policy: access_policy.clone(),
                },
                configured_overlay,
            )
        };
        let workspace_target = workspace.as_ref().and(overlay_target.clone());
        let env_unset = vm_inputs.env_unset.clone();
        let stage_stdio = vm_inputs.stage_stdio.clone();
        let mut env = if invocation.inherit_env {
            std::env::vars().collect::<BTreeMap<_, _>>()
        } else {
            BTreeMap::new()
        };
        let image_lower = root_gate.is_some()
            || root_overlay
                .lowers
                .iter()
                .chain(workspace.iter().flat_map(|overlay| &overlay.lowers))
                .chain(std::iter::once(&root))
                .any(|lower| {
                    crate::image::cache::direct_image_owner(lower).is_some()
                        || lower.canonicalize().is_ok_and(|root| {
                            crate::image::cache::direct_image_owner(&root).is_some()
                        })
                });
        prepare_guest_environment(
            &mut env,
            root.as_path(),
            &invocation.env,
            &env_unset,
            image_lower,
        );
        let mut authority_paths = match host_authority_paths(&spec.metadata, &env) {
            Ok(paths) => paths,
            Err(error) => {
                return failed_to_start(format!("prepare host authority exclusions: {error:#}"));
            }
        };
        strip_agentctl(&mut env);

        let temporary = match tempfile::Builder::new().prefix("pvisor-krun-").tempdir() {
            Ok(value) => value,
            Err(error) => {
                return failed_to_start(error.to_string());
            }
        };
        let executable = match std::env::current_exe() {
            Ok(path) if path.is_absolute() => path,
            Ok(path) => {
                return failed_to_start(format!(
                    "pVisor executable is not absolute: {}",
                    path.display()
                ));
            }
            Err(error) => {
                return failed_to_start(error.to_string());
            }
        };
        let runner_root = root.clone();
        let root_upper = temporary.path().join("root-upper");
        let root_work = temporary.path().join("root-work");
        if let Err(error) =
            std::fs::create_dir_all(&root_upper).and_then(|()| std::fs::create_dir_all(&root_work))
        {
            return failed_to_start(format!("prepare libkrun root overlay: {error}"));
        }
        let mut root_overlay = if root_overlay.upper.as_os_str().is_empty() {
            OverlayDeviceSpec {
                lowers: root_overlay.lowers,
                lower_mutability: root_overlay.lower_mutability,
                apply_target: root_overlay.apply_target,
                baseline_lower: root_overlay.baseline_lower,
                upper: root_upper.clone(),
                work: Some(root_work.clone()),
                preimages: root_overlay.preimages,
                excluded: root_overlay.excluded,
                access_policy: root_overlay.access_policy,
            }
        } else {
            root_overlay
        };
        if let Some(selected) = &self.settings.prepared_rootfs {
            let checked =
                validate_prepared_rootfs_device(&selected.store, &root, &root_overlay, true)
                    .and_then(|()| {
                        workspace.as_ref().map_or(Ok(()), |view| {
                            validate_prepared_rootfs_device(&selected.store, &root, view, false)
                        })
                    });
            if let Err(error) = checked {
                return failed_to_start(format!("validate prepared rootfs ownership: {error:#}"));
            }
        }
        if let Err(error) = protect_overlay_backing(&mut root_overlay, workspace.as_ref()) {
            return failed_to_start(error.to_string());
        }
        let direct_owners = root_overlay
            .lowers
            .iter()
            .chain(workspace.iter().flat_map(|view| view.lowers.iter()))
            .filter_map(|lower| crate::image::cache::direct_image_owner(lower).map(Path::to_owned))
            .collect::<Vec<_>>();
        for owner in direct_owners {
            if let Err(error) = hide_ram_backing(&mut root_overlay, &owner).and_then(|()| {
                if let Some(workspace) = &mut workspace {
                    hide_ram_backing(workspace, &owner)?;
                }
                Ok(())
            }) {
                return failed_to_start(format!("hide private image backend: {error:#}"));
            }
        }
        let network_config = match context.vm_network_config() {
            Ok(config) => config,
            Err(error) => {
                return failed_to_start(format!("read VM network configuration: {error:#}"));
            }
        };
        let vm_network_enabled = network_config.is_some();
        let router = network_config
            .as_ref()
            .map_or(pvisor_overlaynet::api::ROUTER_IPV4, |network| {
                std::net::Ipv4Addr::from(network.gateway)
            });
        if let Err(error) = prepare_network_resolver(
            &mut root_overlay,
            temporary.path(),
            vm_network_enabled,
            router,
        ) {
            return failed_to_start(format!("prepare VM synthetic resolver: {error}"));
        }
        if let Some(workspace) = &workspace {
            if workspace.lowers.is_empty()
                || workspace.lowers.iter().any(|lower| !lower.is_dir())
                || !workspace.upper.is_dir()
                || workspace.work.as_ref().is_some_and(|work| !work.is_dir())
            {
                return failed_to_start(
                    "libkrun workspace overlay contains a missing backing directory".into(),
                );
            }
            let target = workspace_target
                .as_deref()
                .expect("workspace is only configured with an overlay target");
            let mountpoint = match guest_path_in_root(&runner_root, target) {
                Ok(path) => path,
                Err(error) => {
                    return failed_to_start(error.to_string());
                }
            };
            match std::fs::symlink_metadata(&mountpoint) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return failed_to_start(format!(
                        "guest overlay target must be a directory: {}",
                        target.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let upper_mountpoint =
                        guest_path_in_root(&root_upper, target).expect("validated guest target");
                    if let Err(error) = std::fs::create_dir_all(&upper_mountpoint) {
                        return failed_to_start(format!("create guest overlay target: {error}"));
                    }
                }
                Err(error) => {
                    return failed_to_start(error.to_string());
                }
            }
        }
        let mut guest = guest_config(
            &invocation.program,
            &invocation.args,
            env,
            guest_cwd,
            workspace_target.clone(),
            &spec.runtime.resource_limits,
            vm_network_enabled,
        );
        // Publishing the reserved host-only control port explicitly selects the
        // shared guest process/file engine. Ordinary Sessions retain omission.
        guest.control = self
            .vsock_ports
            .contains_key(&pvisor_guest::api::CONTROL_PORT);
        guest.control_ready = self.control_ready.is_some();
        if guest.control {
            guest.process = Some(pvisor_guest::api::ProcessConfig {
                new_session: true,
                ..Default::default()
            });
        }
        if let Some(options) = stage_stdio {
            guest.process = Some(options.process_config());
        } else if env_unset.iter().any(|name| name == "HOME") {
            // An explicit process contract preserves an absent HOME even when
            // callers request environment removal without stage attachment.
            guest.process.get_or_insert_with(Default::default);
        }
        if let Some(network) = guest.network.as_mut()
            && let Some(config) = &network_config
        {
            *network = config.clone();
        }
        let requested_memory_mib = spec
            .runtime
            .resource_limits
            .memory_bytes
            .map(|bytes| bytes.div_ceil(1024 * 1024).max(1))
            .and_then(|mib| u32::try_from(mib).ok());
        let memory_mib = requested_memory_mib
            .map(|requested| requested.min(self.settings.memory_mib))
            .unwrap_or(self.settings.memory_mib);
        let scratch = pvisor_guest::api::TemporaryFilesystem {
            path: PathBuf::from(format!("/.pvisor-tmp-{}", spec.run_id)),
            size_bytes: (u64::from(memory_mib) * 1024 * 1024 / 4).min(64 * 1024 * 1024),
        };
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        let scratch = match &self.restore {
            // The restored process and mount still use their captured path,
            // including after a fork is captured again under a new Run ID.
            Some(restore) => restore.guest.temporary_filesystem.clone(),
            None => Some(scratch),
        };
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        let scratch = Some(scratch);
        if scratch_environment_allowed(&invocation.env, &env_unset)
            && let Some(scratch) = scratch
            && guest.workspace.as_ref().is_none_or(|workspace| {
                !scratch.path.starts_with(workspace) && !workspace.starts_with(&scratch.path)
            })
        {
            guest
                .env
                .insert("TMPDIR".into(), scratch.path.to_string_lossy().into_owned());
            guest.temporary_filesystem = Some(scratch);
        }
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(restore) = &self.restore {
            // The captured environment already contains TMPDIR. That suppresses
            // fresh scratch injection above, but must not erase a captured mount.
            guest.temporary_filesystem = restore.guest.temporary_filesystem.clone();
        }
        if let Err(error) = guest.validate() {
            return failed_to_start(error.to_string());
        }
        let attestation = match tempfile::NamedTempFile::new_in(temporary.path()) {
            Ok(file) => file,
            Err(error) => {
                return failed_to_start(error.to_string());
            }
        };
        crate::util::startup_mark_run("vm.ram_backing_begin", spec.run_id.as_str());
        let mut ram_backing = match self.ram_backing() {
            Ok(backing) => backing,
            Err(error) => return failed_to_start(format!("create VM RAM backing: {error}")),
        };
        if self.settings.ram_compression
            && let Err(error) = ram_backing.enable_compression()
        {
            return failed_to_start(format!(
                "create compressed RAM backing (FUSE/macFUSE required): {error}"
            ));
        }
        let mut hidden = vec![ram_backing.path.clone()];
        if let Some(layers) = ram_backing.layer_directory() {
            hidden.push(layers.to_path_buf());
        }
        if let Some(cache) = dirs::cache_dir()
            .map(|path| path.join("pvisor/ram"))
            .filter(|path| path.exists())
        {
            hidden.push(cache);
        }
        for path in hidden {
            if let Err(error) = hide_ram_backing(&mut root_overlay, &path).and_then(|()| {
                workspace
                    .as_mut()
                    .map_or(Ok(()), |device| hide_ram_backing(device, &path))
            }) {
                return failed_to_start(format!("hide VM RAM backing: {error}"));
            }
        }
        crate::util::startup_mark_run("vm.ram_backing_ready", spec.run_id.as_str());
        crate::util::startup_mark_run("vm.checkpoint_binding_begin", spec.run_id.as_str());
        let checkpoint = if cfg!(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )) && !vm_network_enabled
            && self.vsock_ports.is_empty()
            && !self.settings.cold_pager_requested()
            && self.settings.prepared_rootfs.is_none()
        {
            let prepared = if let Some(drivers) = &context.drivers {
                let store = match drivers.execution_snapshot_store() {
                    Ok(store) => store,
                    Err(error) => {
                        return failed_to_start(format!("bind VM checkpoint store: {error:#}"));
                    }
                };
                let run_id = spec.run_id.to_string();
                let execution_id = context.execution_id().to_string();
                let firmware = self.firmware_path.clone();
                let filesystem_pool = self.settings.snapshot_filesystem_pool.clone();
                tokio::task::spawn_blocking(move || {
                    super::checkpoint::binding(
                        store,
                        run_id,
                        execution_id,
                        firmware.as_deref(),
                        filesystem_pool.as_deref(),
                    )
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|binding| binding.map(Some))
            } else {
                Ok(None)
            };
            match prepared {
                Ok(binding) => binding,
                Err(error) => {
                    return failed_to_start(format!("bind VM checkpoint store: {error:#}"));
                }
            }
        } else {
            None
        };
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(binding) = &checkpoint
            && let Err(error) = super::checkpoint::native::validate_pool_binding(
                binding,
                &root_overlay,
                workspace.as_ref(),
            )
        {
            return failed_to_start(format!("bind immutable snapshot pool: {error:#}"));
        }
        if self.settings.snapshot_filesystem_pool.is_some() && checkpoint.is_none() {
            return failed_to_start(
                "immutable snapshot pool requires the durable no-network native capture profile"
                    .into(),
            );
        }
        crate::util::startup_mark_run("vm.checkpoint_binding_ready", spec.run_id.as_str());
        if let Some(binding) = &checkpoint
            && let Err(error) = hide_ram_backing(&mut root_overlay, &binding.store).and_then(|()| {
                workspace
                    .as_mut()
                    .map_or(Ok(()), |device| hide_ram_backing(device, &binding.store))
            })
        {
            return failed_to_start(format!("hide execution checkpoint store: {error}"));
        }
        if self.features.pvisor_fair && spec.runtime.cpu_qos.is_some() {
            return failed_to_start("pvisor-fair conflicts with native CPU QoS".into());
        }
        #[cfg(target_os = "linux")]
        let cpu_group = if spec.runtime.cpu_qos == Some(pvisor_core::CpuQosClass::LatencySensitive)
        {
            Some(match self.cpu_group.clone() {
                Some(group) => group,
                None => {
                    match tokio::task::spawn_blocking(super::cpu_qos::CpuQosGroup::shared).await {
                        Ok(Ok(group)) => group,
                        other => {
                            return failed_to_start(format!("CPU QoS group creation: {other:?}"));
                        }
                    }
                }
            })
        } else {
            None
        };
        if let Some(owner) = &context.attachments.workspace_base {
            let Some(device) = &workspace else {
                return failed_to_start("owned workspace has no native workspace device".into());
            };
            if let Err(error) = owner.check_handoff(
                &root_overlay.lowers,
                &device.lowers,
                device.baseline_lower.as_deref(),
                device.apply_target.as_deref(),
                &device.lower_mutability,
            ) {
                return failed_to_start(format!("validate owned workspace handoff: {error:#}"));
            }
        }
        let mut runner = RunnerSpec {
            guest_idle: self.guest_idle,
            disable_proactive_compaction: self.disable_proactive_compaction,
            idle_offload_minimum: self.idle_offload_minimum,
            features: self.features.clone(),
            vsock_ports: self.vsock_ports.clone(),
            control_ready: self.control_ready.clone(),
            cpu_qos: spec.runtime.cpu_qos,
            #[cfg(target_os = "linux")]
            cpu_group: cpu_group.as_ref().map(|group| group.binding()),
            run_id: spec.run_id.to_string(),
            setup_attestation: attestation.path().to_path_buf(),
            root: root_overlay,
            workspace,
            workspace_target: workspace_target.clone(),
            guest,
            warm_root: root_gate.is_some(),
            cpus: self.settings.cpus as u8,
            memory_mib,
            ram_dedup: self.settings.ram_dedup,
            private_ram: self.private_ram
                || cfg!(target_os = "linux")
                    && self.settings.ram_dedup
                    && self.settings.ram_backing.is_none(),
            ram_pager: RamPager::from_settings(&self.settings),
            firmware_path: self.firmware_path.clone(),
            checkpoint,
            restore: None,
        };
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(restore) = &self.restore {
            match host_authority_paths(&spec.metadata, &restore.guest.env) {
                Ok(paths) => authority_paths.extend(paths),
                Err(error) => {
                    return failed_to_start(format!(
                        "restore host authority exclusions: {error:#}"
                    ));
                }
            }
            if let Err(error) = apply_restore(&mut runner, restore, context) {
                return failed_to_start(format!("restore launch contract: {error:#}"));
            }
        }
        if let Err(error) = hide_host_authority(
            &mut runner.root,
            runner.workspace.as_mut(),
            runner.workspace_target.as_deref(),
            &authority_paths,
        ) {
            return failed_to_start(format!("hide host authority: {error:#}"));
        }
        if let Err(error) = runner.validate_warm_root() {
            return failed_to_start(error.to_string());
        }
        if runner.warm_root && runner.root.lowers.last() != Some(&root) {
            return failed_to_start(
                "warm root must use the executor's private projection store".into(),
            );
        }
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        if let Some(binding) = &mut runner.checkpoint
            && binding.filesystem_pool.is_some()
        {
            binding.readonly_lowers = match super::checkpoint::native::capture_lower_bindings(
                &runner.root,
                runner.workspace.as_ref(),
            ) {
                Ok(bindings) => bindings,
                Err(error) => {
                    return failed_to_start(format!("bind native lower slots: {error:#}"));
                }
            };
            binding.private_roots = match super::checkpoint::native::capture_private_bindings(
                &runner.root,
                runner.workspace.as_ref(),
            ) {
                Ok(bindings) => bindings,
                Err(error) => {
                    return failed_to_start(format!("bind native private slots: {error:#}"));
                }
            };
        }
        crate::util::startup_mark_run("vm.spec_write_begin", spec.run_id.as_str());
        // This private launch message is consumed only by the child spawned below.
        // It is not recovery metadata: complete the write, without disk sync.
        let runner_file = (|| -> anyhow::Result<_> {
            use std::io::Write;
            let contents = serde_json::to_vec(&runner)?;
            let mut file = tempfile::NamedTempFile::new_in(temporary.path())?;
            file.write_all(&contents)?;
            Ok(file)
        })();
        let runner_file = match runner_file {
            Ok(file) => file,
            Err(error) => return failed_to_start(error.to_string()),
        };
        let runner_path = runner_file.path();
        crate::util::startup_mark_run("vm.spec_write_ready", spec.run_id.as_str());
        let mut ipc_span = crate::startup_profile::Span::start("vm.runner_ipc");
        let mut ipc_phase = crate::startup_profile::Span::start("vm.ipc.network_take");
        let mut vm_network = match context.take_vm_network() {
            Ok(network) => network,
            Err(error) => {
                return failed_to_start(error.to_string());
            }
        };
        if vm_network_enabled && vm_network.is_none() {
            return failed_to_start("pVisor VM network attachment is missing".into());
        }
        ipc_phase.success(None);
        drop(ipc_phase);
        let mut ipc_phase = crate::startup_profile::Span::start("vm.ipc.ram_fd");
        let ram_runner = match runner_fd(ram_backing.file.as_raw_fd()) {
            Ok(fd) => fd,
            Err(error) => {
                return failed_to_start(format!("duplicate RAM backing descriptor: {error}"));
            }
        };
        ipc_phase.success(None);
        drop(ipc_phase);
        let mut ipc_phase = crate::startup_profile::Span::start("vm.ipc.control_socket");
        let control_pair = (|| {
            let (host, runner) = std::os::unix::net::UnixStream::pair()?;
            host.set_nonblocking(true)?;
            let runner = runner_fd(runner.as_raw_fd())?;
            Ok::<_, std::io::Error>((tokio::net::UnixStream::from_std(host)?, runner))
        })();
        let (control_host, control_runner) = match control_pair {
            Ok(pair) => pair,
            Err(error) => return failed_to_start(format!("create VM control socket: {error}")),
        };
        ipc_phase.success(None);
        drop(ipc_phase);
        let mut ipc_phase = crate::startup_profile::Span::start("vm.ipc.idle_network_fds");
        let idle_pair = if self.guest_idle {
            match std::os::unix::net::UnixStream::pair().and_then(|(host, runner)| {
                host.set_nonblocking(true)?;
                Ok((
                    tokio::net::UnixStream::from_std(host)?,
                    runner_fd(runner.as_raw_fd())?,
                ))
            }) {
                Ok(pair) => Some(pair),
                Err(error) => return failed_to_start(format!("create idle channel: {error}")),
            }
        } else {
            None
        };
        let idle_source_fd = idle_pair.as_ref().map(|(_, fd)| fd.as_raw_fd());
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let raw_ready_pair = self
            .restore
            .as_ref()
            .filter(|restore| restore._ram_owner.has_preparation_cache())
            .and_then(|_| {
                let pair = std::os::unix::net::UnixStream::pair().and_then(|(host, runner)| {
                    host.set_nonblocking(true)?;
                    Ok((
                        tokio::net::UnixStream::from_std(host)?,
                        runner_fd(runner.as_raw_fd())?,
                    ))
                });
                match pair {
                    Ok(pair) => Some(pair),
                    Err(error) => {
                        tracing::warn!(%error, "skip raw RAM ready notification");
                        None
                    }
                }
            });
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let raw_ready_pair: Option<(tokio::net::UnixStream, OwnedFd)> = None;
        let raw_ready_source_fd = raw_ready_pair.as_ref().map(|(_, fd)| fd.as_raw_fd());

        let network_runner = match vm_network
            .as_ref()
            .map(|network| runner_fd(network.guest_stream().as_raw_fd()))
            .transpose()
        {
            Ok(fd) => fd,
            Err(error) => return failed_to_start(format!("duplicate VM network socket: {error}")),
        };
        ipc_phase.success(None);
        drop(ipc_phase);
        ipc_span.success(None);
        drop(ipc_span);
        let mut command_span = crate::startup_profile::Span::start("vm.runner_command");
        let mut command = Command::new(executable);
        command
            .env(RUNNER_SPEC_ENV, runner_path)
            .env(CONTROL_FD_ENV, CONTROL_CHILD_FD.to_string())
            .env(RAM_FD_ENV, RAM_CHILD_FD.to_string())
            .stdin(stdio(invocation.stdin))
            .stdout(stdio(invocation.stdout))
            .stderr(stdio(invocation.stderr))
            .kill_on_drop(true)
            .process_group(0);
        configure_prepared_rootfs_flush_environment(
            &mut command,
            self,
            &runner,
            env::os(READONLY_FLUSH_ENV).as_deref(),
        );
        // Policy is carried in RunnerSpec, never inherited as an alias.
        command.env_remove(POOL_ENV);
        let diagnostic_runner =
            crate::diagnostics::runner_output().and_then(|file| runner_fd(file.as_raw_fd()).ok());
        let diagnostic_source_fd = diagnostic_runner.as_ref().map(AsRawFd::as_raw_fd);
        if diagnostic_source_fd.is_some() {
            command.env(crate::diagnostics::INHERITED_LOG_ENV, "201");
        } else {
            command.env_remove(crate::diagnostics::INHERITED_LOG_ENV);
        }
        if idle_source_fd.is_some() {
            command.env(IDLE_FD_ENV, IDLE_CHILD_FD.to_string());
        } else {
            command.env_remove(IDLE_FD_ENV);
        }
        command.env_remove(RAW_READY_FD_ENV);
        if raw_ready_source_fd.is_some() {
            command.env(RAW_READY_FD_ENV, RAW_READY_CHILD_FD.to_string());
        }
        let control_source_fd = control_runner.as_raw_fd();
        let ram_source_fd = ram_runner.as_raw_fd();
        let root_gate_source_fd = root_gate.as_ref().map(AsRawFd::as_raw_fd);
        unsafe {
            command.pre_exec(move || {
                if let Some(fd) = diagnostic_source_fd
                    && libc::dup2(fd, crate::diagnostics::INHERITED_LOG_FD) < 0
                {
                    // Logging cannot prevent execution. Ensure the child cannot
                    // mistake an unrelated descriptor for diagnostic output.
                    libc::close(crate::diagnostics::INHERITED_LOG_FD);
                }
                if let Some(fd) = idle_source_fd
                    && libc::dup2(fd, IDLE_CHILD_FD) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(fd) = raw_ready_source_fd
                    && libc::dup2(fd, RAW_READY_CHILD_FD) < 0
                {
                    // Never leave the advertised descriptor unbound: the
                    // runner could otherwise reuse that number for another FD.
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(control_source_fd, CONTROL_CHILD_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(ram_source_fd, RAM_CHILD_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(fd) = root_gate_source_fd
                    && libc::dup2(fd, ROOT_GATE_CHILD_FD) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        if let Some(network) = &network_runner {
            let source_fd = network.as_raw_fd();
            command.env(NETWORK_FD_ENV, NETWORK_CHILD_FD.to_string());
            // The socketpair has CLOEXEC. Duplicate it to one fixed inherited
            // descriptor after fork and before exec; the JSON runner spec never
            // contains a process-local FD number.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(source_fd, NETWORK_CHILD_FD) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        // The vendored workaround sleeps before every KVM_RUN. Retain protection
        // where the upstream fix is not known from the release, or release
        // detection fails. Vendor backports/reverts can differ: the explicit
        // diagnostic override still takes precedence.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if needs_krun_enomem_workaround() {
            command.env(env::runner::ENOMEM_WORKAROUND_ENV, "1");
        } else {
            command.env_remove(env::runner::ENOMEM_WORKAROUND_ENV);
        }

        scrub_runner_loader_environment(&mut command);
        command_span.success(None);
        drop(command_span);
        crate::util::startup_mark_run("vm.spawn_begin", spec.run_id.as_str());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return failed_to_start(error.to_string());
            }
        };
        crate::util::startup_mark_run("vm.spawn_returned", spec.run_id.as_str());
        drop(diagnostic_runner);
        drop(control_runner);
        drop(ram_runner);
        drop(network_runner);
        drop(root_gate);
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some((mut host, runner_fd)) = raw_ready_pair {
            drop(runner_fd);
            let owner = std::sync::Arc::downgrade(&self.restore.as_ref().unwrap()._ram_owner);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut byte = [0u8; 1];
                if matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        host.read_exact(&mut byte)
                    )
                    .await,
                    Ok(Ok(_))
                ) && byte == [1]
                    && let Some(owner) = owner.upgrade()
                {
                    owner.restored_ready();
                }
            });
        }

        let process_group = child.id();
        // VMM setup configures a terminal inherited on stdout/stderr even with
        // closed stdin. Give its process group the terminal independently of
        // guest input ownership; otherwise tcsetattr can stop it with SIGTTOU.
        // This copy is only a handoff request: command stdin stays unchanged.
        let mut terminal_invocation = invocation.clone();
        if context.vm_inputs().stage_stdio.is_some()
            && [
                (invocation.stdout, libc::STDOUT_FILENO),
                (invocation.stderr, libc::STDERR_FILENO),
            ]
            .into_iter()
            .any(|(mode, fd)| {
                mode == pvisor_core::StdioMode::Inherit && unsafe { libc::isatty(fd) } == 1
            })
        {
            terminal_invocation.stdin = pvisor_core::StdioMode::Inherit;
        }
        let _foreground = match crate::executor::process::ForegroundProcessGroup::give_to(
            &child,
            &terminal_invocation,
        ) {
            Ok(foreground) => foreground,
            Err(error) => {
                crate::execution_context::lifecycle::terminate_process_tree(
                    &mut child,
                    process_group,
                    spec.runtime.termination_grace_ms,
                )
                .await;
                return failed_to_start(format!("failed to give terminal to VM runner: {error}"));
            }
        };
        let stdout_task = child.stdout.take().map(|stdout| {
            let limit = spec.runtime.max_output_bytes;
            tokio::spawn(async move { read_limited(stdout, limit).await })
        });
        let stderr_task = child.stderr.take().map(|stderr| {
            let limit = spec.runtime.max_output_bytes;
            tokio::spawn(async move { read_limited(stderr, limit).await })
        });
        #[cfg(target_os = "linux")]
        if let Some(pid) = child.id() {
            context.vm_control.track_native_process(
                pid,
                (!self.settings.cold_pager_requested()
                    && !self.private_ram
                    && !(self.settings.ram_dedup && self.settings.ram_backing.is_none()))
                .then_some(&ram_backing.file),
            );
        }
        #[cfg(feature = "gateway")]
        context.vm_control.set_automatic_offload_supported(
            !runner.private_ram && !runner.ram_pager.requested() && runner.restore.is_none(),
        );
        context
            .vm_control
            .attach_with_checkpoint(control_host, ram_backing, runner.checkpoint.clone())
            .await;
        if let Some((host, _)) = idle_pair {
            context
                .vm_control
                .idle
                .attach(
                    host,
                    context.execution().cancellation(),
                    context.events.clone(),
                )
                .await;
        }
        context.execution().ready().await;

        crate::util::startup_mark_run("vm.wait_begin", spec.run_id.as_str());
        #[cfg(target_os = "linux")]
        let mut final_cpu = None;
        #[cfg(not(target_os = "linux"))]
        let final_cpu = None;
        #[cfg(target_os = "linux")]
        let cpu_exit = if self.observe_cpu {
            match context.vm_control.cpu_exit_observer() {
                Ok(observer) => Some(observer),
                Err(error) => {
                    final_cpu = Some(pvisor_core::cpu::TerminalCpuUsage::unavailable(format!(
                        "{error:#}"
                    )));
                    None
                }
            }
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let mut unreaped = false;
        #[cfg(target_os = "linux")]
        let mut end = if let Some(observer) = &cpu_exit {
            context
                .wait_exit(
                    async {
                        match observer.ready().await {
                            Ok(status) => {
                                unreaped = true;
                                Ok(status)
                            }
                            Err(error) => {
                                final_cpu = Some(pvisor_core::cpu::TerminalCpuUsage::unavailable(
                                    format!("{error:#}"),
                                ));
                                child.wait().await
                            }
                        }
                    },
                    spec.runtime.timeout_ms,
                )
                .await
        } else {
            context
                .wait_child(&mut child, spec.runtime.timeout_ms)
                .await
        };
        #[cfg(target_os = "linux")]
        if unreaped {
            // Exit wins before the blocking probe. A deadline during final
            // observation cannot reclassify an already exited VM.
            final_cpu = Some(cpu_exit.as_ref().unwrap().sample().await);
            let waited = child.wait().await;
            end = match (&end, waited) {
                (End::Exited(Ok(observed)), Ok(reaped)) if observed != &reaped => {
                    End::Exited(Err(std::io::Error::other(
                        "native exit observation differs from authoritative reap",
                    )))
                }
                (_, waited) => End::Exited(waited),
            };
        }
        #[cfg(not(target_os = "linux"))]
        let end = context
            .wait_child(&mut child, spec.runtime.timeout_ms)
            .await;
        crate::util::startup_mark_run("vm.wait_done", spec.run_id.as_str());
        if matches!(end, End::Cancelled | End::Deadline) {
            #[cfg(target_os = "linux")]
            if let Some(observer) = &cpu_exit {
                final_cpu = Some(
                    observer
                        .terminate(process_group, spec.runtime.termination_grace_ms)
                        .await,
                );
            }
            crate::execution_context::lifecycle::terminate_process_tree(
                &mut child,
                process_group,
                spec.runtime.termination_grace_ms,
            )
            .await;
        }
        let suspension = context.vm_control.detach().await;
        let transport_stdout = join_capture(stdout_task).await;
        let transport_stderr = join_capture(stderr_task).await;
        crate::util::startup_mark_run("vm.transport_drained", spec.run_id.as_str());
        let mut output = ProcessOutput::default();
        if let Some(captured) = transport_stdout {
            output.stdout = Some(captured.text);
            output.stdout_truncated = captured.truncated;
        }
        if let Some(captured) = transport_stderr {
            output.stderr = Some(captured.text);
            output.stderr_truncated = captured.truncated;
        }
        // Signals/cancellation can interrupt between configuring the VMM and
        // entering it. Without a normal runner exit we leave enforcement unknown.
        let runner_exited = matches!(&end, End::Exited(Ok(status)) if status.code().is_some_and(|code| code != 125));
        let (mut state, mut exit_code, mut failure) = match end {
            End::Cancelled => (RunState::Cancelled, None, None),
            End::Deadline => (
                RunState::Failed,
                None,
                Some(RunFailure {
                    kind: RunFailureKind::DeadlineExceeded,
                    message: "libkrun guest exceeded the transport watchdog".into(),
                    retryable: false,
                }),
            ),
            End::Exited(Ok(status))
                if status.code() == Some(SUSPEND_EXIT_CODE) && suspension.is_some() =>
            {
                (RunState::Hibernated, None, None)
            }
            End::Exited(Ok(status)) => guest_exit_outcome(status),
            End::Exited(Err(error)) => (
                RunState::Failed,
                None,
                Some(RunFailure {
                    kind: RunFailureKind::Infrastructure,
                    message: error.to_string(),
                    retryable: true,
                }),
            ),
        };
        // The trusted runner writes only after all VMM devices and confinement
        // controls install successfully. Failed entry clears the receipt.
        let mut executor_observations = ExecutorObservations {
            cpu_usage: final_cpu,
            ..Default::default()
        };
        let receipt = std::fs::read(attestation.path()).unwrap_or_default();
        #[cfg(target_os = "linux")]
        let qos = runner.cpu_qos.and_then(|class| {
            serde_json::from_slice::<pvisor_core::CpuQosObservation>(&receipt)
                .ok()
                .filter(|observation| {
                    super::cpu_qos::valid(observation, class, runner.cpu_group.as_ref())
                })
        });
        #[cfg(not(target_os = "linux"))]
        let qos: Option<pvisor_core::CpuQosObservation> = None;
        let receipt_valid = if runner.cpu_qos.is_some() {
            qos.is_some()
        } else {
            receipt == b"pvisor-vmm-installed-v1\n"
        };
        if runner_exited
            && runner.cpu_qos.is_some()
            && !receipt_valid
            && matches!(state, RunState::Completed | RunState::Hibernated)
        {
            state = RunState::Failed;
            exit_code = None;
            failure = Some(RunFailure {
                kind: RunFailureKind::Infrastructure,
                message: "native runner supplied no valid CPU QoS evidence".into(),
                retryable: false,
            });
        }
        if runner_exited && receipt_valid {
            executor_observations.cpu_qos = qos;
            executor_observations.origin = pvisor_core::event::Origin::Backend;
            executor_observations.enforcement = CapabilityEnforcementEvidence::default()
                .enforced(
                    CapabilityDimension::FilesystemRead,
                    "libkrun-configured-root-device",
                )
                .enforced(
                    CapabilityDimension::FilesystemWrite,
                    "libkrun-configured-overlay-device",
                );
            if vm_network
                .as_ref()
                .is_some_and(|network| network.is_enforcing())
            {
                executor_observations.enforcement = executor_observations.enforcement.enforced(
                    CapabilityDimension::Network,
                    "vm-smoltcp-installed-net-device",
                );
            }
        }
        let mut warnings = Vec::new();
        if let Some(network) = vm_network.take()
            && let Err(error) = network.shutdown()
        {
            tracing::warn!(%error, "failed to stop VM smoltcp backend");
            warnings.push(format!("failed to stop VM smoltcp backend: {error:#}"));
        }
        crate::util::startup_mark_run("vm.output_ready", spec.run_id.as_str());
        ExecutorOutput {
            executor_observations,

            state,

            exit_code,
            failure,
            output,
            value: if state == RunState::Hibernated {
                suspension.map(|receipt| {
                    serde_json::to_value(receipt).expect("validated suspension receipt")
                })
            } else {
                None
            },
            metrics: BTreeMap::from([(
                "resource.vm_memory_bytes".into(),
                f64::from(runner.memory_mib) * 1024.0 * 1024.0,
            )]),
            artifacts: Vec::new(),
            event_stream_ref: None,
            warnings,
        }
    }
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn apply_restore(
    runner: &mut RunnerSpec,
    restore: &super::checkpoint::PreparedRestore,
    context: &ExecutionContext,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        runner.cpu_qos == restore.cpu_qos,
        "restore CPU QoS differs from captured class"
    );
    anyhow::ensure!(
        runner.guest.network.is_none() && context.drivers.is_some(),
        "restore requires a durable no-network Execution"
    );
    anyhow::ensure!(
        context.execution_id().as_str() != restore.checkpoint.source_execution_id,
        "restore must use a new Execution identity"
    );
    anyhow::ensure!(
        context.spec().run_id.as_str() == restore.checkpoint.source_run_id
            || context.spec().parent_run_id.as_ref().map(|id| id.as_str())
                == Some(restore.checkpoint.source_run_id.as_str()),
        "restore parent Run must match the captured source"
    );
    let mut expected_guest = runner.guest.clone();
    let mut saved_guest = restore.guest.clone();
    for key in [
        "PVISOR_RUN_ID",
        "PVISOR_STORAGE",
        "PVISOR_OVERLAY_STAGE",
        "PVISOR_OVERLAY_UPPER",
        "PVISOR_OVERLAY_TARGET",
        "PVISOR_OVERLAY_ID",
    ] {
        expected_guest.env.remove(key);
        saved_guest.env.remove(key);
    }
    anyhow::ensure!(
        expected_guest.argv == saved_guest.argv,
        "restore command differs from captured command"
    );
    anyhow::ensure!(
        expected_guest.cwd == saved_guest.cwd && expected_guest.workspace == saved_guest.workspace,
        "restore guest paths differ from captured paths"
    );
    anyhow::ensure!(
        expected_guest.limits == saved_guest.limits,
        "restore resource limits differ from captured limits"
    );
    anyhow::ensure!(
        expected_guest.agent == saved_guest.agent,
        "restore guest agent differs from captured agent"
    );
    anyhow::ensure!(
        serde_json::to_value(&expected_guest.temporary_filesystem)?
            == serde_json::to_value(&saved_guest.temporary_filesystem)?,
        "restore temporary filesystem differs from captured configuration"
    );
    let changed_keys = expected_guest
        .env
        .keys()
        .chain(saved_guest.env.keys())
        .filter(|key| expected_guest.env.get(*key) != saved_guest.env.get(*key))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    anyhow::ensure!(
        changed_keys.is_empty(),
        "restore projected environment differs at keys: {changed_keys:?}"
    );
    let mut root = restore.root.clone();
    let mut workspace = restore.workspace.clone();
    anyhow::ensure!(
        root.access_policy.same_rules(&runner.root.access_policy),
        "restored root authorization rules changed"
    );
    root.access_policy = runner.root.access_policy.clone();
    if let Some(workspace) = &mut workspace {
        let current = runner
            .workspace
            .as_ref()
            .context("restored workspace projection missing")?;
        anyhow::ensure!(
            workspace.access_policy.same_rules(&current.access_policy),
            "restored workspace authorization rules changed"
        );
        workspace.access_policy = current.access_policy.clone();
    }
    runner.root = root;
    runner.workspace = workspace;
    runner.workspace_target = restore.workspace_target.clone();
    runner.guest = restore.guest.clone();
    runner.restore = Some(restore.launch.clone());
    Ok(())
}

fn write_control_reply(
    control: &mut std::os::unix::net::UnixStream,
    reply: &super::control::ControlReply,
) -> anyhow::Result<()> {
    use std::io::Write;
    let response = serde_json::to_vec(reply)?;
    anyhow::ensure!(
        response.len() <= super::control::MAX_FRAME,
        "VM control response too large"
    );
    control.write_all(&(response.len() as u32).to_be_bytes())?;
    control.write_all(&response)?;
    Ok(())
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64")
))]
fn capture_checkpoint(
    spec: &RunnerSpec,
    handle: &pvisor_vm::api::VmmHandle,
    control: &mut std::os::unix::net::UnixStream,
    request: super::checkpoint::CaptureRequest,
) -> super::control::ControlReply {
    use pvisor_core::operation::{OperationKind, VmState};
    use std::io::Read;
    let operation = request.operation;
    let suspend = matches!(operation, OperationKind::RunSuspend { .. });
    if !suspend && handle.is_paused().ok() == Some(true) {
        return super::control::ControlReply {
            idle_epoch: None,
            state: Some(VmState::Paused),
            memory: None,
            error: Some("checkpoint requires a running source VM".into()),
            checkpoint: None,
            capture: None,
        };
    }
    let result = (|| -> Result<_, String> {
        operation.validate().map_err(|e| e.to_string())?;
        super::checkpoint::native::require_persistent_stages(&spec.root, spec.workspace.as_ref())
            .map_err(|e| format!("{e:#}"))?;
        if spec.ram_pager.requested() {
            return Err(
                "CAPABILITY_UNSUPPORTED: snapshot capture is incompatible with the cold pager"
                    .into(),
            );
        }
        let (OperationKind::RunCheckpoint { ram_storage, .. }
        | OperationKind::RunSuspend { ram_storage, .. }) = operation
        else {
            return Err("invalid snapshot operation".into());
        };
        let binding = spec
            .checkpoint
            .as_ref()
            .ok_or("CAPABILITY_UNSUPPORTED: Session has no durable full-device capture binding")?;
        if spec.guest.network.is_some() {
            return Err("CAPABILITY_UNSUPPORTED: network device capture is unavailable".into());
        }
        let capture = |vm: &mut pvisor_vm::api::FrozenMachine<'_>| {
            // Entering this closure proves the device workers and CPUs are
            // frozen. Keep this boundary separate from native capture I/O.
            crate::util::startup_mark_run("checkpoint.native_capture_begin", &binding.run_id);
            let ready = super::checkpoint::native::capture(
                spec,
                vm,
                &request.directory,
                ram_storage,
                request.ram_delta.as_ref(),
                &request.filesystem_reuse,
            )
            .map_err(|e| format!("{e:#}"))?;
            crate::util::startup_mark_run("checkpoint.native_capture_ready", &binding.run_id);
            write_control_reply(
                control,
                &super::control::ControlReply {
                    idle_epoch: None,
                    state: Some(VmState::Paused),
                    memory: None,
                    error: None,
                    checkpoint: None,
                    capture: Some(ready),
                },
            )
            .unwrap_or_else(|error| {
                eprintln!("checkpoint supervisor disconnected while frozen: {error}");
                std::process::exit(1);
            });
            let mut length = [0; 4];
            control.read_exact(&mut length).unwrap_or_else(|error| {
                eprintln!("checkpoint supervisor disconnected while frozen: {error}");
                std::process::exit(1);
            });
            let length = u32::from_be_bytes(length) as usize;
            if length > super::control::MAX_FRAME {
                std::process::exit(1);
            }
            let mut bytes = vec![0; length];
            control
                .read_exact(&mut bytes)
                .unwrap_or_else(|_| std::process::exit(1));
            let commit: super::checkpoint::CommitReply =
                serde_json::from_slice(&bytes).unwrap_or_else(|_| std::process::exit(1));
            crate::util::startup_mark_run("checkpoint.commit_received", &binding.run_id);
            match (commit.checkpoint, commit.error) {
                (Some(checkpoint), None) => {
                    checkpoint
                        .validate()
                        .unwrap_or_else(|_| std::process::exit(1));
                    if checkpoint.store != binding.store
                        || checkpoint.source_run_id != binding.run_id
                        || checkpoint.source_execution_id != binding.execution_id
                        || checkpoint.ram_storage != ram_storage
                    {
                        std::process::exit(1);
                    }
                    if suspend {
                        // Acknowledgement proves sealing, not exit. The parent
                        // reaps this runner before reporting Hibernated.
                        write_control_reply(
                            control,
                            &super::control::ControlReply {
                                idle_epoch: None,
                                state: Some(VmState::Paused),
                                memory: None,
                                error: None,
                                checkpoint: Some(checkpoint),
                                capture: None,
                            },
                        )
                        .unwrap_or_else(|_| std::process::exit(1));
                        crate::util::startup_mark_run(
                            "checkpoint.suspend_ack_sent",
                            &binding.run_id,
                        );
                        // Exit inside the frozen closure: no device/vCPU thaw
                        // and no guest instruction after the sealed point.
                        std::process::exit(SUSPEND_EXIT_CODE);
                    }
                    Ok(checkpoint)
                }
                (None, Some(error)) => Err(format!("host checkpoint publication failed: {error}")),
                _ => std::process::exit(1),
            }
        };
        crate::util::startup_mark_run("checkpoint.freeze_begin", &binding.run_id);
        if suspend {
            handle.with_snapshot_frozen(std::time::Duration::from_secs(30), capture)
        } else {
            handle.with_snapshot_quiesced(std::time::Duration::from_secs(30), capture)
        }
    })();
    match result {
        Ok(checkpoint) => super::control::ControlReply {
            idle_epoch: None,
            state: Some(VmState::Running),
            memory: None,
            error: None,
            checkpoint: Some(checkpoint),
            capture: None,
        },
        Err(error) => super::control::ControlReply {
            idle_epoch: None,
            // Only a healthy resumed source is a recoverable rejection. A
            // partial freeze/resume failure stays parked and terminates it.
            state: (!suspend)
                .then(|| {
                    handle
                        .is_paused()
                        .ok()
                        .filter(|paused| !paused)
                        .map(|_| VmState::Running)
                })
                .flatten(),
            memory: None,
            error: Some(error),
            checkpoint: None,
            capture: None,
        },
    }
}

fn guest_exit_outcome(
    status: std::process::ExitStatus,
) -> (RunState, Option<i32>, Option<RunFailure>) {
    if status.code().is_some() {
        return crate::executor::exit_outcome(status);
    }
    (
        RunState::Failed,
        None,
        Some(RunFailure {
            kind: RunFailureKind::Infrastructure,
            message: format!("libkrun runner exited with {status}"),
            retryable: false,
        }),
    )
}

/// Dispatch image access, the Linux CPU QoS anchor, restore-RAM watchdog/server,
/// and pvisor-vm runner modes before Tokio, threads, or CLI argument parsing.
/// Returns `true` when the current process was consumed by an internal mode.
pub fn run_internal_if_requested() -> anyhow::Result<bool> {
    if crate::image::cache::run_image_access_internal()? {
        return Ok(true);
    }
    #[cfg(target_os = "linux")]
    if super::cpu_qos::run_anchor_if_requested()? {
        return Ok(true);
    }
    if let Some(path) = env::os(RESTORE_RAM_WATCHDOG_ENV) {
        crate::environment_snapshot::watch_mount(Path::new(&path))?;
        return Ok(true);
    }
    if let Some(path) = env::os(RESTORE_RAM_SERVER_ENV) {
        crate::environment_snapshot::serve_ram(Path::new(&path))?;
        return Ok(true);
    }
    if let Some(path) = env::os(RUNNER_SPEC_ENV) {
        crate::util::startup_mark("runner.spec_read_begin");
        let spec: RunnerSpec = serde_json::from_slice(&std::fs::read(&path)?)?;
        crate::util::startup_mark_run("runner.spec_read_ready", &spec.run_id);
        run_runner(spec)?;
        return Ok(true);
    }
    Ok(false)
}

fn run_runner(spec: RunnerSpec) -> anyhow::Result<()> {
    spec.features.validate(crate::RunExecutorKind::Vm)?;
    spec.validate_ram()?;
    spec.validate_warm_root()?;
    let mut lower_span = crate::startup_profile::Span::start("runner.attach_lazy_lowers");
    let _direct_lowers = crate::image::cache::attach_runner_lowers(
        spec.root.lowers.iter().chain(
            spec.workspace
                .iter()
                .flat_map(|workspace| workspace.lowers.iter()),
        ),
    )?;
    lower_span.success(None);
    drop(lower_span);
    let mut baseline_span = crate::startup_profile::Span::start("runner.lease_baselines");
    // Acquire before Landlock and hold until the VM has stopped. Copy restores
    // use ordinary fingerprints; the original generation is no longer leased.
    let baseline_owners = if spec.restore.is_none() {
        std::iter::once(&spec.root)
            .chain(spec.workspace.iter())
            .map(lease_overlay_baseline)
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        vec![]
    };
    let baseline_indexes = baseline_owners
        .iter()
        .map(|owner| {
            owner.as_ref().and_then(|base| {
                Some(base.content_index()).map(|(file, sha256)| {
                    pvisor_vm::api::BaselineContentIndex {
                        root: base.root(),
                        file,
                        sha256,
                    }
                })
            })
        })
        .collect::<Vec<_>>();
    baseline_span.success(None);
    drop(baseline_span);
    #[cfg(target_os = "linux")]
    let _cpu_qos = spec
        .cpu_qos
        .map(|class| super::cpu_qos::apply(class, spec.cpu_group.as_ref()))
        .transpose()?;
    #[cfg(not(target_os = "linux"))]
    anyhow::ensure!(spec.cpu_qos.is_none(), "CPU QoS requires a Linux VM runner");
    let attestation = std::fs::OpenOptions::new()
        .write(true)
        .open(&spec.setup_attestation)?;
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    let restore = if spec.restore.is_some() {
        let ram = env::required_unicode(RAM_FD_ENV)?.parse::<RawFd>()?;
        anyhow::ensure!(ram == RAM_CHILD_FD, "invalid restore RAM descriptor");
        if unsafe { libc::fcntl(ram, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Some(super::checkpoint::native::machine_restore(&spec, unsafe {
            std::fs::File::from_raw_fd(ram)
        })?)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    {
        let mut read_only = spec.root.lowers.clone();
        read_only.extend(_direct_lowers.read_only.iter().cloned());
        read_only.extend(
            baseline_indexes
                .iter()
                .flatten()
                .map(|index| index.file.clone()),
        );
        let mut read_write = vec![spec.root.upper.clone()];
        read_write.extend(_direct_lowers.read_write.iter().cloned());
        if spec.warm_root {
            read_write.extend(spec.root.lowers.last().cloned());
        }
        read_write.extend(spec.root.work.iter().cloned());
        read_write.extend(spec.root.preimages.iter().cloned());
        // Published sockets have their own private directory; grant only those
        // parents rather than the embedder's entire control/state directory.
        read_write.extend(
            spec.vsock_ports
                .values()
                .chain(spec.control_ready.iter())
                .filter_map(|path| path.parent().map(Path::to_owned)),
        );
        if let Some(binding) = &spec.checkpoint {
            read_write.push(binding.store.clone());
        }
        if let Some(workspace) = &spec.workspace {
            read_only.extend(workspace.lowers.iter().cloned());
            read_write.push(workspace.upper.clone());
            read_write.extend(workspace.work.iter().cloned());
            read_write.extend(workspace.preimages.iter().cloned());
        }
        // Only explicitly opted-in runners may open the host-authorized fault
        // device. Landlock does not replace its administrator-granted ACL.
        if spec.ram_pager.requested() && Path::new("/dev/userfaultfd").exists() {
            read_write.push(PathBuf::from("/dev/userfaultfd"));
        }
        read_only.extend(firmware_read_only_paths(spec.firmware_path.as_deref()));
        let mut sandbox = crate::startup_profile::Span::start("runner.sandbox");
        crate::executor::sandbox::restrict_krun_runner(read_only, read_write, None)?;
        sandbox.success(None);
    }
    run_linked_krun(
        spec,
        attestation,
        &baseline_indexes,
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        restore,
    )
}

fn validate_prepared_rootfs_device(
    store: &Path,
    rootfs: &Path,
    view: &OverlayDeviceSpec,
    root_device: bool,
) -> anyhow::Result<()> {
    for lower in &view.lowers {
        let lower = lower.canonicalize()?;
        if root_device && lower == rootfs {
            continue;
        }
        anyhow::ensure!(
            !lower.starts_with(store) && !store.starts_with(&lower),
            "prepared rootfs store overlaps a guest lower: {}",
            lower.display()
        );
    }
    for path in std::iter::once(&view.upper)
        .chain(view.work.iter())
        .chain(view.preimages.iter())
        .chain(view.apply_target.iter())
        .filter(|path| !path.as_os_str().is_empty())
    {
        let path = crate::session_service::paths::fork_stage_candidate(path)?;
        anyhow::ensure!(
            !path.starts_with(store) && !store.starts_with(&path),
            "prepared rootfs store overlaps a writable guest path: {}",
            path.display()
        );
    }
    Ok(())
}

fn lease_overlay_baseline(
    overlay: &OverlayDeviceSpec,
) -> anyhow::Result<Option<crate::environment_snapshot::SnapshotBase>> {
    let Some(root) = overlay
        .baseline_lower
        .as_ref()
        .or_else(|| overlay.lowers.last())
    else {
        return Ok(None);
    };
    let root = root.canonicalize()?;
    let Some(base) = crate::environment_snapshot::SnapshotBase::lease_root(&root)? else {
        return Ok(None);
    };
    for mutable in std::iter::once(&overlay.upper)
        .chain(overlay.work.iter())
        .chain(overlay.preimages.iter())
        .chain(overlay.apply_target.iter())
    {
        let mutable = mutable.canonicalize()?;
        if root.starts_with(&mutable) || mutable.starts_with(&root) {
            return Ok(None);
        }
    }
    Ok(Some(base))
}

fn run_linked_krun(
    spec: RunnerSpec,
    mut attestation: std::fs::File,
    baseline_indexes: &[Option<pvisor_vm::api::BaselineContentIndex>],
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    mut restore: Option<pvisor_vm::api::MachineRestore>,
) -> anyhow::Result<()> {
    use std::io::Write;
    if std::env::var_os("PVISOR_KRUN_LOG").is_some() {
        pvisor_vm::api::VmPlatform::init_logging("trace");
    }
    let mut guest = spec.guest.clone();
    // Host profiling also instruments PID 1 when ordinary environment projection
    // omits host variables. This diagnostic bit carries no guest authority.
    if std::env::var("PVISOR_STARTUP_PROFILE").as_deref() == Ok("1") {
        guest
            .env
            .insert("PVISOR_STARTUP_PROFILE".into(), "1".into());
    }
    // Virtio-console port names arrive asynchronously. Tell PID 1 which
    // non-terminal streams must be ready before it launches the workload.
    guest.stdio_ports = Some(std::array::from_fn(|fd| {
        // SAFETY: isatty only queries this runner's standard descriptor.
        unsafe { libc::isatty(fd as libc::c_int) != 1 }
    }));
    crate::util::startup_mark_run("runner.context_begin", &spec.run_id);
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    let mut vm = if let Some(restore) = restore.take() {
        pvisor_vm::api::VmBuilder::from_restore(
            pvisor_vm::api::VmConfig {
                cpus: spec.cpus,
                memory_mib: spec.memory_mib,
            },
            restore,
        )?
    } else {
        pvisor_vm::api::VmBuilder::new(spec.cpus, spec.memory_mib)?
    };
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )))]
    let mut vm = pvisor_vm::api::VmBuilder::new(spec.cpus, spec.memory_mib)?;

    if spec.features.pvisor_fair {
        vm.require_pvisor_fair()?;
    }
    configure_runner_firmware(&mut vm, spec.firmware_path.as_deref())?;
    if spec.guest_idle {
        vm.guest_idle_handoff_with_policy(
            spec.disable_proactive_compaction,
            spec.idle_offload_minimum,
        )?;
    }
    crate::util::startup_mark_run("runner.context_ready", &spec.run_id);
    let ram = env::required_unicode(RAM_FD_ENV)?.parse::<RawFd>()?;
    anyhow::ensure!(ram == RAM_CHILD_FD, "invalid RAM backing descriptor");
    if unsafe { libc::fcntl(ram, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let cold_pager = spec.ram_pager.requested();
    spec.validate_ram()?;
    if spec.restore.is_none() && !cold_pager && !spec.private_ram {
        vm.ram_backing(unsafe { std::fs::File::from_raw_fd(ram) })?;
    } else if spec.restore.is_none() {
        // Bookkeeping FD is not guest RAM. Close it; dedup/paging uses private
        // anonymous memory and must never masquerade as shared file backing.
        // Restored RAM has already transferred this descriptor to MachineRestore;
        // constructing another File here would close its still-owned mapping FD.
        drop(unsafe { std::fs::File::from_raw_fd(ram) });
    }
    if spec.checkpoint.is_some() {
        vm.snapshot_profile()?;
    }
    // Both cold launch and restore configure the same built-in supervisor.
    // Restore verifies its virtual inode and restores the saved consumed state;
    // disabling it would change the captured device configuration.

    // OverlayFs cannot service FUSE_SETUPMAPPING; keep DAX disabled.
    let root = vm_overlay_config(&spec.root, baseline_indexes.first().cloned().flatten());
    let late_lower = std::sync::Arc::new(std::sync::OnceLock::new());
    if spec.warm_root {
        let gate = take_root_gate()?;
        let mut launch = pvisor_vm::api::DeferredRoot {
            overlay: root,
            guest: guest.clone(),
        };
        let owner = late_lower.clone();
        vm.deferred_root(move || {
            assign_warm_root(gate, &mut launch, &owner).map_err(std::io::Error::other)?;
            Ok(launch)
        })?;
    } else {
        vm.overlay("/dev/root", root, 0)?;
        vm.virtual_file(
            "/dev/root",
            pvisor_guest::api::CONFIG_PATH,
            serde_json::to_vec(&guest)?,
            0o400,
            true,
        )?;
    }
    if let Some(workspace) = &spec.workspace {
        add_vm_overlay(
            &mut vm,
            WORKSPACE_TAG,
            workspace,
            baseline_indexes.get(1).cloned().flatten(),
        )?;
    }
    if let Some(fd) = env::os(NETWORK_FD_ENV) {
        let fd = fd
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid {NETWORK_FD_ENV}"))?
            .parse::<RawFd>()
            .with_context(|| format!("parse {NETWORK_FD_ENV}"))?;
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        vm.network(
            unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) },
            pvisor_overlaynet::api::VmNetworkConfig::guest_mac(std::net::Ipv4Addr::from(
                guest
                    .network
                    .as_ref()
                    .context("network device requires guest network configuration")?
                    .address,
            )),
        )?;
    }
    // Explicit AF_VSOCK listeners preserve zero-feature vsock: no implicit TSI.
    for (port, path) in &spec.vsock_ports {
        vm.vsock_port(*port, path.clone(), true)?;
    }
    if let Some(path) = &spec.control_ready {
        validate_control_ready(&spec.vsock_ports, path)?;
        vm.vsock_port(pvisor_guest::api::CONTROL_READY_PORT, path.clone(), false)?;
    }

    crate::util::startup_mark_run("runner.devices_configured", &spec.run_id);
    // Private parent/runner IPC: write visibility is sufficient. The parent
    // accepts the receipt only after a normal exit; it is not recovery metadata.
    #[cfg(target_os = "linux")]
    super::cpu_qos::write_attestation(
        &mut attestation,
        spec.cpu_qos
            .map(super::cpu_qos::observe)
            .transpose()?
            .as_ref(),
    )?;
    #[cfg(not(target_os = "linux"))]
    attestation.write_all(b"pvisor-vmm-installed-v1\n")?;
    crate::util::startup_mark_run("runner.attestation_ready", &spec.run_id);
    let control = env::required_unicode(CONTROL_FD_ENV)
        .with_context(|| format!("missing {CONTROL_FD_ENV}"))?
        .parse::<RawFd>()?;
    anyhow::ensure!(control == CONTROL_CHILD_FD, "invalid VM control descriptor");
    // Validate the inherited descriptor before taking ownership and keep it
    // out of any later exec in the VMM.
    if unsafe { libc::fcntl(control, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut control = unsafe { std::os::unix::net::UnixStream::from_raw_fd(control) };
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    let pager = super::pager::prepare(&spec.ram_pager, spec.memory_mib)?;
    crate::util::startup_mark_run("runner.krun_enter", &spec.run_id);
    let started = vm.run( move |handle| {
        crate::util::startup_mark_run("runner.vmm_built", &spec.run_id);
        enable_vcpu_observation(&handle, &spec.features)?;
        if spec.guest_idle {
            let fd = env::required_unicode(IDLE_FD_ENV).map_err(std::io::Error::other)?.parse::<RawFd>().map_err(std::io::Error::other)?;
            if fd != IDLE_CHILD_FD { return Err(std::io::Error::other("invalid idle descriptor")); }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 { return Err(std::io::Error::last_os_error()); }
            super::idle::serve(unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) }, handle.clone()).map_err(std::io::Error::other)?;
        }
        if spec.ram_dedup {
            match handle.advise_ram_dedup() {
                Ok(report) => eprintln!(
                    "VM RAM dedup advice installation: accepted_bytes={} (not merged bytes or savings), mappings={:?}",
                    report.accepted_bytes, report.mappings
                ),
                Err(error) => eprintln!(
                    "VM RAM dedup advice installation failed; continuing VM: {error}"
                ),
            }
        }
        if spec.restore.is_some() {
            handle.resume().map_err(std::io::Error::other)?;
            #[cfg(target_os = "linux")]
            if env::required_unicode(RAW_READY_FD_ENV).ok().as_deref() == Some("203") {
                // One byte only after native restore resumed successfully.
                // Never transmit paths or guest data, or touch the FUSE inode.
                let byte = [1u8];
                unsafe {
                    libc::send(RAW_READY_CHILD_FD, byte.as_ptr().cast(), 1, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT);
                    libc::close(RAW_READY_CHILD_FD);
                }
            }

        }
        #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
        {
            super::pager::start_diagnostics(&handle)?;
            pager.start(handle.clone())
                .inspect_err(|error| eprintln!("cold RAM pager startup failed: {error}"))?;
        }
        std::thread::Builder::new()
            .name("pvisor-vm-control".into())
            .spawn(move || {
                use std::io::Read;
                loop {
                    let mut length = [0; 4];
                    if control.read_exact(&mut length).is_err() {
                        // The host supervisor is gone. Do not leave its VM parked
                        // indefinitely, or resume an orphaned workload.
                        std::process::exit(1);
                    }
                    let size = u32::from_be_bytes(length) as usize;
                    if size > super::control::MAX_FRAME {
                        std::process::exit(1);
                    }
                    let mut request = vec![0; size];
                    if control.read_exact(&mut request).is_err() {
                        std::process::exit(1);
                    }
                    #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
                    if let Ok(capture) = serde_json::from_slice::<super::checkpoint::CaptureRequest>(&request) {
                        let reply = capture_checkpoint(&spec, &handle, &mut control, capture);
                        if write_control_reply(&mut control, &reply).is_err() { std::process::exit(1); }
                        continue;
                    }
                    use pvisor_core::operation::{OperationKind, VmMemory, VmState};
                    if let Ok(request) = serde_json::from_slice::<super::idle::IdlePause>(&request) {
                        use pvisor_vm::api::GuestIdleControl;
                        let result = handle.pause_guest_idle(request.idle_pause_epoch);
                        let reply = match result {
                            Ok(paused) => super::control::ControlReply { idle_epoch: None, state: Some(if paused { VmState::Paused } else { VmState::Running }), memory: None, error: None, checkpoint: None, capture: None },
                            Err(error) => super::control::ControlReply { idle_epoch: None, state: None, memory: None, error: Some(error), checkpoint: None, capture: None },
                        };
                        if write_control_reply(&mut control, &reply).is_err() { std::process::exit(1); }
                        continue;
                    }
                    if let Ok(request) = serde_json::from_slice::<super::idle::IdleResume>(&request) {
                        use pvisor_vm::api::GuestIdleControl;
                        let result = handle.resume_and_arm_guest_idle(request.idle_resume_epoch, std::time::Duration::from_secs(1));
                        let reply = match result {
                            Ok(epoch) => super::control::ControlReply { idle_epoch: Some(epoch), state: Some(VmState::Running), memory: None, error: None, checkpoint: None, capture: None },
                            Err(error) => super::control::ControlReply { idle_epoch: None, state: None, memory: None, error: Some(error), checkpoint: None, capture: None },
                        };
                        if write_control_reply(&mut control, &reply).is_err() { std::process::exit(1); }
                        continue;
                    }
                    if let Ok(request) = serde_json::from_slice::<super::idle::IdleOffload>(&request) {
                        use pvisor_vm::api::GuestIdleControl;
                        let result = if cold_pager || spec.private_ram {
                            Err("whole-VM offload requires writable shared RAM backing".into())
                        } else {
                            handle.offload_guest_idle(request.idle_offload_epoch)
                        };
                        let reply = match result {
                            Ok(memory) => super::control::ControlReply {
                                idle_epoch: None, state: Some(if memory.is_some() { VmState::Offloaded } else { VmState::Paused }),
                                memory: memory.map(|memory| VmMemory {
                                    backing_file: PathBuf::new(),
                                    backed_bytes: memory.backed_bytes,
                                    resident_before_bytes: memory.resident_before_bytes,
                                    resident_after_bytes: memory.resident_after_bytes,
                                }),
                                error: None, checkpoint: None, capture: None,
                            },
                            Err(error) => super::control::ControlReply { idle_epoch: None, state: None, memory: None, error: Some(error), checkpoint: None, capture: None },
                        };
                        if write_control_reply(&mut control, &reply).is_err() { std::process::exit(1); }
                        continue;
                    }
                    let mut rejection_state = None;
                    let result = match serde_json::from_slice::<OperationKind>(&request) {
                        Ok(OperationKind::RunPause) => {
                            handle.pause().map(|()| (VmState::Paused, None))
                        }
                        Ok(OperationKind::RunResume) => {
                            handle.resume().map(|()| (VmState::Running, None))
                        }
                        Ok(OperationKind::RunOffload { .. }) => {
                            if cold_pager || spec.private_ram {
                                rejection_state = handle.is_paused().ok().map(|paused|
                                    if paused { VmState::Paused } else { VmState::Running });
                                Err("whole-VM offload requires writable shared RAM backing".into())
                            } else { handle.offload_ram().map(|memory| {
                                (
                                    VmState::Offloaded,
                                    Some(VmMemory {
                                        backing_file: PathBuf::new(),
                                        backed_bytes: memory.backed_bytes,
                                        resident_before_bytes: memory.resident_before_bytes,
                                        resident_after_bytes: memory.resident_after_bytes,
                                    }),
                                )
                            }) }
                        }
                        Ok(_) => {
                            rejection_state = handle.is_paused().ok().map(|paused|
                                if paused { VmState::Paused } else { VmState::Running });
                            Err("unsupported VM control primitive".into())
                        }
                        Err(_) => Err("invalid VM control request".into()),
                    };
                    let reply = match result {
                        Ok((state, memory)) => super::control::ControlReply {
                            idle_epoch: None, checkpoint: None,
                            capture: None,
                            state: Some(state),
                            memory,
                            error: None,
                        },
                        Err(error) => {
                            eprintln!("VM control failed: {error}");
                            super::control::ControlReply {
                                idle_epoch: None, checkpoint: None,
                                capture: None,
                                state: rejection_state,
                                memory: None,
                                error: Some(error),
                            }
                        }
                    };
                    let Ok(response) = serde_json::to_vec(&reply) else {
                        std::process::exit(1);
                    };
                    if response.len() > super::control::MAX_FRAME {
                        std::process::exit(1);
                    }
                    if control
                        .write_all(&(response.len() as u32).to_be_bytes())
                        .is_err()
                        || control.write_all(&response).is_err()
                    {
                        std::process::exit(1);
                    }
                }
            })?;
        Ok(())
    });
    if let Err(error) = started {
        // A failed build cannot leave an accepted execution receipt.
        attestation.set_len(0)?;
        #[cfg(target_os = "macos")]
        return Err(error).context("VM entry failed; source-built macOS binaries require crates/pvisor/macos-hypervisor.entitlements");
        #[cfg(not(target_os = "macos"))]
        return Err(error.into());
    }
    Ok(())
}

fn enable_vcpu_observation(
    handle: &impl pvisor_vm::api::VcpuObservationControl,
    features: &crate::features::FeatureSettings,
) -> std::io::Result<()> {
    if features.workload_aware_memory_offloading {
        handle.set_vcpu_observation(true).map_err(|error| {
            std::io::Error::other(format!(
                "feature workload-aware-memory-offloading startup failed: {error}"
            ))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod ram_policy_tests {
    use super::*;

    fn runner(pager: serde_json::Value) -> RunnerSpec {
        serde_json::from_value(serde_json::json!({
            "setup_attestation": "/tmp/attestation",
            "root": { "lowers": ["/tmp/root"], "upper": "/tmp/upper" },
            "guest": pvisor_guest::api::GuestConfig::default(),
            "cpus": 1, "memory_mib": 256, "ram_pager": pager
        }))
        .unwrap()
    }

    #[test]
    fn ram_alias_priority_and_conflicts() {
        let mut settings = VmSettings {
            memory_pool: Some("/explicit".into()),
            ..Default::default()
        };
        resolve_ram_settings(&mut settings, Some("/legacy".into())).unwrap();
        assert_eq!(
            settings.memory_pool.as_deref(),
            Some(Path::new("/explicit"))
        );
        let mut settings = VmSettings::default();
        resolve_ram_settings(&mut settings, Some("/legacy".into())).unwrap();
        assert_eq!(
            RamPager::from_settings(&settings),
            RamPager::Pool("/legacy".into())
        );
        for mut settings in [
            VmSettings {
                ram_dedup: true,
                ..Default::default()
            },
            VmSettings {
                ram_compression: true,
                ..Default::default()
            },
            VmSettings {
                cold_ram_compression: true,
                ..Default::default()
            },
            VmSettings {
                ram_backing: Some("/ram".into()),
                ..Default::default()
            },
            VmSettings {
                snapshot_filesystem_pool: Some("/snapshots".into()),
                ..Default::default()
            },
        ] {
            assert!(resolve_ram_settings(&mut settings, Some("/legacy".into())).is_err());
        }
        let mut defaults = VmSettings::default();
        resolve_ram_settings(&mut defaults, None).unwrap();
        assert_eq!(RamPager::from_settings(&defaults), RamPager::Disabled);
    }

    #[test]
    fn ram_runner_roundtrip_and_legacy_descriptor_rejection() {
        for pager in [
            serde_json::json!("disabled"),
            serde_json::json!("local"),
            serde_json::json!({"pool": "/explicit"}),
        ] {
            let spec = runner(pager);
            let value = serde_json::to_value(&spec).unwrap();
            let decoded: RunnerSpec = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(decoded.ram_pager, spec.ram_pager);
            let mut old = value;
            old.as_object_mut().unwrap().remove("ram_pager");
            assert!(
                serde_json::from_value::<RunnerSpec>(old)
                    .unwrap_err()
                    .to_string()
                    .contains("ram_pager")
            );
        }
        let mut spec = runner(serde_json::json!({"pool": "/explicit"}));
        spec.ram_dedup = true;
        assert!(spec.validate_ram().is_err());
        assert!(serde_json::from_value::<RamPager>(serde_json::json!("unknown")).is_err());
    }

    #[test]
    fn ram_child_spec_is_independent_of_inherited_alias() {
        const CHILD: &str = "PVISOR_TEST_RAM_SPEC_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let name = format!(
                "{}::ram_child_spec_is_independent_of_inherited_alias",
                module_path!()
            );
            let name = name.strip_prefix("pvisor::").unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--nocapture"])
                .env(CHILD, "1")
                .env("PVISOR_EXPERIMENTAL_MEMORY_POOL", "/must-not-be-consumed")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert!(VmSettings::default().validate_ram_dedup().is_ok());
        assert!(!VmSettings::default().cold_pager_requested());
        let spec = runner(serde_json::json!("disabled"));
        spec.validate_ram().unwrap();
        assert!(!spec.ram_pager.requested());
        let spec = runner(serde_json::json!({"pool": "/explicit"}));
        assert_eq!(spec.ram_pager, RamPager::Pool("/explicit".into()));
        // The host resolver is deliberately not invoked in the child.
    }
}

#[cfg(test)]
mod feature_tests {
    use super::*;
    use std::cell::Cell;
    struct Observer {
        calls: Cell<u32>,
        fail: bool,
    }
    impl pvisor_vm::api::VcpuObservationControl for Observer {
        fn set_vcpu_observation(&self, enabled: bool) -> Result<(), String> {
            assert!(enabled);
            self.calls.set(self.calls.get() + 1);
            if self.fail {
                Err("unsupported observation".into())
            } else {
                Ok(())
            }
        }
        fn vcpu_observation(&self) -> Result<pvisor_vm::api::VcpuObservationSnapshot, String> {
            unreachable!("startup does not sample or make offload decisions")
        }
    }
    #[test]
    fn explicit_serialized_feature_calls_real_control_and_propagates_failure() {
        let observer = Observer {
            calls: Cell::new(0),
            fail: false,
        };
        enable_vcpu_observation(&observer, &Default::default()).unwrap();
        assert_eq!(observer.calls.get(), 0);
        let features = crate::features::FeatureSettings {
            workload_aware_memory_offloading: true,
            ..Default::default()
        };
        let mut runner: RunnerSpec = serde_json::from_value(serde_json::json!({
            "setup_attestation": "/tmp/attestation",
            "root": { "lowers": ["/tmp/root"], "upper": "/tmp/upper" },
            "guest": pvisor_guest::api::GuestConfig::default(),
            "cpus": 1, "memory_mib": 256,
            "ram_pager": "disabled",
        }))
        .unwrap();
        assert!(!runner.features.workload_aware_memory_offloading);
        runner.features = features;
        let wire = serde_json::to_vec(&runner).unwrap();
        let received: RunnerSpec = serde_json::from_slice(&wire).unwrap();
        assert!(received.features.workload_aware_memory_offloading);
        assert!(!received.ram_pager.requested() && !received.ram_dedup);
        enable_vcpu_observation(&observer, &received.features).unwrap();
        assert_eq!(observer.calls.get(), 1);
        let failing = Observer {
            calls: Cell::new(0),
            fail: true,
        };
        assert!(
            enable_vcpu_observation(&failing, &received.features)
                .unwrap_err()
                .to_string()
                .contains("feature workload-aware-memory-offloading startup failed")
        );
    }
}

fn prepare_network_resolver(
    overlay: &mut OverlayDeviceSpec,
    temporary: &Path,
    enabled: bool,
    router: std::net::Ipv4Addr,
) -> std::io::Result<()> {
    if !enabled {
        return Ok(());
    }
    let network_lower = temporary.join("network-lower");
    let resolver = network_lower.join("etc/resolv.conf");
    std::fs::create_dir_all(resolver.parent().expect("resolver parent"))?;
    std::fs::write(
        &resolver,
        format!("nameserver {router}\noptions timeout:2 executions:2\n"),
    )?;
    if overlay.lower_mutability.is_empty() {
        overlay.lower_mutability =
            vec![pvisor_overlay_core::LayerMutability::Mutable; overlay.lowers.len()];
    }
    overlay.lowers.insert(0, network_lower);
    overlay
        .lower_mutability
        .insert(0, pvisor_overlay_core::LayerMutability::Immutable);
    Ok(())
}

fn add_vm_overlay(
    vm: &mut pvisor_vm::api::VmBuilder,
    tag: &str,
    overlay: &OverlayDeviceSpec,
    baseline_content_index: Option<pvisor_vm::api::BaselineContentIndex>,
) -> anyhow::Result<()> {
    vm.overlay(tag, vm_overlay_config(overlay, baseline_content_index), 0)?;
    Ok(())
}

fn vm_overlay_config(
    overlay: &OverlayDeviceSpec,
    baseline_content_index: Option<pvisor_vm::api::BaselineContentIndex>,
) -> pvisor_vm::api::OverlayConfig {
    use pvisor_vm::api::{OverlayConfig, PermissionSemantics};
    OverlayConfig {
        lower_dirs: overlay.lowers.clone(),
        lower_mutability: if overlay.lower_mutability.is_empty() {
            vec![pvisor_overlay_core::LayerMutability::Mutable; overlay.lowers.len()]
        } else {
            overlay.lower_mutability.clone()
        },
        upper_dir: overlay.upper.clone(),
        work_dir: overlay.work.clone(),
        preimage_dir: overlay.preimages.clone(),
        apply_target: overlay.apply_target.clone(),
        baseline_lower: overlay.baseline_lower.clone(),
        baseline_content_index,
        excluded_paths: overlay.excluded.clone(),
        access_policy: overlay.access_policy.clone(),
        semantics: PermissionSemantics::LinuxComplete,
    }
}

fn take_root_gate() -> std::io::Result<std::os::unix::net::UnixStream> {
    // This FD is installed by the runner's pre-exec callback only for gated launches.
    let fd = ROOT_GATE_CHILD_FD;
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) })
}

fn assign_warm_root(
    gate: std::os::unix::net::UnixStream,
    launch: &mut pvisor_vm::api::DeferredRoot,
    owner: &std::sync::OnceLock<crate::image::cache::RunnerLowers>,
) -> anyhow::Result<()> {
    let request = receive_warm_assignment(gate)?;
    let lower = launch
        .overlay
        .lower_dirs
        .last_mut()
        .context("missing private projection store")?;
    let allowed = lower.canonicalize()?;
    let root = request.root.canonicalize()?;
    anyhow::ensure!(
        root != allowed && root.starts_with(&allowed),
        "warm root outside private store"
    );
    let projection = crate::image::cache::attach_warm_lower(&root)?;
    owner
        .set(projection)
        .map_err(|_| anyhow::anyhow!("warm root already assigned"))?;
    *lower = root.clone();
    launch.guest.argv = request.argv;
    launch.guest.env.clear();
    prepare_guest_environment(&mut launch.guest.env, &root, &request.env, &[], true);
    strip_agentctl(&mut launch.guest.env);
    if request.env.contains_key("TMPDIR") {
        launch.guest.temporary_filesystem = None;
    } else if let Some(scratch) = &launch.guest.temporary_filesystem {
        launch
            .guest
            .env
            .insert("TMPDIR".into(), scratch.path.to_string_lossy().into_owned());
    }
    launch.guest.validate()?;
    Ok(())
}

fn receive_warm_assignment(
    mut gate: std::os::unix::net::UnixStream,
) -> anyhow::Result<super::WarmRootAssignment> {
    use std::io::Write;
    use std::time::Duration;
    gate.set_read_timeout(Some(Duration::from_secs(90)))?;
    gate.set_write_timeout(Some(Duration::from_secs(5)))?;
    gate.write_all(&[1])?;
    crate::host_transport::read_host_frame_sync(&mut gate)
}

use crate::VmStageStdio as StageStdio;

impl StageStdio {
    fn process_config(self) -> pvisor_guest::api::ProcessConfig {
        pvisor_guest::api::ProcessConfig {
            attached: true,
            new_session: true,
            stdin: if self.interactive {
                pvisor_guest::api::StdinMode::Pipe
            } else {
                pvisor_guest::api::StdinMode::Closed
            },
            tty: self.tty,
            ..Default::default()
        }
    }
}

fn prepare_guest_environment(
    env: &mut BTreeMap<String, String>,
    root: &Path,
    explicit: &BTreeMap<String, String>,
    unset: &[String],
    image_lower: bool,
) {
    crate::image::cache::scrub_guest_environment(env, image_lower);
    for name in [
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "LD_LIBRARY_PATH",
    ] {
        env.remove(name);
    }
    for (name, value) in [
        (
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ),
        ("HOME", "/root"),
        ("TMPDIR", "/tmp"),
    ] {
        if !explicit.contains_key(name)
            && (name == "TMPDIR" || root != Path::new("/") || !env.contains_key(name))
        {
            env.insert(name.into(), value.into());
        }
    }
    env.extend(explicit.clone());
    for name in unset {
        env.remove(name);
    }
}

fn validate_control_ready(ports: &BTreeMap<u32, PathBuf>, path: &Path) -> anyhow::Result<()> {
    use pvisor_guest::api::{CONTROL_PORT, CONTROL_READY_PORT};
    anyhow::ensure!(
        ports.contains_key(&CONTROL_PORT)
            && !ports.contains_key(&CONTROL_READY_PORT)
            && !ports.values().any(|existing| existing == path)
            && path.is_absolute()
            && path.as_os_str().len() < 104,
        "control readiness requires the guest command adapter and a distinct absolute Unix path"
    );
    Ok(())
}

fn strip_agentctl(env: &mut BTreeMap<String, String>) {
    for key in [
        crate::AGENTCTL_ENDPOINT_ENV,
        crate::AGENTCTL_TOKEN_ENV,
        crate::AGENTCTL_TRANSPORT_ENV,
        crate::AGENTCTL_VERSION_ENV,
    ] {
        env.remove(key);
    }
}

fn scratch_environment_allowed(explicit: &BTreeMap<String, String>, unset: &[String]) -> bool {
    !explicit.contains_key("TMPDIR") && !unset.iter().any(|name| name == "TMPDIR")
}

fn guest_config(
    program: &str,
    args: &[String],
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    workspace: Option<PathBuf>,
    limits: &ResourceLimits,
    network: bool,
) -> pvisor_guest::api::GuestConfig {
    let mut rlimits = BTreeMap::new();
    // The memory budget sizes guest RAM in the runner specification. It is an
    // aggregate physical-memory boundary, not a guest virtual-address limit:
    // runtimes such as V8 reserve large sparse address ranges without using
    // corresponding RAM. Applying the same bytes as RLIMIT_AS rejects them.
    for (name, value) in [
        ("RLIMIT_NPROC", limits.processes),
        (
            "RLIMIT_CPU",
            limits.cpu_time_ms.map(|ms| ms.div_ceil(1_000)),
        ),
        ("RLIMIT_NOFILE", limits.open_files),
        ("RLIMIT_FSIZE", limits.file_size_bytes),
    ] {
        if let Some(value) = value {
            rlimits.insert(name.into(), (value, value));
        }
    }
    pvisor_guest::api::GuestConfig {
        argv: std::iter::once(program.to_owned())
            .chain(args.iter().cloned())
            .collect(),
        env,
        cwd,
        workspace,
        limits: rlimits,
        network: network.then(|| pvisor_guest::api::NetworkConfig {
            address: pvisor_overlaynet::api::GUEST_IPV4.octets(),
            gateway: pvisor_overlaynet::api::ROUTER_IPV4.octets(),
        }),
        agent: None,
        sidecars: Vec::new(),
        bridges: Vec::new(),
        payloads_dir: None,
        shares: Vec::new(),
        stdio_ports: None,
        temporary_filesystem: None,
        process: None,
        mounts: Vec::new(),
        control: false,
        control_ready: false,
        serial_control: false,
        root_disk: None,
    }
}

fn failed_to_start(message: String) -> ExecutorOutput {
    ExecutorOutput {
        executor_observations: Default::default(),

        state: RunState::Failed,

        exit_code: None,
        failure: Some(RunFailure {
            kind: RunFailureKind::Spawn,
            message,
            retryable: false,
        }),
        output: ProcessOutput::default(),
        value: None,
        metrics: Default::default(),
        artifacts: Vec::new(),
        event_stream_ref: None,
        warnings: Vec::new(),
    }
}

fn guest_path_in_root(root: &Path, target: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        target.is_absolute() && target != Path::new("/"),
        "libkrun guest overlay target must be an absolute path other than /"
    );
    anyhow::ensure!(
        !target
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir)),
        "libkrun guest overlay target must not contain .."
    );
    let relative = target.strip_prefix(Path::new("/"))?;
    let mut resolved = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            continue;
        };
        resolved.push(component);
        match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "libkrun guest overlay target traverses a symlink: {}",
                target.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    #[rstest::rstest]
    #[case::assignment(
        Some("{\"root\":\"/image/root\",\"argv\":[\"/bin/true\"],\"env\":{}}\n"),
        true
    )]
    #[case::malformed(Some("1\n"), false)]
    #[case::owner_disconnected(None, false)]
    fn parked_runner_requires_a_valid_assignment(#[case] frame: Option<&str>, #[case] ok: bool) {
        use super::receive_warm_assignment;
        use std::{
            io::{Read, Write},
            os::unix::net::UnixStream,
            time::Duration,
        };

        let (mut owner, runner) = UnixStream::pair().unwrap();
        owner
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (finished, result) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            finished
                .send(receive_warm_assignment(runner).map(|assignment| assignment.argv))
                .unwrap();
        });
        let mut reached = [0];
        owner.read_exact(&mut reached).unwrap();
        assert_eq!(reached, [1]);
        assert!(matches!(
            result.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        if let Some(frame) = frame {
            owner.write_all(frame.as_bytes()).unwrap();
        }
        drop(owner);
        let assignment = result.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(assignment.is_ok(), ok);
        if let Ok(argv) = assignment {
            assert_eq!(argv, ["/bin/true"]);
        }
        thread.join().unwrap();
    }

    #[test]
    fn guest_environment_scrubs_before_explicit_overlay_and_unsets_last() {
        use super::*;
        let inherited = BTreeMap::from([
            (crate::image::cache::BACKEND_ENV.into(), "s3".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "host-secret".into()),
            ("LD_LIBRARY_PATH".into(), "/host/lib".into()),
            ("DYLD_LIBRARY_PATH".into(), "/host/dyld".into()),
            ("DYLD_FALLBACK_LIBRARY_PATH".into(), "/host/fallback".into()),
            ("KEEP".into(), "inherited".into()),
        ]);
        let explicit = BTreeMap::from([
            ("AWS_SECRET_ACCESS_KEY".into(), "explicit-secret".into()),
            ("LD_LIBRARY_PATH".into(), "/guest/lib".into()),
            ("HOME".into(), "/explicit".into()),
        ]);
        let mut env = inherited.clone();
        prepare_guest_environment(&mut env, Path::new("/image"), &explicit, &[], false);
        assert_eq!(env["AWS_SECRET_ACCESS_KEY"], "explicit-secret");
        assert_eq!(env["LD_LIBRARY_PATH"], "/guest/lib");
        assert_eq!(env["HOME"], "/explicit");
        assert_eq!(env["TMPDIR"], "/tmp");
        assert!(env.contains_key("PATH"));
        assert!(!env.contains_key(crate::image::cache::BACKEND_ENV));
        assert!(!env.contains_key("DYLD_LIBRARY_PATH"));
        assert!(!env.contains_key("DYLD_FALLBACK_LIBRARY_PATH"));
        let unset = ["PATH", "HOME", "TMPDIR", "AWS_SECRET_ACCESS_KEY"].map(String::from);
        let mut env = inherited;
        prepare_guest_environment(&mut env, Path::new("/"), &explicit, &unset, false);
        for key in &unset {
            assert!(!env.contains_key(key));
        }
        assert_eq!(env["KEEP"], "inherited");
        assert!(!scratch_environment_allowed(&BTreeMap::new(), &unset));
        assert!(!scratch_environment_allowed(
            &BTreeMap::from([("TMPDIR".into(), "/explicit".into())]),
            &[]
        ));
        assert!(scratch_environment_allowed(&BTreeMap::new(), &[]));
    }

    #[test]
    fn stage_stdio_metadata_preserves_interactive_and_real_terminal_request() {
        use super::*;
        for interactive in [false, true] {
            for tty in [None, Some([31u16, 97])] {
                let options: StageStdio = serde_json::from_value(serde_json::json!({
                    "interactive": interactive, "tty": tty,
                }))
                .unwrap();
                let process = options.process_config();
                assert!(process.attached && process.new_session);
                assert_eq!(process.tty, tty);
                assert_eq!(
                    matches!(process.stdin, pvisor_guest::api::StdinMode::Pipe),
                    interactive
                );
            }
        }
        for value in [
            serde_json::json!({"interactive": "yes"}),
            serde_json::json!({"interactive": false, "tty": [65536, 80]}),
            serde_json::json!({"interactive": false, "extra": true}),
        ] {
            assert!(serde_json::from_value::<StageStdio>(value).is_err());
        }
    }

    mod network_resolver {
        use super::super::{OverlayDeviceSpec, add_vm_overlay, prepare_network_resolver};
        use pvisor_overlay_core::LayerMutability::{self, Immutable, Mutable};
        use pvisor_vm::api::{VmBuilder, VmConfiguration};

        fn check_preparation(
            enabled: bool,
            declarations: Vec<LayerMutability>,
            count: usize,
            valid: bool,
        ) {
            let temp = tempfile::tempdir().unwrap();
            let lowers = (0..count)
                .map(|i| {
                    let lower = temp.path().join(format!("lower-{i}"));
                    std::fs::create_dir(&lower).unwrap();
                    lower
                })
                .collect::<Vec<_>>();
            let upper = temp.path().join("upper");
            std::fs::create_dir(&upper).unwrap();
            let mut overlay = OverlayDeviceSpec {
                lowers: lowers.clone(),
                lower_mutability: declarations.clone(),
                upper,
                work: None,
                preimages: None,
                apply_target: None,
                baseline_lower: None,
                excluded: Vec::new(),
                access_policy: Default::default(),
            };
            // Exercise the actual handoff contract before and after preparation.
            // No VM boot, firmware, networking or model API is needed.
            let mut before = VmBuilder::new(1, 128).unwrap();
            assert_eq!(
                add_vm_overlay(&mut before, "root", &overlay, None).is_ok(),
                valid
            );
            prepare_network_resolver(
                &mut overlay,
                temp.path(),
                enabled,
                pvisor_overlaynet::api::ROUTER_IPV4,
            )
            .unwrap();
            let mut after = VmBuilder::new(1, 128).unwrap();
            let result = add_vm_overlay(&mut after, "root", &overlay, None);
            assert_eq!(result.is_ok(), valid, "builder handoff: {result:?}");
            assert_eq!(&overlay.lowers[usize::from(enabled)..], lowers.as_slice());
            let mut expected = declarations;
            if enabled {
                if expected.is_empty() {
                    expected = vec![Mutable; count];
                }
                expected.insert(0, Immutable);
            }
            assert_eq!(overlay.lower_mutability, expected);
            if enabled {
                assert_eq!(
                    super::super::vm_overlay_config(&overlay, None).lower_mutability,
                    expected
                );
            }
            let resolver_lower = temp.path().join("network-lower");
            if enabled {
                assert_eq!(overlay.lowers[0], resolver_lower);
                assert_eq!(
                    std::fs::read(resolver_lower.join("etc/resolv.conf")).unwrap(),
                    b"nameserver 192.0.2.1\noptions timeout:2 executions:2\n"
                );
            } else {
                assert!(!resolver_lower.exists());
            }
        }

        #[test]
        fn explicit_mutable_lower_remains_valid() {
            check_preparation(true, vec![Mutable], 1, true);
        }
        #[test]
        fn mixed_declarations_keep_their_physical_lower_order() {
            check_preparation(true, vec![Immutable, Mutable], 2, true);
        }
        #[test]
        fn legacy_lowers_remain_mutable_but_private_resolver_is_immutable() {
            check_preparation(true, vec![], 2, true);
        }
        #[test]
        fn disabled_network_keeps_the_original_overlay() {
            check_preparation(false, vec![Mutable], 1, true);
        }
        #[test]
        fn invalid_declaration_length_is_not_repaired_by_insertion() {
            check_preparation(true, vec![Mutable; 2], 1, false);
        }

        #[test]
        fn resolver_write_failure_does_not_change_overlay() {
            let temp = tempfile::tempdir().unwrap();
            let mut overlay: OverlayDeviceSpec = serde_json::from_value(serde_json::json!({
                "lowers": [temp.path()], "lower_mutability": ["mutable"],
                "upper": temp.path().join("upper"), "work": null,
            }))
            .unwrap();
            let before = serde_json::to_value(&overlay).unwrap();
            // A file at the resolver directory makes preparation fail locally.
            std::fs::write(temp.path().join("network-lower"), b"occupied").unwrap();
            prepare_network_resolver(
                &mut overlay,
                temp.path(),
                false,
                pvisor_overlaynet::api::ROUTER_IPV4,
            )
            .unwrap();
            assert!(
                prepare_network_resolver(
                    &mut overlay,
                    temp.path(),
                    true,
                    pvisor_overlaynet::api::ROUTER_IPV4
                )
                .is_err()
            );
            assert_eq!(serde_json::to_value(&overlay).unwrap(), before);
            assert_eq!(
                std::fs::read(temp.path().join("network-lower")).unwrap(),
                b"occupied"
            );
        }
    }

    #[test]
    fn runner_sources_do_not_overlap_idle_or_other_child_descriptors() {
        use std::os::fd::AsRawFd;
        let file = tempfile::tempfile().unwrap();
        let sources = (0..5)
            .map(|_| super::runner_fd(file.as_raw_fd()).unwrap())
            .collect::<Vec<_>>();
        for source in sources {
            assert!(source.as_raw_fd() > super::IDLE_CHILD_FD);
            assert!(source.as_raw_fd() > crate::diagnostics::INHERITED_LOG_FD);
        }
    }
    #[test]
    fn runner_lower_mutability_is_ordered_and_legacy_metadata_defaults_mutable() {
        use super::OverlayDeviceSpec;
        use pvisor_overlay_core::LayerMutability::{Immutable, Mutable};
        let legacy =
            serde_json::json!({ "lowers": ["/stable", "/live"], "upper": "/upper", "work": null });
        let mut decoded: OverlayDeviceSpec = serde_json::from_value(legacy).unwrap();
        assert!(decoded.lower_mutability.is_empty());
        decoded.lower_mutability = vec![Immutable, Mutable];
        let roundtrip: OverlayDeviceSpec =
            serde_json::from_value(serde_json::to_value(&decoded).unwrap()).unwrap();
        assert_eq!(roundtrip.lower_mutability, [Immutable, Mutable]);
        assert_eq!(roundtrip.lowers, decoded.lowers);
    }

    fn local_firmware_settings(root: &Path) -> VmSettings {
        let mut settings = VmSettings {
            rootfs: Some(root.to_owned()),
            ..Default::default()
        };
        if pvisor_vm::api::VmPlatform::embedded_kernel().is_none() {
            std::fs::write(
                root.join(pvisor_vm::api::VmPlatform::firmware_name()),
                b"fixture firmware",
            )
            .unwrap();
            settings.library_dir = Some(root.to_owned());
        }
        settings
    }

    fn prepared_rootfs_flush_fixture() -> (tempfile::TempDir, VmExecutor, RunnerSpec) {
        use crate::environment_snapshot::SnapshotStore;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let mut settings = local_firmware_settings(&source);
        let store_path = directory.path().join("store");
        let store = SnapshotStore::new(&store_path).unwrap();
        let base = store.prepare_rootfs(&source).unwrap();
        settings.rootfs = Some(base.root());
        settings.prepared_rootfs = Some(crate::PreparedRootfs {
            store: store_path,
            base: base.reference().clone(),
        });
        let executor = VmExecutor::new(settings).unwrap();
        let mut runner: RunnerSpec = serde_json::from_value(serde_json::json!({
            "setup_attestation": directory.path().join("setup"),
            "root": {"lowers": [base.root()], "upper": directory.path().join("upper")},
            "guest": pvisor_guest::api::GuestConfig::default(), "cpus": 1, "memory_mib": 128,
            "ram_pager": "disabled"
        }))
        .unwrap();
        runner.root.lower_mutability = vec![pvisor_overlay_core::LayerMutability::Immutable];
        (directory, executor, runner)
    }

    fn prepared_rootfs_flush_command_setting(
        executor: &VmExecutor,
        runner: &RunnerSpec,
        setting: Option<&std::ffi::OsStr>,
    ) -> Option<std::ffi::OsString> {
        let mut command = Command::new("unused-runner");
        configure_prepared_rootfs_flush_environment(&mut command, executor, runner, setting);
        command
            .as_std()
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new(READONLY_FLUSH_ENV))
            .and_then(|(_, value)| value.map(std::ffi::OsStr::to_owned))
    }

    #[test]
    fn prepared_rootfs_flush_default_requires_matching_owner_and_final_lower() {
        let (_directory, executor, mut runner) = prepared_rootfs_flush_fixture();
        let expected = cfg!(all(target_os = "linux", target_arch = "x86_64"))
            .then(|| std::ffi::OsString::from("1"));
        assert_eq!(
            prepared_rootfs_flush_command_setting(&executor, &runner, None),
            expected
        );
        assert!(!executor.descriptor().supports_checkpoint);

        let mut missing_owner = executor.clone();
        missing_owner.rootfs_base = None;
        assert!(prepared_rootfs_flush_command_setting(&missing_owner, &runner, None).is_none());
        let mut wrong_generation = executor.clone();
        wrong_generation
            .settings
            .prepared_rootfs
            .as_mut()
            .unwrap()
            .base
            .id
            .push('x');
        assert!(prepared_rootfs_flush_command_setting(&wrong_generation, &runner, None).is_none());
        let mut wrong_root = executor.clone();
        wrong_root.settings.rootfs = Some(PathBuf::from("/different-root"));
        assert!(prepared_rootfs_flush_command_setting(&wrong_root, &runner, None).is_none());

        let root = runner.root.lowers[0].clone();
        runner.root.lowers[0] = PathBuf::from("/different-lower");
        assert!(prepared_rootfs_flush_command_setting(&executor, &runner, None).is_none());
        runner.root.lowers[0] = root;
        runner.root.lower_mutability[0] = pvisor_overlay_core::LayerMutability::Mutable;
        assert!(prepared_rootfs_flush_command_setting(&executor, &runner, None).is_none());
        runner.root.lower_mutability.clear();
        assert!(prepared_rootfs_flush_command_setting(&executor, &runner, None).is_none());
    }

    #[test]
    fn prepared_rootfs_flush_explicit_values_preserve_strict_worker_input() {
        use std::os::unix::ffi::OsStringExt;
        let (_directory, executor, runner) = prepared_rootfs_flush_fixture();
        for value in [
            std::ffi::OsString::from("0"),
            std::ffi::OsString::from("1"),
            std::ffi::OsString::from("invalid"),
            std::ffi::OsString::from(""),
            std::ffi::OsString::from_vec(vec![0xff]),
        ] {
            assert_eq!(
                prepared_rootfs_flush_command_setting(&executor, &runner, Some(&value)),
                Some(value)
            );
        }
    }

    #[test]
    fn prepared_rootfs_flush_default_does_not_promote_snapshotable_sdk_owners() {
        let (_directory, executor, runner) = prepared_rootfs_flush_fixture();
        let mut settings = executor.settings.clone();
        settings.prepared_rootfs = None;
        // Even rootfs_immutable plus the real sealed physical path is not an
        // authenticated prepared selector or a capture-unsupported contract.
        assert!(settings.rootfs_immutable);
        let ordinary = VmExecutor::new(settings).unwrap();
        assert!(ordinary.descriptor().supports_checkpoint);
        assert!(prepared_rootfs_flush_command_setting(&ordinary, &runner, None).is_none());
        let owned_only = ordinary
            .with_rootfs_base(
                executor
                    .rootfs_base
                    .as_ref()
                    .unwrap()
                    .0
                    .try_clone()
                    .unwrap(),
            )
            .unwrap();
        assert!(owned_only.descriptor().supports_checkpoint);
        assert!(prepared_rootfs_flush_command_setting(&owned_only, &runner, None).is_none());
        assert_eq!(
            prepared_rootfs_flush_command_setting(
                &owned_only,
                &runner,
                Some(std::ffi::OsStr::new("0"))
            ),
            Some(std::ffi::OsString::from("0"))
        );
    }

    #[test]
    fn prepared_rootfs_flush_default_rejects_final_capture_and_restore_launches() {
        let (_directory, executor, mut runner) = prepared_rootfs_flush_fixture();
        runner.checkpoint = Some(super::super::checkpoint::LaunchBinding {
            store: "/unused/snapshots".into(),
            filesystem_pool: None,
            readonly_lowers: vec![],
            private_roots: vec![],
            compatibility: crate::environment_snapshot::Compatibility {
                host_boot: "boot".into(),
                build: "build".into(),
                firmware: "firmware".into(),
                profile: "pvisor-session-owned-overlay-v1".into(),
            },
            run_id: "run".into(),
            execution_id: "execution".into(),
        });
        assert!(prepared_rootfs_flush_command_setting(&executor, &runner, None).is_none());
        runner.checkpoint = None;
        runner.restore = Some(super::super::checkpoint::RestoreLaunch {
            ram_extents: Vec::new(),
            machine: "/unused/machine".into(),
            copies: vec![],
            shared_readonly_lowers: vec![],
        });
        assert!(prepared_rootfs_flush_command_setting(&executor, &runner, None).is_none());
    }

    #[test]
    fn owned_rootfs_rejects_other_generations_and_pins_backing_until_last_executor() {
        use crate::environment_snapshot::SnapshotStore;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("file"), b"owned content").unwrap();
        // Create any fixture firmware before importing: never write the base.
        let mut settings = local_firmware_settings(&source);
        let store = SnapshotStore::new(&directory.path().join("store")).unwrap();
        let base = store.import_base(&source).unwrap();
        assert!(
            VmExecutor::new(settings.clone())
                .unwrap()
                .with_rootfs_base(base.try_clone().unwrap())
                .is_err()
        );
        settings.rootfs = Some(base.root());
        let executor = VmExecutor::new(settings)
            .unwrap()
            .with_rootfs_base(base.try_clone().unwrap())
            .unwrap();
        std::fs::write(source.join("file"), b"later source edit").unwrap();
        assert_eq!(
            std::fs::read(base.root().join("file")).unwrap(),
            b"owned content"
        );
        let root = base.root();
        let cloned = executor.clone();
        drop((base, executor));
        assert_eq!(store.collect_abandoned().unwrap(), 0);
        assert!(root.is_dir());
        drop(cloned);
        assert_eq!(store.collect_abandoned().unwrap(), 1);
        assert!(!root.exists());
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn firmware_symlink_target_survives_serialization_and_locator_replacement() {
        let root = tempfile::tempdir().unwrap();
        let packaged = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let selected = target.path().join("versioned-firmware-payload");
        std::fs::write(&selected, b"selected firmware").unwrap();
        let selected = selected.canonicalize().unwrap();
        let locator = packaged
            .path()
            .join(pvisor_vm::api::VmPlatform::firmware_name());
        std::os::unix::fs::symlink(&selected, &locator).unwrap();
        let settings = VmSettings {
            rootfs: Some(root.path().to_owned()),
            library_dir: Some(packaged.path().to_owned()),
            ..Default::default()
        };
        let executor = VmExecutor::new(settings.clone()).unwrap();
        assert_eq!(executor.settings().library_dir, settings.library_dir);
        assert_eq!(executor.firmware_path.as_ref(), Some(&selected));
        assert!(selected.is_absolute());

        let mut spec: RunnerSpec = serde_json::from_value(serde_json::json!({
            "run_id": "run", "setup_attestation": "/private/setup.json",
            "root": {"lowers": [root.path()], "upper": root.path()},
            "workspace": null, "workspace_target": null,
            "guest": pvisor_guest::api::GuestConfig::default(), "cpus": 1, "memory_mib": 128,
            "ram_pager": "disabled"
        }))
        .unwrap();
        spec.firmware_path = executor.firmware_path.clone();
        let encoded = serde_json::to_vec(&spec).unwrap();
        let decoded: RunnerSpec = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.firmware_path.as_ref(), Some(&selected));
        assert_eq!(
            firmware_read_only_paths(decoded.firmware_path.as_deref()),
            vec![selected.parent().unwrap().to_owned(), selected.clone()]
        );

        // Once selected, replacing the packaging locator must not select a
        // different file for either the runner or checkpoint identity.
        std::fs::remove_file(&locator).unwrap();
        std::fs::write(&locator, b"different firmware").unwrap();
        let binding =
            super::super::checkpoint::compatibility(executor.firmware_path.as_deref()).unwrap();
        assert_eq!(
            binding.firmware,
            crate::environment_snapshot::file_hash(&selected).unwrap()
        );
        let mut vm = pvisor_vm::api::VmBuilder::new(1, 128).unwrap();
        configure_runner_firmware(&mut vm, decoded.firmware_path.as_deref()).unwrap();
        std::fs::remove_file(&selected).unwrap();
        assert!(configure_runner_firmware(&mut vm, decoded.firmware_path.as_deref()).is_err());
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn dynamic_firmware_missing_or_unselected_fails_closed_without_loading() {
        let root = tempfile::tempdir().unwrap();
        let error = VmExecutor::new(VmSettings {
            rootfs: Some(root.path().to_owned()),
            library_dir: Some(root.path().to_owned()),
            ..Default::default()
        })
        .unwrap_err();
        let cause = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains(pvisor_vm::api::VmPlatform::firmware_name())
        );

        let settings = VmSettings {
            rootfs: Some(root.path().to_owned()),
            ..Default::default()
        };
        match pvisor_vm::api::VmPlatform::resolve_firmware_path(None) {
            Ok(path) => assert_eq!(VmExecutor::new(settings).unwrap().firmware_path, Some(path)),
            Err(_) => assert!(VmExecutor::new(settings).is_err()),
        }
        let mut vm = pvisor_vm::api::VmBuilder::new(1, 128).unwrap();
        assert!(
            configure_runner_firmware(&mut vm, None)
                .unwrap_err()
                .to_string()
                .contains("explicitly selected local firmware file")
        );
        assert!(configure_runner_firmware(&mut vm, Some(Path::new("libkrunfw.so.5"))).is_err());
        std::fs::write(root.path().join("payload"), b"firmware").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path().join("payload"), &link).unwrap();
        assert!(
            configure_runner_firmware(&mut vm, Some(&link))
                .unwrap_err()
                .to_string()
                .contains("canonical")
        );
    }

    #[test]
    fn runner_loader_environment_is_removed_not_injected() {
        let mut command = Command::new("unused-runner");
        for key in [
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "DYLD_FALLBACK_LIBRARY_PATH",
        ] {
            command.env(key, "/untrusted/firmware");
        }
        command.env("PVISOR_KRUN_LOG", "1");
        scrub_runner_loader_environment(&mut command);
        let environment = command.as_std().get_envs().collect::<BTreeMap<_, _>>();
        for key in [
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
            "DYLD_FALLBACK_LIBRARY_PATH",
        ] {
            assert_eq!(environment.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(
            environment.get(std::ffi::OsStr::new("PVISOR_KRUN_LOG")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
    }

    #[test]
    fn baseline_receipt_lease_requires_an_imported_readonly_generation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let upper = temp.path().join("upper");
        let target = temp.path().join("target");
        for directory in [&source, &upper, &target] {
            std::fs::create_dir(directory).unwrap();
        }
        std::fs::write(source.join("file"), b"content").unwrap();
        let mut overlay: OverlayDeviceSpec = serde_json::from_value(serde_json::json!({
            "lowers": [source], "upper": upper, "preimages": temp.path().join("not-yet-created")
        }))
        .unwrap();
        assert!(lease_overlay_baseline(&overlay).unwrap().is_none());
        overlay.preimages = None;
        let store =
            crate::environment_snapshot::SnapshotStore::new(&temp.path().join("store")).unwrap();
        let base = store.import_base(&source).unwrap();
        overlay.lowers = vec![base.root()];
        overlay.baseline_lower = Some(base.root());
        overlay.apply_target = Some(target);
        let lease = lease_overlay_baseline(&overlay).unwrap().unwrap();
        assert_eq!(lease.content_index(), base.content_index());
        overlay.apply_target = Some(base.root());
        assert!(lease_overlay_baseline(&overlay).unwrap().is_none());
    }

    #[test]
    fn private_ram_control_rejects_explicit_backing_and_keeps_advice_disabled() {
        let root = tempfile::tempdir().unwrap();
        let settings = local_firmware_settings(root.path());
        let plain = VmExecutor::new(settings.clone())
            .unwrap()
            .with_private_ram()
            .unwrap();
        assert!(!plain.settings().ram_dedup);
        let file = VmExecutor::new(VmSettings {
            ram_backing: Some(root.path().join("ram")),
            ..settings
        })
        .unwrap();
        assert!(file.with_private_ram().is_err());
    }

    #[test]
    fn runner_checkpoint_binding_is_optional_and_roundtrips() {
        let legacy = serde_json::json!({
            "run_id": "run",
            "setup_attestation": "/private/setup.json",
            "root": {"lowers": ["/private/lower"], "upper": "/private/upper"},
            "workspace": null,
            "workspace_target": null,
            "guest": pvisor_guest::api::GuestConfig::default(),
            "cpus": 1,
            "memory_mib": 128,
            "ram_pager": "disabled",
            "library_dir": null
        });
        let mut spec: RunnerSpec = serde_json::from_value(legacy.clone()).unwrap();
        assert!(spec.checkpoint.is_none());
        assert!(!spec.ram_dedup);
        assert!(!spec.private_ram);
        let encoded = serde_json::to_value(&spec).unwrap();
        assert!(encoded.get("checkpoint").is_none());

        spec.firmware_path = Some("/private/firmware/libkrunfw.so.5.5.0".into());
        spec.ram_dedup = true;
        spec.private_ram = true;
        spec.checkpoint = Some(super::super::checkpoint::LaunchBinding {
            store: "/private/snapshots".into(),
            filesystem_pool: None,
            readonly_lowers: vec![],
            private_roots: vec![],
            compatibility: crate::environment_snapshot::Compatibility {
                host_boot: "boot".into(),
                build: "build".into(),
                firmware: "firmware".into(),
                profile: "pvisor-session-owned-overlay-v1".into(),
            },
            run_id: "run".into(),
            execution_id: "execution".into(),
        });
        let encoded = serde_json::to_value(&spec).unwrap();
        let decoded: RunnerSpec = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), encoded);
        assert_eq!(decoded.checkpoint.unwrap().execution_id, "execution");
        assert!(decoded.ram_dedup);
        assert!(decoded.private_ram);
        assert_eq!(
            decoded.firmware_path,
            Some("/private/firmware/libkrunfw.so.5.5.0".into())
        );
        assert!(encoded.get("library_dir").is_none());
    }

    #[test]
    fn host_authority_paths_include_common_root_custom_socket_and_locator_stages() {
        let temporary = tempfile::tempdir().unwrap();
        let host = temporary.path().canonicalize().unwrap();
        let authority = host.join("authority");
        let custom = host.join("custom");
        let stage = host.join("stage");
        for path in [&authority, &custom, &stage] {
            std::fs::create_dir(path).unwrap();
        }
        let metadata = BTreeMap::from([(
            crate::runtime::instance_control::INSTANCE_CONTROL_DIRECTORY_METADATA.into(),
            serde_json::to_value(&custom).unwrap(),
        )]);
        let socket = custom.join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::os::unix::fs::symlink(&socket, stage.join("control.sock")).unwrap();
        let old_stage = host.join("old-stage");
        let env = BTreeMap::from([
            ("PVISOR_STORAGE".into(), stage.display().to_string()),
            (
                "PVISOR_OVERLAY_STAGE".into(),
                old_stage.display().to_string(),
            ),
            (
                crate::AGENTCTL_ENDPOINT_ENV.into(),
                socket.display().to_string(),
            ),
        ]);
        let paths = collect_host_authority_paths(authority.clone(), &metadata, &env).unwrap();
        for path in [&authority, &custom, &stage, &old_stage, &socket] {
            assert!(paths.contains(path));
        }
        assert_eq!(paths.len(), 5);
        assert_eq!(
            collect_host_authority_paths(authority.clone(), &BTreeMap::new(), &BTreeMap::new())
                .unwrap(),
            vec![authority]
        );
        let malformed = BTreeMap::from([(
            crate::runtime::instance_control::INSTANCE_CONTROL_DIRECTORY_METADATA.into(),
            serde_json::Value::Bool(true),
        )]);
        assert!(collect_host_authority_paths(host, &malformed, &env).is_err());
    }

    #[test]
    fn cooperative_tmp_socket_exclusion_preserves_tmp_and_siblings_in_all_views() {
        let temporary = tempfile::tempdir().unwrap();
        let host = temporary.path().canonicalize().unwrap();
        let authority = host.join("authority");
        let image = host.join("image");
        let restored = host.join("restored");
        for path in [&authority, &image, &restored] {
            std::fs::create_dir(path).unwrap();
        }
        let socket = tempfile::Builder::new()
            .prefix("pvisor-agent-")
            .suffix(".sock")
            .tempfile_in("/tmp")
            .unwrap()
            .into_temp_path();
        std::fs::remove_file(&socket).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let sibling = tempfile::NamedTempFile::new_in("/tmp").unwrap();
        let env = BTreeMap::from([(
            crate::AGENTCTL_ENDPOINT_ENV.into(),
            socket.display().to_string(),
        )]);
        let make = |lower: PathBuf| OverlayDeviceSpec {
            lower_mutability: Vec::new(),
            lowers: vec![lower],
            apply_target: None,
            baseline_lower: None,
            upper: host.join("upper"),
            work: None,
            preimages: None,
            excluded: vec![],
            access_policy: Default::default(),
        };
        // Exercise both a live ExecutionContext socket and its now-missing captured path.
        for live in [true, false] {
            let paths =
                collect_host_authority_paths(authority.clone(), &BTreeMap::new(), &env).unwrap();
            assert!(paths.contains(&socket.to_path_buf()));
            assert!(!paths.contains(&PathBuf::from("/tmp")));
            assert!(!paths.contains(&std::fs::canonicalize("/tmp").unwrap()));
            for lower in [PathBuf::from("/"), image.clone(), restored.clone()] {
                for target in [Path::new("/tmp"), temporary.path()] {
                    let mut root = make(lower.clone());
                    let mut workspace = make(if lower == Path::new("/") {
                        target.to_owned()
                    } else {
                        lower.clone()
                    });
                    hide_host_authority(&mut root, Some(&mut workspace), Some(target), &paths)
                        .unwrap();
                    let hidden = |device: &OverlayDeviceSpec, relative: &Path| {
                        device
                            .excluded
                            .iter()
                            .any(|path| relative.starts_with(path))
                    };
                    assert!(hidden(&root, socket.strip_prefix("/").unwrap()));
                    assert!(!hidden(&root, Path::new("tmp")));
                    assert!(!hidden(&root, Path::new("tmp/unrelated")));
                    assert!(!hidden(&root, sibling.path().strip_prefix("/").unwrap()));
                    assert!(!hidden(&workspace, Path::new("")));
                    assert!(!hidden(&workspace, Path::new("unrelated")));
                    if let Ok(relative) = socket.strip_prefix(target) {
                        assert!(hidden(&workspace, relative));
                    }
                    if let Ok(relative) = sibling.path().strip_prefix(target) {
                        assert!(!hidden(&workspace, relative));
                    }
                }
            }
            if live {
                std::fs::remove_file(&socket).unwrap();
            }
        }
        drop(listener);
    }

    #[test]
    fn host_authority_exclusions_cover_every_projection_and_restored_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let host = temporary.path().canonicalize().unwrap();
        let home = host.join("home");
        let project = home.join("project");
        let authority = host.join("tmp/pvisor-host-test");
        let custom = project.join("custom-control");
        let stage = project.join("stage");
        for path in [&home, &project, &authority, &custom, &stage] {
            std::fs::create_dir_all(path).unwrap();
        }
        // The missing old stage can still contain locator data in a snapshot.
        let old_stage = project.join("old-stage");
        let paths = vec![authority.clone(), custom.clone(), stage.clone(), old_stage];
        let make = |lower: PathBuf| OverlayDeviceSpec {
            lower_mutability: Vec::new(),
            lowers: vec![lower],
            apply_target: None,
            baseline_lower: None,
            upper: host.join("upper"),
            work: None,
            preimages: None,
            excluded: vec!["already-hidden".into()],
            access_policy: pvisor_core::overlay::FileAccessPolicy::new(
                vec!["private.key".into()],
                vec![".env".into()],
            )
            .unwrap(),
        };
        for restored in [false, true] {
            for target in [&host, &home, &project] {
                let lower = if restored {
                    let copy = host.join("relocated-image");
                    std::fs::create_dir_all(&copy).unwrap();
                    copy
                } else {
                    target.clone()
                };
                let mut root = make(lower.clone());
                let mut workspace = make(lower);
                let root_policy = serde_json::to_value(&root.access_policy).unwrap();
                let workspace_policy = serde_json::to_value(&workspace.access_policy).unwrap();
                hide_host_authority(&mut root, Some(&mut workspace), Some(target), &paths).unwrap();
                hide_host_authority(&mut root, Some(&mut workspace), Some(target), &paths).unwrap();
                for path in &paths {
                    assert!(
                        root.excluded
                            .contains(&path.strip_prefix("/").unwrap().to_owned())
                    );
                    if let Ok(relative) = path.strip_prefix(target) {
                        assert!(workspace.excluded.contains(&relative.to_owned()));
                    }
                }
                for device in [&root, &workspace] {
                    assert!(device.excluded.contains(&PathBuf::from("already-hidden")));
                    let unique = device
                        .excluded
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>();
                    assert_eq!(unique.len(), device.excluded.len());
                }
                assert_eq!(
                    serde_json::to_value(&root.access_policy).unwrap(),
                    root_policy
                );
                assert_eq!(
                    serde_json::to_value(&workspace.access_policy).unwrap(),
                    workspace_policy
                );
                // External common authority is not a workspace-relative path.
                if *target != host {
                    assert!(
                        !workspace
                            .excluded
                            .contains(&PathBuf::from("tmp/pvisor-host-test"))
                    );
                }
            }
        }
        let mut root = make(authority.clone());
        assert!(hide_host_authority(&mut root, None, None, &paths).is_err());
        let mut root = make(host.clone());
        let mut workspace = make(host.clone());
        assert!(
            hide_host_authority(&mut root, Some(&mut workspace), Some(&custom), &paths).is_err()
        );
    }

    #[test]
    fn instance_control_directory_is_hidden_from_guest_lower_views() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("private-control");
        std::fs::create_dir(&directory).unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(directory.join("ctrl.sock")).unwrap();
        let mut device = OverlayDeviceSpec {
            lower_mutability: Vec::new(),
            lowers: vec![root.path().to_owned()],
            apply_target: None,
            baseline_lower: None,
            upper: root.path().join("upper"),
            work: None,
            preimages: None,
            excluded: vec![],
            access_policy: Default::default(),
        };
        hide_ram_backing(&mut device, &directory).unwrap();
        assert!(device.excluded.contains(&PathBuf::from("private-control")));
        assert!(hide_ram_backing(&mut device, root.path()).is_err());
    }

    #[test]
    fn executor_rejects_conflicting_ram_dedup_strategies() {
        for settings in [
            VmSettings {
                ram_dedup: true,
                ram_compression: true,
                ..Default::default()
            },
            VmSettings {
                ram_dedup: true,
                memory_pool: Some("/private/pool/socket".into()),
                ..Default::default()
            },
        ] {
            assert!(
                VmExecutor::new(settings)
                    .unwrap_err()
                    .to_string()
                    .contains("vm.ram_dedup")
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn executor_rejects_ineligible_memory_pool_before_socket_validation_on_linux() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("missing-pool.sock");
        assert!(!socket.exists());
        let settings = VmSettings {
            memory_pool: Some(socket.clone()),
            ram_backing: Some(directory.path().join("unused.ram")),
            ram_dedup: false,
            ..Default::default()
        };
        assert_eq!(
            VmExecutor::new(settings).unwrap_err().to_string(),
            "cold pager requires private anonymous RAM, without vm.ram_backing, vm.ram_compression or snapshot capture/pool"
        );
        let eligible = VmSettings {
            memory_pool: Some(socket.clone()),
            ..Default::default()
        };
        let error = VmExecutor::new(eligible).unwrap_err().to_string();
        assert_eq!(error, "resolve vm.memory_pool socket");
        assert!(!socket.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn vm_nonzero_exit_is_failed() {
        use std::os::unix::process::ExitStatusExt;
        let (state, code, failure) = guest_exit_outcome(std::process::ExitStatus::from_raw(1 << 8));
        assert_eq!(state, RunState::Failed);
        assert_eq!(code, Some(1));
        assert_eq!(failure.unwrap().kind, RunFailureKind::ProcessExit);
        assert_eq!(
            guest_exit_outcome(std::process::ExitStatus::from_raw(0)).0,
            RunState::Completed
        );
    }

    use super::*;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn krun_workaround_tracks_upstream_and_stable_fix_boundaries() {
        for release in [
            "6.12.44",
            "6.12.45",
            "6.12.100",
            "6.14.0",
            "6.14.1",
            "6.17.0-19-generic\n",
            "6.17.0-foo",
            "6.18.0",
            "7.0.0",
            "8.1.0",
        ] {
            assert!(!krun_workaround_policy(None, Some(release)), "{release}");
        }
        for release in [
            "5.15.0", "6.11.0", "6.12.13", "6.12.43", "6.13.0", "6.13.12",
        ] {
            assert!(krun_workaround_policy(None, Some(release)), "{release}");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn krun_workaround_accepts_vendor_suffixes_without_treating_them_as_patchlevels() {
        for release in [
            "6.12.44-1-amd64",
            "6.14.0-27-generic",
            "6.17.1-200.fc43.x86_64",
            "6.17.0+",
            "7.1.13-200.fc44.x86_64",
        ] {
            assert!(!krun_workaround_policy(None, Some(release)), "{release}");
        }
        for release in [
            "6.12.0-100-generic",
            "6.12.43-999-vendor",
            "6.13.12-200.fc41.x86_64",
        ] {
            assert!(krun_workaround_policy(None, Some(release)), "{release}");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn krun_workaround_prereleases_and_malformed_versions_stay_conservative() {
        for release in [
            "6.14.0-rc1",
            "6.14.0-rc7+",
            "7.0.0-rc1",
            "6.12.44-rc1",
            "",
            "unknown",
            "7",
            "7.foo",
            "6.14",
            "6.14.0.1",
            "6.14.0-",
            "6.14.0 ",
            "6.14.0\n\n",
            "+7.0.0",
            "4294967296.0.0",
        ] {
            assert!(krun_workaround_policy(None, Some(release)), "{release}");
        }
        assert!(krun_workaround_policy(None, None));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn krun_workaround_explicit_override_wins_over_kernel_detection() {
        for release in [
            None,
            Some("unknown"),
            Some("6.12.43"),
            Some("6.12.44"),
            Some("6.17.0-19-generic"),
            Some("7.0.0-rc1"),
            Some("7.1.13"),
        ] {
            assert!(krun_workaround_policy(Some("1"), release));
            assert!(!krun_workaround_policy(Some("0"), release));
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn krun_workaround_invalid_overrides_fall_back_to_version_policy() {
        for value in [None, Some(""), Some("false"), Some("0 "), Some("2")] {
            assert!(krun_workaround_policy(value, None));
            assert!(krun_workaround_policy(value, Some("unknown")));
            assert!(krun_workaround_policy(value, Some("6.12.43")));
            assert!(!krun_workaround_policy(value, Some("6.12.44")));
        }
    }

    #[test]
    fn file_rules_cover_original_vm_workspace_paths_and_hide_backing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["project[1]", "snapshot", "upper", "work", "root-upper"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let policy = pvisor_core::overlay::FileAccessPolicy::new(
            vec!["private.key".into()],
            vec![".env".into()],
        )
        .unwrap();
        for frozen in [false, true] {
            let baseline = if frozen {
                root.join("snapshot")
            } else {
                root.join("project[1]")
            };
            let workspace = OverlayDeviceSpec {
                lower_mutability: Vec::new(),
                lowers: vec![baseline.clone()],
                apply_target: Some(root.join("project[1]")),
                baseline_lower: frozen.then_some(baseline),
                upper: root.join("upper"),
                work: Some(root.join("work")),
                preimages: None,
                excluded: vec![],
                access_policy: policy.clone(),
            };
            let mut device = OverlayDeviceSpec {
                lower_mutability: Vec::new(),
                lowers: vec![root.clone()],
                apply_target: None,
                baseline_lower: None,
                upper: root.join("root-upper"),
                work: None,
                preimages: None,
                excluded: vec![],
                access_policy: policy.clone(),
            };
            protect_overlay_backing(&mut device, Some(&workspace)).unwrap();
            let access = &device.access_policy;
            assert!(access.denied(Path::new("project[1]/private.key")));
            if frozen {
                assert!(access.denied(Path::new("snapshot/private.key")));
            }
            assert!(!access.denied(Path::new("project1/private.key")));
            for name in ["root-upper", "upper", "work"] {
                assert!(device.excluded.contains(&PathBuf::from(name)));
            }
        }
    }

    #[test]
    fn settings_validate_resource_limits() {
        let rootfs = tempfile::tempdir().unwrap();
        let settings = local_firmware_settings(rootfs.path());
        assert!(VmExecutor::new(settings.clone()).is_ok());
        assert!(VmExecutor::new(VmSettings::default()).is_err());
        assert!(
            VmExecutor::new(VmSettings {
                cpus: 9,
                ..settings
            })
            .is_err()
        );
    }

    #[test]
    fn guest_config_carries_limits_without_shell_unit_conversion() {
        let config = guest_config(
            "/bin/true",
            &[],
            BTreeMap::new(),
            PathBuf::from("/"),
            None,
            &ResourceLimits {
                open_files: Some(32),
                memory_bytes: Some(4097),
                cpu_time_ms: Some(1001),
                ..ResourceLimits::default()
            },
            true,
        );
        assert_eq!(config.limits["RLIMIT_NOFILE"], (32, 32));
        assert!(!config.limits.contains_key("RLIMIT_AS"));
        assert_eq!(config.limits["RLIMIT_CPU"], (2, 2));
        assert!(config.network.is_some());
    }
}
