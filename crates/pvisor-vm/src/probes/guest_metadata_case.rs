//! Real guest directory-cache and deferred-open contracts through the public API.
use pvisor_overlay_core::LayerMutability;
use pvisor_vm::api::{
    OverlayConfig, PermissionSemantics, RuntimeSupport, VmBuilder, VmConfiguration, VmPlatform,
    VmRuntime,
};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    VmPlatform::init_logging("error");
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 2 && args[0] == "--verify-rust-lower-stage" {
        return verify_lower_stage(&std::path::PathBuf::from(&args[1]));
    }
    match args.get(3).and_then(|arg| arg.to_str()) {
        Some("rust-lower-data") => return data_workspace(&args, false),
        Some("rust-mixed-data") => return data_workspace(&args, true),
        Some("rust-workspace-ab") => return data_workspace(&args, false),
        _ => (),
    }
    if !(3..=5).contains(&args.len()) {
        return Err("expected ROOTFS FIRMWARE GUEST_BINARY [MODE [SEED]]".into());
    }
    let mode = args
        .get(3)
        .map(|s| s.to_str().ok_or("mode must be UTF-8"))
        .transpose()?
        .unwrap_or("full");
    if !matches!(
        mode,
        "full"
            | "baseline"
            | "warm"
            | "bench"
            | "directory-pages"
            | "copyup-concurrent"
            | "pinned-lower-fd"
            | "atime"
            | "review"
            | "review-time"
            | "review-setxattr"
            | "review-removexattr"
            | "review-link"
            | "review-poll"
            | "review-pages"
            | "review-attrs"
            | "review-flush"
            | "stage-upper-flush"
            | "stage-private-scratch"
            | "review-data"
            | "review-negative"
            | "rust-readindex"
    ) {
        return Err("unsupported probe mode".into());
    }
    let seed = args
        .get(4)
        .map(|s| {
            if mode != "rust-readindex" {
                return Err("SEED requires rust-readindex");
            }
            s.to_str()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or("SEED must be an unsigned 64-bit integer")
        })
        .transpose()?;
    let root = tempfile::tempdir()?;
    let mutable = root.path().join("mutable-lower");
    let stable = root.path().join("stable-lower");
    let fixture = root.path().join("root-lower");
    std::fs::create_dir(&mutable)?;
    std::fs::create_dir(&stable)?;
    std::fs::create_dir(&fixture)?;
    std::fs::write(fixture.join("copyup-source"), b"original")?;
    if mode == "rust-readindex" {
        let dense = fixture.join("dense");
        std::fs::create_dir(&dense)?;
        for i in 0..2048 {
            std::fs::write(dense.join(format!("f{i:04}")), b"lower")?;
        }
        std::fs::write(dense.join("f0051"), b"moved")?;
        let private = fixture.join("private");
        std::fs::create_dir(&private)?;
        std::fs::write(private.join("file"), b"private")?;
    }
    for kind in ["time", "setxattr", "removexattr", "link"] {
        std::fs::write(fixture.join(format!("lifetime-{kind}")), b"original")?;
    }
    if matches!(mode, "review" | "review-removexattr") {
        let path = std::ffi::CString::new(
            fixture
                .join("lifetime-removexattr")
                .as_os_str()
                .as_encoded_bytes(),
        )?;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"user.lifetime".as_ptr(),
                b"v".as_ptr().cast(),
                1,
                0,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"user.lifetime".as_ptr(),
                b"v".as_ptr().cast(),
                1,
                0,
                0,
            )
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err("xattr lifetime probe requires Linux or macOS".into());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    for i in 0..300 {
        let directory = stable.join(format!("dir-{i:04}"));
        std::fs::create_dir(&directory)?;
        std::fs::write(directory.join("file"), b"x")?;
    }
    for name in ["wide-lookup", "dense-lookup"] {
        let directory = stable.join(name);
        std::fs::create_dir(&directory)?;
        for i in 0u64..256 {
            std::fs::write(directory.join(format!("f{i:04}")), i.to_le_bytes())?;
        }
    }
    if mode == "directory-pages" {
        let directory = stable.join("pages");
        std::fs::create_dir(&directory)?;
        for i in 0u64..8192 {
            std::fs::write(
                directory.join(format!("f{i:05}-{}", "x".repeat(64))),
                i.to_le_bytes(),
            )?;
        }
    }
    if mode == "copyup-concurrent" {
        use std::io::Write;
        let mut block = vec![0u8; 1 << 20];
        let mut state = 79213u64;
        for byte in &mut block {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        for round in 1..=3 {
            let mut file = std::fs::File::create(stable.join(format!("copy-{round}")))?;
            for _ in 0..32 {
                file.write_all(&block)?;
            }
        }
        std::fs::write(stable.join("copy-sentinel"), b"independent")?;
    }
    if mode == "atime" {
        for mask in ["size-mtime", "atime", "basic"] {
            for (directory, prefix) in [
                (&fixture, "atime-lower"),
                (&stable, "atime"),
                (&mutable, "atime"),
            ] {
                std::fs::write(directory.join(format!("{prefix}-{mask}")), b"original")?;
            }
        }
    }
    if mode == "review-poll" {
        std::fs::write(mutable.join("poll-target"), b"original")?;
    }
    if mode == "review-pages" {
        let bytes: Vec<u8> = (0..16384).map(|i| (i % 251) as u8).collect();
        for bound in [false, true] {
            for size in [4096, 8192] {
                std::fs::write(fixture.join(format!("pages-{bound}-{size}")), &bytes)?;
            }
        }
    }
    if mode == "review-flush" {
        for directory in [&fixture, &stable, &mutable] {
            std::fs::write(directory.join("flush-read"), b"original")?;
        }
        std::fs::write(fixture.join("flush-copyup"), vec![b'a'; 16384])?;
    }
    if mode == "review-data" {
        let pattern = |size: usize, seed: usize| -> Vec<u8> {
            (0..size)
                .map(|index| ((index * 17 + index / 4096 * 29 + seed) % 251) as u8)
                .collect()
        };
        for bound in [false, true] {
            for mutation in ["full", "partial", "zero", "shrink", "extend"] {
                std::fs::write(
                    fixture.join(format!("data-{mutation}-{bound}")),
                    pattern(16384, 3),
                )?;
            }
        }
        for name in [
            "reopen",
            "shared",
            "private",
            "rename-victim",
            "unlink",
            "transfer",
            "hardlink",
            "link-transition",
            "copy-range",
            "direct",
            "map-files",
        ] {
            std::fs::write(stable.join(format!("data-{name}")), pattern(16384, 3))?;
        }
        for name in ["mmap-shrink", "mmap-extend"] {
            std::fs::write(stable.join(format!("data-{name}")), pattern(8192 + 17, 3))?;
        }
        std::fs::write(stable.join("data-rename-source"), pattern(16384, 97))?;
        std::fs::hard_link(
            stable.join("data-hardlink"),
            stable.join("data-hardlink-alias"),
        )?;
        std::fs::write(mutable.join("data-fallback-mutable"), pattern(16384, 3))?;
    }
    if mode == "review-attrs" {
        use std::os::unix::fs::PermissionsExt;
        for kind in [
            "chmod",
            "time",
            "truncate",
            "write",
            "copyup",
            "link",
            "link-opath",
            "rename-overwrite",
            "unlink-recreate",
            "alias",
        ] {
            let path = fixture.join(format!("attrs-{kind}"));
            std::fs::write(&path, b"original")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        }
        std::fs::hard_link(
            fixture.join("attrs-alias"),
            fixture.join("attrs-alias-other"),
        )?;
        std::fs::write(fixture.join("attrs-rename-source"), b"replacement")?;
        std::fs::set_permissions(
            fixture.join("attrs-rename-source"),
            std::fs::Permissions::from_mode(0o600),
        )?;
    }
    if mode == "review-negative" {
        for lower in [&fixture, &stable, &mutable] {
            for name in [
                "repeat",
                "expiry",
                "create",
                "mkdir",
                "symlink",
                "link",
                "rename",
                "exchange",
                "failed",
                "parent",
                "permissions",
                "concurrent",
                "external",
            ] {
                let directory = lower.join(format!("negative-{name}"));
                std::fs::create_dir(&directory)?;
                std::fs::write(directory.join("existing"), b"original")?;
            }
        }
        std::fs::create_dir(stable.join("negative-hidden"))?;
        std::fs::write(stable.join("negative-hidden/existing"), b"host-only")?;
    }
    let overlay = |name: &str, lowers: Vec<PathBuf>, stability| -> std::io::Result<OverlayConfig> {
        let upper = root.path().join(format!("{name}-upper"));
        let work = root.path().join(format!("{name}-work"));
        std::fs::create_dir(&upper)?;
        std::fs::create_dir(&work)?;
        Ok(OverlayConfig {
            lower_dirs: lowers,
            lower_mutability: stability,
            upper_dir: upper,
            work_dir: Some(work),
            preimage_dir: None,
            apply_target: None,
            baseline_lower: None,
            baseline_content_index: None,
            excluded_paths: if mode == "review-negative" && name == "stable" {
                vec![
                    PathBuf::from("negative-hidden"),
                    PathBuf::from("negative-excluded-ancestor/secret"),
                ]
            } else {
                vec![]
            },
            access_policy: Default::default(),
            semantics: PermissionSemantics::LinuxComplete,
        })
    };
    let journaled_stage = matches!(mode, "stage-upper-flush" | "stage-private-scratch");
    let stability = if journaled_stage {
        LayerMutability::Mutable
    } else {
        LayerMutability::Immutable
    };
    let input_root = PathBuf::from(&args[0]);
    let lowers = if journaled_stage {
        vec![input_root, fixture.clone()]
    } else {
        vec![fixture.clone(), input_root]
    };
    let mut root_overlay = overlay("root", lowers, vec![stability; 2])?;
    if journaled_stage {
        use pvisor_overlay_core::stage::{self, StageDurability};
        let journal = root.path().join("root-preimages");
        stage::begin(&journal, StageDurability::Checkpoint)?;
        std::fs::write(fixture.join("stage-input"), b"lower")?;
        root_overlay.apply_target = Some(fixture.clone());
        root_overlay.preimage_dir = Some(journal);
    }
    std::fs::write(root_overlay.upper_dir.join("metadata-only"), b"metadata")?;
    if mode == "review-flush" {
        std::fs::write(root_overlay.upper_dir.join("flush-upper"), b"upper")?;
    }
    if mode == "review-data" {
        let bytes: Vec<u8> = (0..16384)
            .map(|index| ((index * 17 + index / 4096 * 29 + 3) % 251) as u8)
            .collect();
        std::fs::write(root_overlay.upper_dir.join("data-fallback-upper"), bytes)?;
    }
    if mode == "atime" {
        for mask in ["size-mtime", "atime", "basic"] {
            std::fs::write(
                root_overlay.upper_dir.join(format!("atime-upper-{mask}")),
                b"original",
            )?;
        }
    }
    let mut vm = VmBuilder::new(2, 512)?;
    if args[1] != "-" {
        vm.set_firmware_path(PathBuf::from(&args[1]))?;
    }
    let task_stdio = matches!(
        mode,
        "rust-readindex" | "pinned-lower-fd" | "stage-upper-flush" | "stage-private-scratch"
    );
    if task_stdio {
        vm.task_stdio(0, 1, 2)?;
    }
    vm.overlay("/dev/root", root_overlay, 0)?;
    if mode != "rust-readindex" {
        vm.overlay(
            "metadata-mutable",
            overlay(
                "mutable",
                vec![mutable.clone()],
                vec![LayerMutability::Mutable],
            )?,
            0,
        )?;
        vm.overlay(
            "metadata-stable",
            overlay("stable", vec![stable], vec![LayerMutability::Immutable])?,
            0,
        )?;
    }
    vm.virtual_file(
        "/dev/root",
        "/metadata-probe",
        std::fs::read(&args[2])?,
        0o755,
        false,
    )?;
    let mut argv = vec!["/metadata-probe".to_owned(), mode.to_owned()];
    if let Some(seed) = seed {
        argv.push(seed.to_string());
    }
    let mut config = serde_json::json!({"argv": argv, "env": {}, "cwd": "/"});
    if mode == "stage-private-scratch" {
        config["temporary_filesystem"] =
            serde_json::json!({"path": "/scratch", "size_bytes": 8 * 1024 * 1024});
    }
    if task_stdio {
        config["stdio_ports"] = serde_json::json!([true, true, true]);
    }
    vm.virtual_file(
        "/dev/root",
        "/.pvisor-guest.json",
        serde_json::to_vec(&config)?,
        0o400,
        true,
    )?;
    let ready = root.path().join("root-upper/metadata-ready");
    let poll_failure = mode == "review-poll";
    let negative_external = mode == "review-negative";
    let watcher = (mode == "full" || poll_failure || negative_external).then(|| {
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.exists() {
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "guest did not become ready",
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if poll_failure {
                std::fs::remove_file(mutable.join("poll-target"))?;
                return std::fs::write(mutable.join("poll-removed"), b"removed");
            }
            if negative_external {
                let temporary = mutable.join("negative-external/pending");
                std::fs::write(&temporary, b"external-visible")?;
                return std::fs::rename(temporary, mutable.join("negative-external/arrived"));
            }
            // Publish complete bytes atomically; creation alone exposes an empty file.
            let temporary = mutable.join("pending-create");
            std::fs::write(&temporary, b"visible")?;
            std::fs::rename(temporary, mutable.join("created-after-import"))
        })
    });
    vm.run(|_| Ok(()))?;
    if mode == "stage-upper-flush" {
        assert_eq!(std::fs::read(fixture.join("stage-input"))?, b"lower");
        assert_eq!(
            std::fs::read(root.path().join("root-upper/stage-input"))?,
            b"upper"
        );
    }
    if mode == "stage-private-scratch" {
        let upper = root.path().join("root-upper");
        assert_eq!(std::fs::read(fixture.join("stage-input"))?, b"lower");
        assert_eq!(
            std::fs::read(upper.join("published"))?,
            vec![b'y'; 128 * 1024]
        );
        assert!(std::fs::read_dir(upper.join("scratch"))?.next().is_none());
        assert!(!upper.join("pending").exists());
    }
    if let Some(watcher) = watcher {
        watcher.join().map_err(|_| "watcher panicked")??;
    }
    Ok(())
}

