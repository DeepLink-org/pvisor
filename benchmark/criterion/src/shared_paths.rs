//! Benchmark: B-FS-ENG and B-VM-GUEST-ENG, engineering A/B; B-FS-DIAG for separate profiles.
//! Compare workspace policies for repeated search, and host-confirmed publication paths.
//! Keep output validation and diagnostic runs out of the timing windows.
use crate::filesystem::support::{Rng, checked, clean, output, required, run, save, sha};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command, time::Duration};

const ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];
const SEED: u64 = 290112;

fn blocks(
    root: &Path,
    arms: [&str; 3],
    mut trial: impl FnMut(&Path, &str) -> Result<Value>,
) -> Result<()> {
    let mut rng = Rng(SEED);
    let mut one = |block: &str, order: [usize; 3]| -> Result<()> {
        let dir = root.join(block);
        fs::create_dir_all(&dir)?;
        save(dir.join("order.json"), &json!(order.map(|i| arms[i])))?;
        for i in order {
            let logs = dir.join(arms[i]);
            fs::create_dir(&logs)?;
            let result = trial(&logs, arms[i]).with_context(|| logs.display().to_string())?;
            save(logs.join("result.json"), &result)?;
        }
        Ok(())
    };
    one("warmup", ORDERS[0])?;
    for group in 0..3 {
        let mut orders = ORDERS;
        rng.shuffle(&mut orders);
        for (i, order) in orders.into_iter().enumerate() {
            one(&format!("{:02}", group * 6 + i), order)?;
        }
    }
    Ok(())
}

fn subject(binary: &Path, profile: bool) -> Command {
    let mut cmd = Command::new(binary);
    clean(&mut cmd);
    cmd.env("PVISOR_GUEST_KERNEL", "rust-native");
    if profile {
        cmd.env("PVISOR_FS_PROFILE", "1");
    }
    cmd
}

fn profiles(logs: &Path, devices: usize) -> Result<()> {
    let stderr = fs::read_to_string(logs.join("stderr.log"))?;
    let records = |prefix: &str| -> Result<Vec<Value>> {
        let mut found = Vec::new();
        for line in stderr.lines().filter_map(|l| l.strip_prefix(prefix)) {
            let row: Value = serde_json::from_str(line)?;
            if row["component"] == "virtio-fs-protocol" {
                found.push(row);
            }
        }
        Ok(found)
    };
    let starts = records("pvisor-fs-profile-start ")?;
    let finals = records("pvisor-fs-profile ")?
        .into_iter()
        .filter(|row| row["final_record"] == true)
        .collect::<Vec<_>>();
    ensure!(
        starts.len() == devices && finals.len() == devices,
        "wrong protocol device count"
    );
    let mut ordered = Vec::new();
    for start in starts {
        let mut matching = finals
            .iter()
            .filter(|row| row["pid"] == start["pid"] && row["instance"] == start["instance"]);
        let report = matching.next().context("missing final protocol report")?;
        ensure!(matching.next().is_none(), "duplicate final protocol report");
        ordered.push(report);
    }
    save(logs.join("profiles.json"), &json!(ordered))
}

fn search_output(mut data: &[u8], oracle: &[u8], rounds: usize) -> Result<Value> {
    let mut times = Vec::new();
    for round in 1..=rounds {
        let end = data
            .iter()
            .position(|&c| c == b'\n')
            .context("search header")?;
        let header = std::str::from_utf8(&data[..end])?;
        let fields: Vec<_> = header.split_ascii_whitespace().collect();
        ensure!(
            fields.len() == 4 && fields[0] == "SEARCH" && fields[1].parse::<usize>()? == round,
            "wrong search round"
        );
        let ns = fields[2].parse::<u64>()?;
        ensure!(
            ns > 0 && fields[3].parse::<usize>()? == oracle.len(),
            "wrong search length/time"
        );
        data = data[end + 1..]
            .strip_prefix(oracle)
            .context("search output differs from oracle")?;
        times.push(ns);
    }
    ensure!(data.is_empty(), "unexpected search output");
    Ok(json!({"search_ns": times}))
}

