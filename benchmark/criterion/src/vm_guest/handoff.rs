//! B-VM-GUEST-ENG: same-runner off/forced/auto diagnostics, outside the regression gate.
use super::{Subjects, duration, pvisor_command, rootfs};
use crate::filesystem::support::{Rng, records, run, save, sha};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{fmt::Write, fs, path::Path, time::Duration};

const MODES: [&str; 3] = ["0", "1", "auto"];

/// Compare both revisions with and without handoff when a native read trips
/// the sequential screen. These records do not participate in the gate.
pub(super) fn diagnose_reads(dir: &Path, arms: [&Subjects; 2], metrics: &[&str]) -> Result<()> {
    if metrics.is_empty() {
        return Ok(());
    }
    fs::create_dir(dir)?;
    let mut report = String::from(
        "### Both revisions: native passthrough read handoff (diagnostic only)\n\n\
         Uses a passthrough root, not the gate's private stage workspace.\n\
         Counters are from separate profiled VMs; hit/miss/inline counts include setup.\n\n\
         | Workload | Handoff | Main ms | Candidate ms | Paired median change | Main hit/miss/inline | Candidate hit/miss/inline |\n\
         |---|---|---:|---:|---:|---|---|\n",
    );
    for &metric in metrics {
        let mut samples = [const { [Vec::new(), Vec::new()] }; MODES.len()];
        let mut deltas = [const { Vec::new() }; MODES.len()];
        let mut counters_by_mode = [const { [String::new(), String::new()] }; MODES.len()];
        let mut rng = Rng(21341);
        for block in 0..=16u32 {
            let mut order = [0, 1, 2];
            rng.shuffle(&mut order);
            for mode_idx in order {
                let mode = MODES[mode_idx];
                let first = (block.count_ones() as usize + mode_idx) % 2;
                let mut trial = [0.0; 2];
                let profiling = block == 16;
                for index in [first, 1 - first] {
                    let logs = dir
                        .join(metric)
                        .join(mode)
                        .join(block.to_string())
                        .join(["main", "candidate"][index]);
                    let temp = tempfile::tempdir_in(dir)?;
                    let root = temp.path().join("root");
                    rootfs(&root, &arms[index].guest)?;
                    let mut cmd = pvisor_command(&arms[index].vm, &root, "rust-native", 1);
                    cmd.env("PVISOR_VM_FS_QUEUE_HANDOFF", mode)
                        .args(["--", "/probe", metric]);
                    if profiling {
                        cmd.env("PVISOR_FS_PROFILE", "1");
                    }
                    let (wall, stdout) = run(&mut cmd, &logs, Duration::from_secs(30), &[])?;
                    let elapsed = duration(&stdout, metric)?;
                    ensure!(elapsed <= wall, "guest duration exceeds VM lifetime");
                    if profiling {
                        let stderr = fs::read_to_string(logs.join("stderr.log"))?;
                        let profiles = records(&stderr, "pvisor-fs-profile ")?;
                        let counters = &profiles
                            .iter()
                            .find(|r| {
                                r["final_record"] == true && r["component"] == "virtio-fs-dispatch"
                            })
                            .context("no final dispatch profile")?["measurements"];
                        let units = |k: &str| counters[k]["units"].as_u64().unwrap_or(0);
                        let negotiated =
                            match (units("handoff_auto_queues"), units("handoff_forced_queues")) {
                                (0, 0) => "off/fallback",
                                (1.., 0) if mode == "auto" => "auto",
                                (0, 1..) if mode == "1" => "forced",
                                _ => anyhow::bail!("unexpected handoff mode for {metric}: {mode}"),
                            };
                        counters_by_mode[mode_idx][index] = format!(
                            "{}/{}/{} ({})",
                            units("handoff_hit"),
                            units("handoff_miss"),
                            units("vcpu_inline_metadata"),
                            negotiated
                        );
                    } else {
                        trial[index] = elapsed.as_secs_f64() * 1000.0;
                        samples[mode_idx][index].push(trial[index]);
                        save(
                            logs.join("result.json"),
                            &json!({"guest_ns": elapsed.as_nanos()}),
                        )?;
                    }
                }
                if !profiling {
                    deltas[mode_idx].push(100.0 * (trial[1] / trial[0] - 1.0));
                }
            }
        }
        for (((mode, times), changes), counts) in MODES
            .into_iter()
            .zip(samples)
            .zip(deltas)
            .zip(counters_by_mode)
        {
            let median = |mut samples: Vec<f64>| {
                samples.sort_by(f64::total_cmp);
                (samples[7] + samples[8]) / 2.0
            };
            let [main, candidate] = times.map(median);
            writeln!(
                report,
                "| {metric} | {mode} | {main:.3} | {candidate:.3} | {:+.2}% | {} | {} |",
                median(changes),
                counts[0],
                counts[1]
            )?;
        }
    }
    fs::write(dir.join("summary.md"), report)?;
    Ok(())
}

