#!/usr/bin/env python3
"""Attach-only recovery verification for a LIVE IndustrialRust1710 server.

This is a verification-only Python client (repository language policy:
Python never implements product behaviour). Unlike the reg1xx scripts it
starts NO server and writes NO world files: it connects to an already
running server, then verifies the five live gates in order:

  1. login        handshake(state 2) + Login Start -> Login Success
  2. chunks       S21 map-chunk / S26 chunk-delta frames arrive after join
  3. movement     C06 position updates accepted without a kick
  4. save         player sidecar (world/players/<name>.dat) rewrites after
                  the session, and the moved position survives reload
  5. reconnect    a second login lands within tolerance of the moved
                  position (load path == save path)

Only the whitelisted debug account (default "RaikaDebug") may be used; the
tool refuses otherwise so it can never disturb the operator account. Keep
this to loopback, matching the server's offline-mode warning.

Usage:
  python tools/verify_live_25565_recovery.py --world <live world dir>
"""
from __future__ import annotations

import argparse
import json
import math
import socket
import struct
import sys
import time
from pathlib import Path

from e48_load_benchmark import frame, mc_string, read_frame, varint

PROTOCOL = 5  # Minecraft Java 1.7.10
SERVER = "127.0.0.1"


class AttachClient:
    """Minimal protocol-5 client for an ALREADY RUNNING server."""

    def __init__(self, host: str, port: int, name: str, timeout: float = 10.0):
        self.name = name
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(timeout)
        self.chunks = 0
        self.keepalives = 0
        self.spawn: tuple[float, float, float] | None = None
        self.disconnected_reason: str | None = None
        self.logged_in = False

    def send(self, packet_id: int, payload: bytes) -> None:
        self.sock.sendall(frame(packet_id, payload))

    def login(self) -> None:
        handshake = (
            varint(PROTOCOL) + mc_string("localhost")
            + struct.pack(">H", self.sock.getsockname()[1]) + varint(2)
        )
        self.send(0, handshake)
        self.send(0, mc_string(self.name))
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            packet_id, payload = read_frame(self.sock)
            if packet_id == 0 and not self.logged_in:
                reason = payload.decode("utf-8", "replace")[:160] or "login rejected"
                raise RuntimeError(f"{self.name}: login rejected: {reason}")
            if packet_id == 2:
                self.logged_in = True
                return
        raise TimeoutError(f"{self.name}: Login Success timed out")

    def pump(self, seconds: float) -> None:
        """Read packets for `seconds`, echoing KeepAlive, counting chunks."""
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            try:
                packet_id, payload = read_frame(self.sock)
            except socket.timeout:
                continue
            if packet_id == 0 and len(payload) == 4:
                self.send(0, payload)
                self.keepalives += 1
            elif packet_id in (0x21, 0x26):
                self.chunks += 1
            elif packet_id == 8 and len(payload) >= 24:
                x, y, z = struct.unpack(">ddd", payload[:24])
                if all(math.isfinite(v) for v in (x, y, z)):
                    # S08 carries the CLIENT y (feet + 1.62 yOffset, exactly
                    # what the vanilla client consumes); C06 speaks feet y.
                    # Convert once so movement and rejoin checks compare the
                    # server's authoritative feet coordinates (REG-188 rule).
                    self.spawn = (x, y - 1.62, z)
            elif packet_id == 0x40:
                self.disconnected_reason = payload.decode("utf-8", "replace")
                raise RuntimeError(f"{self.name}: server disconnect: {self.disconnected_reason}")

    def send_position(self, x: float, y: float, z: float) -> None:
        # C06 wire order (vanilla 1.7.10, verified against the server parser):
        # X, feet Y, stance (feet+1.62), Z, yaw f32, pitch f32, onGround.
        self.send(6, struct.pack(">ddddffB", x, y, y + 1.62, z, 0.0, 0.0, 1))

    def close(self) -> None:
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()