pub(crate) fn measure() -> Result<()> {
    let batch = output()?;
    let vm = required("PVISOR_BENCH_BINARY")?;
    let metadata = required("PVISOR_BENCH_WORKSPACE_VM")?;
    let root = required("PVISOR_BENCH_TOOLS_ROOT")?;
    let tree = required("PVISOR_BENCH_SEARCH_TREE")?;
    let oracle = fs::read(required("PVISOR_BENCH_SEARCH_ORACLE")?)?;
    let search = required("PVISOR_BENCH_SEARCH_PROBE")?;
    let phases = required("PVISOR_BENCH_GUEST")?;
    let packed = required("PVISOR_BENCH_TREE_ONCE")?;
    let staged = required("PVISOR_BENCH_TREE_PROBE")?;
    ensure!(!oracle.is_empty(), "search must match files");
    ensure!(
        checked(Command::new("stat").args(["-f", "-c", "%T"]).arg(&batch))?.trim() == "btrfs",
        "shared-path cohort requires Btrfs backing"
    );
    let status = fs::read_to_string("/proc/self/status")?;
    ensure!(
        status.lines().any(|s| s
            .strip_prefix("Cpus_allowed_list:")
            .is_some_and(|v| v.trim() == "2-5")),
        "bind to CPUs 2-5 for this cohort"
    );
    save(
        batch.join("manifest.json"),
        &json!({
            "benchmarks": ["B-FS-ENG", "B-FS-DIAG", "B-VM-GUEST-ENG"],
            "host": checked(Command::new("uname").arg("-a"))?, "cpus": "2-5",
            "seed": SEED, "blocks": 18, "guest_memory_mib": 256,
            "vm": sha(&vm)?, "workspace_vm": sha(&metadata)?, "harness": sha(&std::env::current_exe()?)?,
            "search": sha(&search)?, "phases": sha(&phases)?, "packed_driver": sha(&packed)?,
            "tree_probe": sha(&staged)?, "rg": sha(&root.join("usr/bin/rg"))?,
        }),
    )?;
    let search_trial = |logs: &Path, arm: &str, prefix: Option<usize>| -> Result<Value> {
        let rounds = prefix.unwrap_or(3);
        let fixture = logs.join("fixture");
        fs::create_dir(&fixture)?;
        for part in ["lower", "target"] {
            let mount = fixture.join(part);
            fs::create_dir(&mount)?;
            checked(
                Command::new("cp")
                    .args(["-a", "--reflink=auto"])
                    .arg(&tree)
                    .arg(mount.join("tree")),
            )?;
        }
        let mut cmd = subject(&metadata, prefix.is_some());
        cmd.arg(&root)
            .arg("-")
            .arg(&search)
            .arg("rust-workspace-ab")
            .arg(&fixture)
            .arg(arm)
            .arg(rounds.to_string());
        let (wall, out) = run(&mut cmd, logs, Duration::from_secs(30), &[])?;
        let row = search_output(out.as_bytes(), &oracle, rounds)?;
        ensure!(
            row["search_ns"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_u64().unwrap())
                .sum::<u64>() as u128
                <= wall.as_nanos(),
            "search spans exceed VM lifetime"
        );
        for part in ["lower", "target"] {
            checked(
                Command::new("diff")
                    .args(["-r", "--no-dereference"])
                    .arg(&tree)
                    .arg(fixture.join(part).join("tree")),
            )?;
        }
        ensure!(
            !fixture.join("stage/upper/tree").exists(),
            "search copied input into the upper"
        );
        if prefix.is_some() {
            profiles(logs, 2)?;
        }
        fs::remove_dir_all(fixture)?;
        Ok(row)
    };
    let search_arms = ["live", "exclusive", "stage"];
    blocks(&batch.join("search"), search_arms, |logs, arm| {
        search_trial(logs, arm, None)
    })?;
    for arm in search_arms {
        for rounds in 0..=3 {
            let logs = batch
                .join("search-profile")
                .join(arm)
                .join(rounds.to_string());
            fs::create_dir_all(&logs)?;
            search_trial(&logs, arm, Some(rounds)).with_context(|| logs.display().to_string())?;
        }
    }
    for i in 0..19 {
        let logs = batch.join("phases").join(if i == 0 {
            "warmup".into()
        } else {
            format!("{:02}", i - 1)
        });
        phase_trial(&logs, &vm, &phases, None).with_context(|| logs.display().to_string())?;
    }
    for i in 0..3 {
        for prefix in 0..=4 {
            let logs = batch.join("phases-profile").join(format!("{i}/{prefix}"));
            phase_trial(&logs, &vm, &phases, Some(prefix))
                .with_context(|| logs.display().to_string())?;
        }
    }
    blocks(
        &batch.join("publish"),
        ["shared", "local", "pack"],
        |logs, arm| {
            let mut cmd = subject(&packed, false);
            let trial = logs.join("trial");
            cmd.arg(&vm).arg(&staged).arg(arm).arg(&trial);
            let (wall, out) = run(&mut cmd, logs, Duration::from_secs(30), &[])?;
            let row: Value = serde_json::from_str(&out)?;
            let ns = row["end_to_end_ns"]
                .as_u64()
                .context("missing completion time")?;
            ensure!(
                row["arm"] == arm && ns > 0 && u128::from(ns) <= wall.as_nanos(),
                "invalid publication result"
            );
            fs::remove_dir_all(trial)?;
            Ok(row)
        },
    )?;
    save(
        batch.join("complete.json"),
        &json!({"blocks":18, "profiles_per_phase":3}),
    )
}

