//! Local image pool usage, reclamation and verification commands.
use super::*;
use pvisor::docker::PoolPruneOptions;

#[derive(Debug, Args)]
pub(in crate::cli) struct PruneImages {
    /// Delete all unreferenced revisions regardless of age. Requires quiescence.
    #[arg(long)]
    pub(super) all: bool,
    /// Keep unreferenced data younger than this duration, e.g. 24h.
    #[arg(long, value_name = "DURATION")]
    pub(super) until: Option<String>,
    /// Keep at most this much pool data, e.g. 20GB. Referenced data is never removed.
    #[arg(long, value_parser = builder::storage, value_name = "SIZE")]
    pub(super) keep_storage: Option<u64>,
    /// Report candidates without deleting anything.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Emit a machine-readable report.
    #[arg(long)]
    pub(super) json: bool,
    /// Do not prompt for confirmation.
    #[arg(short, long)]
    pub(super) force: bool,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct DfImages {
    /// Emit a machine-readable report.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct VerifyImages {
    /// Emit a machine-readable report.
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(in crate::cli) struct StatsImages {
    /// Query this cache endpoint instead of reporting the local image store.
    #[arg(long, value_name = "ENDPOINT")]
    pub(super) endpoint: Option<String>,
    /// Emit the raw JSON snapshot.
    #[arg(long)]
    pub(super) json: bool,
}

fn confirm(action: &str) -> anyhow::Result<bool> {
    use std::io::IsTerminal;
    ensure!(
        io::stdin().is_terminal(),
        "{action} requires --force without an interactive terminal"
    );
    eprintln!("WARNING! This removes unreferenced local image data, imports and projections.");
    eprint!("Are you sure you want to continue? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(super) fn prune(args: PruneImages) -> anyhow::Result<i32> {
    let until = args.until.as_deref().map(builder::age).transpose()?;
    if !args.dry_run && !args.force && !confirm("image prune")? {
        return Ok(0);
    }
    let report = Store::discover()?.prune_images(&PoolPruneOptions {
        all: args.all,
        until,
        keep_storage: args.keep_storage,
        dry_run: args.dry_run,
    })?;
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
    } else if args.dry_run {
        println!(
            "Would reclaim: {}B\nCandidate revisions: {}\nInterrupted imports: {}",
            report.bytes_removed, report.candidate_revisions, report.removed_staging
        );
    } else {
        println!(
            "Reclaimed: {}B\nRemoved revisions: {}\nRemoved objects: {}\nRemoved heads: {}\nInterrupted imports: {}\nStale projections: {}",
            report.bytes_removed,
            report.removed_revisions,
            report.removed_objects,
            report.removed_heads,
            report.removed_staging,
            report.removed_projections
        );
        if report.over_quota {
            println!("Referenced image data exceeds --keep-storage; no further data is removable.");
        }
    }
    Ok(0)
}

pub(super) fn df(args: DfImages) -> anyhow::Result<i32> {
    let usage = Store::discover()?.pool_usage()?;
    if args.json {
        println!("{}", serde_json::to_string(&usage)?);
    } else {
        println!(
            "Format: {}\nRevisions: {}\nHeads: {}\nObjects: {}\nMetadata: {}B\nContent: {}B\nTotal: {}B\nProjection files: {}\nProjection bytes: {}B\nRoots: {}",
            usage.format.as_deref().unwrap_or("uninitialized"),
            usage.revisions,
            usage.heads,
            usage.objects,
            usage.metadata_bytes,
            usage.data_bytes,
            usage.total_bytes,
            usage.projection_files,
            usage.projection_bytes,
            usage.roots
        );
    }
    Ok(0)
}

pub(super) fn verify(args: VerifyImages) -> anyhow::Result<i32> {
    let report = Store::discover()?.verify_images()?;
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "Verified revisions: {}\nVerified objects: {}\nVerified bytes: {}",
            report.revisions, report.objects, report.bytes
        );
    }
    Ok(0)
}

pub(super) fn stats(args: StatsImages) -> anyhow::Result<i32> {
    if let Some(endpoint) = args.endpoint {
        let token = std::env::var("PVISOR_CACHE_TOKEN").ok();
        let (response, _) = pvisor::cache::CacheClient::new(endpoint, token)?
            .request(pvisor::cache::Request::Stats)?;
        let pvisor::cache::Response::Stats { stats } = response else {
            anyhow::bail!("cache endpoint returned an unexpected response");
        };
        if args.json {
            println!("{stats}");
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(&stats)?)?
            );
        }
        return Ok(0);
    }
    // Server counters are process-local; without an endpoint report the local
    // store's durable usage, which is the useful fallback for daemonless runs.
    df(DfImages { json: args.json })
}
