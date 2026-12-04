#!/usr/bin/env bash
set -euo pipefail

example=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
pvisor=$(realpath "$(command -v "${PVISOR_BIN:-pvisor}")")
record=$1 trace_sha=$2 image=$3 cpus=$4 memory=$5 mode=$6
memory="${memory%GiB}g"
trial=${record##*/}
workspace=$record/workspace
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
download() {
    curl -fsSL --retry 2 --retry-all-errors --retry-max-time 180 --max-time 90 "$1" -o "$2"
}
base=https://huggingface.co/datasets/harborframework/terminal-bench-2-leaderboard/resolve/572b2614be2c0cb2527e14f5b1e4026f1072e6c1
job=submissions/terminal-bench/2.0/terminus-2__AfterQuery-GPT-OSS-20B/new-s30-k5-dragon
download "$base/$job/$trial/agent/trajectory.json" "$workspace/trajectory.json"
printf '%s  %s\n' "$trace_sha" "$workspace/trajectory.json" | sha256sum --check
cp "$example/replay.py" "$workspace/"
sha256sum "$workspace/replay.py" > "$record/runner.sha256"
guest_args=(--calls-only)
if [[ "$mode" == grade ]]; then
    task=https://raw.githubusercontent.com/harbor-framework/terminal-bench-2/69671fbaac6d67a7ef0dfec016cc38a64ef7a77c/regex-log
    download "$task/tests/test_outputs.py" "$workspace/test_outputs.py"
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

private=$(mktemp -d "$record/runtime.XXXXXX")
export PVISOR_DOCKER_HOME="$private/containers"
export PVISOR_IMAGE_STORE="$private/images"
export PVISOR_RUN_HOME="$private/runs"
export XDG_CACHE_HOME="$private/cache"
prepared=terminal-bench-replay:local
container=trajectory
launch_attempted=false
cleanup() {
    local rc=$?
    if [[ "$launch_attempted" == true ]] &&
        "$pvisor" container inspect "$container" >/dev/null 2>&1; then
        if ! "$pvisor" rm -f "$container"; then
            echo "$trial: container cleanup failed; private state retained at $private" >&2
            exit 1
        fi
    fi
    rm -rf -- "$private" || rc=1
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
context=$private/context
# Keep build inputs disjoint from the private runtime stores.
mkdir "$context"
cat > "$context/Dockerfile" <<EOF
FROM $image
RUN set -e; packages=""; \
    for tool in tmux python3 script; do \
        if ! command -v "\$tool" >/dev/null; then \
            case "\$tool" in script) tool=util-linux ;; esac; \
            packages="\$packages \$tool"; \
        fi; \
    done; \
    if [ -n "\$packages" ]; then \
        apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \$packages && rm -rf /var/lib/apt/lists/*; \
    fi
EOF
for attempt in 1 2 3; do
    pull_log="$record/pull-$attempt.log"
    if timeout --kill-after=15s 15m "$pvisor" image pull "$image" >"$pull_log" 2>&1; then
        break
    fi
    echo "$trial: image pull failed (attempt $attempt); see $pull_log" >&2
    if (( attempt == 3 )) ||
        ! grep -Eiq 'EOF|connection reset|TLS handshake timeout|i/o timeout|temporary failure|502 Bad Gateway|503 Service Unavailable' "$pull_log" ||
        grep -Eiq '429 Too Many Requests|toomanyrequests' "$pull_log"; then
        exit 1
    fi
    sleep "$((attempt * 5))"
done
if ! timeout --kill-after=15s 15m "$pvisor" image build --platform linux/amd64 \
    --memory "$memory" --timeout 600 --tag "$prepared" "$context" >"$record/build.log" 2>&1; then
    echo "$trial: image build failed; see $record/build.log" >&2
    exit 1
fi

rc=0
launch_attempted=true
timeout --kill-after=15s "${deadline}s" "$pvisor" run --name "$container" --network none \
    --cpus "$cpus" --memory "$memory" --no-healthcheck \
    --volume "$workspace:/pvisor-replay-input:ro" --entrypoint /bin/bash "$prepared" \
    -c 'exec python3 /pvisor-replay-input/replay.py --workspace /pvisor-replay-input \
        --output /tmp/pvisor-replay-result.json "$@"' bash "${guest_args[@]}" \
    >"$record/vm.log" 2>&1 || rc=$?
"$pvisor" container inspect "$container" >"$record/container.json" || rc=1
"$pvisor" cp "$container:/tmp/pvisor-replay-result.json" "$record/replay.json" || rc=1
if (( rc != 0 )); then
    echo "$trial: replay failed; see $record" >&2
    exit "$rc"
fi
printf '%s  %s\n' "$trace_sha" "$workspace/trajectory.json" | sha256sum --check
sha256sum --check "$record/runner.sha256"
python3 - "$record" "$mode" <<'PY'
import json
import sys
from pathlib import Path

root = Path(sys.argv[1])
graded = sys.argv[2] == "grade"
trace = json.loads((root / "workspace/trajectory.json").read_text())
replay = json.loads((root / "replay.json").read_text())
state = json.loads((root / "container.json").read_text())[0]["State"]
expected = []
last_confirmation_turn = None
for turn, step in enumerate(step for step in trace["steps"] if step["source"] == "agent"):
    for call in step.get("tool_calls") or []:
        name = call["function_name"]
        if name == "mark_task_complete":
            outcome = "completed" if last_confirmation_turn == turn - 1 else "confirmation_requested"
            last_confirmation_turn = turn
        else:
            last_confirmation_turn = None
            outcome = "executed" if call["arguments"]["keystrokes"] else "waited"
        expected.append((step["step_id"], call["tool_call_id"], name, outcome))
actual = [(c["step_id"], c["tool_call_id"], c["function_name"], c["outcome"]) for c in replay["calls"]]
if (
    actual != expected
    or (state["Status"], state["ExitCode"]) != ("exited", 0)
    or (root / "workspace/replay.json").exists()
    or (graded and replay["reward"] != 1)
):
    raise SystemExit(f"{root.name}: incomplete replay ({len(actual)}/{len(expected)})")
grading = "upstream verifier passed (reward=1)" if graded else "upstream grader not run"
print(f"{root.name}: {len(actual)}/{len(expected)} calls; {grading}")
PY
