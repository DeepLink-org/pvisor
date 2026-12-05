use std::{
    fs, io,
    path::{Component, Path},
};

const POLICY: i32 = 7; // Linux SCHED_EXT

pub(crate) fn generation() -> io::Result<u64> {
    let scx = Path::new("/sys/kernel/sched_ext");
    if !fs::read_to_string(scx.join("state")).is_ok_and(|s| s.trim() == "enabled")
        || fs::read_to_string(scx.join("root/ops"))?.trim() != "pvisor_fair"
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pvisor_fair is not active",
        ));
    }
    fs::read_to_string(scx.join("enable_seq"))?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

fn check_cpu_limits(root: &Path, membership: &str) -> io::Result<()> {
    if membership
        .lines()
        .filter_map(|line| line.split(':').nth(1))
        .any(|controllers| controllers.split(',').any(|c| c == "cpu"))
    {
        return Err(io::Error::other(
            "legacy CPU controller; cannot verify sched_ext quota compatibility",
        ));
    }
    let path = membership
        .lines()
        .find_map(|s| s.strip_prefix("0::/"))
        .ok_or_else(|| io::Error::other("unified cgroup membership required"))?;
    if !Path::new(path)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(io::Error::other("unresolvable cgroup membership"));
    }
    let leaf = root.join(path);
    fs::metadata(root.join("cgroup.controllers"))?;
    fs::metadata(&leaf)?;
    for dir in leaf.ancestors().take_while(|p| p.starts_with(root)) {
        match fs::read_to_string(dir.join("cpu.max")) {
            Ok(limit) if limit.split_whitespace().next() != Some("max") => {
                return Err(io::Error::other(format!(
                    "CPU quota at {}; refusing sched_ext",
                    dir.display()
                )))
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Called only on a newly spawned vCPU thread; on error that thread must exit.
pub(crate) fn enroll_current(expected: u64) -> io::Result<()> {
    if generation()? != expected {
        return Err(io::Error::other("scheduler generation changed"));
    }
    check_cpu_limits(
        Path::new("/sys/fs/cgroup"),
        &fs::read_to_string("/proc/thread-self/cgroup")?,
    )?;
    if unsafe { libc::sched_getscheduler(0) } != libc::SCHED_OTHER {
        return Err(io::Error::other(
            "refusing to replace a non-default vCPU policy",
        ));
    }
    let param = unsafe { std::mem::zeroed::<libc::sched_param>() };
    if unsafe { libc::sched_setscheduler(0, POLICY, &param) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let sched = fs::read_to_string("/proc/thread-self/sched")?;
    if !sched
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(k, v)| k.trim() == "ext.enabled" && v.trim() == "1")
        || generation()? != expected
    {
        return Err(io::Error::other(
            "vCPU enrollment not acknowledged by pvisor_fair",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("0::/parent/leaf", "max 100000", true)]
    #[case("0::/parent/leaf", "200000 100000", false)]
    #[case("0::/parent/../parent/leaf", "max 100000", false)]
    #[case("2:cpu,cpuacct:/group\n0::/parent/leaf", "max 100000", false)]
    fn checks_visible_cpu_ancestors(
        #[case] membership: &str,
        #[case] quota: &str,
        #[case] ok: bool,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("parent/leaf")).unwrap();
        fs::write(root.join("cgroup.controllers"), "cpu").unwrap();
        fs::write(root.join("parent/cpu.max"), quota).unwrap();
        fs::write(root.join("parent/leaf/cpu.max"), "max 100000").unwrap();
        assert_eq!(check_cpu_limits(root, membership).is_ok(), ok);
    }

    #[test]
    #[ignore = "requires an isolated node with pvisor_fair loaded and an uncapped cgroup v2"]
    fn enrolls_only_calling_worker() {
        let seq = generation().unwrap();
        let before = unsafe { libc::sched_getscheduler(0) };
        assert_eq!(before, libc::SCHED_OTHER);
        std::thread::spawn(move || {
            assert!(enroll_current(seq.wrapping_add(1)).is_err());
            assert_eq!(unsafe { libc::sched_getscheduler(0) }, libc::SCHED_OTHER);
            enroll_current(seq).unwrap();
            assert_eq!(unsafe { libc::sched_getscheduler(0) }, POLICY);
        })
        .join()
        .unwrap();
        assert_eq!(unsafe { libc::sched_getscheduler(0) }, before);
    }
}