fn phase_trial(logs: &Path, vm: &Path, probe: &Path, prefix: Option<usize>) -> Result<()> {
    let root = logs.join("root");
    fs::create_dir_all(root.join("work"))?;
    fs::create_dir(root.join("dev"))?;
    fs::copy(probe, root.join("probe"))?;
    let metric = prefix.map_or_else(
        || "fs-metadata-phases-4vcpu".to_owned(),
        |i| format!("fs-metadata-prefix{i}-4vcpu"),
    );
    let mut cmd = subject(vm, prefix.is_some());
    cmd.arg("--rootfs").arg(&root).args([
        "--cpus",
        "4",
        "--memory",
        "256",
        "--task-stdio",
        "--",
        "/probe",
        &metric,
    ]);
    let (wall, out) = run(&mut cmd, logs, Duration::from_secs(30), &[])?;
    let mut lines = out.lines();
    let spans = lines
        .next()
        .and_then(|l| l.strip_prefix("TREE_PHASES "))
        .context("missing phase spans")?
        .split_ascii_whitespace()
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()?;
    ensure!(
        spans.len() == 4
            && (prefix.is_some() || spans.iter().all(|&ns| ns > 0))
            && u128::from(spans.iter().sum::<u64>()) <= wall.as_nanos(),
        "invalid phase spans"
    );
    let marker = format!("VM_GUEST_OK {metric} ");
    ensure!(
        lines
            .next()
            .and_then(|l| l.strip_prefix(&marker))
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|ns| ns > 0)
            && lines.next().is_none(),
        "missing guest completion"
    );
    let work = root.join("work");
    if matches!(prefix, Some(1 | 2)) {
        ensure!(fs::read_dir(&work)?.count() == 32, "missing directories");
        for d in 0..32 {
            let dir = work.join(format!("benchmeta-{d:02}"));
            ensure!(fs::read_dir(&dir)?.count() == 32, "missing files");
            for f in 0..32 {
                let file = fs::symlink_metadata(dir.join(format!("f{f:02}")))?;
                ensure!(file.is_file() && file.len() == 0, "invalid file");
            }
        }
    } else {
        ensure!(
            fs::read_dir(&work)?.next().is_none(),
            "tree was not removed"
        );
    }
    if prefix.is_some() {
        profiles(logs, 1)?;
    } else {
        save(
            logs.join("result.json"),
            &json!({"create_ns": spans[0],"stat_ns": spans[1],
            "delete_ns": spans[2], "sync_ns": spans[3]}),
        )?;
    }
    fs::remove_dir_all(root)?;
    Ok(())
}
