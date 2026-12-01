use pvisor_daemon::api::{PressureScheduler, PressureService};
mod cache_component;
mod prepared_image;
mod registries;
mod user_service;
use axum::serve::ListenerExt;
use clap::{Parser, Subcommand};
use pvisor_daemon::api::{
    self, Config, Daemon, DaemonService, MemoryPoolService, NativeRuntime, NativeRuntimeConfig,
    NativeRuntimeService,
};
use std::{net::SocketAddr, path::PathBuf};

const DEFAULT_IMAGES: &str = ".pvisor/images";

#[derive(Parser)]
#[command(
    version,
    about = "pVisor shared services: image cache, memory pool and VM sandboxes"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Schedule explicitly enrolled ordinary OCI executions; never prepares images.
    PressureServe {
        /// Fresh private state directory, retained on uncertainty.
        #[arg(long)]
        state: PathBuf,
        /// Frozen api::PressureConfig JSON; reads existing cgroup v2 counters.
        #[arg(long)]
        config: PathBuf,
    },
    /// Send a api::PressureEnvelope JSON file to the same-user scheduler.
    PressureRequest {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        request: PathBuf,
    },
    /// Start or reuse a detached same-user daemon; configuration is fixed until stopped.
    Start {
        #[command(flatten)]
        options: user_service::StartOptions,
    },
    /// Query the same-user daemon without starting it (JSON output).
    Status {
        #[command(flatten)]
        location: user_service::Location,
    },
    /// Stop the manager, preserving the pool and live VMs (JSON output).
    Stop {
        #[command(flatten)]
        location: user_service::Location,
    },
    #[command(hide = true)]
    UserService {
        #[command(flatten)]
        options: user_service::StartOptions,
    },
    #[command(hide = true)]
    ResolveMemoryPool {
        #[command(flatten)]
        location: user_service::Location,
    },
    /// Prepare a pooled native template or an explicitly supplied upstream service.
    PrepareImage(prepared_image::PrepareImage),
    /// Configure ordered V2 image registries (not OCI/Docker registry endpoints).
    Registry(registries::Registry),
    #[command(hide = true)]
    CacheWorker {
        #[arg(long)]
        listen: String,
        #[arg(long)]
        image_store: Option<PathBuf>,
    },
    /// Run the selected shared-service components under one daemon lifecycle.
    #[command(group(clap::ArgGroup::new("state_service").args(["sandbox", "memory_pool"]).multiple(true)))]
    Serve {
        /// Enable the cache component (disabled by default).
        #[arg(long)]
        cache: bool,
        /// Cache endpoint; defaults to PVISOR_CACHE_LOCATION / PVISOR_CACHE_SERVER.
        #[arg(long, requires = "cache")]
        cache_listen: Option<String>,
        /// Cache OCI staging directory; defaults to PVISOR_IMAGE_STORE.
        #[arg(long, requires = "cache")]
        cache_image_store: Option<PathBuf>,
        /// Enable the sandbox lifecycle API.
        #[arg(long, requires = "cgroup_root")]
        sandbox: bool,
        #[arg(long, default_value = "127.0.0.1:8080", requires = "sandbox")]
        listen: SocketAddr,
        /// Explicitly allow plaintext non-loopback serving; prefer a TLS proxy on loopback.
        #[arg(long, requires = "sandbox")]
        allow_insecure_listen: bool,
        /// Externally reachable host:port, without scheme/path. Required behind a proxy.
        #[arg(long, requires = "sandbox")]
        public_endpoint: Option<String>,
        /// Private persistent state. Keep the absolute path short for Unix control sockets.
        #[arg(long, default_value = ".pvisor/daemon", requires = "state_service")]
        state: PathBuf,
        /// Image repository; defaults to .pvisor/images, as in prepare-image.
        #[arg(long, requires = "sandbox")]
        images_dir: Option<PathBuf>,
        /// Soft target for the prepared image store; unreferenced data is
        /// reclaimed automatically and referenced data is never removed.
        #[arg(long, requires = "sandbox")]
        images_max_bytes: Option<u64>,
        /// Existing delegated cgroup v2 subtree for per-sandbox process-tree limits.
        #[arg(long, requires = "sandbox")]
        cgroup_root: Option<PathBuf>,
        #[arg(long, default_value_t = 32, requires = "sandbox")]
        max_sandboxes: usize,
        /// Total admitted CPU quota, in thousandths of one CPU. No implicit overcommit.
        #[arg(long, default_value_t = 4000, requires = "sandbox")]
        cpu_millis: u64,
        /// Admitted hard limits include each sandbox's supervisor and VM process tree.
        #[arg(long, default_value_t = 8 * 1024 * 1024 * 1024, requires = "sandbox")]
        memory_bytes: u64,
        #[arg(long, default_value_t = 86400, requires = "sandbox")]
        max_timeout_seconds: u64,
        /// Enable the daemon-owned experimental shared cold-page pool.
        #[arg(long)]
        memory_pool: bool,
        /// Linux physical sharing, or compression/deduplication (also macOS HVF).
        #[arg(long, value_enum, requires = "memory_pool")]
        memory_pool_mode: Option<pvisor_daemon::api::PoolMode>,
        /// Keep one parked VM per resource class (e.g. 4cx256M); repeat for more classes.
        #[arg(long, requires = "sandbox", value_parser = warm_profile)]
        warm_pool: Vec<api::WarmPoolProfile>,
    },
    /// Print the fixed protocol baseline, not a claim of full API support.
    Protocol,
    #[command(hide = true)]
    MemoryPool {
        #[arg(long)]
        directory: PathBuf,
    },
    #[command(hide = true)]
    NativeSupervisor {
        #[arg(long)]
        sandbox_dir: PathBuf,
    },
}

