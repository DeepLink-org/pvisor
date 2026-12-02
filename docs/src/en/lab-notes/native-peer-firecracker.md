# Same-host VM pairs: shared ring versus Firecracker networking

## Motivation {#motivation}

For the same IPv4 application across two same-host KVM guests, pVisor's shared ring reduced 256 B median RPC RTT by about **74%** and delivered about **65%** higher sustained goodput than Firecracker's standard virtual NIC path. This is not a general VM networking ranking.

## Experiment design {#method}

Both arms ran on the same AMD Ryzen 7 9700X host (Linux `7.3.3-300.fc45.x86_64`). Each guest had one vCPU and 256 MiB of guest RAM. Server and client VMM processes and threads were pinned to physical cores 4 and 5, with the observer on core 6. The 256 MiB setting is guest RAM, not a host process memory limit.

- **pVisor:** PR #253 at `0a42c4e5`, with a debug VMM and optimized Rust native guest. The same-host pair uses a shared ring and automatic KVM doorbells. The measured connection does not traverse virtio-net.
- **Firecracker:** `1.13.1` with a stock Fedora 45 `7.2.11-300.fc45.x86_64` guest kernel and a temporary initramfs carrying the virtio drivers. Each virtio-net interface uses an MTU-1500 TAP connected to a fresh Linux bridge. The bridge and TAP devices live in a temporary user/network namespace, leaving host networking unchanged. Default offloads were retained and their effective state recorded.

Both arms ran the same static `AF_INET` executable with matching IPv4 addresses and `TCP_NODELAY`. The persistent connection warmed up for 100 requests before 5,000 timed 256 B echoes. Bulk transfer sent 32 MiB and then another 32 MiB in the reverse direction over one connection. Application timing excludes VM startup and connection establishment. Each workload used three warmup pairs and 30 seeded randomized pairs, starting two fresh VMs per arm per round. RPC percentiles were computed per round, then summarized by their medians; differences use paired bootstrap 95% confidence intervals. Goodput is verified application bytes divided by guest elapsed time. CPU is the combined `/proc/*/task/*/schedstat` runtime of the two VMMs during the workload, including guest execution and verification but not bridge work charged to other host threads or all host CPU.

## Results and analysis {#results}

All 30 measured pairs passed, with no failures or discarded samples. Every run confirmed MTU 1500 and enabled TSO, GSO, and GRO on both Firecracker guests and TAP interfaces; offloads were not changed during measurement.

| Metric | Firecracker / TAP bridge | pVisor shared ring | Paired difference (95% CI, ring − Firecracker) |
| --- | ---: | ---: | ---: |
| 256 B RPC RTT P50 | 110.25 µs | 29.11 µs | −82.50 µs [−87.34, −80.68] |
| 256 B RPC RTT P95 | 134.66 µs | 74.30 µs | −59.82 µs [−67.50, −53.57] |
| 256 B RPC RTT P99 | 160.50 µs | 91.29 µs | −76.68 µs [−95.09, −67.59] |
| Combined VMM CPU / RPC | 183.95 µs | 43.86 µs | −140.81 µs [−143.33, −139.06] |
| Sustained goodput, 32 MiB each way | 7.57 Gbit/s | 12.41 Gbit/s | +4.75 Gbit/s [+4.63, +5.05] |
| Combined VMM CPU to transfer 64 MiB | 121.84 ms | 74.81 ms | −45.01 ms [−50.97, −41.45] |

Firecracker retains general-purpose TCP/IP networking with device offloads. The ring relies on same-host shared pages and direct KVM wakeups. The data compare the complete paths and do not isolate any one component's contribution. They do not cover Docker, cross-host or multi-connection workloads, connection setup, or equivalent functionality or isolation.

Raw RTTs, per-round CPU and goodput, Firecracker configurations and console logs, TAP and offload state, the random seed, and artifact hashes are retained locally in `target/firecracker-ring-ab/samples/`. The parent directory holds the artifacts and harness. This is the independent two-VM `B-FOUR-PEER-ENG` engineering subexperiment, not combined with the four-node or historical Docker cohorts.

For a rerun, freeze one worker and both runtime artifacts. Boot Firecracker with the stock Fedora ELF kernel and an initramfs built with the matching modules. In `unshare -Urn`, join one TAP per guest to an unnumbered bridge; configure `10.231.70.11/24` and `10.231.70.12/24` inside the temporary guest roots. Boot pVisor using the [shared ring configuration](https://github.com/DeepLink-org/pvisor/blob/0a42c4e5bc10434efe3e67118e1a868c1d395203/crates/pvisor-vm/README.md#shared-ring-data-path) and a fresh memfd every round. Both runners start CPU accounting after the applications connect and check payload integrity before accepting a sample. The ring runner additionally checks the cursors and verifies that no virtio-net output was emitted.
