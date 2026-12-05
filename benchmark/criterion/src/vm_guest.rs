//! Benchmark: B-VM-GUEST-ENG (benchmark/REGISTRY.md#b-vm-guest-eng), role engineering A/B.
//! Motivation: catch guest CPU, memory, storage, tmpfs, virtio-fs metadata and
//! cross-vCPU wake regressions.
//! Conclusion sought: a per-kernel verdict per workload, with a fixed Firecracker reference.
//! Design: identical guest probe, fresh writable backing, guest clock and verified results.
//! Benchmark: B-VM-STARTUP-ENG (benchmark/REGISTRY.md#b-vm-startup-eng), role engineering A/B.
//! Measure Create → guest command entry, independent of VMM and control-plane readiness.
use crate::{
    command::measured_total,
    filesystem::support::{checked, clean, output, required, run, save, sha},
    vm_matrix::{self, GROUP, REFERENCE},
};
use anyhow::{Context, Result, ensure};
use criterion::{Criterion, SamplingMode};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

mod handoff;
pub(crate) mod publication;

struct Subjects {
    vm: PathBuf,
    firmware: PathBuf,
    guest: PathBuf,
    fc: PathBuf,
    kernel: PathBuf,
    stage_workloads: bool,
}

impl Subjects {
    fn prepared(guest: PathBuf, stage_workloads: bool) -> Result<Self> {
        Ok(Self {
            vm: required("PVISOR_BENCH_BINARY")?,
            firmware: required("PVISOR_BENCH_LINUX_FW")?,
            guest,
            fc: required("PVISOR_BENCH_FIRECRACKER")?,
            kernel: required("PVISOR_BENCH_FC_KERNEL")?,
            stage_workloads,
        })
    }

    fn prepare_template(&self, batch: &Path) -> Result<()> {
        let template = batch.join("template.ext4");
        let seed = tempfile::tempdir_in(batch)?;
        let root = seed.path().join("root");
        rootfs(&root, &self.guest)?;
        fs::File::create_new(&template)?.set_len(32 << 20)?;
        checked(
            Command::new("mke2fs")
                .args(["-q", "-F", "-t", "ext4", "-d"])
                .arg(root)
                .arg(template),
        )?;
        Ok(())
    }
}

fn rootfs(root: &Path, guest: &Path) -> Result<()> {
    fs::create_dir(root)?;
    for dir in ["dev", "ram", "work"] {
        fs::create_dir(root.join(dir))?;
    }
    fs::copy(guest, root.join("probe"))?;
    Ok(())
}

fn duration(stdout: &str, metric: &str) -> Result<Duration> {
    let mut lines = stdout.lines().filter(|s| s.starts_with("VM_GUEST_OK"));
    let line = lines.next().context("missing guest completion record")?;
    let ns: u64 = line
        .strip_prefix(&format!("VM_GUEST_OK {metric} "))
        .context("wrong guest metric")?
        .parse()?;
    ensure!(ns > 0 && lines.next().is_none(), "invalid guest result");
    Ok(Duration::from_nanos(ns))
}

fn pvisor_command(vm: &Path, root: &Path, backend: &str, cpus: u32) -> Command {
    let mut cmd = Command::new(vm);
    clean(&mut cmd);
    cmd.env("PVISOR_GUEST_KERNEL", backend)
        .arg("--rootfs")
        .arg(root)
        .arg("--cpus")
        .arg(cpus.to_string())
        .args(["--memory", "256", "--task-stdio"]);
    cmd
}

fn uses_stage(metric: &str) -> bool {
    matches!(
        metric.strip_suffix("-4vcpu").unwrap_or(metric),
        "disk-write-fsync"
            | "disk-warm-read"
            | "disk-shuffled-read"
            | "disk-shuffled-overwrite-fsync"
            | "fs-metadata-tree"
    )
}

