#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Sample drivesalvage loader driver (contract 1, docs/LOADER.md).

It drives no hardware: it keeps a pretend robot (one drive, an input stack
of five discs, an output and a reject bin) in a state file, so you can see
the contract work end to end:

    drivesalvage loader test --loader program:/path/to/sample-driver.py

To write a driver for a real robot, keep the request/response handling and
replace the functions marked ROBOT with calls to your robot's own interface.

State file: $DS_SAMPLE_LOADER_STATE, else
$XDG_RUNTIME_DIR/drivesalvage-sample-loader.json.
"""
import json
import os
import sys

CONTRACT = 1


def state_path():
    p = os.environ.get("DS_SAMPLE_LOADER_STATE")
    if p:
        return p
    return os.path.join(os.environ.get("XDG_RUNTIME_DIR", "/tmp"),
                        "drivesalvage-sample-loader.json")


def load_state():
    try:
        with open(state_path()) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {"input": 5, "drive": False, "output": 0, "reject": 0,
                "paused": False, "error": None}


def save_state(s):
    with open(state_path(), "w") as f:
        json.dump(s, f)


def reply(code=0, **fields):
    fields["contract"] = CONTRACT
    fields.setdefault("ok", code == 0)
    print(json.dumps(fields))
    sys.exit(code)


def fail(kind, message, code=1):
    reply(code, ok=False, error={"kind": kind, "message": message})


def main():
    try:
        req = json.loads(sys.stdin.readline())
    except ValueError:
        fail("driver", "the request is not JSON", 2)
    if req.get("contract", 1) > CONTRACT:
        fail("unsupported", "contract %s is newer than this driver" % req.get("contract"), 2)
    op = req.get("op")
    drive = req.get("drive", 0)
    s = load_state()
    if op == "discover":
        reply(robots=[{"id": "sample-1", "name": "Sample robot", "model": "pretend"}])
    if op == "info":
        reply(name="Sample robot", model="pretend",
              drives=[{"index": 0, "device": None, "name": "Drive 0"}],
              capabilities=["home", "reject", "pause", "recover", "abort"])
    if op == "status":
        reply(state="error" if s["error"] else "paused" if s["paused"] else "ready",
              input=s["input"], output=s["output"], reject=s["reject"],
              drives=[{"index": 0, "disc": s["drive"]}], message=s["error"])
    if op in ("load", "unload", "reject") and drive != 0:
        fail("not-found", "drive %s (this robot has drive 0 only)" % drive)
    if op == "load":
        if s["error"] or s["paused"]:
            fail("busy", s["error"] or "paused")
        if s["drive"]:
            fail("busy", "drive 0 already holds a disc")
        if s["input"] == 0:
            fail("input-empty", "no discs in the input")
        # ROBOT: pick a disc from the input and put it in the drive.
        s["input"] -= 1
        s["drive"] = True
    elif op in ("unload", "reject"):
        if not s["drive"]:
            fail("no-disc", "drive 0 is empty")
        # ROBOT: take the disc from the drive to the output or reject bin.
        s["drive"] = False
        s["output" if op == "unload" else "reject"] += 1
    elif op in ("home", "abort"):
        pass  # ROBOT: move to the start position / stop.
    elif op == "pause":
        s["paused"] = True
    elif op == "resume":
        s["paused"] = False
    elif op == "recover":
        s["error"] = None
    else:
        fail("unsupported", "unknown operation %r" % op, 2)
    save_state(s)
    reply()


if __name__ == "__main__":
    main()
