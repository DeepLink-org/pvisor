//! Execution-scoped Gateway + OverlayFS session owned by pVisor.

use super::execution::RunRecordState;
use super::implant::{ImplantPlan, OverlayHint};
use super::overlay::{
    OverlayMount, OverlayRecord, apply_overlay, discard_overlay, hint_from_record,
    lower_stack_from_config, mount_overlay_record_observed, prepare_execution_overlay_record,
    prepare_overlay_record_mountless, resolve_overlay_workspace, stage_overlay_record,
};
use super::registry::{RunLease, RunRecord};
#[cfg(feature = "gateway")]
use crate::TrajectoryEventSink;
use anyhow::Context as _;
use pvisor_core::ControlController;
#[cfg(feature = "gateway")]
use pvisor_core::NetworkCapability;
use pvisor_core::network::{NetworkConfig, NetworkPolicy};
use pvisor_core::{ProcessInvocation, RunInvocation, RunSpec, RunState};
#[cfg(feature = "gateway")]
use pvisor_gateway::injection::{client_gateway_config_args, proxy_environment_with_local_auth};
#[cfg(feature = "gateway")]
use pvisor_gateway::lifecycle::{
    CaptureMode, append_lifecycle, root_session_route, session_ended_record, session_started_record,
};
#[cfg(feature = "gateway")]
use pvisor_gateway::runtime::in_process::{InProcessCapture, InProcessRuntime};
#[cfg(feature = "gateway")]
use pvisor_gateway::runtime::run_config::snapshot_proxy_config;
#[cfg(feature = "gateway")]
use pvisor_gateway::runtime::run_env::write_run_session;
#[cfg(feature = "gateway")]
use pvisor_gateway::sink::JournalObserver;
#[cfg(feature = "gateway")]
use pvisor_journal::api::JournalStore;
use pvisor_overlayfs::api::{FilesystemMetrics, FsMetrics};
use pvisor_overlaynet::api::{
    BandwidthRegistry, EgressContext, EgressRuntime, InterceptionMetrics,
};
use pvisor_overlaynet::api::{
    EgressControl, InterceptionCoverage, InterceptionObservation, VmNetworkConfiguration,
    VmNetworkRuntime,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "gateway")]
use std::time::Instant;

/// Live controls for one Execution: capture proxy + optional overlay mount.
pub(crate) struct SessionDrivers {
    workspace_overlay: Option<crate::GuestOverlay>,
    proxy: Option<super::proxy::Proxy>,
    root_session: String,
    #[cfg(feature = "gateway")]
    agent_id: String,
    /// Staging record retained after unmount (for apply / discard).
    overlay_record: Option<OverlayRecord>,
    #[cfg(feature = "gateway")]
    gateway: Option<InProcessCapture>,
    vm_network: Option<Arc<std::sync::Mutex<Option<VmNetworkAttachment>>>>,
    network_metrics: Option<InterceptionMetrics>,
    fs_metrics: Option<FsMetrics>,
    overlay: Option<OverlayMount>,
    #[cfg(feature = "gateway")]
    sink: Option<Arc<dyn TrajectoryEventSink>>,
    #[cfg(feature = "gateway")]
    started_at: Instant,
    run_record: RunRecord,
    _lease: RunLease,
    _workspace_base: Option<Arc<super::owned_workspace::OwnedWorkspace>>,
}

impl SessionDrivers {
    pub(crate) fn control_metrics(&self) -> (Option<FsMetrics>, Option<InterceptionMetrics>) {
        (self.fs_metrics.clone(), self.network_metrics.clone())
    }

    fn finish_preparation(
        mut self,
        execution_id: &pvisor_core::ExecutionId,
        safe: bool,
        prepare: impl FnOnce(&mut Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<Self> {
        let prepared = self
            .run_record
            .initialize_apply_observation_locks()
            .and_then(|()| prepare(&mut self));
        if let Err(error) = prepared {
            let snapshot = crate::AgentCtlSnapshot {
                run_id: self.run_record.run_id.clone(),
                execution_id: execution_id.to_string(),
                directive: pvisor_core::AgentDirective::Continue,
                clients: Vec::new(),
            };
            let message = format!("Execution preparation failed: {error:#}");
            return match self.abort_startup(execution_id, snapshot, safe, message) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.context(format!("startup cleanup failed: {cleanup:#}"))),
            };
        }
        Ok(self)
    }

