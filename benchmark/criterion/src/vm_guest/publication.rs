//! Benchmark: B-GUEST-KERNEL (benchmark/REGISTRY.md#b-guest-kernel), role user-facing.
//! Motivation: choose a guest kernel based on the operations a task repeats.
//! Conclusion sought: per-operation medians and paired difference intervals.
//! Design: 30 balanced randomized blocks of three fresh 4-vCPU KVM guests per operation.

use super::{Subjects, backing_fs, checked, fs, json, output, required, save, sha, vm_matrix};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeSet, path::Path, process::Command};

const BLOCKS: usize = 30;
const SEED: u64 = 0x7067_6b32_3032_3601;
const PERMUTATIONS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];

pub(crate) fn measure() -> Result<()> {
    let batch = output()?;
    let runtime = Subjects::prepared(required("PVISOR_BENCH_GUEST")?, false)?;
    let startup = Subjects::prepared(required("PVISOR_BENCH_STARTUP_GUEST")?, false)?;
    let filesystem = backing_fs(&batch)?;
    save(
        batch.join("manifest.json"),
        &json!({
            "benchmark": "B-GUEST-KERNEL",
            "blocks_per_operation": BLOCKS, "seed": SEED, "vcpus": 4, "memory_mib": 256,
            "backing_fs": filesystem, "affinity": physical_affinity()?,
            "host": checked(Command::new("uname").arg("-a"))?.trim(),
            "harness_sha256": sha(&std::env::current_exe()?)?,
            "vm_sha256": sha(&runtime.vm)?, "linux_fw_sha256": sha(&runtime.firmware)?,
            "firecracker_sha256": sha(&runtime.fc)?, "fc_kernel_sha256": sha(&runtime.kernel)?,
            "runtime_probe_sha256": sha(&runtime.guest)?, "startup_probe_sha256": sha(&startup.guest)?,
        }),
    )?;
    for (name, contents) in [
        ("publication.rs", include_str!("publication.rs")),
        ("vm_guest.rs", include_str!("../vm_guest.rs")),
        ("vm_matrix.rs", include_str!("../vm_matrix.rs")),
        ("probe.c", include_str!("../../../vm/probe.c")),
        (
            "startup_probe.c",
            include_str!("../../../vm/startup_probe.c"),
        ),
    ] {
        fs::write(batch.join(name), contents)?;
    }
    let direct = batch.join("direct");
    let guest = batch.join("guest");
    fs::create_dir(&direct)?;
    fs::create_dir(&guest)?;
    startup.prepare_template(&direct)?;
    runtime.prepare_template(&guest)?;
    let mut seed = SEED;
    let mut rows = vec![operation(
        &startup,
        &direct,
        vm_matrix::DIRECT_START,
        &mut seed,
    )?];
    for (_, _, metric, _) in vm_matrix::cells()
        .filter(|(backend, _, _, cpus)| *backend == vm_matrix::BACKENDS[0] && *cpus == 4)
    {
        rows.push(operation(&runtime, &guest, &metric, &mut seed)?);
    }
    save(batch.join("summary.json"), &json!(rows))
}

fn physical_affinity() -> Result<Vec<usize>> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) } == 0,
        "query CPU affinity: {}",
        std::io::Error::last_os_error()
    );
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) })
        .collect();
    ensure!(cpus.len() == 4, "bind to exactly four logical CPUs");
    let mut cores = BTreeSet::new();
    for cpu in &cpus {
        let siblings = fs::read_to_string(format!(
            "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
        ))?;
        ensure!(
            cores.insert(siblings),
            "bind to four distinct physical cores"
        );
    }
    Ok(cpus)
}

fn schedule(seed: &mut u64) -> Vec<[usize; 3]> {
    let mut result = Vec::with_capacity(BLOCKS);
    for _ in 0..BLOCKS / PERMUTATIONS.len() {
        let mut batch = PERMUTATIONS;
        for i in (1..batch.len()).rev() {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            batch.swap(i, (*seed % (i + 1) as u64) as usize);
        }
        result.extend(batch);
    }
    result
}

fn operation(
    subjects: &Subjects,
    batch: &Path,
    metric: &str,
    seed: &mut u64,
) -> Result<serde_json::Value> {
    let logs = batch.join(metric);
    let run = |block: &str, order: [usize; 3]| -> Result<[f64; 3]> {
        let path = logs.join(block);
        fs::create_dir_all(&path)?;
        save(
            path.join("order.json"),
            &json!(order.map(|i| vm_matrix::BACKENDS[i])),
        )?;
        let mut values = [0.; 3];
        for index in order {
            let backend = vm_matrix::BACKENDS[index];
            let arm = path.join(backend);
            values[index] = subjects
                .operation(batch, &arm, backend, metric, 4)
                .with_context(|| format!("trial failed: {}", arm.display()))?
                .as_secs_f64()
                * 1000.;
        }
        Ok(values)
    };
    run("warmup", PERMUTATIONS[0])?;
    let blocks = schedule(seed)
        .into_iter()
        .enumerate()
        .map(|(i, order)| run(&format!("{i:02}"), order))
        .collect::<Result<Vec<_>>>()?;
    let row = summarize(metric, &blocks);
    save(logs.join("summary.json"), &row)?;
    println!("{row}");
    Ok(row)
}

fn summarize(metric: &str, blocks: &[[f64; 3]]) -> serde_json::Value {
    assert_eq!(blocks.len(), BLOCKS);
    let sorted = |select: fn(&[f64; 3]) -> f64| {
        let mut values: Vec<_> = blocks.iter().map(select).collect();
        values.sort_by(f64::total_cmp);
        values
    };
    let median = |v: &[f64]| (v[14] + v[15]) / 2.;
    let arm = |select| median(&sorted(select));
    let contrast = |select| {
        let v = sorted(select);
        // For n=30, binomial sign coverage of ranks [10,21] is 95.72%.
        json!({"median": median(&v), "ci95": [v[9], v[20]]})
    };
    json!({
        "metric": metric, "n": BLOCKS,
        "p50_ms": [arm(|v| v[0]), arm(|v| v[1]), arm(|v| v[2])],
        "rust_minus_linux_ms": contrast(|v| v[1] - v[0]),
        "rust_minus_firecracker_ms": contrast(|v| v[1] - v[2]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_six_blocks_have_each_order_once() {
        let mut seed = SEED;
        let orders = schedule(&mut seed);
        assert_eq!(orders.len(), BLOCKS);
        let expected = BTreeSet::from(PERMUTATIONS);
        for group in orders.chunks_exact(6) {
            assert_eq!(group.iter().copied().collect::<BTreeSet<_>>(), expected);
        }
        assert_ne!(orders, schedule(&mut (SEED + 1)));
    }

    #[test]
    fn interval_uses_paired_differences_not_differences_of_arm_medians() {
        let blocks: Vec<_> = [[1., 101., 10.], [11., 2., 10.], [21., 3., 10.]]
            .into_iter()
            .cycle()
            .take(BLOCKS)
            .collect();
        let summary = summarize("example", &blocks);
        assert_eq!(summary["p50_ms"], json!([11., 3., 10.]));
        assert_eq!(
            summary["rust_minus_linux_ms"],
            json!({"median": -9., "ci95": [-18., 100.]})
        );
        assert_eq!(
            summary["rust_minus_firecracker_ms"]["ci95"],
            json!([-8., 91.])
        );
    }
}
