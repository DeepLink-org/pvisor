pub const GROUP: &str = "vm_guest_private_stage";
pub const STARTUP_GROUP: &str = "vm_guest_command_start";
pub const DIRECT_START: &str = "direct-command-start";
pub const WARM_START: &str = "linux-warm-command-start";
pub const REFERENCE: &str = "firecracker";
pub const BACKENDS: [&str; 3] = ["linux", "rust-native", REFERENCE];
const CROSS_VCPU_WAKE: &str = "ipc-wake-cross-vcpu";
const SMP_VCPUS: u32 = 4;
pub const GUEST_VCPU_COUNTS: [u32; 3] = [1, 2, SMP_VCPUS];
const METRICS: [&str; 17] = [
    "cpu-integer",
    "syscall-getpid",
    "ipc-pipe-roundtrip",
    "memory-copy",
    "memory-map-touch",
    "disk-write-fsync",
    "disk-warm-read",
    "disk-shuffled-read",
    "disk-shuffled-overwrite-fsync",
    "tmpfs-write",
    "tmpfs-read",
    "tmpfs-shuffled-read",
    "tmpfs-shuffled-overwrite",
    "tmpfs-metadata",
    "tmpfs-dirscan",
    CROSS_VCPU_WAKE,
    "fs-metadata-tree",
];

pub fn cells() -> impl Iterator<Item = (&'static str, String, String, u32)> {
    BACKENDS.into_iter().flat_map(|backend| {
        let original = METRICS.into_iter().map(|metric| {
            let vcpus = if metric == CROSS_VCPU_WAKE { 2 } else { 1 };
            (metric.to_owned(), vcpus)
        });
        let smp = METRICS
            .into_iter()
            .map(|metric| (format!("{metric}-{SMP_VCPUS}vcpu"), SMP_VCPUS));
        original
            .chain(smp)
            .map(move |(metric, vcpus)| (backend, format!("{backend}-{metric}"), metric, vcpus))
    })
}