    pub(crate) fn start_proxy(
        &mut self,
        spec: &mut RunSpec,
        network: &crate::NetworkDriverConfig,
        controller: Arc<dyn ControlController>,
        execution_id: &pvisor_core::ExecutionId,
    ) -> anyhow::Result<()> {
        let metrics = InterceptionMetrics::default();
        let proxy = super::proxy::Proxy::start(
            &network.listen,
            NetworkPolicy::compile(&network.network)?,
            controller,
            metrics.clone(),
            spec.run_id.to_string(),
            execution_id.to_string(),
        )?;
        spec.metadata.insert(
            crate::executor::sandbox::SANDBOX_PROXY_KEY.into(),
            proxy.listen.clone().into(),
        );
        let mut plan = ImplantPlan {
            overlay: self
                .overlay_record
                .as_ref()
                .map(|record| hint_from_record(record, self.run_record.overlay_lowers.clone()))
                .unwrap_or_default(),
            ..Default::default()
        };
        let url = format!("http://{}", proxy.listen);
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            plan.env.insert(key.into(), url.clone());
        }
        for key in ["NO_PROXY", "no_proxy"] {
            plan.env
                .insert(key.into(), "localhost,127.0.0.1,::1".into());
        }
        plan.env
            .insert("PVISOR_OVERLAYNET_DRIVER".into(), "explicit-proxy".into());
        plan.env
            .insert("PVISOR_OVERLAYNET_STRENGTH".into(), "cooperative".into());
        plan.notes.push(
            "network interception: explicit proxy (cooperative; direct sockets remain ambient)"
                .into(),
        );
        crate::agent::prepare_proxy(spec, &mut plan, &proxy.listen, &self.run_record.storage)?;
        let RunInvocation::Process(process) = &mut spec.invocation;
        apply_implant(process, &plan);
        self.run_record.overlaynet_listen = Some(proxy.listen.clone());
        self.run_record.network_interception =
            Some(pvisor_overlaynet::api::InterceptionProfile::explicit_proxy());
        self.run_record.network_policy = Some(serde_json::to_value(&network.network)?);
        self.run_record.environment.runtime_injected_keys = plan.env.keys().cloned().collect();
        self.network_metrics = Some(metrics.clone());
        self.proxy = Some(proxy);
        self.run_record.write()?;
        let metadata = spec
            .metadata
            .entry("pvisor.runtime.implant".into())
            .or_insert_with(|| plan.as_metadata_json());
        for key in ["env_keys", "notes"] {
            if let Some(values) = metadata
                .get_mut(key)
                .and_then(serde_json::Value::as_array_mut)
            {
                for value in plan.as_metadata_json()[key].as_array().unwrap() {
                    if !values.contains(value) {
                        values.push(value.clone());
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn root_session(&self) -> &str {
        &self.root_session
    }

    pub(crate) fn attachments(&self) -> crate::executor::ExecutionAttachments {
        crate::executor::ExecutionAttachments {
            workspace_overlay: self.workspace_overlay.clone(),
            filesystem: self
                .overlay_record
                .as_ref()
                .map(|record| record.access_policy.clone()),
            vm_network: self.vm_network.clone(),
            workspace_base: self._workspace_base.clone(),
        }
    }
    pub(crate) fn record(&self) -> RunRecord {
        self.run_record.clone()
    }

    pub(crate) fn checkpoint_record(&self) -> Option<RunRecord> {
        self.overlay_record
            .as_ref()
            .map(|_| self.run_record.clone())
    }

    pub(crate) fn execution_snapshot_store(&self) -> anyhow::Result<PathBuf> {
        super::session_execution::snapshot_store(
            &self.run_record.stage_dir(),
            &self.run_record.orchestration,
        )
    }

    pub(crate) fn teardown(
        self,
        exit_code: Option<i32>,
        executed: bool,
        hibernated: bool,
    ) -> ExecutionTeardown {
        self.teardown_inner(exit_code, executed, hibernated)
    }

    fn teardown_inner(
        mut self,
        exit_code: Option<i32>,
        allow_apply: bool,
        preserve_backing: bool,
    ) -> ExecutionTeardown {
        if let Some(execution) = self.run_record.execution_id.as_deref() {
            super::instance_control::close_inspections(&self.run_record.run_id, execution);
        }
        let mut errors = Vec::new();
        if let Some(proxy) = self.proxy.take()
            && let Err(error) = proxy.shutdown()
        {
            errors.push(format!("shutdown OverlayNet proxy: {error:#}"));
        }
        #[cfg(not(feature = "gateway"))]
        let _ = exit_code;
        #[cfg(feature = "gateway")]
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        #[cfg(feature = "gateway")]
        if let Some(sink) = &self.sink
            && let Err(err) = append_lifecycle(
                sink.as_ref(),
                &root_session_route(&self.root_session),
                &self.agent_id,
                session_ended_record(
                    Some(self.root_session.clone()),
                    Some(self.agent_id.clone()),
                    CaptureMode::Run,
                    "child_exit",
                    exit_code,
                    Some(duration_ms),
                ),
            )
        {
            errors.push(format!("append session.ended: {err:#}"));
        }

        let mut overlay_unmounted = true;
        let mut record = if let Some(mount) = self.overlay.take() {
            let fallback = self.overlay_record.take();
            match mount.unmount() {
                Ok(record) => Some(record),
                Err(err) => {
                    overlay_unmounted = false;
                    errors.push(format!("unmount OverlayFS: {err:#}"));
                    fallback
                }
            }
        } else {
            let mut record = self.overlay_record.take();
            if let Some(record) = record.as_mut()
                && let Err(err) = stage_overlay_record(record)
            {
                errors.push(format!("stage OverlayFS: {err:#}"));
            }
            record
        };

        if let Some(ref mut rec) = record
            && !preserve_backing
            && let Err(err) = finalize_overlay(
                rec,
                overlay_unmounted,
                allow_apply,
                self.run_record.project_apply_scope.as_ref(),
            )
        {
            errors.push(format!("finalize OverlayFS staging: {err:#}"));
        }
        self.overlay_record = record;
        if let Some(metrics) = &self.fs_metrics {
            self.run_record.filesystem_observation = Some(metrics.snapshot());
        }

        if let Some(metrics) = &self.network_metrics {
            self.run_record.network_interception_metrics = Some(metrics.snapshot());
        }
        if let Some(network) = self.vm_network.take() {
            match network.lock() {
                Ok(mut attachment) => {
                    if let Some(attachment) = attachment.take() {
                        match attachment.shutdown() {
                            Ok(snapshot) => {
                                self.run_record.network_interception_metrics = Some(snapshot)
                            }
                            Err(err) => errors.push(format!("shutdown VM OverlayNet: {err:#}")),
                        }
                    }
                }
                Err(_) => errors.push("shutdown VM OverlayNet: attachment lock poisoned".into()),
            }
        }
        #[cfg(feature = "gateway")]
        if let Some(gateway) = self.gateway.take()
            && let Err(err) = gateway.shutdown()
        {
            errors.push(format!("shutdown Gateway: {err:#}"));
        }
        self.run_record.finished_at_unix_ms = Some(crate::util::unix_now_ms());
        self.run_record.overlay = self.overlay_record.clone();
        ExecutionTeardown {
            run_record: self.run_record,
            errors,
            _lease: self._lease,
        }
    }

    /// Finalize durable state when pVisor prepared the Execution drivers but
    /// could not hand the Execution to an executor.
    ///
    /// Preparation writes a live RunRecord and may start an overlay, Gateway,
    /// or VM network attachment.  A later AgentCtl or event-publisher failure
    /// must therefore take the same teardown path as an executed Execution
    /// instead of leaving a stale `running` record behind.
    pub(crate) fn abort_startup(
        self,
        execution_id: &pvisor_core::ExecutionId,
        agentctl: crate::AgentCtlSnapshot,
        safe_profile_requested: bool,
        message: String,
    ) -> anyhow::Result<()> {
        let run_id = pvisor_core::RunId::new(self.run_record.run_id.clone());
        let started_at_unix_ms = self.run_record.started_at_unix_ms;
        let mut teardown = self.teardown_inner(None, false, false);
        let mut warnings = Vec::new();
        if let Some(error) = teardown.error_message() {
            warnings.push(format!("execution teardown after startup failure: {error}"));
        }
        let result = pvisor_core::RunResult {
            executor_observations: Default::default(),
            run_id,
            execution_id: execution_id.clone(),
            state: RunState::Failed,
            started_at_unix_ms,
            finished_at_unix_ms: crate::util::unix_now_ms(),
            exit_code: None,
            completion_error: None,
            failure: Some(pvisor_core::RunFailure {
                kind: pvisor_core::RunFailureKind::Infrastructure,
                message,
                retryable: true,
            }),
            output: Default::default(),
            value: None,
            metrics: Default::default(),
            artifacts: Vec::new(),
            event_stream_ref: None,
            warnings,
        };
        teardown.persist(&result, agentctl, safe_profile_requested)?;
        teardown.complete(&result)?;
        Ok(())
    }
}

// Never mutate backing data while an overlay may still be mounted. Startup
// failures retain auto-apply effects for review because execution never began.
fn finalize_overlay(
    record: &mut OverlayRecord,
    unmounted: bool,
    allow_apply: bool,
    scope: Option<&super::session_service::ProjectApplyScope>,
) -> anyhow::Result<()> {
    if !unmounted {
        return Ok(());
    }
    if record.auto_discard {
        discard_overlay(record)?;
    } else if record.auto_apply && allow_apply {
        if let Some(scope) = scope.filter(|_| record.target != Path::new("/")) {
            let lower = record
                .baseline_lower
                .as_ref()
                .unwrap_or(&record.target)
                .clone();
            scope.apply_selected(record, &[lower], &Default::default())?;
        } else {
            apply_overlay(record)?;
        }
    }
    Ok(())
}

pub(crate) struct ExecutionTeardown {
    run_record: RunRecord,
    errors: Vec<String>,
    // Finalization is still a mutation of the Run. Keep its exclusive ownership
    // until both the durable result and terminal events have been committed.
    _lease: RunLease,
}

impl ExecutionTeardown {
    pub(crate) fn run_record(&self) -> &RunRecord {
        &self.run_record
    }

    pub(crate) fn error_message(&self) -> Option<String> {
        (!self.errors.is_empty()).then(|| self.errors.join("; "))
    }

    pub(crate) fn persist(
        &mut self,
        result: &pvisor_core::RunResult,
        agentctl: crate::AgentCtlSnapshot,
        safe: bool,
    ) -> anyhow::Result<()> {
        crate::RunBundle::capture(self.run_record(), result, agentctl, safe)?
            .write(&self.run_record().stage_dir())
            .context("write durable Run Bundle failed")?;
        Ok(())
    }

    pub(crate) fn complete(
        &mut self,
        result: &pvisor_core::RunResult,
    ) -> Result<(), pvisor_core::CompletionError> {
        use pvisor_core::{CompletionError, CompletionPhase, CompletionPublication};
        let failure = |phase, error: anyhow::Error| CompletionError {
            phase,
            publication: match error.downcast_ref::<crate::util::PublicationError>() {
                Some(error) if !error.published => CompletionPublication::Rejected,
                _ => CompletionPublication::Unknown,
            },
            message: format!("{error:#}"),
        };
        self.commit_state(result.state)
            .map_err(|error| failure(CompletionPhase::RunProjection, error))?;
        super::completion::Completion::commit(self.run_record(), result)
            .map_err(|error| failure(CompletionPhase::Receipt, error))
    }

    pub(crate) fn commit_state(&mut self, state: RunState) -> anyhow::Result<()> {
        self.run_record.live_control = None;
        self.run_record.state = super::execution::record_state(state)?;
        self.run_record.write()
    }
}

#[cfg(feature = "gateway")]
pub(crate) struct ExecutionPrepareOpts<'a> {
    pub config: &'a crate::GatewayDriverConfig,
    /// Durable pVisor Run storage and default OverlayFS stage.
    pub storage: &'a Path,
    pub sink: Option<Arc<dyn TrajectoryEventSink>>,
    /// Extra overlay hint from CLI (overrides paths when set).
    pub overlay_override: OverlayHint,
    pub controller: Arc<dyn ControlController>,
    pub bound_model_wait: Option<Arc<dyn pvisor_gateway::model_wait::ModelWaitLifecycle>>,
    pub vm_network: bool,
    pub peers: Option<crate::PeerNetworkSettings>,
    pub execution_id: &'a str,
}

pub(crate) struct OverlayExecutionPrepareOpts<'a> {
    pub storage: &'a Path,
    pub overlay: OverlayHint,
    pub vm_network: Option<VmNetworkPrepareOpts>,
    pub execution_id: &'a pvisor_core::ExecutionId,
}

#[derive(Clone)]
pub(crate) struct VmNetworkPrepareOpts {
    pub peers: Option<crate::PeerNetworkSettings>,
    pub network: NetworkConfig,
    pub controller: Arc<dyn ControlController>,
    pub execution_id: String,
}

/// Owned network backend and guest transport for one Execution. Fields stay
/// private; install the borrowed stream in a guest adapter, retain this owner
/// through guest exit, then call shutdown. Drop also stops and joins the backend.
/// Any duplicated stream must be closed before shutdown; no live control or
/// checkpoint support is implied by this attachment.
pub struct VmNetworkAttachment {
    guest_config: pvisor_guest::api::NetworkConfig,
    guest_stream: std::os::unix::net::UnixStream,
    backend: pvisor_overlaynet::api::VmNetwork,
    enforcing: bool,
}

impl VmNetworkAttachment {
    /// Static guest IPv4 configuration for the transport selected by this owner.
    pub fn guest_config(&self) -> pvisor_guest::api::NetworkConfig {
        self.guest_config.clone()
    }
    /// Ethernet address expected by the packet backend.
    pub fn mac_address(&self) -> [u8; 6] {
        pvisor_overlaynet::api::VmNetworkConfig::guest_mac(pvisor_overlaynet::api::GUEST_IPV4)
    }

    /// Whether this backend enforces egress at the guest transport boundary.
    /// This is not evidence that the executor installed that transport.
    pub fn is_enforcing(&self) -> bool {
        self.enforcing
    }
    /// Borrow the full-duplex guest-facing Ethernet stream. Each frame is prefixed
    /// by its four-byte big-endian byte length (excluding the prefix), 14..=65535.
    /// Reads/writes may be partial; this is not a datagram socket. Malformed framing
    /// terminates the backend. Use guest_config/mac_address for guest device setup.
    /// The caller must not retain duplicates
    /// after guest teardown or backend shutdown.
    pub fn guest_stream(&self) -> &std::os::unix::net::UnixStream {
        &self.guest_stream
    }

    /// Close the peer first so a backend blocked on socket I/O can observe EOF
    /// before we join its thread.
    /// Consume the owner and join the backend. On error the owner is still consumed.
    pub fn shutdown(self) -> anyhow::Result<pvisor_overlaynet::api::InterceptionSnapshot> {
        let Self {
            backend,
            guest_stream,
            enforcing: _,
            guest_config: _,
        } = self;
        drop(guest_stream);
        backend.shutdown()
    }
}

fn mark_vm_network(plan: &mut ImplantPlan) {
    plan.env
        .insert("PVISOR_OVERLAYNET_DRIVER".into(), "vm-smoltcp".into());
    plan.env
        .insert("PVISOR_OVERLAYNET_STRENGTH".into(), "non-bypassable".into());
    plan.notes.push(
        "network interception: libkrun virtio-net → smoltcp (non-bypassable IPv4 TCP + DNS)".into(),
    );
}

struct PreparedVmNetwork {
    attachment: Arc<std::sync::Mutex<Option<VmNetworkAttachment>>>,
    metrics: InterceptionMetrics,
    policy: serde_json::Value,
}

struct PreparedOverlay {
    lease: RunLease,
    mount: Option<OverlayMount>,
    fs_metrics: Option<FsMetrics>,
    hint: OverlayHint,
    record: Option<OverlayRecord>,
    lowers: Vec<std::path::PathBuf>,
    target_scope: Option<super::session_service::ProjectApplyScope>,
}

fn initial_run_record(
    spec: &RunSpec,
    preparation: &super::run::PreparedRun,
    storage: &Path,
    execution_id: String,
) -> anyhow::Result<RunRecord> {
    let RunInvocation::Process(process) = &spec.invocation;
    let command = std::iter::once(process.program.clone())
        .chain(process.args.iter().cloned())
        .collect::<Vec<_>>();
    Ok(RunRecord {
        execution_id: Some(execution_id),
        schema_version: 3,
        completion_protocol: Some(super::completion::VERSION),
        live_control: preparation.live_control.clone(),
        run_id: spec.run_id.as_str().to_string(),
        parent_run_id: spec.parent_run_id.as_ref().map(ToString::to_string),
        task_id: spec.task_id.clone(),
        session_id: spec.run_id.as_str().to_string(),
        agent: spec.agent.name.clone(),
        pid: std::process::id(),
        command,
        executor: Some((&preparation.executor).into()),
        executor_plan: Some(preparation.executor.clone()),
        state: RunRecordState::Running,
        started_at_unix_ms: crate::util::unix_now_ms(),
        finished_at_unix_ms: None,
        storage: storage.to_path_buf(),
        workspace: preparation.workspace.clone(),
        project_apply_scope: spec
            .metadata
            .get(super::session_service::PROJECT_APPLY_SCOPE_KEY)
            .map(
                |value| -> anyhow::Result<super::session_service::ProjectApplyScope> {
                    let scope: super::session_service::ProjectApplyScope =
                        serde_json::from_value(value.clone())?;
                    scope.validate()?;
                    anyhow::ensure!(
                        preparation.workspace.as_deref() == Some(scope.root.as_path()),
                        "project apply scope must match recorded workspace"
                    );
                    Ok(scope)
                },
            )
            .transpose()?,
        overlaynet_listen: None,
        network_interception: None,
        network_interception_metrics: None,
        filesystem_observation: None,
        gateway_listen: None,
        network: serde_json::to_value(&spec.capabilities.network)?,
        network_policy: None,
        environment: preparation.environment.clone(),
        resource_limits: spec.runtime.resource_limits.clone(),
        overlay: None,
        overlay_lowers: Vec::new(),
        lineage: preparation.lineage.clone(),
        orchestration: orchestration_from_spec(spec),
        operation: Some(preparation.operation.clone()),
    })
}

/// Start pVisor's configured Gateway and OverlayFS drivers, then enrich `spec`.
#[cfg(feature = "gateway")]
pub(crate) fn prepare_execution(
    spec: &mut RunSpec,
    preparation: &super::run::PreparedRun,
    opts: ExecutionPrepareOpts<'_>,
) -> anyhow::Result<SessionDrivers> {
    let config = &opts.config.proxy;
    spec.agent.name = config.agent_id.clone();
    let storage = opts
        .storage
        .canonicalize()
        .unwrap_or_else(|_| opts.storage.to_path_buf());
    let capture_storage = opts
        .config
        .output_dir
        .canonicalize()
        .unwrap_or_else(|_| opts.config.output_dir.clone());

    let sink = opts.sink.unwrap_or_else(|| {
        Arc::new(JournalObserver {
            journal: crate::trace::Journal::memory(),
        }) as Arc<dyn TrajectoryEventSink>
    });
    let sink = super::supervisor::execution_observer(sink);

    let network_metrics = InterceptionMetrics::default();
    let bandwidth_registry = BandwidthRegistry::default();
    let client_token = (opts.config.gateway_enabled
        && config
            .models
            .iter()
            .any(|route| route.api_key.is_some() || route.api_key_env.is_some()))
    .then(|| format!("pvisor-local-{}", uuid::Uuid::new_v4()));
    let gateway = InProcessCapture::start_with_runtime(
        config.clone(),
        capture_storage.clone(),
        Arc::clone(&sink),
        InProcessRuntime {
            run_id: Some(spec.run_id.to_string()),
            client_token: client_token.clone(),
            controller: Arc::clone(&opts.controller),
            interception_metrics: network_metrics.clone(),
            bandwidth_registry: bandwidth_registry.clone(),
            resolved_address_policy: if opts.vm_network {
                pvisor_core::network::ResolvedAddressPolicy::VmEgress
            } else {
                pvisor_core::network::ResolvedAddressPolicy::HostConnectorAliases
            },
            execution_id: Some(opts.execution_id.to_owned()),
            gateway_enabled: opts.config.gateway_enabled,
            model_wait: opts
                .bound_model_wait
                .or_else(|| opts.config.model_wait.clone()),
        },
    )?;
    spec.metadata.insert(
        crate::executor::sandbox::SANDBOX_PROXY_KEY.into(),
        gateway.listen.clone().into(),
    );

    // A Run has one top-level identity across pVisor and Gateway.
    // Subagent capture sessions remain separate beneath this root.
    let root_session = spec.run_id.as_str().to_string();
    write_run_session(&capture_storage, &root_session)?;
    // Listener bindings are observations of this Execution, not resolved policy.
    // Only the diagnostic copy carries the actual ports.
    let mut diagnostic_config = config.clone();
    diagnostic_config.listen = gateway.listen.clone();
    diagnostic_config.admin_listen = gateway.admin_listen.clone();
    let config_snapshot =
        snapshot_proxy_config(&capture_storage, &root_session, &diagnostic_config)?;

    let mut overlay_cfg = config.overlay.clone();
    apply_overlay_override(&mut overlay_cfg, &opts.overlay_override);
    overlay_cfg
        .recording
        .validate(overlay_cfg.durability)
        .map_err(anyhow::Error::msg)?;

    crate::util::startup_mark_run("storage.overlay_begin", spec.run_id.as_str());
    let prepared_overlay = prepare_overlay(
        &overlay_cfg,
        &storage,
        &root_session,
        preparation.guest_workspace_overlay,
        opts.overlay_override.execution_snapshot.as_ref(),
        &opts.overlay_override,
        preparation.workspace_base.as_deref(),
        Some(spec),
    )?;
    crate::util::startup_mark_run("storage.overlay_ready", spec.run_id.as_str());
    let PreparedOverlay {
        lease,
        mount: overlay_mount,
        fs_metrics,
        hint: overlay_hint,
        record: overlay_record,
        lowers: overlay_lowers,
        target_scope,
    } = prepared_overlay;

    let vm_network = opts
        .vm_network
        .then(|| {
            start_vm_network(
                spec,
                VmNetworkPrepareOpts {
                    peers: opts.peers.clone(),
                    network: config.network.clone(),
                    controller: Arc::clone(&opts.controller),
                    execution_id: opts.execution_id.to_owned(),
                },
                Some((&gateway.listen, opts.config.gateway_enabled)),
                network_metrics.clone(),
                bandwidth_registry,
            )
        })
        .transpose()?;
    let mut run_record =
        initial_run_record(spec, preparation, &storage, opts.execution_id.to_string())?;
    run_record.overlaynet_listen = Some(gateway.listen.clone());
    run_record.network_interception = Some(if opts.vm_network {
        vm_network_profile(spec)
    } else {
        pvisor_overlaynet::api::InterceptionProfile::explicit_proxy()
    });
    run_record.gateway_listen = opts.config.gateway_enabled.then(|| gateway.listen.clone());
    run_record.network_policy = Some(serde_json::to_value(&config.network)?);
    run_record.overlay = overlay_record.clone();
    run_record.overlay_lowers = overlay_lowers;
    run_record.project_apply_scope = target_scope.or(run_record.project_apply_scope);
    let listen = gateway.listen.clone();
    let session = SessionDrivers {
        workspace_overlay: None,
        proxy: None,
        root_session: root_session.clone(),
        agent_id: config.agent_id.clone(),
        overlay_record: overlay_record.clone(),
        gateway: Some(gateway),
        vm_network,
        network_metrics: Some(network_metrics),
        fs_metrics,
        overlay: overlay_mount,
        sink: Some(sink),
        #[cfg(feature = "gateway")]
        started_at: Instant::now(),
        run_record,
        _lease: lease,
        _workspace_base: preparation.workspace_base.clone(),
    };
    let safe = spec.runtime.profile == pvisor_core::RunProfile::Safe;
    session.finish_preparation(
        &pvisor_core::ExecutionId::new(opts.execution_id),
        safe,
        |session| {
            crate::util::startup_mark_run("storage.record_write_begin", spec.run_id.as_str());
            session.run_record.write()?;
            crate::util::startup_mark_run("storage.record_write_ready", spec.run_id.as_str());

            let RunInvocation::Process(ref process) = spec.invocation;
            let program = process.program.clone();
            append_lifecycle(
                session.sink.as_ref().expect("Gateway observer").as_ref(),
                &root_session_route(&root_session),
                &config.agent_id,
                session_started_record(
                    Some(root_session.clone()),
                    Some(config.agent_id.clone()),
                    CaptureMode::Run,
                    Some(&listen),
                    Some(program.as_str()),
                ),
            )?;

            let implant = enrich_with_session(
                spec,
                SessionImplantOpts {
                    preparation,
                    listen: &listen,
                    root_session: &root_session,
                    overlay: &overlay_hint,
                    overlay_record: overlay_record.as_ref(),
                    run_storage: &storage,
                    capture_storage: &capture_storage,
                    config_path: &config_snapshot,
                    gateway_enabled: opts.config.gateway_enabled,
                    vm_network: opts.vm_network,
                    local_gateway_token: client_token.as_deref(),
                },
            )?;
            session.run_record.environment.runtime_injected_keys =
                implant.env.keys().cloned().collect();
            crate::util::startup_mark_run("storage.record_write_begin", spec.run_id.as_str());
            session.run_record.write()?;
            crate::util::startup_mark_run("storage.record_write_ready", spec.run_id.as_str());
            // VM proxy addresses require guest-reachable rewriting even when LLM capture is disabled.
            if opts.vm_network {
                rewrite_vm_gateway_implant(spec, &listen);
            }
            session.workspace_overlay =
                workspace_attachment(preparation, &overlay_hint, overlay_record.as_ref());

            Ok(())
        },
    )
}

/// Prepare a durable OverlayFS Run without enabling the optional Gateway.
pub(crate) fn prepare_overlay_execution(
    spec: &mut RunSpec,
    preparation: &super::run::PreparedRun,
    opts: OverlayExecutionPrepareOpts<'_>,
) -> anyhow::Result<SessionDrivers> {
    let storage = opts
        .storage
        .canonicalize()
        .unwrap_or_else(|_| opts.storage.to_path_buf());
    let root_session = spec.run_id.as_str().to_string();
    let mut overlay_cfg = pvisor_core::overlay::OverlayConfig::default();
    apply_overlay_override(&mut overlay_cfg, &opts.overlay);
    overlay_cfg
        .recording
        .validate(overlay_cfg.durability)
        .map_err(anyhow::Error::msg)?;
    crate::util::startup_mark_run("storage.overlay_begin", spec.run_id.as_str());
    let prepared_overlay = prepare_overlay(
        &overlay_cfg,
        &storage,
        &root_session,
        preparation.guest_workspace_overlay,
        opts.overlay.execution_snapshot.as_ref(),
        &opts.overlay,
        preparation.workspace_base.as_deref(),
        Some(spec),
    )?;
    crate::util::startup_mark_run("storage.overlay_ready", spec.run_id.as_str());
    let PreparedOverlay {
        lease,
        mount: overlay_mount,
        fs_metrics,
        hint: overlay_hint,
        record: overlay_record,
        lowers: overlay_lowers,
        target_scope,
    } = prepared_overlay;
    let overlay_record = overlay_record.ok_or_else(|| {
        anyhow::anyhow!("overlay preparation requested without a target or lower directory")
    })?;

    let prepared_network = opts
        .vm_network
        .map(|network| prepare_vm_network(spec, network, None))
        .transpose()?;
    let vm_network = prepared_network
        .as_ref()
        .map(|network| Arc::clone(&network.attachment));
    let network_metrics = prepared_network
        .as_ref()
        .map(|network| network.metrics.clone());
    let network_policy = prepared_network.map(|network| network.policy);
    let mut run_record =
        initial_run_record(spec, preparation, &storage, opts.execution_id.to_string())?;
    run_record.network_interception = vm_network.as_ref().map(|_| vm_network_profile(spec));
    run_record.network_policy = network_policy;
    run_record.overlay = Some(overlay_record.clone());
    run_record.overlay_lowers = overlay_lowers;
    run_record.project_apply_scope = target_scope.or(run_record.project_apply_scope);
    let session = SessionDrivers {
        workspace_overlay: None,
        proxy: None,
        root_session: root_session.clone(),
        #[cfg(feature = "gateway")]
        agent_id: spec.agent.name.clone(),
        overlay_record: Some(overlay_record.clone()),
        #[cfg(feature = "gateway")]
        gateway: None,
        vm_network,
        network_metrics,
        fs_metrics,
        overlay: overlay_mount,
        #[cfg(feature = "gateway")]
        sink: None,
        #[cfg(feature = "gateway")]
        started_at: Instant::now(),
        run_record,
        _lease: lease,
        _workspace_base: preparation.workspace_base.clone(),
    };
    let safe = spec.runtime.profile == pvisor_core::RunProfile::Safe;
    session.finish_preparation(opts.execution_id, safe, |session| {
        let mut plan = ImplantPlan {
            env: ImplantPlan::marker_env(),
            cwd: overlay_cwd(spec, preparation, &overlay_hint, Some(&overlay_record)),
            overlay: overlay_hint,
            notes: vec![format!(
                "filesystem: overlay target={} staging={} (apply later unless auto_apply)",
                overlay_record.target.display(),
                overlay_record.stage_dir.display()
            )],
        };
        plan.env
            .insert("PVISOR_RUN_ID".into(), spec.run_id.as_str().to_string());
        plan.env
            .insert("PVISOR_AGENT".into(), spec.agent.name.clone());
        plan.env
            .insert("PVISOR_STORAGE".into(), storage.display().to_string());
        plan.env.insert(
            "PVISOR_OVERLAY_TARGET".into(),
            overlay_record.target.display().to_string(),
        );
        plan.env.insert(
            "PVISOR_OVERLAY_STAGE".into(),
            overlay_record.stage_dir.display().to_string(),
        );
        plan.env
            .insert("PVISOR_OVERLAY_ID".into(), overlay_record.id.clone());
        if session.vm_network.is_some() {
            mark_vm_network(&mut plan);
        }
        plan.env.insert(
            "PVISOR_OVERLAY_UPPER".into(),
            overlay_record.upper.path().display().to_string(),
        );
        let RunInvocation::Process(ref mut process) = spec.invocation;
        apply_implant(process, &plan);
        session.run_record.environment.runtime_injected_keys = plan.env.keys().cloned().collect();
        crate::util::startup_mark_run("storage.record_write_begin", spec.run_id.as_str());
        session.run_record.write()?;
        crate::util::startup_mark_run("storage.record_write_ready", spec.run_id.as_str());
        spec.metadata
            .insert("pvisor.runtime.implant".into(), plan.as_metadata_json());
        session.workspace_overlay =
            workspace_attachment(preparation, &plan.overlay, Some(&overlay_record));

        Ok(())
    })
}

/// Prepare metadata-only durable Run storage without Gateway or OverlayFS.
pub(crate) fn prepare_storage_execution(
    spec: &mut RunSpec,
    preparation: &super::run::PreparedRun,
    storage: &Path,
    execution_id: &pvisor_core::ExecutionId,
    vm_network_opts: Option<VmNetworkPrepareOpts>,
) -> anyhow::Result<SessionDrivers> {
    let storage = storage
        .canonicalize()
        .unwrap_or_else(|_| storage.to_path_buf());
    let root_session = spec.run_id.as_str().to_string();
    let lease = RunLease::acquire_new(&storage)?;
    let prepared_network = vm_network_opts
        .map(|network| prepare_vm_network(spec, network, None))
        .transpose()?;
    let vm_network = prepared_network
        .as_ref()
        .map(|network| Arc::clone(&network.attachment));
    let network_metrics = prepared_network
        .as_ref()
        .map(|network| network.metrics.clone());
    let network_policy = prepared_network.map(|network| network.policy);
    let mut run_record = initial_run_record(spec, preparation, &storage, execution_id.to_string())?;
    run_record.network_interception = vm_network.as_ref().map(|_| vm_network_profile(spec));
    run_record.network_policy = network_policy;
    let session = SessionDrivers {
        workspace_overlay: None,
        proxy: None,
        root_session: root_session.clone(),
        #[cfg(feature = "gateway")]
        agent_id: spec.agent.name.clone(),
        overlay_record: None,
        #[cfg(feature = "gateway")]
        gateway: None,
        vm_network,
        network_metrics,
        fs_metrics: None,
        overlay: None,
        #[cfg(feature = "gateway")]
        sink: None,
        #[cfg(feature = "gateway")]
        started_at: Instant::now(),
        run_record,
        _lease: lease,
        _workspace_base: preparation.workspace_base.clone(),
    };
    let safe = spec.runtime.profile == pvisor_core::RunProfile::Safe;
    session.finish_preparation(execution_id, safe, |session| {
        let mut plan = ImplantPlan {
            env: ImplantPlan::marker_env(),
            cwd: None,
            overlay: OverlayHint::default(),
            notes: vec![format!("durable Run storage: {}", storage.display())],
        };
        plan.env
            .insert("PVISOR_RUN_ID".into(), root_session.clone());
        plan.env
            .insert("PVISOR_AGENT".into(), spec.agent.name.clone());
        plan.env
            .insert("PVISOR_STORAGE".into(), storage.display().to_string());
        if session.vm_network.is_some() {
            mark_vm_network(&mut plan);
        }
        let RunInvocation::Process(ref mut process) = spec.invocation;
        apply_implant(process, &plan);
        session.run_record.environment.runtime_injected_keys = plan.env.keys().cloned().collect();
        crate::util::startup_mark_run("storage.record_write_begin", spec.run_id.as_str());
        session.run_record.write()?;
        crate::util::startup_mark_run("storage.record_write_ready", spec.run_id.as_str());
        spec.metadata
            .insert("pvisor.runtime.implant".into(), plan.as_metadata_json());

        Ok(())
    })
}

fn vm_network_profile(spec: &RunSpec) -> pvisor_overlaynet::api::InterceptionProfile {
    let mut profile = pvisor_overlaynet::api::InterceptionProfile::vm_smoltcp();
    profile.peer_ipv4 = spec.metadata.contains_key("pvisor.network.peers");
    profile
}

fn start_vm_network(
    spec: &mut RunSpec,
    opts: VmNetworkPrepareOpts,
    gateway: Option<(&str, bool)>,
    metrics: InterceptionMetrics,
    bandwidth_registry: BandwidthRegistry,
) -> anyhow::Result<Arc<std::sync::Mutex<Option<VmNetworkAttachment>>>> {
    let mut startup = crate::startup_profile::Span::start("storage.network");
    let policy = NetworkPolicy::compile(&opts.network)?;
    let egress = if opts.peers.is_some() {
        EgressRuntime::for_peer_network(policy, bandwidth_registry)?
    } else {
        EgressRuntime::with_bandwidth_registry(policy, opts.controller, bandwidth_registry)
    };
    let mut config = pvisor_overlaynet::api::VmNetworkConfig::new(
        egress,
        EgressContext {
            run_id: Some(spec.run_id.as_str().to_owned()),
            execution_id: Some(opts.execution_id),
        },
    );
    config.metrics = metrics;
    config.peer_network = opts
        .peers
        .as_ref()
        .map(crate::PeerNetworkSettings::resolve)
        .transpose()?;
    let guest_address = config
        .peer_network
        .as_ref()
        .map_or(pvisor_overlaynet::api::GUEST_IPV4, |peer| peer.address);
    let router = config
        .peer_network
        .as_ref()
        .map_or(pvisor_overlaynet::api::ROUTER_IPV4, |p| p.gateway);
    spec.metadata.insert(
        "pvisor.network.gateway_ipv4".into(),
        serde_json::to_value(router)?,
    );
    spec.metadata.remove("pvisor.network.peers");
    if let Some(peers) = &opts.peers {
        spec.metadata
            .insert("pvisor.network.peers".into(), serde_json::to_value(peers)?);
    }
    if let Some((listen, _)) = gateway {
        let host: std::net::SocketAddr = listen
            .strip_prefix("http://")
            .or_else(|| listen.strip_prefix("https://"))
            .unwrap_or(listen)
            .parse()
            .with_context(|| format!("parse Execution Gateway listen address `{listen}`"))?;
        config.gateway = Some(pvisor_overlaynet::api::VmGatewayRoute {
            guest_port: host.port(),
            host,
        });
    }
    let (transport, guest_stream) = std::os::unix::net::UnixStream::pair()?;
    transport.set_nonblocking(true)?;
    let backend = pvisor_overlaynet::api::VmNetwork::start_with_io(config, move || {
        tokio::net::UnixStream::from_std(transport)
    })?;
    spec.metadata.insert(
        "pvisor.network.driver".into(),
        serde_json::Value::String("vm-smoltcp".into()),
    );
    spec.metadata.insert(
        "pvisor.network.guest_ipv4".into(),
        serde_json::Value::String(guest_address.to_string()),
    );
    startup.success(None);
    Ok(Arc::new(std::sync::Mutex::new(Some(VmNetworkAttachment {
        guest_stream,
        backend,
        // Even a public policy is enforced at the guest's only network device:
        // the guest cannot bypass smoltcp by opening a host socket.
        enforcing: true,
        guest_config: pvisor_guest::api::NetworkConfig {
            address: guest_address.octets(),
            gateway: router.octets(),
        },
    }))))
}

fn prepare_vm_network(
    spec: &mut RunSpec,
    opts: VmNetworkPrepareOpts,
    gateway: Option<(&str, bool)>,
) -> anyhow::Result<PreparedVmNetwork> {
    let metrics = InterceptionMetrics::default();
    let policy = serde_json::to_value(&opts.network)?;
    let attachment = start_vm_network(
        spec,
        opts,
        gateway,
        metrics.clone(),
        BandwidthRegistry::default(),
    )?;
    Ok(PreparedVmNetwork {
        attachment,
        metrics,
        policy,
    })
}

#[cfg(any(feature = "gateway", test))]
fn rewrite_vm_gateway_implant(spec: &mut RunSpec, listen: &str) {
    let listen = listen.trim_end_matches('/');
    let listen_authority = listen
        .strip_prefix("http://")
        .or_else(|| listen.strip_prefix("https://"))
        .unwrap_or(listen);
    let gateway_port = listen_authority
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .expect("Gateway listen address was validated before implant rewriting");
    let router = spec
        .metadata
        .get("pvisor.network.gateway_ipv4")
        .and_then(|v| v.as_str())
        .unwrap_or("192.0.2.1")
        .to_owned();
    let virtual_base = format!("http://{router}:{gateway_port}");
    let mut source_bases = vec![
        format!("http://{listen_authority}"),
        format!("https://{listen_authority}"),
    ];
    if listen_authority.starts_with("127.0.0.1:") {
        source_bases.push(format!("http://localhost:{gateway_port}"));
        source_bases.push(format!("https://localhost:{gateway_port}"));
    } else if listen_authority.starts_with("localhost:") {
        source_bases.push(format!("http://127.0.0.1:{gateway_port}"));
        source_bases.push(format!("https://127.0.0.1:{gateway_port}"));
    }
    let RunInvocation::Process(process) = &mut spec.invocation;
    for value in process.env.values_mut() {
        for source in &source_bases {
            if value.contains(source) {
                *value = value.replace(source, &virtual_base);
            }
        }
    }
    for argument in &mut process.args {
        for source in &source_bases {
            if argument.contains(source) {
                *argument = argument.replace(source, &virtual_base);
            }
        }
    }
    let no_proxy = format!("127.0.0.1,localhost,{router}");
    process.env.insert("NO_PROXY".into(), no_proxy.clone());
    process.env.insert("no_proxy".into(), no_proxy);
    process
        .env
        .insert("PVISOR_GATEWAY_VIRTUAL_ADDR".into(), virtual_base);
}

fn orchestration_from_spec(
    spec: &RunSpec,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    spec.metadata
        .iter()
        .filter(|(key, _)| {
            key.starts_with("pvisor.orchestration.") || key.starts_with("pvisor.supervisor.")
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn apply_overlay_override(
    overlay_cfg: &mut pvisor_core::overlay::OverlayConfig,
    overlay_override: &OverlayHint,
) {
    if let Some(recording) = overlay_override.recording {
        overlay_cfg.recording = recording;
    }
    if let Some(durability) = overlay_override.durability {
        overlay_cfg.durability = durability;
    }
    if overlay_override != &OverlayHint::default() {
        overlay_cfg.access_policy = overlay_override.access_policy.clone();
    }
    overlay_cfg.auto_apply = overlay_override.auto_apply;
    overlay_cfg.auto_discard = overlay_override.auto_discard;
    overlay_cfg.protect_target = overlay_override.protect_target;
    if let Some(stage) = &overlay_override.stage_dir {
        overlay_cfg.stage_dir = Some(stage.display().to_string());
        overlay_cfg.enabled = true;
    }
    if let Some(merged) = &overlay_override.merged_dir {
        overlay_cfg.merged_dir = Some(merged.display().to_string());
        overlay_cfg.enabled = true;
    }
    if let Some(upper) = &overlay_override.upper_dir {
        overlay_cfg.upper_dir = Some(upper.display().to_string());
    }
    if let Some(work) = &overlay_override.work_dir {
        overlay_cfg.work_dir = Some(work.display().to_string());
    }
    if !overlay_override.lower_dirs.is_empty() {
        // The final lower is the base/apply target; preceding entries are
        // read-only compose layers ordered from highest to lowest priority.
        if overlay_cfg.target.is_none() {
            let (target, compose) = overlay_override
                .lower_dirs
                .split_last()
                .expect("non-empty lower stack");
            overlay_cfg.target = Some(target.display().to_string());
            overlay_cfg.lower_dirs = compose.iter().map(|p| p.display().to_string()).collect();
        } else {
            overlay_cfg.lower_dirs = overlay_override
                .lower_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect();
        }
        overlay_cfg.enabled = true;
    }
    if let Some(saved) = &overlay_override.execution_snapshot {
        overlay_cfg.target = Some(saved.target.display().to_string());
        overlay_cfg.lower_dirs = overlay_override
            .lower_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
    }
}

// Do not infer immutable from digest-looking paths, protect_target or a frozen
// baseline. Normalization may insert/replace lowers, so only an exact final
// stack can inherit the caller's explicit per-physical-layer promises.
fn validated_lower_mutability(
    hint: &OverlayHint,
    lowers: &[PathBuf],
) -> anyhow::Result<Vec<pvisor_overlay_core::LayerMutability>> {
    use pvisor_overlay_core::LayerMutability;
    if hint.lower_mutability.is_empty() {
        return Ok(vec![LayerMutability::Mutable; lowers.len()]);
    }
    anyhow::ensure!(
        hint.lower_mutability.len() == hint.lower_dirs.len(),
        "lower mutability length mismatch"
    );
    anyhow::ensure!(
        hint.lower_dirs.len() == lowers.len(),
        "lower mutability requires exact normalized lower stack"
    );
    for (declared, actual) in hint.lower_dirs.iter().zip(lowers) {
        anyhow::ensure!(
            declared.canonicalize()? == actual.canonicalize()?,
            "lower mutability cannot transfer to a replacement lower"
        );
    }
    Ok(hint.lower_mutability.clone())
}

fn prepare_overlay(
    overlay_cfg: &pvisor_core::overlay::OverlayConfig,
    storage: &Path,
    root_session: &str,
    mountless: bool,
    execution_snapshot: Option<&super::implant::ExecutionOverlayHint>,
    declaration: &OverlayHint,
    workspace_base: Option<&super::owned_workspace::OwnedWorkspace>,
    spec: Option<&RunSpec>,
) -> anyhow::Result<PreparedOverlay> {
    if !overlay_cfg.enabled && overlay_cfg.target.is_none() {
        return Ok(PreparedOverlay {
            lease: RunLease::acquire_new(storage)?,
            mount: None,
            fs_metrics: None,
            hint: OverlayHint::default(),
            record: None,
            lowers: Vec::new(),
            target_scope: None,
        });
    }
    match resolve_overlay_workspace(overlay_cfg, storage, root_session)? {
        Some(mut record) => {
            if let Some(owner) = workspace_base {
                anyhow::ensure!(
                    mountless && execution_snapshot.is_none(),
                    "owned workspace requires a fresh native VM stage"
                );
                owner.validate_record(&record, storage)?;
            }
            let lease =
                crate::util::persistence_step(root_session, "overlay", "lease_prepare", || {
                    RunLease::acquire_new(&record.stage_dir)
                })?;
            let target_scope = if record.protect_target || execution_snapshot.is_some() {
                None
            } else {
                if workspace_base.is_none() && !record.target.try_exists()? {
                    use pvisor_journal::api::{DurableFiles, Persistence};
                    Persistence::create_dir_all_durable(&record.target)?;
                }
                let target = record.target.canonicalize()?;
                (target != Path::new("/"))
                    .then(|| super::session_service::ProjectApplyScope::capture(&target))
                    .transpose()?
            };
            let lowers = if let Some(owner) = workspace_base {
                owner.validate_record(&record, storage)?;
                record.target = owner.target.clone();
                record.baseline_lower = Some(owner.base.root());
                vec![owner.base.root()]
            } else if let Some(saved) = execution_snapshot {
                anyhow::ensure!(mountless, "execution snapshot backing requires a native VM");
                record.target = saved.target.clone();
                record.baseline_lower = saved.baseline_lower.clone();
                record.excluded_paths = saved.excluded_paths.clone();
                overlay_cfg
                    .lower_dirs
                    .iter()
                    .map(PathBuf::from)
                    .collect::<Vec<_>>()
            } else {
                lower_stack_from_config(overlay_cfg, storage, &mut record, !mountless)?
            };
            let lower_mutability = if workspace_base.is_some() {
                vec![pvisor_overlay_core::LayerMutability::Immutable]
            } else {
                validated_lower_mutability(declaration, &lowers)?
            };
            let (mount, record, fs_metrics) = if mountless {
                (
                    None,
                    if execution_snapshot.is_some() {
                        prepare_execution_overlay_record(
                            &record,
                            &lowers,
                            root_session,
                            overlay_cfg.durability,
                            overlay_cfg.recording,
                        )?
                    } else {
                        prepare_overlay_record_mountless(
                            &record,
                            &lowers,
                            root_session,
                            overlay_cfg.durability,
                            overlay_cfg.recording,
                        )?
                    },
                    None,
                )
            } else {
                #[cfg(target_os = "linux")]
                let private_mount = if let Some(spec) =
                    spec.filter(|spec| crate::executor::sandbox::sandbox_required(spec))
                {
                    let RunInvocation::Process(process) = &spec.invocation;
                    super::overlay::private_host_mount(&mut record, process)?
                } else {
                    None
                };
                #[cfg(not(target_os = "linux"))]
                let _ = spec;
                let metrics = FsMetrics::default();
                let mount = mount_overlay_record_observed(
                    &record,
                    &lowers,
                    Some(metrics.clone()),
                    &lower_mutability,
                    overlay_cfg.durability,
                    overlay_cfg.recording,
                )?;
                #[cfg(target_os = "linux")]
                if let Some(directory) = private_mount {
                    // The live mount now removes the directory after unmount.
                    let _ = directory.keep();
                }
                let record = mount.record().clone();
                (Some(mount), record, Some(metrics))
            };
            if let Some(owner) = workspace_base {
                owner.write_receipt(&record.stage_dir)?;
            }
            super::overlay::save_lower_mutability(&record.stage_dir, &lowers, &lower_mutability)?;
            let mut hint = hint_from_record(&record, lowers.clone());
            hint.lower_mutability = lower_mutability;
            if mountless {
                hint.merged_dir = None;
            }
            Ok(PreparedOverlay {
                lease,
                mount,
                fs_metrics,
                hint,
                record: Some(record),
                lowers,
                target_scope,
            })
        }
        None => Ok(PreparedOverlay {
            lease: RunLease::acquire_new(storage)?,
            mount: None,
            fs_metrics: None,
            hint: OverlayHint::default(),
            record: None,
            lowers: Vec::new(),
            target_scope: None,
        }),
    }
}

fn workspace_attachment(
    preparation: &super::run::PreparedRun,
    hint: &OverlayHint,
    record: Option<&OverlayRecord>,
) -> Option<crate::GuestOverlay> {
    if !preparation.guest_workspace_overlay {
        return None;
    }
    let record = record?;
    Some(crate::GuestOverlay {
        lowers: hint.lower_dirs.clone(),
        lower_mutability: hint.lower_mutability.clone(),
        apply_target: Some(record.target.clone()),
        baseline_lower: record.baseline_lower.clone(),
        upper: record.upper.upper_dir.clone(),
        work: Some(record.upper.work_dir.clone()),
        preimages: Some(record.stage_dir.join("preimages")),
        excluded: record.excluded_paths.clone(),
        access_policy: record.access_policy.clone(),
    })
}

#[cfg(feature = "gateway")]
struct SessionImplantOpts<'a> {
    preparation: &'a super::run::PreparedRun,
    listen: &'a str,
    root_session: &'a str,
    overlay: &'a OverlayHint,
    overlay_record: Option<&'a OverlayRecord>,
    run_storage: &'a Path,
    capture_storage: &'a Path,
    config_path: &'a Path,
    gateway_enabled: bool,
    vm_network: bool,
    local_gateway_token: Option<&'a str>,
}

#[cfg(feature = "gateway")]
fn enrich_with_session(
    spec: &mut RunSpec,
    opts: SessionImplantOpts<'_>,
) -> anyhow::Result<ImplantPlan> {
    let SessionImplantOpts {
        preparation,
        listen,
        root_session,
        overlay,
        overlay_record,
        run_storage,
        capture_storage,
        config_path,
        gateway_enabled,
        vm_network,
        local_gateway_token,
    } = opts;
    let mut plan = ImplantPlan {
        env: ImplantPlan::marker_env(),
        cwd: overlay_cwd(spec, preparation, overlay, overlay_record),
        overlay: overlay.clone(),
        notes: Vec::new(),
    };

    plan.env
        .insert("PVISOR_RUN_ID".into(), spec.run_id.as_str().to_string());
    plan.env
        .insert("PVISOR_AGENT".into(), spec.agent.name.clone());
    plan.env.insert(
        "PVISOR_CAPTURE_CONFIG".into(),
        config_path.display().to_string(),
    );
    plan.env.insert(
        "PVISOR_CAPTURE_STORAGE".into(),
        capture_storage.display().to_string(),
    );
    plan.env
        .insert("PVISOR_STORAGE".into(), run_storage.display().to_string());
    plan.notes
        .push("network service: in-process HTTP proxy started".into());

    for (key, value) in
        proxy_environment_with_local_auth(listen, root_session, local_gateway_token.is_some())
    {
        plan.env.insert(key, value);
    }
    if let Some(token) = local_gateway_token {
        for key in [
            "OPENAI_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "GEMINI_API_KEY",
        ] {
            plan.env.insert(key.into(), token.into());
        }
    }
    if !gateway_enabled {
        for key in [
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            "AZURE_OPENAI_ENDPOINT",
            "ANTHROPIC_BASE_URL",
            "GEMINI_API_BASE",
        ] {
            plan.env.remove(key);
        }
    }
    plan.notes
        .push(format!("network service: proxy env → http://{listen}"));
    if vm_network {
        mark_vm_network(&mut plan);
    } else {
        plan.env
            .insert("PVISOR_OVERLAYNET_DRIVER".into(), "explicit-proxy".into());
        plan.env
            .insert("PVISOR_OVERLAYNET_STRENGTH".into(), "cooperative".into());
        plan.notes.push(
            "network interception: explicit proxy (cooperative; direct sockets remain ambient)"
                .into(),
        );
    }

    match &spec.capabilities.network {
        NetworkCapability::Scoped { .. } => {
            plan.env
                .insert("PVISOR_NETWORK_POLICY".into(), "scoped".into());
            plan.notes
                .push("network: session > workspace > user policy".into());
        }

        NetworkCapability::Ambient => {
            plan.env
                .insert("PVISOR_NETWORK_POLICY".into(), "ambient".into());
            plan.notes
                .push("network: ambient (from capture config)".into());
        }
        NetworkCapability::Deny => {
            plan.env
                .insert("PVISOR_NETWORK_POLICY".into(), "deny".into());
            plan.notes.push(if vm_network {
                "network: deny on the non-bypassable VM data plane".into()
            } else {
                "network: deny for traffic intercepted by the proxy".into()
            });
        }
        NetworkCapability::AllowList { hosts, rules } => {
            plan.env
                .insert("PVISOR_NETWORK_POLICY".into(), "allowlist".into());
            plan.env
                .insert("PVISOR_NETWORK_ALLOWLIST".into(), hosts.join(","));
            if let Ok(serialized) = serde_json::to_string(rules) {
                plan.env.insert("PVISOR_NETWORK_RULES".into(), serialized);
            }
            plan.notes.push(format!(
                "network: allowlist ({} legacy hosts, {} structured rules, applied to {} traffic)",
                hosts.len(),
                rules.len(),
                if vm_network {
                    "VM"
                } else {
                    "intercepted proxy"
                },
            ));
        }
        NetworkCapability::Policy {
            default_action,
            allow,
            deny,
            limits,
        } => {
            plan.env.insert(
                "PVISOR_NETWORK_POLICY".into(),
                match default_action {
                    pvisor_core::NetworkDefaultAction::Allow => "default-allow",
                    pvisor_core::NetworkDefaultAction::Deny => "default-deny",
                }
                .into(),
            );
            for (key, value) in [
                ("PVISOR_NETWORK_RULES", allow),
                ("PVISOR_NETWORK_DENY", deny),
            ] {
                if let Ok(serialized) = serde_json::to_string(value) {
                    plan.env.insert(key.into(), serialized);
                }
            }
            if let Ok(serialized) = serde_json::to_string(limits) {
                plan.env.insert("PVISOR_NETWORK_LIMITS".into(), serialized);
            }
            plan.notes.push(format!(
                "network: policy ({} allow, {} deny, {} bandwidth limits, applied to {} traffic)",
                allow.len(),
                deny.len(),
                limits.len(),
                if vm_network {
                    "VM"
                } else {
                    "intercepted proxy"
                },
            ));
        }
    }

    if let Some(rec) = overlay_record {
        plan.env.insert(
            "PVISOR_OVERLAY_TARGET".into(),
            rec.target.display().to_string(),
        );
        plan.env.insert(
            "PVISOR_OVERLAY_UPPER".into(),
            rec.upper.path().display().to_string(),
        );
        plan.env.insert(
            "PVISOR_OVERLAY_STAGE".into(),
            rec.stage_dir.display().to_string(),
        );
        plan.env.insert("PVISOR_OVERLAY_ID".into(), rec.id.clone());
        plan.notes.push(format!(
            "filesystem: overlay target={} staging={} (apply later unless auto_apply)",
            rec.target.display(),
            rec.stage_dir.display()
        ));
    } else if overlay.merged_dir.is_some() {
        plan.notes
            .push("filesystem: embedded overlay merged root as cwd".into());
    } else {
        plan.notes.push("filesystem: host view (no overlay)".into());
    }

    crate::agent::prepare_capture(spec, &mut plan, listen, run_storage)?;

    let RunInvocation::Process(ref mut process) = spec.invocation;
    apply_implant(process, &plan);
    if gateway_enabled {
        inject_gateway_args(process, listen);
    }
    spec.metadata
        .insert("pvisor.runtime.implant".into(), plan.as_metadata_json());
    Ok(plan)
}

fn process_cwd(spec: &RunSpec) -> Option<PathBuf> {
    match &spec.invocation {
        RunInvocation::Process(process) => process
            .cwd
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok()),
    }
}

fn overlay_cwd(
    spec: &RunSpec,
    preparation: &super::run::PreparedRun,
    overlay: &OverlayHint,
    record: Option<&OverlayRecord>,
) -> Option<PathBuf> {
    // Only Linux binds the merged view over the original path in a private root.
    if cfg!(target_os = "linux")
        && crate::executor::sandbox::sandbox_required(spec)
        && !preparation.guest_workspace_overlay
        && overlay.merged_dir.is_some()
        && let Some(record) = record
    {
        return Some(record.target.clone());
    }
    overlay.merged_dir.clone().or_else(|| process_cwd(spec))
}

#[cfg(feature = "gateway")]
fn inject_gateway_args(process: &mut ProcessInvocation, listen: &str) {
    let extra = client_gateway_config_args(&process.program, listen);
    if extra.is_empty() {
        return;
    }
    let mut args = extra;
    args.append(&mut process.args);
    process.args = args;
}

pub(crate) fn apply_implant(process: &mut ProcessInvocation, plan: &ImplantPlan) {
    for (key, value) in &plan.env {
        process
            .env
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    if process.cwd.is_none()
        && let Some(cwd) = &plan.cwd
    {
        process.cwd = Some(cwd.display().to_string());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn project_apply_contract_requires_matching_initial_workspace() {
        use crate::runtime::session_service::{PROJECT_APPLY_SCOPE_KEY, ProjectApplyScope};
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap();
        let scope = ProjectApplyScope::capture(&project).unwrap();
        for workspace in [None, Some(project.join("other")), Some(project.clone())] {
            let mut spec = pvisor_core::RunSpec::process("scope-binding", "test", "true");
            spec.metadata.insert(
                PROJECT_APPLY_SCOPE_KEY.into(),
                serde_json::to_value(&scope).unwrap(),
            );
            if let Some(workspace) = &workspace {
                spec.metadata.insert(
                    "pvisor.workspace".into(),
                    serde_json::to_value(workspace).unwrap(),
                );
            }
            let preparation = crate::PVisor::new()
                .resolve_run(spec.clone())
                .unwrap()
                .preparation;
            let result = super::initial_run_record(
                &spec,
                &preparation,
                root.path(),
                "execution-scope".into(),
            );
            if workspace.as_ref() == Some(&project) {
                let record = result.unwrap();
                assert_eq!(record.project_apply_scope.as_ref(), Some(&scope));
                assert_eq!(record.workspace.as_ref(), Some(&project));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("must match recorded workspace")
                );
            }
        }
        let spec = pvisor_core::RunSpec::process("no-scope", "test", "true");
        let preparation = crate::PVisor::new()
            .resolve_run(spec.clone())
            .unwrap()
            .preparation;
        let record = super::initial_run_record(
            &spec,
            &preparation,
            root.path(),
            "execution-no-scope".into(),
        )
        .unwrap();
        assert!(record.project_apply_scope.is_none());
    }

    #[test]
    fn lower_promises_require_exact_final_physical_stack() {
        use pvisor_overlay_core::LayerMutability::{Immutable, Mutable};
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for path in [&a, &b] {
            std::fs::create_dir(path).unwrap();
        }
        let mut hint = super::OverlayHint {
            lower_dirs: vec![a.clone(), b.clone()],
            lower_mutability: vec![Immutable, Mutable],
            ..Default::default()
        };
        assert_eq!(
            super::validated_lower_mutability(&hint, &[a.clone(), b.clone()]).unwrap(),
            [Immutable, Mutable]
        );
        assert!(super::validated_lower_mutability(&hint, &[b.clone(), a.clone()]).is_err());
        assert!(super::validated_lower_mutability(&hint, std::slice::from_ref(&a)).is_err());
        hint.lower_mutability.pop();
        assert!(super::validated_lower_mutability(&hint, &[a.clone(), b.clone()]).is_err());
        hint.lower_mutability.clear();
        assert_eq!(
            super::validated_lower_mutability(&hint, &[b, a]).unwrap(),
            [Mutable, Mutable]
        );
    }

    #[test]
    fn hibernation_retains_partial_workspace_without_auto_apply_or_discard() {
        for discard in [false, true] {
            let temporary = tempfile::tempdir().unwrap();
            let target = temporary.path().join("target");
            let storage = temporary.path().join("storage");
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join("value"), b"original").unwrap();
            let mut spec = pvisor_core::RunSpec::process("hibernated", "agent", "true");
            let preparation = crate::PVisor::new()
                .resolve_run(spec.clone())
                .unwrap()
                .preparation;
            let execution = pvisor_core::ExecutionId::new("hibernated-execution");
            let mut session = super::prepare_storage_execution(
                &mut spec,
                &preparation,
                &storage,
                &execution,
                None,
            )
            .unwrap();
            let config = pvisor_core::overlay::OverlayConfig {
                enabled: true,
                target: Some(target.display().to_string()),
                stage_dir: Some(storage.display().to_string()),
                ..Default::default()
            };
            let record = super::resolve_overlay_workspace(&config, &storage, "hibernated")
                .unwrap()
                .unwrap();
            let mut record = super::prepare_overlay_record_mountless(
                &record,
                std::slice::from_ref(&target),
                "hibernated",
                Default::default(),
                Default::default(),
            )
            .unwrap();
            std::fs::write(record.upper.path().join("value"), b"partial").unwrap();
            record.auto_apply = !discard;
            record.auto_discard = discard;
            session.overlay_record = Some(record);
            let mut teardown = session.teardown(None, true, true);
            assert!(teardown.error_message().is_none());
            teardown
                .commit_state(pvisor_core::RunState::Hibernated)
                .unwrap();
            assert_eq!(
                crate::RunRecord::read(&storage).unwrap().state,
                crate::RunRecordState::Unknown
            );
            let result: pvisor_core::RunResult = serde_json::from_value(serde_json::json!({
                "run_id":spec.run_id, "execution_id":execution, "state":"hibernated",
                "started_at_unix_ms":teardown.run_record().started_at_unix_ms,
                "finished_at_unix_ms":pvisor_core::unix_now_ms(),
                "value":{"request_id":"suspend", "checkpoint":{
                    "snapshot_id":"a".repeat(64), "store":temporary.path(),
                    "source_run_id":spec.run_id, "source_execution_id":execution,
                    "created_at_unix_ms":1, "ram_storage":"compressed"
                }}
            }))
            .unwrap();
            let agentctl = crate::AgentCtlSnapshot {
                run_id: spec.run_id.to_string(),
                execution_id: execution.to_string(),
                directive: pvisor_core::AgentDirective::Continue,
                clients: vec![],
            };
            teardown.persist(&result, agentctl, false).unwrap();
            teardown.complete(&result).unwrap();
            let record = crate::RunRecord::read(&storage).unwrap();
            assert_eq!(record.state, crate::RunRecordState::Hibernated);
            assert_eq!(
                record.overlay.as_ref().unwrap().state,
                pvisor_core::overlay::OverlayState::Staged
            );
            assert_eq!(std::fs::read(target.join("value")).unwrap(), b"original");
            assert_eq!(
                std::fs::read(record.overlay.unwrap().upper.path().join("value")).unwrap(),
                b"partial"
            );
        }
    }

    #[test]
    fn finalization_retains_backing_on_unmount_or_startup_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let target = temporary.path().join("target");
        let stage = temporary.path().join("stage");
        let config = pvisor_core::overlay::OverlayConfig {
            enabled: true,
            target: Some(target.display().to_string()),
            stage_dir: Some(stage.display().to_string()),
            ..Default::default()
        };
        let record = super::resolve_overlay_workspace(&config, temporary.path(), "run-1")
            .unwrap()
            .unwrap();
        let mut record = super::prepare_overlay_record_mountless(
            &record,
            std::slice::from_ref(&target),
            "test-run",
            Default::default(),
            Default::default(),
        )
        .unwrap();
        std::fs::write(record.upper.path().join("value"), b"staged").unwrap();
        record.auto_discard = true;
        super::finalize_overlay(&mut record, false, true, None).unwrap();
        assert!(record.upper.path().join("value").exists());
        record.auto_discard = false;
        record.auto_apply = true;
        super::finalize_overlay(&mut record, true, false, None).unwrap();
        assert!(!target.join("value").exists());
        assert!(record.upper.path().join("value").exists());
        record.auto_discard = true;
        super::finalize_overlay(&mut record, true, false, None).unwrap();
        assert!(!record.upper.path().exists());
    }

    #[test]
    fn auto_apply_keeps_candidates_when_the_target_is_replaced() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let target = root.join("target");
        let stage = root.join("stage");
        let original = root.join("original");
        std::fs::create_dir(&target).unwrap();
        let config = pvisor_core::overlay::OverlayConfig {
            enabled: true,
            target: Some(target.display().to_string()),
            stage_dir: Some(stage.display().to_string()),
            auto_apply: true,
            ..Default::default()
        };
        let prepared = super::prepare_overlay(
            &config,
            &root,
            "auto-apply",
            true,
            None,
            &crate::OverlayHint::default(),
            None,
            None,
        )
        .unwrap();
        let mut record = prepared.record.unwrap();
        {
            let core = pvisor_overlay_core::OverlayCore::open_existing_for_layout(
                pvisor_overlay_core::OverlayLayout::new(vec![target.clone()], target.clone())
                    .unwrap(),
                record.upper.upper_dir.clone(),
                Some(record.upper.work_dir.clone()),
                Vec::new(),
                Some(stage.join("preimages")),
            )
            .unwrap();
            use std::io::Write;
            core.create_file(std::path::Path::new("candidate"), 0o600, libc::O_WRONLY)
                .unwrap()
                .write_all(b"staged")
                .unwrap();
        }
        super::stage_overlay_record(&mut record).unwrap();
        std::fs::rename(&target, &original).unwrap();
        std::fs::create_dir(&target).unwrap();
        let scope = prepared.target_scope.as_ref();
        assert!(
            super::finalize_overlay(&mut record, true, true, scope)
                .unwrap_err()
                .to_string()
                .contains("project apply root identity changed")
        );
        assert!(!target.join("candidate").exists());
        assert!(!stage.join("apply-ledger.json").exists());
        assert_eq!(
            std::fs::read(record.upper.path().join("candidate")).unwrap(),
            b"staged"
        );
        std::fs::remove_dir(&target).unwrap();
        std::fs::rename(&original, &target).unwrap();
        super::finalize_overlay(&mut record, true, true, scope).unwrap();
        assert_eq!(std::fs::read(target.join("candidate")).unwrap(), b"staged");
    }

    use super::rewrite_vm_gateway_implant;
    use pvisor_core::{RunInvocation, RunSpec};

    #[test]
    fn teardown_holds_the_lease_and_preparation_errors_commit_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let mut spec = RunSpec::process("owned-run", "agent", "true");
        let preparation = crate::PVisor::new()
            .resolve_run(spec.clone())
            .unwrap()
            .preparation;
        let execution_id = pvisor_core::ExecutionId::new("execution-owned");
        let session = super::prepare_storage_execution(
            &mut spec,
            &preparation,
            temporary.path(),
            &execution_id,
            None,
        )
        .unwrap();
        let mut teardown = session.teardown(None, false, false);
        assert!(
            teardown
                .commit_state(pvisor_core::RunState::Running)
                .is_err()
        );
        assert!(crate::runtime::is_live(temporary.path()).unwrap());
        teardown
            .commit_state(pvisor_core::RunState::Failed)
            .unwrap();
        assert!(crate::runtime::is_live(temporary.path()).unwrap());
        drop(teardown);
        assert!(!crate::runtime::is_live(temporary.path()).unwrap());

        let failed_storage = temporary.path().join("failed");
        let session = super::prepare_storage_execution(
            &mut spec,
            &preparation,
            &failed_storage,
            &execution_id,
            None,
        )
        .unwrap();
        assert!(
            session
                .finish_preparation(&execution_id, false, |_| {
                    anyhow::bail!("injected preparation failure")
                })
                .is_err()
        );
        let record = crate::RunRecord::read(&failed_storage).unwrap();
        assert_eq!(record.state, crate::RunRecordState::Failed);
        assert!(record.finished_at_unix_ms.is_some());
        assert_eq!(
            crate::RunBundle::read(&failed_storage).unwrap().run.state,
            pvisor_core::RunState::Failed
        );
        assert!(!crate::runtime::is_live(&failed_storage).unwrap());
    }