/// Mixed fixtures use an ordinary root and a live project as their apply baseline.
fn data_workspace(
    args: &[std::ffi::OsString],
    mixed: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use pvisor_overlay_core::stage::{self, StageDurability};

    let root = PathBuf::from(&args[0]).canonicalize()?;
    let fixture = PathBuf::from(args.get(4).ok_or("missing stage fixture")?).canonicalize()?;
    let comparison = if args[3] == "rust-workspace-ab" {
        let arm = args
            .get(5)
            .and_then(|arg| arg.to_str())
            .ok_or("missing workspace arm")?;
        if !matches!(arm, "live" | "exclusive" | "stage") {
            return Err("expected live, exclusive, or stage".into());
        }
        Some(arm)
    } else {
        None
    };
    if args[1] != "-"
        || root.parent().is_none()
        || root.starts_with(&fixture)
        || fixture.starts_with(&root)
    {
        return Err(
            "expected embedded firmware and disjoint disposable rootfs/stage directories".into(),
        );
    }
    let state = fixture.join("stage");
    std::fs::create_dir(&state)?;
    let upper = state.join("upper");
    let work = state.join("work");
    std::fs::create_dir(&upper)?;
    std::fs::create_dir(&work)?;
    let journal = state.join("preimages");
    stage::begin(&journal, StageDurability::Checkpoint)?;
    let lower = fixture.join("lower").canonicalize()?;
    let target = fixture.join("target").canonicalize()?;
    let mut vm = VmBuilder::new(if comparison.is_some() { 4 } else { 2 }, 256)?;
    let mut workspace = OverlayConfig {
        lower_dirs: vec![lower.clone()],
        lower_mutability: vec![LayerMutability::Immutable],
        upper_dir: upper,
        work_dir: Some(work),
        preimage_dir: Some(journal),
        apply_target: Some(target.clone()),
        baseline_lower: Some(lower),
        baseline_content_index: None,
        excluded_paths: vec![],
        access_policy: Default::default(),
        semantics: PermissionSemantics::LinuxComplete,
    };
    if mixed {
        vm.filesystem("/dev/root", &root, 0)?;
        workspace
            .lower_dirs
            .insert(0, fixture.join("mutable").canonicalize()?);
        workspace
            .lower_mutability
            .insert(0, LayerMutability::Mutable);
        workspace.lower_dirs.push(target.clone());
        workspace.lower_mutability.push(LayerMutability::Mutable);
        workspace.baseline_lower = None;
    } else {
        let root_upper = fixture.join("root-upper");
        let root_work = fixture.join("root-work");
        std::fs::create_dir(&root_upper)?;
        std::fs::create_dir(&root_work)?;
        vm.overlay(
            "/dev/root",
            OverlayConfig {
                lower_dirs: vec![root],
                lower_mutability: vec![LayerMutability::Immutable],
                upper_dir: root_upper,
                work_dir: Some(root_work),
                preimage_dir: None,
                apply_target: None,
                baseline_lower: None,
                ..workspace.clone()
            },
            0,
        )?;
    }
    match comparison {
        Some("live") => vm.filesystem("workspace", &target, 0)?,
        Some("exclusive") => {
            vm.filesystem_with_metadata_ttl("workspace", &target, 0, Duration::from_secs(1))?
        }
        _ => vm.overlay("workspace", workspace, 0)?,
    }
    vm.task_stdio(0, 1, 2)?;
    vm.virtual_file(
        "/dev/root",
        "/probe",
        std::fs::read(&args[2])?,
        0o755,
        false,
    )?;
    let mut argv = vec!["/probe".to_owned()];
    for arg in &args[5 + usize::from(comparison.is_some())..] {
        argv.push(arg.to_str().ok_or("non-UTF-8 guest argument")?.to_owned());
    }
    let config = pvisor_guest::api::GuestConfig {
        argv,
        cwd: "/".into(),
        stdio_ports: Some([true; 3]),
        shares: vec![pvisor_guest::api::GuestShare {
            tag: "workspace".into(),
            path: "/workspace".into(),
            read_only: false,
        }],
        ..Default::default()
    };
    vm.virtual_file(
        "/dev/root",
        pvisor_guest::api::CONFIG_PATH,
        serde_json::to_vec(&config)?,
        0o400,
        true,
    )?;
    vm.run(|_| Ok(()))?;
    Err("VM returned without an authenticated guest exit".into())
}

