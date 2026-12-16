#!/usr/bin/env python3
"""Deterministic, network-free stand-in for the Pi CLI used by speech_graph.rs.

Copied to <sandbox>/bin/pi so PATH resolution finds it before any real Pi
installation. The script never reads user configuration, never touches the
network, and records the exact process request (argv, stdin, cwd, cwd entries,
selected environment variables) before emitting a scripted Pi JSONL stream.
"""

import json
import os
import sys
import time


def emit(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def main():
    argv = sys.argv[1:]
    if "--version" in argv:
        print("9.9.9-aero-fake-pi")
        return 0
    if "--list-models" in argv:
        print("provider model context max-out thinking images")
        print("aero-fake isolated-mock-model 32768 4096 no no")
        return 0

    control = os.environ["AERO_FAKE_PI_CONTROL"]
    scenario_path = os.path.join(control, "scenario.txt")
    response_path = os.path.join(control, "response.txt")
    error_path = os.path.join(control, "error.txt")
    capture_log = os.path.join(control, "capture.jsonl")

    with open(scenario_path, "r", encoding="utf-8") as handle:
        scenario = handle.read().strip()

    stdin_bytes = sys.stdin.buffer.read()
    stdin_text = stdin_bytes.decode("utf-8", errors="replace")
    cwd = os.getcwd()
    try:
        cwd_entries = sorted(os.listdir(cwd))
    except OSError as error:
        cwd_entries = ["<listdir failed: %s>" % error]

    record = {
        "argv": argv,
        "stdin": stdin_text,
        "stdin_bytes": len(stdin_bytes),
        "cwd": cwd,
        "cwd_entries": cwd_entries,
        "pid": os.getpid(),
        "scenario": scenario,
        "env": {
            key: os.environ.get(key)
            for key in (
                "HOME",
                "TMPDIR",
                "PATH",
                "AERO_PI_CLI",
                "AERO_WHISPER_CLI",
                "AERO_WHISPER_MODEL",
                "PI_CODING_AGENT_DIR",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
            )
        },
        "env_keys": sorted(os.environ.keys()),
    }
    with open(capture_log, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record, sort_keys=True) + "\n")
        handle.flush()

    if scenario in ("valid", "malformed"):
        with open(response_path, "r", encoding="utf-8") as handle:
            response = handle.read()
        emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
        emit(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": response}],
                    "stopReason": "stop",
                },
            }
        )
        return 0

    if scenario == "failed":
        with open(error_path, "r", encoding="utf-8") as handle:
            error = handle.read().strip()
        emit(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [],
                    "stopReason": "error",
                    "errorMessage": error,
                },
            }
        )
        return 0

    if scenario == "cancel":
        emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
        emit(
            {
                "type": "message_update",
                "assistantMessageEvent": {
                    "type": "text_delta",
                    "delta": "partial fake response before cancel",
                    "contentIndex": 0,
                },
            }
        )
        while True:
            time.sleep(1)

    sys.stderr.write("unknown fake pi scenario: %s\n" % scenario)
    return 2


if __name__ == "__main__":
    sys.exit(main())