fn main() -> anyhow::Result<()> {
    // The re-executed VM runner enters namespaces before any Tokio threads exist.
    if pvisor::run_krun_internal_if_requested()? {
        return Ok(());
    }
    let args = Args::try_parse().unwrap_or_else(|error| {
        use clap::error::{ContextKind, ContextValue, ErrorKind};
        if error.kind() == ErrorKind::InvalidSubcommand
            && matches!(error.get(ContextKind::InvalidSubcommand), Some(ContextValue::String(name)) if name == "image")
        {
            eprintln!("Use pvisor image --help for image commands.");
        }
        error.exit()
    });
    match &args.command {
        Command::Start { options } => {
            return user_service::print(&user_service::start(options)?);
        }
        Command::Status { location } => {
            return user_service::print(&user_service::status(location)?);
        }
        Command::Stop { location } => {
            return user_service::print(&user_service::stop(location)?);
        }
        Command::ResolveMemoryPool { location } => {
            let status = user_service::start(&user_service::StartOptions {
                location: location.clone(),
                memory_pool: true,
                memory_pool_mode: None,
            })?;
            return user_service::print(&status.memory_pool.unwrap().socket);
        }
        _ => {}
    }
    if let Command::PrepareImage(options) = args.command {
        return options.run();
    }
    if let Command::Registry(options) = args.command {
        return options.run();
    }
    if let Command::CacheWorker {
        listen,
        image_store,
    } = args.command
    {
        return cache_component::worker(listen, image_store);
    }
    if let Command::MemoryPool { directory } = &args.command {
        return pvisor_daemon::api::PoolConfig::run(directory);
    }
    if matches!(args.command, Command::Protocol) {
        println!(
            "OpenSandbox {} ({})",
            api::OPENSANDBOX_VERSION,
            api::OPENSANDBOX_COMMIT
        );
        return Ok(());
    }
    if matches!(args.command, Command::NativeSupervisor { .. }) {
        // Exec resets descriptor-table capacity. Prepare in this fresh owner,
        // before Tokio or image workers share the table. This is optional;
        // resource limits must retain their existing startup/error behavior.
        let _ = pvisor::VmExecutor::prepare_process();
    }
    // Supervisors and discovery managers do not need a host-sized worker pool.
    let mut runtime = if matches!(
        args.command,
        Command::NativeSupervisor { .. } | Command::UserService { .. }
    ) {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    runtime.enable_all().build()?.block_on(run(args.command))
}

async fn run(command: Command) -> anyhow::Result<()> {
    match command {
        Command::PressureServe { state, config } => {
            let config = serde_json::from_slice(&std::fs::read(config)?)?;
            PressureScheduler::serve(state, config).await?;
        }
        Command::PressureRequest { socket, request } => {
            let request = serde_json::from_slice(&std::fs::read(request)?)?;
            let reply = PressureScheduler::exchange(&socket, &request).await?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        Command::UserService { options } => user_service::serve(options).await?,
        Command::Start { .. }
        | Command::Status { .. }
        | Command::Stop { .. }
        | Command::ResolveMemoryPool { .. } => unreachable!(),
        Command::PrepareImage(_)
        | Command::Registry(_)
        | Command::Protocol
        | Command::MemoryPool { .. }
        | Command::CacheWorker { .. } => {
            unreachable!()
        }
        Command::NativeSupervisor { sandbox_dir } => {
            NativeRuntime::run_supervisor(&sandbox_dir).await?;
        }
        Command::Serve {
            cache,
            cache_listen,
            cache_image_store,
            sandbox,
            listen,
            allow_insecure_listen,
            public_endpoint,
            state,
            images_dir,
            images_max_bytes,
            cgroup_root,
            max_sandboxes,
            cpu_millis,
            memory_bytes,
            max_timeout_seconds,
            memory_pool,
            memory_pool_mode,
            warm_pool,
        } => {
            anyhow::ensure!(
                cache || sandbox || memory_pool,
                "select at least one service: --cache, --memory-pool or --sandbox"
            );
            // Install handlers before publishing readiness or starting workers.
            // A manager stopped immediately after readiness must drain normally.
            let stop = shutdown()?;
            tokio::pin!(stop);
            #[cfg(target_os = "macos")]
            anyhow::ensure!(
                memory_pool_mode != Some(pvisor_daemon::api::PoolMode::Physical),
                "use --memory-pool-mode physical-pages for macOS physical sharing or compressed for cold compression"
            );
            let standalone_pool = if memory_pool && !sandbox {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&state)?;
                let socket = (pvisor_daemon::api::PoolConfig {
                    mode: memory_pool_mode
                        .unwrap_or(pvisor_daemon::api::PoolConfig::default().mode),
                    ..Default::default()
                })
                .ensure_service(&state, &std::env::current_exe()?.canonicalize()?)?;
                println!(
                    "{}",
                    serde_json::json!({"ready": true, "memory_pool": socket,
                        "shared_kernel_base": cfg!(all(target_os = "macos", target_arch = "aarch64"))
                            .then(|| socket.parent().unwrap().join("shared-kernel"))})
                );
                Some(socket)
            } else {
                None
            };
            // Prepare sandbox resources before starting optional components.
            let mut image_maintenance_images = None;
            let sandbox_service = if sandbox {
                validate_listen(listen, allow_insecure_listen)?;
                anyhow::ensure!(
                    cfg!(all(target_os = "linux", target_arch = "x86_64")),
                    "sandbox service requires Linux x86-64, KVM and delegated cgroup v2"
                );
                anyhow::ensure!(
                    (60..=365 * 24 * 60 * 60).contains(&max_timeout_seconds),
                    "timeout limit must be between 60 seconds and one year"
                );
                anyhow::ensure!(
                    !listen.ip().is_unspecified() || public_endpoint.is_some(),
                    "wildcard listen requires an explicit public endpoint"
                );
                let images_dir = images_dir
                    .unwrap_or_else(|| DEFAULT_IMAGES.into())
                    .canonicalize()?;
                image_maintenance_images = Some(images_dir.clone());
                let cgroup_root = cgroup_root
                    .ok_or_else(|| anyhow::anyhow!("sandbox requires --cgroup-root"))?
                    .canonicalize()?;
                let executable = std::env::current_exe()?.canonicalize()?;
                // Store::open creates and locks this directory before constructing the runtime.
                let runtime_state = if state.is_absolute() {
                    state.clone()
                } else {
                    std::env::current_dir()?.join(&state)
                };
                // Bind first: local port-zero instances publish their actual
                // authority and a bind failure never starts detached services.
                let listener = tokio::net::TcpListener::bind(listen).await?;
                let config = Config {
                    state_dir: state,
                    api_key: std::env::var("OPEN_SANDBOX_API_KEY").ok()
                        .or_else(|| std::env::var("E2B_API_KEY").ok())
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "sandbox requires OPEN_SANDBOX_API_KEY or E2B_API_KEY in the environment"
                            )
                        })?,
                    public_endpoint: public_endpoint.unwrap_or(listener.local_addr()?.to_string()),
                    max_sandboxes,
                    cpu_millis,
                    memory_bytes,
                    max_timeout_seconds,
                };
                let daemon = Daemon::open_native(config, warm_pool, move |owner| {
                    let runtime = NativeRuntime::new(NativeRuntimeConfig {
                        state_dir: runtime_state.canonicalize()?,
                        owner,
                        cgroup_root,
                        images_dir,
                        executable: executable.clone(),
                    })?;
                    let pool = if memory_pool {
                        Some(
                            (pvisor_daemon::api::PoolConfig {
                                mode: memory_pool_mode
                                    .unwrap_or(pvisor_daemon::api::PoolConfig::default().mode),
                                ..Default::default()
                            })
                            .ensure_service(&runtime_state.canonicalize()?, &executable)?,
                        )
                    } else {
                        None
                    };
                    Ok(runtime.with_memory_pool(pool))
                })
                .await?;
                Some((daemon, listener))
            } else {
                None
            };
            let mut cache = if cache {
                Some(cache_component::start(cache_listen, cache_image_store).await?)
            } else {
                None
            };
            let cache_endpoint = cache.as_ref().map(|cache| cache.endpoint().to_owned());
            let image_maintenance = if let (Some((daemon, _)), Some(images_dir)) =
                (sandbox_service.as_ref(), image_maintenance_images)
            {
                Some(daemon.start_image_maintenance(
                    images_dir,
                    images_max_bytes,
                    cache_endpoint,
                )?)
            } else {
                None
            };
            let mut maintenance = sandbox_service
                .as_ref()
                .map(|(daemon, _)| daemon.start_maintenance());
            let warm_owner = sandbox_service.as_ref().map(|(daemon, _)| daemon.clone());
            let (api_stop, api_stopped) = tokio::sync::oneshot::channel::<()>();
            let api_enabled = sandbox_service.is_some();
            let api = async {
                if let Some((daemon, listener)) = sandbox_service {
                    eprintln!(
                        "pVisor sandbox service listening on {}",
                        listener.local_addr()?
                    );
                    let router = daemon.router();
                    axum::serve(
                        listener.tap_io(|stream| {
                            let _ = stream.set_nodelay(true);
                        }),
                        router,
                    )
                    .with_graceful_shutdown(async {
                        let _ = api_stopped.await;
                    })
                    .await?;
                    return Ok(());
                }
                std::future::pending::<anyhow::Result<()>>().await
            };
            tokio::pin!(api);
            let (result, api_finished) = tokio::select! {
                _ = &mut stop => (Ok(()), false),
                result = &mut api => (result.and_then(|_| Err(anyhow::anyhow!("sandbox service exited unexpectedly"))), true),
                result = wait_maintenance(&mut maintenance) => (result, false),
                result = cache_component::wait(&mut cache) => (result, false),
                result = wait_pool(standalone_pool) => (result, false),
            };
            let _ = api_stop.send(());
            let drained = if api_enabled && !api_finished {
                tokio::time::timeout(std::time::Duration::from_secs(10), api)
                    .await
                    .map_err(|_| anyhow::anyhow!("sandbox service shutdown timed out"))
                    .and_then(|result| result)
            } else {
                Ok(())
            };
            if let Some(task) = maintenance {
                task.abort();
                let _ = task.await;
            }
            if let Some(task) = image_maintenance {
                task.abort();
                let _ = task.await;
            }
            let warm_stopped = if let Some(daemon) = warm_owner {
                tokio::time::timeout(std::time::Duration::from_secs(35), daemon.stop_warm_pool())
                    .await
                    .map_err(|_| anyhow::anyhow!("warm pool shutdown timed out"))
                    .and_then(|result| result)
            } else {
                Ok(())
            };
            let cache_stopped = if let Some(mut child) = cache {
                cache_component::stop(&mut child).await
            } else {
                Ok(())
            };
            result?;
            drained?;
            warm_stopped?;
            cache_stopped?;
        }
    }
    Ok(())
}

