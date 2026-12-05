#!/usr/bin/env python3
"""Enroll one preapproved, owner-local Fabric worker for a loopback trial."""

import argparse
import ipaddress
import json
import os
from pathlib import Path
import stat
import subprocess
import sys


def owner_state(state: Path) -> Path:
    state = state.resolve(strict=True)
    info = state.stat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ValueError(f"expected a private owner state directory: {state}")
    socket = (state / "fabric.sock").lstat()
    if not stat.S_ISSOCK(socket.st_mode) or socket.st_uid != os.geteuid():
        raise ValueError(f"expected an owner-local Fabric socket: {state}")
    return state


def node_command(fabric: Path, state: Path, *args: str) -> dict:
    reply = subprocess.run(
        [fabric, "--json", "node", *args],
        env={**os.environ, "FABRIC_HOME": str(state)},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    if reply.returncode != 0:
        raise ValueError(f"Fabric node {args[0]} failed for the owner socket in {state}")
    document = json.loads(reply.stdout)
    node = document.get("node") if isinstance(document, dict) else None
    if not isinstance(node, dict):
        raise ValueError("Fabric did not return a node reply")
    return node


def loopback_listener(address: str) -> str:
    host, separator, port = address.rpartition(":")
    if not separator or not port.isdecimal() or not 0 < int(port) < 65536:
        raise ValueError("expected a bound Fabric listener")
    if not ipaddress.ip_address(host.strip("[]")).is_loopback:
        raise ValueError("trusted worker trial requires loopback listeners")
    return address


def enroll(fabric: Path, authority: Path, authority_id: str, worker: Path, worker_id: str) -> dict:
    authority, worker = owner_state(authority), owner_state(worker)
    if authority == worker or authority_id == worker_id:
        raise ValueError("authority and worker must have distinct sockets and node IDs")
    authority_identity = node_command(fabric, authority, "id")
    worker_identity = node_command(fabric, worker, "id")
    if authority_identity.get("node") != authority_id or worker_identity.get("node") != worker_id:
        raise ValueError("node identity does not match the preapproved pin")
    authority_listener = loopback_listener(authority_identity["listen"])
    worker_listener = loopback_listener(worker_identity["listen"])
    if authority_listener == worker_listener:
        raise ValueError("authority and worker listeners must be distinct")

    # Start with the runner's trust entry. It may be added again after a
    # partial failure, but the authority is not taught to dial until then.
    if node_command(fabric, worker, "add", authority_id).get("node") != authority_id:
        raise ValueError("worker did not confirm the pinned authority")
    if node_command(fabric, authority, "add", worker_id, worker_listener).get("node") != worker_id:
        raise ValueError("authority did not confirm the pinned worker")
    pong = node_command(fabric, authority, "ping", worker_id)
    if pong.get("node") != worker_id:
        raise ValueError("worker did not answer as the pinned peer")
    return {"authority": authority_id, "worker": worker_id, "wire": pong["wire"]}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fabric", type=Path, required=True)
    parser.add_argument("--authority-home", type=Path, required=True)
    parser.add_argument("--authority-id", required=True)
    parser.add_argument("--worker-home", type=Path, required=True)
    parser.add_argument("--worker-id", required=True)
    args = parser.parse_args()
    try:
        print(json.dumps(enroll(
            args.fabric.resolve(strict=True), args.authority_home, args.authority_id,
            args.worker_home, args.worker_id,
        )))
    except (KeyError, OSError, ValueError, subprocess.TimeoutExpired) as error:
        print(f"worker enrollment refused: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