def dist2d(a: tuple[float, float, float], b: tuple[float, float, float]) -> float:
    return math.hypot(a[0] - b[0], a[2] - b[2])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=SERVER)
    parser.add_argument("--port", type=int, default=25565)
    parser.add_argument("--player", default="RaikaDebug",
                        help="whitelisted debug account only; the operator "
                             "account is refused to protect real player data")
    parser.add_argument("--world", required=True, type=Path,
                        help="live world directory (read-only sidecar check)")
    parser.add_argument("--save-timeout", type=float, default=45.0,
                        help="max seconds to wait for the player sidecar rewrite")
    args = parser.parse_args(argv)

    if args.player.lower() == "ryuu7777777":
        print("REFUSED: the operator account must not be driven by the probe",
              file=sys.stderr)
        return 2
    world = args.world.resolve(strict=True)
    sidecar = world / "players" / f"{args.player}.dat"
    before_mtime = sidecar.stat().st_mtime if sidecar.exists() else None
    before_hash = None
    if sidecar.exists():
        import hashlib
        before_hash = hashlib.sha256(sidecar.read_bytes()).hexdigest()

    report: dict[str, object] = {"steps": {}}
    ok = True

    def step(name: str, passed: bool, detail: str) -> None:
        nonlocal ok
        report["steps"][name] = {"pass": passed, "detail": detail}
        ok = ok and passed
        print(f"[{'PASS' if passed else 'FAIL'}] {name}: {detail}")

    # 1. login + 2. chunks
    try:
        client = AttachClient(args.host, args.port, args.player)
        client.login()
        step("login", True, f"Login Success as {args.player}")
    except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
        step("login", False, f"{exc}")
        return 1
    try:
        client.pump(6.0)
        step("chunks", client.chunks > 0 and client.spawn is not None,
             f"chunks={client.chunks} spawn={client.spawn}")
        if client.spawn is None:
            return finish(report, 1)
        start = client.spawn
        # 3. movement: stair-hop (+1 horizontal, +1 feet per step). The live
        # terrain around spawn has one-block rises; vanilla clients step up
        # them, a naive constant-Y C06 stream would legitimately be rejected
        # into the hillside. Upward dy <= 1.25 is the server's L-corner path.
        x, y, z = start
        moved_to = None
        for k in range(1, 4):
            moved_to = (start[0] + k, start[1] + k, start[2] + k)
            client.send_position(*moved_to)
            client.pump(0.6)
        step("movement", client.disconnected_reason is None,
             f"stair-hopped to {moved_to}, no kick, keepalives={client.keepalives}")
    except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
        step("movement", False, f"{exc}")
        client.close()
        return finish(report, 1)

    # 4. save: disconnect, then the sidecar must be (re)written.
    client.close()
    deadline = time.monotonic() + args.save_timeout
    saved = False
    import hashlib
    while time.monotonic() < deadline and not saved:
        time.sleep(1.0)
        if sidecar.exists():
            now_hash = hashlib.sha256(sidecar.read_bytes()).hexdigest()
            saved = now_hash != before_hash  # first join: None -> hash is a write
    step("save", saved, f"sidecar {sidecar.name} rewritten after session")

    # 5. reconnect: the moved position must come back.
    try:
        again = AttachClient(args.host, args.port, args.player)
        again.login()
        again.pump(5.0)
        back = again.spawn
        again.close()
        # Persisted: within 2.5 blocks of the last stair candidate AND at
        # least 1 block away from the session start (so "never moved at all"
        # can never pass).
        persisted = (
            back is not None
            and moved_to is not None
            and dist2d(back, moved_to) <= 2.5
            and dist2d(back, start) >= 1.0
        )
        step("reconnect", persisted,
             f"relogin spawn={back} vs moved={moved_to} start={start}")
    except (OSError, RuntimeError, TimeoutError, ValueError) as exc:
        step("reconnect", False, f"{exc}")

    return finish(report, 0 if ok else 1)


def finish(report: dict, code: int) -> int:
    report["verified"] = code == 0
    print(json.dumps(report, ensure_ascii=False))
    return code


if __name__ == "__main__":
    raise SystemExit(main())