async fn wait_maintenance(task: &mut Option<tokio::task::JoinHandle<()>>) -> anyhow::Result<()> {
    let Some(running) = task.as_mut() else {
        return std::future::pending().await;
    };
    let result = running.await;
    *task = None;
    match result {
        Ok(()) => anyhow::bail!("sandbox maintenance exited unexpectedly"),
        Err(error) => anyhow::bail!("sandbox maintenance failed: {error}"),
    }
}

fn warm_profile(value: &str) -> Result<api::WarmPoolProfile, String> {
    let invalid = || "expected CPU cores and memory in MiB, for example 4cx256M".to_owned();
    let (cpu, memory) = value.split_once("cx").ok_or_else(invalid)?;
    let memory = memory.strip_suffix('M').ok_or_else(invalid)?;
    let number = |s: &str, min: u64, max: u64| {
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        s.parse::<u64>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(invalid)
    };
    Ok(api::WarmPoolProfile {
        cpu_millis: number(cpu, 1, 8)? * 1000,
        memory_bytes: number(memory, 6, u64::from(u32::MAX))? * 1024 * 1024,
    })
}

fn validate_listen(listen: SocketAddr, allow_insecure: bool) -> anyhow::Result<()> {
    let loopback = match listen.ip() {
        std::net::IpAddr::V4(ip) => ip.is_loopback(),
        std::net::IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map_or_else(|| ip.is_loopback(), |ip| ip.is_loopback()),
    };
    anyhow::ensure!(
        loopback || allow_insecure,
        "non-loopback plaintext listening requires --allow-insecure-listen; prefer a trusted TLS proxy with a loopback backend"
    );
    Ok(())
}

