#!/usr/bin/env bash
set -euo pipefail

example=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pvisor=$(realpath "$(command -v "${PVISOR_BIN:-pvisor}")")
record=$1 trace_sha=$2 image=$3 cpus=$4 memory=$5 mode=$6
trial=${record##*/}
workspace=$record/workspace
stage=$record/stage
mkdir "$workspace"

check_space() {
    local minimum_kib=$((12 * 1024 * 1024)) available_kib
    available_kib=$(df -Pk "$1" | awk 'NR == 2 {print $4}')
    if (( available_kib < minimum_kib )); then
        echo "At least 12 GiB must be available on $1" >&2
        return 1
    fi
}

check_space "$record"
check_space "$(docker info --format '{{.DockerRootDir}}')"
base=https://huggingface.co/datasets/harborframework/terminal-bench-2-leaderboard/resolve/572b2614be2c0cb2527e14f5b1e4026f1072e6c1
job=submissions/terminal-bench/2.0/terminus-2__AfterQuery-GPT-OSS-20B/new-s30-k5-dragon
curl -fsSL --retry 2 --max-time 90 "$base/$job/$trial/agent/trajectory.json" -o "$workspace/trajectory.json"
printf '%s  %s\n' "$trace_sha" "$workspace/trajectory.json" | sha256sum --check
cp "$example/replay.py" "$workspace/"
guest_args=(--calls-only)
if [[ "$mode" == grade ]]; then
    task=https://raw.githubusercontent.com/harbor-framework/terminal-bench-2/69671fbaac6d67a7ef0dfec016cc38a64ef7a77c/regex-log
    curl -fsSL --retry 2 --max-time 90 "$task/tests/test_outputs.py" -o "$workspace/test_outputs.py"
    printf '%s  %s\n' \
        345c3bd09ab6f6fe8c8361a58c0a47bf0a13b3fcb38a5ac7824e44ff855e8f72 \
        "$workspace/test_outputs.py" | sha256sum --check
    guest_args=()
fi
deadline=$(PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$example" python3 - "$workspace/trajectory.json" <<'PY'
import json
import math
import sys
from pathlib import Path
from replay import load_calls

calls = load_calls(json.loads(Path(sys.argv[1]).read_text()))
print(math.ceil(sum(c["arguments"].get("duration", 0) for c in calls)) + 180 + len(calls))
PY
)

rootfs=$(mktemp -d "$record/rootfs.XXXXXX")
builder="pvisor-replay-${rootfs##*.}"
builder_image=moby/buildkit:buildx-stable-1
builder_created=false
builder_image_existed=true
release_builder() {
    docker buildx rm "$builder" || return 1
    builder_created=false
    if [[ "$builder_image_existed" == false ]] && docker image inspect "$builder_image" >/dev/null 2>&1; then
        docker image rm "$builder_image" || return 1
    fi
}
cleanup() {
    local rc=$?
    rm -rf -- "$rootfs" || rc=1
    if [[ "$builder_created" == true ]]; then release_builder || rc=1; fi
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# Local shards can share the daemon's BuildKit image tag.
exec 9>"${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/pvisor-replay-buildkit-$UID.lock"
flock -w 1800 9
if ! docker image inspect "$builder_image" >/dev/null 2>&1; then builder_image_existed=false; fi
docker buildx create --driver docker-container --driver-opt "image=$builder_image" --name "$builder"
builder_created=true
if ! timeout 15m docker buildx build --builder "$builder" --platform linux/amd64 --progress plain \
    --output type=tar,dest=- - 2>"$record/build.log" <<EOF | tar --extract --no-same-owner -C "$rootfs"
FROM $image
RUN if ! command -v tmux || ! command -v python3; then apt-get update && apt-get install -y --no-install-recommends tmux \$(command -v python3 >/dev/null || echo python3) && rm -rf /var/lib/apt/lists/*; fi
EOF
then
    echo "$trial: could not prepare rootfs from $image; see $record/build.log" >&2
    grep -Ei -m 5 'ERROR:|Too Many Requests' "$record/build.log" >&2 || true
    exit 1
fi
release_builder
exec 9>&-

rc=0
(
    cd "$workspace"
    "$pvisor" spawn --executor vm --rootfs "$rootfs" --overlaynet off \
        --cpu "$cpus" --memory "$memory" --timeout "${deadline}s" --stdio inherit \
        --overlayfs-max-size 64MiB --stage "$stage" --mount "$workspace:stage" \
        -- /bin/bash -c 'exec python3 replay.py "$@"' bash "${guest_args[@]}"
) > "$record/vm.log" 2>&1 || rc=$?

if "$pvisor" status --review --json "$stage" > "$record/bundle.json"; then
    "$pvisor" inspect "$stage" -- cat replay.json > "$record/replay.json" || rc=1
    "$pvisor" drop "$stage" || rc=1
else
    rc=1
fi
if (( rc != 0 )); then
    echo "$trial: replay failed; see $record" >&2
    exit "$rc"
fi
printf '%s  %s\n' "$trace_sha" "$workspace/trajectory.json" | sha256sum --check
cmp "$example/replay.py" "$workspace/replay.py"
python3 - "$record" "$mode" <<'PY'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
graded = sys.argv[2] == "grade"
trace = json.loads((root / "workspace/trajectory.json").read_text())
replay = json.loads((root / "replay.json").read_text())
bundle = json.loads((root / "bundle.json").read_text())["run"]
expected = []
confirmations = 0
for step in trace["steps"]:
    for call in step.get("tool_calls") or []:
        name = call["function_name"]
        if name == "mark_task_complete":
            confirmations += 1
            outcome = "confirmation_requested" if confirmations == 1 else "completed"
        else:
            confirmations = 0
            outcome = "executed" if call["arguments"]["keystrokes"] else "waited"
        expected.append((step["step_id"], call["tool_call_id"], name, outcome))
actual = [(c["step_id"], c["tool_call_id"], c["function_name"], c["outcome"]) for c in replay["calls"]]
if (
    actual != expected
    or (bundle["state"], bundle["exit_code"]) != ("completed", 0)
    or (root / "workspace/replay.json").exists()
    or (graded and replay["reward"] != 1)
):
    raise SystemExit(f"{root.name}: incomplete replay ({len(actual)}/{len(expected)})")
grading = "upstream verifier passed (reward=1)" if graded else "upstream grader not run"
print(f"{root.name}: {len(actual)}/{len(expected)} calls; {grading}")
PY
