# Terminal-Bench trajectory replay

Run from the repository root on Linux x86-64 with accessible `/dev/kvm`, pVisor
with Linux guest firmware, Python 3, curl and GNU coreutils:

```bash
bash examples/pvisor/09-trajectory-replay/run.sh
```

`PVISOR_BIN` selects the CLI under test. `WORK_ROOT` selects the parent of the
unique output directory (default `.work/`). Network access is required on the
host to fetch the pinned inputs and the task image. `pvisor image build` adds
missing Python, tmux and `script` while preserving the base image configuration.
`pvisor run --network none` replays the workload in a single KVM VM using the
image's working directory and environment, not the host's.
No model is called.

The fixture is Terminal-Bench 2.0 `regex-log__YjNkvGj`, from the
[public Terminus-2 submission](https://huggingface.co/datasets/harborframework/terminal-bench-2-leaderboard/tree/572b2614be2c0cb2527e14f5b1e4026f1072e6c1/submissions/terminal-bench/2.0/terminus-2__AfterQuery-GPT-OSS-20B/new-s30-k5-dragon/regex-log__YjNkvGj).
The runner fetches and checksums the original ATIF and the verifier test at the
task revision recorded in that trial. The seven recorded key batches run in
one tmux pane with their recorded waits. The two `mark_task_complete` calls
perform the confirmation handshake; they are not shell commands. Old
observations are not used. This runner supports the printable keystrokes and
newlines in this fixture, not arbitrary ATIF tools or terminal key notation.

Success requires all nine call IDs in source order, fresh Python output,
unchanged host inputs, and the unmodified upstream `test_regex_matches_dates`
passing against the generated `/app/regex.txt`. The test function runs directly
under guest Python instead of downloading the upstream pytest/reporting wrapper.
`replay.json` contains the live pane captures and reward; `container.json` and
`vm.log` contain container evidence. The nightly Linux/KVM regression uses the
same trial runner.

## Complete 445-trial corpus

```bash
python3 examples/pvisor/09-trajectory-replay/corpus.py --list
PVISOR_BIN="$PWD/target/debug/pvisor" python3 examples/pvisor/09-trajectory-replay/corpus.py --pilot
PVISOR_BIN="$PWD/target/debug/pvisor" python3 examples/pvisor/09-trajectory-replay/corpus.py --shard 0
```

`cohort.txt` pins all 445 trajectories (89 tasks, five trials each) in the linked
leaderboard submission, along with the matching Linux/amd64 image digests and
task CPU and RAM settings. It does not include other leaderboard submissions.
The [nightly workflow](../../../.github/workflows/nightly.yml) runs ten shards
daily at 03:00 UTC and on manual dispatch from `main`. Each trial is assigned by
`SHA-256("130:" + trial ID) % 10`; the fixed seed balances recorded wait time.
Replay does not gate PR CI or nightly publishing.
If any shard fails, the workflow opens an issue with a link to the run and
artifacts, or comments on the existing open issue.

Within each shard, trials run sequentially in fresh offline VMs. `--pilot`
selects three short trials, and `--trial TRIAL_ID` reruns an individual failure.
The terminal starts in the task image's working directory. If its shell exits
at startup, the retained pane is included in the VM log. As in the source
recording, exiting the inner PTY shell returns to an outer shell in the same
pane; it does not restart the VM or reset the filesystem.
Consecutive agent turns must confirm completion; an intervening turn without a
tool call breaks the confirmation sequence.
The gate checks ordered call IDs, dispatch outcomes, VM exit and unchanged host
inputs. It does not require a successful original solve or compare all terminal
output byte-for-byte. Guest processes that need external downloads cannot reach
them. Only `regex-log__YjNkvGj` runs the upstream verifier.

Empty keystrokes are waits, the observed control-key tokens are sent to tmux as
keys, and a trace that ends without a completion handshake is not rewritten.
Unknown tools or NUL bytes in terminal input fail validation before execution. Only
bounded fresh pane excerpts are retained per call.

The runner checks for 12 GiB of free space before each trial. It uses
trial-private pVisor image, container and cache directories. Inputs are mounted
read-only, and the result is copied out of the stopped container before the
runner removes the container and deletes its private storage. It never prunes
shared caches. Call records, runtime and build logs, and per-trial exit codes
remain under `WORK_ROOT` (default `.work/`).

Nightly uses anonymous Docker Hub pulls by default. To use authenticated pulls,
configure the repository variable `DOCKERHUB_USERNAME` and the repository secret
`DOCKERHUB_TOKEN` with a read-only Docker Hub access token.
Image pull failures are reported separately from replay failures.