fn verify_lower_stage(fixture: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    use pvisor_overlay_core::{apply::*, stage};
    let fixture = fixture.canonicalize()?;
    let dir = fixture.join("stage");
    let lower = fixture.join("lower");
    let upper = dir.join("upper");
    stage::complete(&upper, &dir.join("preimages"))?;
    let mut record = OverlayRecord {
        id: "rust-lower-stage".into(),
        generation: 0,
        target: fixture.join("target"),
        baseline_lower: Some(lower.clone()),
        upper: OverlayUpper {
            upper_dir: upper,
            work_dir: dir.join("work"),
        },
        merged_dir: fixture.join("merged"),
        stage_dir: dir,
        excluded_paths: vec![],
        access_policy: Default::default(),
        auto_apply: false,
        auto_discard: false,
        protect_target: false,
        state: OverlayState::Staged,
    };
    write_overlay_record(&record)?;
    let lowers = [lower];
    let changes = overlay_changes(&record, &lowers)?;
    for (name, kind) in [
        ("source", ChangeKind::Modified),
        ("victim", ChangeKind::Deleted),
    ] {
        if !changes
            .iter()
            .any(|change| change.path == name && change.kind == kind)
        {
            return Err(format!("missing {kind:?} {name} in {changes:?}").into());
        }
    }
    apply_overlay_selected(
        &mut record,
        &lowers,
        &ApplySelection {
            paths: vec!["source".into()],
            ..Default::default()
        },
    )?;
    discard_overlay(&mut record)?;
    Ok(())
}
