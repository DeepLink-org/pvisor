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
    if any(step.get("tool_calls") and step["source"] != "agent" for step in trajectory["steps"]):
        raise ValueError("Tool calls must belong to agent turns")
    calls = [
        {"step_id": step["step_id"], "agent_turn": turn, **call}
        for turn, step in enumerate(
            step for step in trajectory["steps"] if step["source"] == "agent"
        )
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
                    and "\0" not in keys
                    and type(duration) in (int, float)
                    and math.isfinite(duration)
                    and 0 <= duration <= 60
                ):
                    continue
        elif name == "mark_task_complete" and args == {}:
            continue
        raise ValueError(f"Unsupported tool or arguments: {call['tool_call_id']}")
    return calls


def tmux(*args, check=True, **kwargs):
    # Directory-backed rootfs paths report host ownership; use a guest-only socket.
    return subprocess.run(
        ["tmux", "-S", "/tmp/pvisor-trajectory-replay.sock", *args],
        check=check,
        timeout=10,
        env={**os.environ, "SHELL": "/bin/bash"},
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


def pane_dead():
    result = tmux(
        "display-message",
        "-p",
        "-t",
        "replay",
        "#{pane_dead}",
        capture_output=True,
        text=True,
    )
    return result.stdout.strip() == "1"


def wait_for_prompt():
    deadline = time.monotonic() + 10
    while True:
        terminal = capture()
        if pane_dead():
            raise RuntimeError(f"Guest shell exited during startup:\n{terminal}")
        if terminal.endswith("pvisor-replay>"):
            return
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Guest terminal did not become ready:\n{terminal}")
        time.sleep(0.05)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--calls-only", action="store_true")
    parser.add_argument("--workdir")
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    workspace = args.workspace.resolve()
    output = (args.output or workspace / "replay.json").resolve()
    calls = load_calls(json.loads((workspace / "trajectory.json").read_text()))
    result = {"calls": [], "reward": None}

    def save():
        output.write_text(json.dumps(result, indent=2) + "\n")

    if args.workdir:
        os.chdir(args.workdir)
    if not args.calls_only and any(os.path.lexists(name) for name in ("regex.txt", "test.py")):
        raise RuntimeError("Replay requires a pristine task workspace")
    save()
    tmux(
        "-f",
        "/dev/null",
        "set-option",
        "-g",
        "remain-on-exit",
        "on",
        ";",
        "new-session",
        "-d",
        "-s",
        "replay",
        "-c",
        os.getcwd(),
        "-x",
        "160",
        "-y",
        "40",
        # The source recording has an inner PTY shell and an outer fallback shell.
        "script -q -c \"env PS1='pvisor-replay> ' /bin/bash --noprofile --norc -i\" /dev/null; "
        "PS1='pvisor-outer> ' exec /bin/bash --noprofile --norc -i",
    )
    try:
        wait_for_prompt()
        last_confirmation_turn = None
        completed = False
        for call in calls:
            name, arguments = call["function_name"], call["arguments"]
            if completed:
                raise ValueError("Tool call after completion")
            if name == "bash_command":
                if pane_dead():
                    raise RuntimeError(
                        f"Guest terminal exited before {call['tool_call_id']}:\n{capture()}"
                    )
                last_confirmation_turn = None
                keys = arguments["keystrokes"]
                send_keys(keys)
                time.sleep(arguments["duration"])
                outcome = "executed" if keys else "waited"
            else:
                turn = call["agent_turn"]
                completed = last_confirmation_turn == turn - 1
                last_confirmation_turn = turn
                outcome = "completed" if completed else "confirmation_requested"
            terminal = capture()
            dead = pane_dead()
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
        if args.calls_only:
            return
        if not completed:
            raise RuntimeError("Replay did not complete the two-call confirmation")
        if "Pattern length: 335" not in result["calls"][-1]["terminal"].splitlines():
            raise RuntimeError("Missing output from the recorded Python tool call")
        # The upstream test is a plain Python function; no online pytest bootstrap is needed.
        verifier = runpy.run_path(str(workspace / "test_outputs.py"))
        verifier["test_regex_matches_dates"]()
        result["reward"] = 1
        save()
    finally:
        if tmux("has-session", "-t", "replay", check=False, capture_output=True).returncode == 0:
            tmux("kill-server")


if __name__ == "__main__":
    main()
