#!/usr/bin/env python3
"""Scripted, network-free stand-in for the Pi CLI used by the native UI smoke test.

The smoke test copies this file to an absolute path and points AERO_PI_CLI at it.
It answers --version and --list-models (declaring one vision model), records
every invocation as one JSON line in AERO_FAKE_PI_LOG, and for an image-capture
proposal streams a deterministic four-node/three-wire workflow proposal as Pi JSONL. Attachments passed as @PATH are copied verbatim
to AERO_FAKE_PI_IMAGES for byte-level assertions. It never uses the network and
never reads real user configuration.
"""

import hashlib
import json
import os
import shutil
import sys

FAKE_VERSION = "aero-fake-pi 0.0.1"

PROPOSAL = {
    "nodes": [
        {
            "id": "n1",
            "kind": "system",
            "title": "Drawn constraint",
            "body": "Keep the drawn flow local and deterministic.",
        },
        {
            "id": "n2",
            "kind": "function",
            "title": "Drawn step",
            "body": "Do the drawn step.",
        },
        {
            "id": "n3",
            "kind": "function",
            "title": "Drawn follow-up",
            "body": "Handle the drawn follow-up step.",
        },
        {
            "id": "n4",
            "kind": "note",
            "title": "Drawn check",
            "body": "Verify the drawn result.",
        },
    ],
    "edges": [
        {"from": "n1", "to": "n2"},
        {"from": "n2", "to": "n3"},
        {"from": "n3", "to": "n4"},
    ],
}


def append_log(path, record):
    line = (json.dumps(record, sort_keys=True) + "\n").encode("utf-8")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, line)
    finally:
        os.close(fd)


def emit(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def main():
    argv = sys.argv[1:]
    record = {
        "argv": argv,
        "cwd": os.getcwd(),
        "env": {
            key: os.environ.get(key)
            for key in (
                "HOME",
                "TMPDIR",
                "PATH",
                "DISPLAY",
                "XAUTHORITY",
                "AERO_PI_CLI",
                "AERO_OPENCODE_CLI",
                "AERO_CODEX_CLI",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
                "XDG_RUNTIME_DIR",
            )
        },
        "attachments": [],
        "env_keys": sorted(os.environ.keys()),
    }
    try:
        record["cwd_entries"] = sorted(os.listdir("."))
    except OSError as error:
        record["cwd_entries"] = ["<listdir failed: %s>" % error]

    if "--version" in argv:
        record["kind"] = "version"
        append_log(os.environ["AERO_FAKE_PI_LOG"], record)
        print(FAKE_VERSION)
        return 0

    if "--list-models" in argv:
        record["kind"] = "list_models"
        append_log(os.environ["AERO_FAKE_PI_LOG"], record)
        print("provider model context max-out thinking images")
        print("aero-fake fake-vision 32768 4096 no yes")
        return 0

    prompt = sys.stdin.buffer.read().decode("utf-8", errors="replace")
    is_capture = (
        "Interpret the attached hand-drawn sketch" in prompt
        and "Do NOT use any tools" in prompt
    )
    record["kind"] = "proposal" if is_capture else "unexpected"
    record["prompt"] = prompt
    record["prompt_chars"] = len(prompt)

    images_dir = os.environ.get("AERO_FAKE_PI_IMAGES")
    if images_dir:
        os.makedirs(images_dir, exist_ok=True)
    attachment_index = 0
    for arg in argv:
        if not (arg.startswith("@") and os.path.isfile(arg[1:])):
            continue
        source = arg[1:]
        with open(source, "rb") as handle:
            data = handle.read()
        digest = hashlib.sha256(data).hexdigest()
        saved = None
        if images_dir:
            saved = os.path.join(
                images_dir, "attachment-%d-%s.png" % (attachment_index, digest[:12])
            )
            with open(saved, "wb") as handle:
                handle.write(data)
        record["attachments"].append(
            {
                "path": source,
                "basename": os.path.basename(source),
                "bytes": len(data),
                "sha256": digest,
                "saved": saved,
            }
        )
        attachment_index += 1

    append_log(os.environ["AERO_FAKE_PI_LOG"], record)

    if record["kind"] != "proposal":
        emit(
            {
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "UNEXPECTED FAKE PI INVOCATION"}],
                    "stopReason": "error",
                    "errorMessage": "fake_pi: unexpected invocation (see fake-pi.jsonl)",
                },
            }
        )
        return 0

    text = json.dumps(PROPOSAL)
    emit({"type": "message_start", "message": {"role": "assistant", "content": []}})
    emit(
        {
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "text_delta",
                "delta": text,
                "contentIndex": 0,
            },
        }
    )
    emit(
        {
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": text}],
                "stopReason": "stop",
            },
        }
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