    #[test]
    fn safe_overlay_cwd_uses_original_path_only_on_linux() {
        let mut spec = RunSpec::process("run-1", "agent", "sh");
        let preparation = crate::PVisor::new()
            .resolve_run(spec.clone())
            .unwrap()
            .preparation;
        spec.metadata.insert(
            crate::executor::sandbox::REQUIRED_SANDBOX_KEY.into(),
            true.into(),
        );
        let config = pvisor_core::overlay::OverlayConfig {
            enabled: true,
            target: Some("/workspace".into()),
            stage_dir: Some("/stage".into()),
            ..Default::default()
        };
        let record = super::super::overlay::resolve_overlay_workspace(
            &config,
            std::path::Path::new("/runs"),
            "run-1",
        )
        .unwrap()
        .unwrap();
        let overlay = super::OverlayHint {
            merged_dir: Some(record.merged_dir.clone()),
            ..Default::default()
        };
        let expected = if cfg!(target_os = "linux") {
            &record.target
        } else {
            &record.merged_dir
        };
        assert_eq!(
            super::overlay_cwd(&spec, &preparation, &overlay, Some(&record)).as_ref(),
            Some(expected)
        );
    }

    #[test]
    fn absent_overlay_hint_preserves_configured_file_policy() {
        let mut config = pvisor_core::overlay::OverlayConfig {
            access_policy: pvisor_core::FileAccessPolicy::new(vec!["**/.ssh".into()], vec![])
                .unwrap(),
            ..Default::default()
        };
        super::apply_overlay_override(&mut config, &super::OverlayHint::default());
        assert_eq!(config.access_policy.deny(), ["**/.ssh"]);
        super::apply_overlay_override(
            &mut config,
            &super::OverlayHint {
                stage_dir: Some("/stage".into()),
                ..Default::default()
            },
        );
        assert!(config.access_policy.deny().is_empty());
    }

