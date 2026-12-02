"""Replay recorded Terminus-2 calls in a single guest terminal."""

import argparse
import json
import math
import os
import runpy
import subprocess
import time
from pathlib import Path


def load_calls(trajectory):
    if trajectory["schema_version"] != "ATIF-v1.6" or trajectory["agent"]["name"] != "terminus-2":
        raise ValueError("Expected a Terminus-2 ATIF-v1.6 trajectory")
    calls = [
        {"step_id": step["step_id"], **call}
        for step in trajectory["steps"]
        for call in step.get("tool_calls") or []
    ]
    ids = [call["tool_call_id"] for call in calls]
    if not calls or len(set(ids)) != len(ids):
        raise ValueError("Expected a nonempty sequence of distinct tool calls")
    for call in calls:
        name, args = call["function_name"], call["arguments"]
        if name == "bash_command":
            if set(args) == {"keystrokes", "duration"}:
                keys, duration = args["keystrokes"], args["duration"]
                if (
                    isinstance(keys, str)
                    and all(c in "\n\r\t\x03\x08" or c.isprintable() for c in keys)
                    and type(duration) in (int, float)
                    and math.isfinite(duration)
                    and 0 <= duration <= 60
                ):
                    continue
        elif name == "mark_task_complete" and args == {}:
            continue
        raise ValueError(f"Unsupported tool or arguments: {call['tool_call_id']}")
    return calls


def tmux(*args, **kwargs):
    # Directory-backed rootfs paths report host ownership; use a guest-only socket.
    return subprocess.run(
        ["tmux", "-S", "/tmp/pvisor-trajectory-replay.sock", *args],
        check=True,
        timeout=10,
        **kwargs,
    )


def capture():
    return tmux(
        "capture-pane",
        "-p",
        "-J",
        "-S",
        "-100",
        "-t",
        "replay",
        stdout=subprocess.PIPE,
        text=True,
        errors="replace",
    ).stdout.rstrip()[-8192:]


def send_keys(keys):
    if keys in {"C-c", "C-d", "C-z"}:
        tmux("send-keys", "-t", "replay", "--", keys)
    elif keys:
        tmux("load-buffer", "-", input=keys, text=True)
        tmux("paste-buffer", "-d", "-t", "replay")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--calls-only", action="store_true")
    args = parser.parse_args()
    workspace = Path.cwd()
    calls = load_calls(json.loads((workspace / "trajectory.json").read_text()))
    result = {"calls": [], "reward": None}

    def save():
        (workspace / "replay.json").write_text(json.dumps(result, indent=2) + "\n")

    os.chdir("/app")
    if not args.calls_only and any(os.path.lexists(name) for name in ("regex.txt", "test.py")):
        raise RuntimeError("Replay requires a pristine task workspace")
    save()
    tmux(
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-s",
        "replay",
        "-c",
        "/app",
        "-x",
        "160",
        "-y",
        "40",
        "env PS1='pvisor-replay> ' bash --noprofile --norc -i",
    )
    try:
        tmux("set-option", "-w", "-t", "replay", "remain-on-exit", "on")
        deadline = time.monotonic() + 10
        while not capture().endswith("pvisor-replay>"):
            if time.monotonic() >= deadline:
                raise TimeoutError("Guest terminal did not become ready")
            time.sleep(0.05)
        confirmations = 0
        for index, call in enumerate(calls):
            name, arguments = call["function_name"], call["arguments"]
            if confirmations == 2:
                raise ValueError("Tool call after completion")
            if name == "bash_command":
                confirmations = 0
                keys = arguments["keystrokes"]
                send_keys(keys)
                time.sleep(arguments["duration"])
                outcome = "executed" if keys else "waited"
            else:
                confirmations += 1
                outcome = "confirmation_requested" if confirmations == 1 else "completed"
            terminal = capture()
            dead = (
                tmux(
                    "display-message",
                    "-p",
                    "-t",
                    "replay",
                    "#{pane_dead}",
                    stdout=subprocess.PIPE,
                    text=True,
                ).stdout.strip()
                == "1"
            )
            result["calls"].append(
                {
                    "step_id": call["step_id"],
                    "tool_call_id": call["tool_call_id"],
                    "function_name": name,
                    "outcome": outcome,
                    "terminal": terminal,
                    "pane_dead": dead,
                }
            )
            save()
            if (
                dead
                and name == "bash_command"
                and any(c["function_name"] == "bash_command" for c in calls[index + 1 :])
            ):
                raise RuntimeError("Guest terminal exited before the last terminal call")
        if args.calls_only:
            return
        if confirmations != 2:
            raise RuntimeError("Replay did not complete the two-call confirmation")
        if "Pattern length: 335" not in result["calls"][-1]["terminal"].splitlines():
            raise RuntimeError("Missing output from the recorded Python tool call")
        # The upstream test is a plain Python function; no online pytest bootstrap is needed.
        verifier = runpy.run_path(str(workspace / "test_outputs.py"))
        verifier["test_regex_matches_dates"]()
        result["reward"] = 1
        save()
    finally:
        tmux("kill-server")


if __name__ == "__main__":
    main()