impl Subjects {
    fn operation(
        &self,
        batch: &Path,
        logs: &Path,
        backend: &str,
        metric: &str,
        cpus: u32,
    ) -> Result<Duration> {
        let startup = metric == vm_matrix::DIRECT_START;
        fs::create_dir_all(logs)?;
        let backing = tempfile::tempdir_in(batch)?;
        let root = backing.path().join("root");
        let stage = (self.stage_workloads && backend != REFERENCE && uses_stage(metric))
            .then(|| backing.path().join("stage"));
        let mut cmd;
        if backend == REFERENCE {
            let image = backing.path().join("root.ext4");
            checked(
                Command::new("cp")
                    .args(["--reflink=auto", "--sparse=always"])
                    .arg(batch.join("template.ext4"))
                    .arg(&image),
            )?;
            let config = logs.join("config.json");
            save(
                &config,
                &json!({
                    "boot-source":{"kernel_image_path":self.kernel, "boot_args":format!(
                        "console=ttyS0 reboot=k panic=1 quiet pci=off rw root=/dev/vda init=/probe BENCH_METRIC={metric}")},
                    "machine-config":{"vcpu_count":cpus,"mem_size_mib":256},
                    "drives":[{"drive_id":"rootfs","path_on_host":image,
                        "is_root_device":true,"is_read_only":false,"cache_type":"Writeback"}],
                }),
            )?;
            cmd = Command::new(&self.fc);
            clean(&mut cmd);
            cmd.args(["--no-api", "--config-file"]).arg(config);
        } else {
            rootfs(&root, &self.guest)?;
            cmd = pvisor_command(&self.vm, &root, backend, cpus);
            if let Some(stage) = &stage {
                fs::create_dir(stage)?;
                cmd.arg("--stage-workspace").arg(stage);
            }
            if backend == "linux" {
                cmd.arg("--firmware").arg(&self.firmware);
            }
            cmd.args(["--", "/probe", metric]);
        }
        if startup {
            return crate::startup::guest_command_start(cmd, logs);
        }
        let (wall, stdout) = run(&mut cmd, logs, Duration::from_secs(30), &[])?;
        let elapsed = duration(&stdout, metric)?;
        ensure!(elapsed <= wall, "guest duration exceeds VM lifetime");
        if let Some(stage) = &stage {
            for path in [stage.join("lower"), root.join("work")] {
                ensure!(
                    fs::read_dir(&path)?.next().is_none(),
                    "changed {}",
                    path.display()
                );
            }
            ensure!(
                stage.join("upper").is_dir() && stage.join("work").is_dir(),
                "missing stage"
            );
        }
        save(
            logs.join("result.json"),
            &json!({"backend":backend,"metric":metric,"vcpus":cpus,"guest_ns":elapsed.as_nanos()}),
        )?;
        Ok(elapsed)
    }
}