    #[test]
    fn gateway_loopback_urls_and_embedded_arguments_are_rewritten() {
        let mut spec = RunSpec::process("run-1", "agent", "codex");
        let RunInvocation::Process(process) = &mut spec.invocation;
        process
            .env
            .insert("OPENAI_BASE_URL".into(), "http://127.0.0.1:19081/v1".into());
        process
            .args
            .push("openai_base_url=\"http://127.0.0.1:19081/v1\"".into());

        rewrite_vm_gateway_implant(&mut spec, "127.0.0.1:19081");

        let RunInvocation::Process(process) = &spec.invocation;
        assert_eq!(
            process.env.get("OPENAI_BASE_URL").map(String::as_str),
            Some("http://192.0.2.1:19081/v1")
        );
        assert_eq!(
            process.args.last().map(String::as_str),
            Some("openai_base_url=\"http://192.0.2.1:19081/v1\"")
        );
        assert!(process.env["NO_PROXY"].contains("192.0.2.1"));
    }
}

#[cfg(test)]
mod peer_attachment_tests {
    use super::*;

    #[test]
    fn peer_attachment_publishes_real_identity_address_and_coverage() {
        let peers = crate::PeerNetworkSettings {
            network: format!(
                "peer-test-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            ),
            address: "192.0.2.11".parse().unwrap(),
            gateway: pvisor_overlaynet::api::ROUTER_IPV4,
            aliases: vec![],
        };
        let mut spec = RunSpec::process("peer-attachment", "test", "/bin/true");
        let attachment = start_vm_network(
            &mut spec,
            VmNetworkPrepareOpts {
                peers: Some(peers.clone()),
                network: Default::default(),
                controller: Arc::new(pvisor_core::PolicyControlController),
                execution_id: "execution-peer-attachment".into(),
            },
            None,
            InterceptionMetrics::default(),
            BandwidthRegistry::default(),
        )
        .unwrap();
        assert_eq!(spec.metadata["pvisor.network.guest_ipv4"], "192.0.2.11");
        assert_eq!(
            spec.metadata["pvisor.network.peers"]["network"],
            peers.network
        );
        assert!(vm_network_profile(&spec).peer_ipv4);
        let directory = peers.resolve().unwrap().directory;
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join("11/peer.json")).unwrap())
                .unwrap();
        assert_eq!(record["instance"], "execution-peer-attachment");
        attachment
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .shutdown()
            .unwrap();
        assert!(!directory.join("11/net.sock").exists());
        std::fs::remove_dir_all(directory).unwrap();

        // Untrusted input metadata cannot claim peer coverage on an isolated link.
        let attachment = start_vm_network(
            &mut spec,
            VmNetworkPrepareOpts {
                peers: None,
                network: Default::default(),
                controller: Arc::new(pvisor_core::PolicyControlController),
                execution_id: "execution-isolated".into(),
            },
            None,
            InterceptionMetrics::default(),
            BandwidthRegistry::default(),
        )
        .unwrap();
        assert!(!vm_network_profile(&spec).peer_ipv4);
        assert_eq!(spec.metadata["pvisor.network.guest_ipv4"], "192.0.2.2");
        attachment
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .shutdown()
            .unwrap();
    }
}