fn child_cpu_us() -> Result<i64> {
    let mut usage = std::mem::MaybeUninit::uninit();
    // SAFETY: getrusage initializes the supplied buffer on success.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) };
    ensure!(rc == 0, "getrusage: {}", std::io::Error::last_os_error());
    let usage = unsafe { usage.assume_init() };
    Ok([usage.ru_utime, usage.ru_stime]
        .iter()
        .map(|t| t.tv_sec * 1_000_000 + t.tv_usec)
        .sum())
}

pub(super) fn compare(dir: &Path, candidate: &Subjects, spacing_probe: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    const SEED: u64 = 21341;
    let mut rng = Rng(SEED);
    save(
        dir.join("inputs.json"),
        &json!({
            "seed": SEED, "runner": sha(&candidate.vm)?, "gate_probe": sha(&candidate.guest)?,
            "spacing_probe": sha(spacing_probe)?, "vcpus": 1, "memory_mib": 256
        }),
    )?;
    let mut report = String::from(concat!(
        "### Candidate queue handoff (diagnostic, not the gate)\n\n",
        "Medians over 15 fresh-VM blocks, same binary. Read time excludes think time; ",
        "CPU includes the whole VMM lifetime. Path counters come from a separate VM, including setup.\n\n",
        "| Workload | Requested | Guest ms | VMM CPU ms | Negotiated | Worker hits / misses | Inline metadata |\n",
        "|---|---|---:|---:|---|---:|---:|\n",
    ));
    for metric in [
        "disk-warm-read",
        "disk-shuffled-read",
        "disk-write-fsync",
        "disk-shuffled-overwrite-fsync",
        "dense",
        "spaced",
    ] {
        let probe = if matches!(metric, "dense" | "spaced") {
            spacing_probe
        } else {
            &candidate.guest
        };
        let mut samples = [[(0u64, 0i64); 15]; 3];
        // Block 15 verifies selected paths separately. Never time the profile as a trial.
        for block in 0..=15 {
            let mut order = [0, 1, 2];
            if block < 15 {
                rng.shuffle(&mut order);
            }
            for arm in order {
                let mode = MODES[arm];
                let logs = dir.join(metric).join(format!("{block}-{mode}"));
                let temp = tempfile::tempdir_in(dir)?;
                let root = temp.path().join("root");
                rootfs(&root, probe)?;
                let mut cmd = pvisor_command(&candidate.vm, &root, "rust-native", 1);
                cmd.env("PVISOR_VM_FS_QUEUE_HANDOFF", mode)
                    .args(["--", "/probe", metric]);
                if block == 15 {
                    cmd.env("PVISOR_FS_PROFILE", "1");
                }
                let before = child_cpu_us()?;
                let (wall, stdout) = run(&mut cmd, &logs, Duration::from_secs(30), &[])?;
                let cpu = child_cpu_us()? - before;
                let elapsed = duration(&stdout, metric)?;
                ensure!(elapsed <= wall && cpu > 0, "invalid handoff trial");
                if block < 15 {
                    let ns = elapsed.as_nanos() as u64;
                    samples[arm][block] = (ns, cpu);
                    save(
                        logs.join("result.json"),
                        &json!({"mode":mode,"guest_ns":ns,"whole_vm_cpu_us":cpu}),
                    )?;
                    continue;
                }
                let stderr = fs::read_to_string(logs.join("stderr.log"))?;
                let profiles = records(&stderr, "pvisor-fs-profile ")?;
                let counters = &profiles
                    .iter()
                    .find(|r| r["final_record"] == true && r["component"] == "virtio-fs-dispatch")
                    .context("no final dispatch profile")?["measurements"];
                let units = |k: &str| counters[k]["units"].as_u64().unwrap_or(0);
                let selected = match (units("handoff_auto_queues"), units("handoff_forced_queues"))
                {
                    (0, 0) => "off/fallback",
                    (1.., 0) if mode == "auto" => "auto",
                    (0, 1..) if mode == "1" => "forced",
                    _ => anyhow::bail!("unexpected handoff negotiation: {mode} {counters}"),
                };
                let mut times = samples[arm].map(|s| s.0);
                times.sort_unstable();
                let mut cpus = samples[arm].map(|s| s.1);
                cpus.sort_unstable();
                writeln!(
                    report,
                    "| {metric} | {mode} | {:.3} | {:.3} | {selected} | {} / {} | {} |",
                    times[7] as f64 / 1e6,
                    cpus[7] as f64 / 1e3,
                    units("handoff_hit"),
                    units("handoff_miss"),
                    units("vcpu_inline_metadata")
                )?;
            }
        }
    }
    fs::write(dir.join("summary.md"), report)?;
    Ok(())
}