/// Replay failed cells plus a guest-local control on the original runner, outside Criterion.
/// Derive commands from the fixed matrix, never from archived argv or comparison row names.
pub(crate) fn diagnose(batch: &Path) -> Result<()> {
    let batch = batch.canonicalize()?;
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(batch.join("comparison/comparison.json"))?)?;
    let threshold = report["threshold_pct"]
        .as_f64()
        .context("missing gate threshold")?;
    let rows = report["rows"]
        .as_array()
        .context("missing comparison rows")?;
    let builds = required("PVISOR_BENCH_REVISION_BUILDS")?;
    let subject = |arm: &str| -> Result<Subjects> {
        let vm = builds.join(format!("benchmark-build-{arm}/vm"));
        let subjects = Subjects {
            vm: vm.join("vm_api_case"),
            firmware: vm.join("libkrunfw.so.5"),
            guest: required("PVISOR_BENCH_GUEST")?,
            fc: required("PVISOR_BENCH_FIRECRACKER")?,
            kernel: required("PVISOR_BENCH_FC_KERNEL")?,
            stage_workloads: true,
        };
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(batch.join(arm).join("manifest.json"))?)?;
        ensure!(
            manifest["pvisor_workspace"] == "private-stage-for-disk-and-tree",
            "{arm} uses a different workspace protocol"
        );
        for (key, path) in [
            ("vm_sha256", &subjects.vm),
            ("firmware_sha256", &subjects.firmware),
            ("guest_sha256", &subjects.guest),
        ] {
            ensure!(manifest[key] == sha(path)?, "{arm} {key} mismatch");
        }
        Ok(subjects)
    };
    let arms = [
        ("main", subject("main")?),
        ("candidate", subject("candidate")?),
    ];
    let destination = batch.join("paired-diagnostic");
    fs::create_dir(&destination)?;
    let mut read_challenges = Vec::new();
    for (backend, name, metric, cpus) in vm_matrix::cells().filter(|(b, ..)| *b != REFERENCE) {
        let row = rows
            .iter()
            .find(|row| row["condition"] == name)
            .with_context(|| format!("missing comparison row: {name}"))?;
        let passed = row["passed"].as_bool().context("missing gate verdict")?;
        if !passed
            && backend == "rust-native"
            && cpus == 1
            && matches!(metric.as_str(), "disk-warm-read" | "disk-shuffled-read")
        {
            read_challenges.push(metric.clone());
        }
        if passed && name != "linux-tmpfs-shuffled-overwrite" {
            continue;
        }
        let mut changes = Vec::new();
        for block in 0..16u32 {
            // Balanced AB/BA order, also balanced in each consecutive group of four.
            let first = (block.count_ones() % 2) as usize;
            let mut ns = [0.0; 2];
            for index in [first, 1 - first] {
                let (arm, subjects) = &arms[index];
                let trial = destination.join(&name).join(block.to_string()).join(arm);
                ns[index] = subjects
                    .operation(&destination, &trial, backend, &metric, cpus)?
                    .as_nanos() as f64;
            }
            changes.push(100.0 * (ns[1] / ns[0] - 1.0));
        }
        changes.sort_by(f64::total_cmp);
        let median = (changes[7] + changes[8]) / 2.0;
        // The fourth-smallest of 16 paired changes is a conservative 95% lower
        // bound for the median; host stalls can move the median itself.
        let lower = changes[(changes.len() - 1) / 4];
        save(
            destination.join(&name).join("summary.json"),
            &json!({
                "condition": name, "gate_passed": passed, "blocks": changes.len(),
                "median_paired_change_pct": median,
                "lower_paired_change_pct": lower,
                "threshold_pct": threshold,
                "paired_passed": lower <= threshold
            }),
        )?;
        println!("{name}: 16 paired blocks, median change {median:+.2}%, lower bound {lower:+.2}%");
    }
    if let Some(probe) = std::env::var_os("PVISOR_BENCH_HANDOFF_PROBE") {
        handoff::compare(&batch.join("handoff"), &arms[1].1, &PathBuf::from(probe))?;
    }
    let reads: Vec<_> = read_challenges.iter().map(String::as_str).collect();
    handoff::diagnose_reads(
        &batch.join("paired-read-handoff"),
        [&arms[0].1, &arms[1].1],
        &reads,
    )?;
    Ok(())
}