async fn wait_pool(socket: Option<PathBuf>) -> anyhow::Result<()> {
    let Some(socket) = socket else {
        return std::future::pending().await;
    };
    let mut client = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let stream = std::os::unix::net::UnixStream::connect(socket)?;
        pvisor::host_transport::authorize_host_peer_sync(&stream)?;
        Ok(pvisor::ram_backing::ipc::PoolClient::new(
            stream,
            std::time::Duration::from_secs(2),
        )?)
    })
    .await??;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tick.tick().await;
        client = tokio::task::spawn_blocking(move || client.stats().map(|_| client))
            .await?
            .map_err(|error| anyhow::anyhow!("memory-pool service unavailable: {error}"))?;
    }
}

fn shutdown() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
    // Detached native supervisors and durable ownership survive daemon-only restart.
}

#[cfg(test)]
mod tests {
    use super::*;
    use pvisor_daemon::api::PoolMode;

    #[tokio::test]
    async fn maintenance_completion_is_a_service_failure() {
        let mut maintenance = Some(tokio::spawn(async {}));
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            wait_maintenance(&mut maintenance),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), "sandbox maintenance exited unexpectedly");
        assert!(maintenance.is_none());
    }

    #[test]
    fn warm_pool_accepts_repeatable_resource_classes_only_for_sandboxes() {
        let args = Args::try_parse_from([
            "pvisor-daemon",
            "serve",
            "--sandbox",
            "--cgroup-root",
            "/cg",
            "--warm-pool",
            "4cx256M",
            "--warm-pool",
            "1cx64M",
        ])
        .unwrap();
        let Command::Serve { warm_pool, .. } = args.command else {
            unreachable!()
        };
        assert_eq!(
            warm_pool,
            [
                api::WarmPoolProfile {
                    cpu_millis: 4000,
                    memory_bytes: 256 * 1024 * 1024,
                },
                api::WarmPoolProfile {
                    cpu_millis: 1000,
                    memory_bytes: 64 * 1024 * 1024,
                },
            ]
        );
        for input in [
            "0cx256M", "9cx256M", "4cx0M", "ubuntu", "4cx256", "4cx+256M", "4cx256Mi",
        ] {
            assert!(warm_profile(input).is_err(), "{input}");
        }
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache",
                "--warm-pool",
                "4cx256M",
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--sandbox",
                "--cgroup-root",
                "/cg",
                "--deferred-root",
            ])
            .is_err()
        );
    }

    #[test]
    fn cluster_credentials_are_not_accepted_in_argv() {
        for flag in ["--cluster-secret", "--cluster-key"] {
            let error = Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache",
                flag,
                "canary-cluster-secret",
            ])
            .err()
            .unwrap()
            .to_string();
            assert!(error.contains(flag));
            assert!(!error.contains("canary-cluster-secret"));
        }
        for command in ["start", "user-service"] {
            assert!(
                Args::try_parse_from([
                    "pvisor-daemon",
                    command,
                    "--cluster-listen",
                    "127.0.0.1:9000"
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn retired_cluster_flags_are_rejected() {
        for options in [
            vec!["--cluster-listen", "127.0.0.1:9000"],
            vec!["--cluster-seed", "127.0.0.1:9001"],
            vec!["--cluster-image", "ubuntu"],
            vec!["--allow-insecure-peer-http"],
        ] {
            let mut args = vec![
                "pvisor-daemon",
                "serve",
                "--sandbox",
                "--cgroup-root",
                "/groups",
            ];
            args.extend(options);
            let error = Args::try_parse_from(args).err().unwrap().to_string();
            assert!(error.contains("unexpected argument"), "{error}");
        }
    }

    #[test]
    fn non_loopback_plaintext_requires_explicit_opt_in() {
        for address in ["127.0.0.1:8080", "[::1]:8080", "[::ffff:127.0.0.1]:8080"] {
            assert!(validate_listen(address.parse().unwrap(), false).is_ok());
        }
        for address in [
            "0.0.0.0:8080",
            "[::]:8080",
            "192.0.2.1:8080",
            "[2001:db8::1]:8080",
            "[::ffff:192.0.2.1]:8080",
        ] {
            assert!(validate_listen(address.parse().unwrap(), false).is_err());
            assert!(validate_listen(address.parse().unwrap(), true).is_ok());
        }
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache",
                "--allow-insecure-listen"
            ])
            .is_err()
        );
    }

    #[test]
    fn lifecycle_credentials_are_not_accepted_in_argv() {
        let error = Args::try_parse_from([
            "pvisor-daemon",
            "serve",
            "--sandbox",
            "--images-dir",
            "/images",
            "--cgroup-root",
            "/groups",
            "--api-key",
            "canary-lifecycle-secret",
        ])
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains("--api-key"));
        assert!(!error.contains("canary-lifecycle-secret"));
        let help = Args::try_parse_from(["pvisor-daemon", "serve", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(!help.contains("--api-key"));
    }

    #[test]
    fn registry_configuration_operations_parse() {
        for args in [
            vec!["registry"],
            vec!["registry", "list"],
            vec![
                "registry",
                "add",
                "cdn",
                "https://mirror.example/pvisor",
                "--download-only",
            ],
            vec!["registry", "move", "cdn", "1"],
            vec!["registry", "remove", "cdn"],
        ] {
            let mut command = vec!["pvisor-daemon"];
            command.extend(args);
            assert!(Args::try_parse_from(command).is_ok());
        }
    }

    #[test]
    fn retired_image_subcommand_is_rejected_and_services_still_parse() {
        for options in [
            vec![],
            vec!["--public", "--to", "s3://images/releases"],
            vec!["--private"],
            vec!["--pull"],
            vec!["--from", "https://mirror.example/releases/revision"],
            vec!["--from", &"b".repeat(59)],
        ] {
            let mut command = vec!["pvisor-daemon", "image", "python"];
            command.extend(options);
            assert_eq!(
                Args::try_parse_from(command).err().unwrap().kind(),
                clap::error::ErrorKind::InvalidSubcommand,
            );
        }
        assert_eq!(
            Args::try_parse_from(["pvisor-daemon", "image-manage", "--help"])
                .err()
                .unwrap()
                .kind(),
            clap::error::ErrorKind::InvalidSubcommand,
        );
        for option in ["--ipfs", "--ipfs-repo"] {
            let error = Args::try_parse_from(["pvisor-daemon", "serve", "--cache", option])
                .err()
                .unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--sandbox",
                "--cgroup-root",
                "/groups"
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--sandbox",
                "--cgroup-root",
                "/groups",
                "--images-max-bytes",
                "1048576"
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache",
                "--images-max-bytes",
                "1048576"
            ])
            .is_err()
        );
    }

    #[test]
    fn composite_service_selection_and_component_options() {
        assert!(matches!(
            Args::try_parse_from(["pvisor-daemon", "serve", "--cache"])
                .unwrap()
                .command,
            Command::Serve {
                cache: true,
                sandbox: false,
                images_dir: None,
                ..
            }
        ));
        assert!(Args::try_parse_from(["pvisor-daemon", "cache"]).is_err());
        assert!(Args::try_parse_from(["pvisor-daemon", "serve", "--sandbox"]).is_err());
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache-listen",
                "unix:///tmp/cache.sock"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--cache",
                "--sandbox",
                "--images-dir",
                "/images",
                "--cgroup-root",
                "/groups"
            ])
            .is_ok()
        );
    }

    #[test]
    fn sandbox_options_cannot_implicitly_select_or_configure_a_disabled_component() {
        for options in [
            vec!["--images-dir", "/images", "--cgroup-root", "/groups"],
            vec!["--listen", "127.0.0.1:8081"],
            vec!["--public-endpoint", "example.test:8080"],
            vec!["--state", "/state"],
            vec!["--max-sandboxes", "2"],
            vec!["--cpu-millis", "1000"],
            vec!["--memory-bytes", "1073741824"],
            vec!["--max-timeout-seconds", "60"],
        ] {
            let mut args = vec!["pvisor-daemon", "serve", "--cache"];
            args.extend(options);
            assert!(Args::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn memory_pool_can_run_without_linux_sandbox_services() {
        assert!(matches!(
            Args::try_parse_from([
                "pvisor-daemon",
                "serve",
                "--memory-pool",
                "--state",
                "/private/pool",
                "--memory-pool-mode",
                "compressed"
            ])
            .unwrap()
            .command,
            Command::Serve {
                memory_pool: true,
                sandbox: false,
                cache: false,
                memory_pool_mode: Some(PoolMode::Compressed),
                ..
            }
        ));
        assert!(
            Args::try_parse_from(["pvisor-daemon", "serve", "--memory-pool-mode", "compressed"])
                .is_err()
        );
    }

    #[test]
    fn compressed_pool_selection_requires_explicit_pool_enablement() {
        let base = [
            "pvisor-daemon",
            "serve",
            "--sandbox",
            "--images-dir",
            "/images",
            "--cgroup-root",
            "/groups",
        ];
        let mut args = base.to_vec();
        args.extend(["--memory-pool-mode", "compressed"]);
        assert!(Args::try_parse_from(&args).is_err());
        args.push("--memory-pool");
        assert!(matches!(
            Args::try_parse_from(&args).unwrap().command,
            Command::Serve {
                memory_pool: true,
                memory_pool_mode: Some(PoolMode::Compressed),
                ..
            }
        ));
        assert!(matches!(
            Args::try_parse_from(base).unwrap().command,
            Command::Serve {
                memory_pool: false,
                memory_pool_mode: None,
                ..
            }
        ));
    }
}