pub fn register(c: &mut Criterion, startup: bool) -> Result<()> {
    let batch = output()?;
    let subjects = Subjects::prepared(required("PVISOR_BENCH_GUEST")?, !startup)?;
    let backing_fs = backing_fs(&batch)?;
    let status = fs::read_to_string("/proc/self/status")?;
    save(
        batch.join("manifest.json"),
        &json!({
            "benchmark":if startup {"B-VM-STARTUP-ENG"} else {"B-VM-GUEST-ENG"},
            "vcpus":if startup {json!(4)} else {json!(vm_matrix::GUEST_VCPU_COUNTS)},
            "memory_mib":256,
            "backing_fs":backing_fs,"host":checked(Command::new("uname").arg("-a"))?.trim(),
            "pvisor_workspace": if startup { "passthrough" } else { "private-stage-for-disk-and-tree" },
            "affinity":status.lines().find(|s| s.starts_with("Cpus_allowed_list:")),
            "harness_sha256":sha(&std::env::current_exe()?)?,
            "vm_sha256":sha(&subjects.vm)?,"firmware_sha256":sha(&subjects.firmware)?,
            "guest_sha256":sha(&subjects.guest)?,"firecracker_sha256":sha(&subjects.fc)?,
            "fc_kernel_sha256":sha(&subjects.kernel)?
        }),
    )?;
    fs::write(
        batch.join("probe.c"),
        if startup {
            include_str!("../../vm/startup_probe.c")
        } else {
            include_str!("../../vm/probe.c")
        },
    )?;
    fs::write(batch.join("vm_guest.rs"), include_str!("vm_guest.rs"))?;
    fs::write(batch.join("vm_matrix.rs"), include_str!("vm_matrix.rs"))?;
    subjects.prepare_template(&batch)?;

    let mut group = c.benchmark_group(if startup {
        vm_matrix::STARTUP_GROUP
    } else {
        GROUP
    });
    group
        .sample_size(10)
        .sampling_mode(SamplingMode::Flat)
        .warm_up_time(Duration::from_millis(100))
        .measurement_time(Duration::from_secs(1));
    let cells: Vec<_> = if startup {
        vm_matrix::BACKENDS
            .into_iter()
            .map(|b| {
                (
                    b,
                    format!("{b}-{}", vm_matrix::DIRECT_START),
                    vm_matrix::DIRECT_START.to_owned(),
                    4,
                )
            })
            .collect()
    } else {
        vm_matrix::cells().collect()
    };
    for (backend, name, metric, cpus) in cells {
        let logs = batch.join(&name);
        let mut index = 0u64;
        group.bench_function(name, |b| {
            b.iter_custom(|iters| {
                measured_total(iters, || {
                    index += 1;
                    let trial = logs.join(index.to_string());
                    subjects
                        .operation(&batch, &trial, backend, &metric, cpus)
                        .with_context(|| format!("see {}", trial.display()))
                })
                .expect("valid guest measurements")
            })
        });
    }
    if startup {
        crate::startup::startup_hits(&mut group, &batch)?;
    }
    Ok(())
}

fn backing_fs(batch: &Path) -> Result<String> {
    let filesystem = checked(Command::new("stat").args(["-f", "-c", "%T"]).arg(batch))?;
    let filesystem = filesystem.trim();
    ensure!(
        matches!(filesystem, "ext2/ext3" | "btrfs" | "xfs"),
        "use disk-backed ext4, btrfs or XFS for --output, got {filesystem}"
    );
    Ok(filesystem.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_workspace_cells_use_stage() {
        let results: Vec<_> = vm_matrix::cells()
            .filter(|(backend, _, metric, _)| *backend != REFERENCE && uses_stage(metric))
            .collect();
        assert_eq!(results.len(), 20);
        assert!(!uses_stage(vm_matrix::DIRECT_START));
        assert!(!uses_stage("fs-metadata-phases-4vcpu"));
    }

    #[test]
    fn completion_requires_one_matching_positive_duration() {
        assert_eq!(
            duration("boot\nVM_GUEST_OK cpu-integer 23\r\n", "cpu-integer").unwrap(),
            Duration::from_nanos(23)
        );
        for text in [
            "",
            "VM_GUEST_OK tmpfs-read 23",
            "VM_GUEST_OK cpu-integer 0",
            "VM_GUEST_OK cpu-integer -1",
            "VM_GUEST_OK cpu-integer 2\nVM_GUEST_OK cpu-integer 3",
        ] {
            assert!(duration(text, "cpu-integer").is_err());
        }
    }
}
