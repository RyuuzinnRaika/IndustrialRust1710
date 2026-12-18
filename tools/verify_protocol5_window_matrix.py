#!/usr/bin/env python3
"""Protocol-level acceptance matrix for the #573 GUI/decoration integration.

This is a verification-only Python client (repository language policy:
Python never implements product behaviour). It launches a DISPOSABLE
vanilla-server on a probed free loopback port with a throwaway world in a
private temporary directory, then drives unmodified Protocol 5 sessions
through the surfaces #573 tracks:

  * every implemented window kind: place, Open Window (0x2D) with the exact
    1.7.10 numeric type + slot count, a transaction-confirmed click (0x32)
    and Window Items (0x30), then Close Window (0x0D);
  * storage deposits (each window receives an item its 1.7.10 slot rules
    legitimately accept), re-read after a full server restart;
  * the furnace Shift-click (mode 1) routing fuel to the fuel slot;
  * a double chest (54 slots) with a cursor drag (mode 5) across three
    slots and a deep-slot deposit, re-read after restart;
  * the player inventory (window 0): 2x2 crafting result, take-out,
    slot-to-slot exchange and the survival-style drop (mode 4), plus hotbar
    persistence across restart;
  * GUI rejections the 1.7.10 rules demand: enchant result without levels,
    anvil result with empty inputs, reagent into a brewing potion slot,
    command block placement for a non-operator;
  * a Beacon (type 7) opened from a built 3x3 pyramid with a payment
    deposit that survives restart, its selection sent over C->S 0x17
    "MC|Beacon" and answered by the 0x35 action-3 tile update;
  * a villager trade (type 6): summon, use-entity, 0x3F MC|TrList trade
    list, C17 MC|TrSel row selection and result-slot execution;
  * horse family windows: a chested donkey (type 11, 17 slots) accepting a
    saddle and a chest item while refusing armour, re-verified after a full
    restart;
  * sign text (0x36 editor, C12 update, 0x33 broadcast) re-delivered at
    rejoin from the decoration sidecar;
  * skull type (held-item damage -> 0x35 TileEntity SkullType) re-delivered
    at rejoin;
  * every clientbound packet id must be inside the authoritative 1.7.10
     (protocol 5) play-state table; the legacy CPP/SPP channels this server
     once used are gone, so anything outside the table is a hard FAIL.

Frames are parsed from a growing buffer (never one blocking read per frame)
so a poll timeout can never lose a partially received packet. Wire formats
mirror the server's own contract test add034_protocol5_gui_packet_contract.

Safety rails: the tool refuses port 25565 (the live server), refuses the
operator account name, and only ever drives its own spawned child processes
inside its own fresh temporary directory.

Usage:
  python tools/verify_protocol5_window_matrix.py \
      --server target/release/vanilla-server.exe
  python tools/verify_protocol5_window_matrix.py --json-out reports/p5.json
"""
from __future__ import annotations

import argparse
import gzip
import json
import math
import os
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from e48_load_benchmark import frame, mc_string, reserve_loopback_port, varint

PROTOCOL = 5
LIVE_PORT = 25565  # the production listener: must never be probed or driven
OPERATOR = "ryuu7777777"

# The authoritative Java Edition 1.7.10 (protocol version 5) clientbound
# play-state packet ids. Source: the canonical 1.7.10 protocol data shipped
# as PrismarineJS/minecraft-data `data/pc/1.7/proto.yml` (version.json pins
# minecraftVersion 1.7.10, protocol 5), fetched 2026-12-17. In protocol 5
# the clientbound play table is contiguous: 0x00 keep_alive .. 0x3f
# custom_payload plus 0x40 disconnect; 0x41+ is undefined. The gate is the
# id RANGE, so the expected set is spec data, never derived from this
# repository's Rust code. Names of the packets this matrix decodes:
# 0x08 position & look, 0x0f spawn mob, 0x1f experience, 0x23 block change,
# 0x2d open window, 0x2e close window, 0x2f set slot, 0x30 window items,
# 0x31 window property, 0x32 transaction, 0x33 update sign,
# 0x35 update tile entity, 0x36 sign editor, 0x39 abilities, 0x40 kick.
PROTOCOL5_MIN = 0x00
PROTOCOL5_MAX = 0x40
# Documented, intentional deviations from the vanilla channel choice. They
# are reported as `spec-deviation` steps, never as silent passes, and they
# are excluded from the range gate only through this explicit list. The
# merchant list migrated to the vanilla 0x3F "MC|TrList" payload and the
# beacon moved to the C->S 0x17 "MC|Beacon" payload answered by the 0x35
# action-3 tile update, so no legacy CPP/SPP channel remains.
KNOWN_LEGACY_CHANNELS = set()

# name, item id, item damage, expected Open Window type, expected slot count,
# and an optional (item id, item damage, target slot) that the window must
# legitimately accept and hold across a restart. These follow the 1.7.10
# slot rules: the furnace input takes only smeltable recipes while
# recognised fuel belongs in the fuel slot; brewing slot 0 takes bottles.
WINDOW_SCENARIOS = [
    ("chest", 54, 0, 0, 27, (264, 0, 0)),
    ("workbench", 58, 0, 1, 0, None),
    ("furnace", 61, 0, 2, 3, (263, 0, 1)),
    ("dispenser", 23, 0, 3, 9, (264, 0, 0)),
    ("enchanting-table", 116, 0, 4, 0, None),
    ("brewing-stand", 117, 0, 5, 4, (373, 0, 0)),
    ("anvil", 145, 0, 8, 0, None),
    ("hopper", 154, 0, 9, 5, (264, 0, 0)),
    ("dropper", 158, 0, 10, 9, (264, 0, 0)),
    ("ender-chest", 130, 0, 0, 27, (264, 0, 3)),
]
SIGN = ("sign", 323, 0)  # vanilla sign *item* 323 places standing sign 63
SKULL = ("skull", 397, 2)  # damage 2 == SkullType zombie head

# Placement grid around the spawn cell: every centre within the server's
# reach check (squared distance <= 64.0 == 8 blocks). Rows are spaced 2 so
# adjacent blocks never merge into double chests by accident; the large
# chest scenario deliberately reserves an adjacent pair.
GRID = []
for _dz in (-5, -3, -1, 1, 3, 5):
    for _dx in (-6, -4, -2, 0, 2, 4, 6):
        if _dx * _dx + _dz * _dz <= 60:
            GRID.append((_dx, _dz))
GRID += [(-8, 0), (8, 0)]
SIGN_LINES = ["#573", "protocol", "zombie", "\u00a71blue"]


# ---------------------------------------------------------------- NBT helpers
def read_varint_at(payload: bytes, pos: int) -> tuple[int, int]:
    """Decode a protocol-5 VarInt; return (value, next_pos)."""
    value = 0
    shift = 0
    while True:
        byte = payload[pos]
        pos += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, pos
        shift += 7


def _nbt_skip(data: bytes, pos: int, tag: int) -> int:
    """Return the offset after one full NBT payload (type byte excluded)."""
    if tag == 0:
        return pos
    if tag in (1, 7):
        return pos + 1
    if tag == 2:
        return pos + 2
    if tag in (3, 6):
        return pos + 4
    if tag in (4, 12):
        return pos + 8
    if tag == 5:
        return pos + 4
    if tag == 8:
        length = int.from_bytes(data[pos : pos + 2], "big")
        return pos + 2 + length
    if tag == 9:
        elem = data[pos]
        length = int.from_bytes(data[pos + 1 : pos + 5], "big")
        pos += 5
        for _ in range(length):
            pos = _nbt_skip(data, pos, elem)
        return pos
    if tag == 10:
        while True:
            inner = data[pos]
            pos += 1
            if inner == 0:
                return pos
            name_len = int.from_bytes(data[pos : pos + 2], "big")
            pos += 2 + name_len
            pos = _nbt_skip(data, pos, inner)
    if tag == 11:
        length = int.from_bytes(data[pos : pos + 4], "big")
        return pos + 4 + length
    raise ValueError(f"unknown nbt tag {tag}")


def read_nbt_flat(data: bytes) -> dict:
    """Parse the top-level named fields of an NBT compound. Scalars decode;
    nested structures are skipped and recorded as None."""
    pos = 1  # skip the root TAG_Compound type byte
    name_len = int.from_bytes(data[pos : pos + 2], "big")
    pos += 2 + name_len  # skip the root name
    fields: dict = {}
    while True:
        tag = data[pos]
        pos += 1
        if tag == 0:
            return fields
        name_len = int.from_bytes(data[pos : pos + 2], "big")
        name = data[pos + 2 : pos + 2 + name_len].decode("utf-8", "replace")
        pos += 2 + name_len
        if tag == 1:
            fields[name] = struct.unpack(">b", data[pos : pos + 1])[0]
            pos += 1
        elif tag == 2:
            fields[name] = struct.unpack(">h", data[pos : pos + 2])[0]
            pos += 2
        elif tag == 3:
            fields[name] = struct.unpack(">i", data[pos : pos + 4])[0]
            pos += 4
        elif tag == 4:
            fields[name] = struct.unpack(">q", data[pos : pos + 8])[0]
            pos += 8
        elif tag == 5:
            fields[name] = struct.unpack(">f", data[pos : pos + 4])[0]
            pos += 4
        elif tag == 6:
            fields[name] = struct.unpack(">d", data[pos : pos + 8])[0]
            pos += 8
        elif tag == 8:
            length = int.from_bytes(data[pos : pos + 2], "big")
            fields[name] = data[pos + 2 : pos + 2 + length].decode("utf-8", "replace")
            pos += 2 + length
        else:
            fields[name] = None
            pos = _nbt_skip(data, pos, tag)


def parse_window_items(payload: bytes) -> dict:
    window = payload[0]
    count = struct.unpack(">h", payload[1:3])[0]
    pos = 3
    slots: list[dict] = []
    for _ in range(count):
        item_id = struct.unpack(">h", payload[pos : pos + 2])[0]
        pos += 2
        if item_id == -1:
            slots.append({"id": -1})
            continue
        item_count = payload[pos]
        damage = struct.unpack(">h", payload[pos + 1 : pos + 3])[0]
        pos += 3
        tag = payload[pos]
        had_nbt = tag != 0
        if tag == 0:
            pos += 1  # single TAG_End terminates an item with no NBT
        else:
            # Uncompressed self-delimiting compound: type, name, fields.
            name_len = int.from_bytes(payload[pos + 1 : pos + 3], "big")
            pos = _nbt_skip(payload, pos + 3 + name_len, tag)
        slots.append({"id": item_id, "count": item_count, "damage": damage, "nbt": had_nbt})
    return {"window": window, "slots": slots}


def parse_sign_packet(payload: bytes) -> dict:
    x = struct.unpack(">i", payload[0:4])[0]
    y = struct.unpack(">h", payload[4:6])[0]
    z = struct.unpack(">i", payload[6:10])[0]
    pos = 10
    lines = []
    for _ in range(4):
        # legacy-protocol write_string stores the *byte* count (UTF-16),
        # matching the server's own read_string.
        length = struct.unpack(">H", payload[pos : pos + 2])[0]
        pos += 2
        lines.append(payload[pos : pos + length].decode("utf-16-be", "replace"))
        pos += length
    return {"pos": (x, y, z), "lines": lines}


def parse_tile_entity(payload: bytes) -> dict:
    """S35 Update Tile Entity: x i32, y i16, z i32, action u8, short len, gzip."""
    x = struct.unpack(">i", payload[0:4])[0]
    y = struct.unpack(">h", payload[4:6])[0]
    z = struct.unpack(">i", payload[6:10])[0]
    action = payload[10]
    length = struct.unpack(">h", payload[11:13])[0]
    raw = gzip.decompress(payload[13 : 13 + length])
    return {"pos": (x, y, z), "action": action, "nbt": read_nbt_flat(raw)}


def parse_tr_list(payload: bytes) -> dict:
    """0x3F custom payload MC|TrList: String channel (UTF-16BE, the server's
    wire string convention), Short length, Int window, then entries of
    ItemStack buy1, ItemStack buy2 (-1 when absent), ItemStack sell, Byte
    wants-more, Int uses, terminated by a Short -1. A wire ItemStack is
    Short id, Byte count, Short damage, Short NBT (-1)."""
    chan_len = struct.unpack(">H", payload[0:2])[0]
    channel = payload[2:2 + chan_len].decode("utf-16-be", "replace")
    pos = 2 + chan_len
    data_len = struct.unpack(">H", payload[pos:pos + 2])[0]
    pos += 2
    end = pos + data_len
    window = struct.unpack(">i", payload[pos:pos + 4])[0]
    pos += 4

    def read_stack():
        nonlocal pos
        item_id = struct.unpack(">h", payload[pos:pos + 2])[0]
        pos += 2
        if item_id == -1:
            return (-1, 0)
        count = payload[pos]
        pos += 1
        pos += 2  # damage
        nbt = struct.unpack(">h", payload[pos:pos + 2])[0]
        pos += 2
        assert nbt == -1, "trade items carry no NBT"
        return (item_id, count)

    offers = []
    while struct.unpack(">h", payload[pos:pos + 2])[0] != -1:
        buy1 = read_stack()
        buy2 = read_stack()
        sell = read_stack()
        wants = payload[pos]
        pos += 1
        uses = struct.unpack(">i", payload[pos:pos + 4])[0]
        pos += 4
        offers.append({"buy1": buy1, "buy2": buy2, "sell": sell,
                       "wants": wants, "uses": uses})
    assert pos + 2 == end, "MC|TrList length mismatch"
    return {"channel": channel, "window": window, "offers": offers}


def parse_spawn_mob(payload: bytes) -> tuple[int, int]:
    """0x0F: entity id VarInt, then the 1.7.10 mob type u8."""
    entity_id, pos = read_varint_at(payload, 0)
    return entity_id, payload[pos]


# ---------------------------------------------------------------- protocol-5 client
class P5Client:
    def __init__(self, port: int, name: str):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.sock.settimeout(0.05)
        self.buffer = bytearray()
        self.backlog: list[tuple[int, bytes]] = []
        self.seen: set[int] = set()
        self.login(name)

    def send(self, packet_id: int, payload: bytes) -> None:
        self.sock.sendall(frame(packet_id, payload))

    def login(self, name: str) -> None:
        handshake = (
            varint(PROTOCOL) + mc_string("127.0.0.1")
            + struct.pack(">H", self.sock.getsockname()[1]) + varint(2)
        )
        self.send(0, handshake)
        self.send(0, mc_string(name))
        assert self.until(lambda pid, _: pid == 2, timeout=15.0) is not None, \
            "Login Success not delivered"

    def poll(self) -> None:
        """Drain the socket into a buffer; parse only complete frames."""
        while True:
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                break
            except OSError:
                break
            if not chunk:
                break
            self.buffer += chunk
            while True:
                parsed = self._try_frame()
                if parsed is None:
                    break
                packet_id, payload = parsed
                if packet_id == 0 and len(payload) == 4:
                    self.send(0, payload)
                self.seen.add(packet_id)
                self.backlog.append((packet_id, payload))

    def _try_frame(self):
        # Length-prefix varint, then exactly that many bytes of body.
        value = 0
        shift = 0
        index = 0
        while index < 5 and index < len(self.buffer):
            byte = self.buffer[index]
            value |= (byte & 0x7F) << shift
            index += 1
            if not byte & 0x80:
                break
            shift += 7
        else:
            return None
        if value <= 0 or value > 2_097_152 or len(self.buffer) < index + value:
            return None
        body = self.buffer[index : index + value]
        del self.buffer[: index + value]
        packet_id = 0
        for position, byte in enumerate(body[:5]):
            packet_id |= (byte & 0x7F) << (7 * position)
            if not byte & 0x80:
                return packet_id, bytes(body[position + 1 :])
        return None

    def until(self, pred, timeout: float = 5.0):
        deadline = time.monotonic() + timeout
        while True:
            for index, (packet_id, payload) in enumerate(self.backlog):
                if pred(packet_id, payload):
                    del self.backlog[index]
                    return payload
            if time.monotonic() >= deadline:
                return None
            self.poll()

    def collect(self, seconds: float) -> None:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.poll()

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass

    # -- gameplay helpers (wire formats mirror the Rust contract test
    #    add034_protocol5_gui_packet_contract, the server's own GUI table)
    def spawn_position(self) -> tuple[float, float, float]:
        pos = self.until(lambda pid, _: pid == 0x08, timeout=15.0)
        assert pos is not None, "no Position & Look after login"
        x, y, z = struct.unpack(">ddd", pos[:24])
        self.collect(0.4)
        return x, y, z

    def creative_set(self, slot: int, item: int, count: int, damage: int) -> None:
        payload = struct.pack(">hh", slot, item) + bytes([count])
        payload += struct.pack(">h", damage) + b"\x00"
        self.send(0x10, payload)
        want = struct.pack(">bh", 0, slot)
        assert self.until(
            lambda pid, p: pid == 0x2F and p.startswith(want), timeout=15.0
        ) is not None, f"creative set slot {slot} not confirmed"

    def use_block(self, x: int, y: int, z: int, item: tuple[int, int] | None,
                  damage: int = 0, face: int = 1) -> None:
        payload = struct.pack(">i", x) + bytes([y]) + struct.pack(">i", z)
        payload += bytes([face])
        if item is None:
            payload += struct.pack(">h", -1)
        else:
            payload += struct.pack(">h", item[0]) + bytes([item[1]])
            payload += struct.pack(">h", damage) + b"\x00"
        payload += bytes([8, 8, 8])
        self.send(0x08, payload)

    def block_change(self, x: int, y: int, z: int, timeout: float = 5.0):
        """Return (block id, metadata) of the 0x23 at the cell, or None."""
        payload = self.until(
            lambda pid, p: pid == 0x23 and len(p) >= 11
            and struct.unpack(">i", p[0:4])[0] == x
            and struct.unpack(">i", p[5:9])[0] == z,
            timeout=timeout,
        )
        if payload is None:
            return None
        block, meta_at = read_varint_at(payload, 9)
        try:
            return block, payload[meta_at]
        except IndexError:
            raise IndexError(
                f"0x23 at ({x},{y},{z}) truncated after id {block}: {payload.hex()}"
            )

    def place(self, x: int, y: int, z: int, item: int, damage: int,
              block: int | None = None) -> None:
        """Place on top of the clicked cell (face 1): the block appears at y+1.

        Block Change (0x23) carries the *block* id as a VarInt plus one
        metadata byte; when the held item id differs from the placed block
        (skull item 397 places block 144) the caller passes ``block``.
        """
        want = item if block is None else block
        self.creative_set(36, item, 1, damage)
        self.use_block(x, y, z, (item, 1), damage)
        seen = self.block_change(x, y + 1, z)
        assert seen is not None, \
            f"placement of block {want} at ({x},{y + 1},{z}) unseen"
        assert seen[0] == want, \
            f"cell ({x},{y + 1},{z}) holds block {seen[0]}, want {want}"

    def expect_reject_place(self, x: int, y: int, z: int, item: int, damage: int) -> None:
        """The placement path must answer with an air resync (block id 0)."""
        self.creative_set(36, item, 1, damage)
        self.use_block(x, y, z, (item, 1), damage)
        seen = self.block_change(x, y + 1, z)
        assert seen is not None, f"rejected placement at ({x},{y + 1},{z}) must resync"
        assert seen[0] == 0, f"cell ({x},{y + 1},{z}) accepted block {seen[0]}, want air"

    def click(self, window: int, slot: int, action: int,
              button: int = 0, mode: int = 0) -> dict:
        payload = bytes([window]) + struct.pack(">h", slot) + bytes([button])
        payload += struct.pack(">h", action) + bytes([mode]) + struct.pack(">h", -1)
        self.send(0x0E, payload)
        want = bytes([window]) + struct.pack(">h", action) + b"\x01"
        assert self.until(
            lambda pid, p: pid == 0x32 and p == want, timeout=5.0
        ) is not None, f"click {action} not transaction-confirmed"
        sync = self.until(
            lambda pid, p: pid == 0x30 and p[0] == window, timeout=5.0
        )
        assert sync is not None, "click not followed by Window Items"
        # The server answers every accepted click with the authoritative
        # Window Items of the clicked window; return it so callers never
        # race a stale sync.
        return parse_window_items(sync)

    def expect_reject_click(self, window: int, slot: int, action: int,
                            button: int = 0, mode: int = 0) -> None:
        payload = bytes([window]) + struct.pack(">h", slot) + bytes([button])
        payload += struct.pack(">h", action) + bytes([mode]) + struct.pack(">h", -1)
        self.send(0x0E, payload)
        want = bytes([window]) + struct.pack(">h", action) + b"\x00"
        assert self.until(
            lambda pid, p: pid == 0x32 and p == want, timeout=5.0
        ) is not None, f"click {action} should have been refused (accepted=0)"

    def drag(self, window: int, slots: list[int]) -> bytes:
        """1.7.10 left drag: start (slot -999, button 0), one button-1
        packet per visited slot, finish (slot -999, button 2). Every drag
        packet carries its own Window Items sync; the distribution lands
        in the terminal (finish) one - return the LAST matching sync."""
        start = bytes([window]) + struct.pack(">h", -999) + bytes([0])
        start += struct.pack(">h", 0) + bytes([5]) + struct.pack(">h", -1)
        self.send(0x0E, start)
        for slot in slots:
            step = bytes([window]) + struct.pack(">h", slot) + bytes([1])
            step += struct.pack(">h", 0) + bytes([5]) + struct.pack(">h", -1)
            self.send(0x0E, step)
        finish = bytes([window]) + struct.pack(">h", -999) + bytes([2])
        finish += struct.pack(">h", 0) + bytes([5]) + struct.pack(">h", -1)
        self.send(0x0E, finish)
        self.collect(0.5)
        picks = [p for pid, p in self.backlog if pid == 0x30 and p[0] == window]
        self.backlog = [
            bp for bp in self.backlog
            if not (bp[0] == 0x30 and bp[1][:1] == bytes([window]))
        ]
        assert picks, "drag not followed by Window Items"
        return picks[-1]

    def use_entity(self, target: int, x: float = 0.0, y: float = 0.0,
                   z: float = 0.0) -> None:
        # Server contract (protocol5_e2e merchant/horse paths): the interact
        # trigger is action 0 with no trailing floats. Action 1 attacks; the
        # action-2 floats are parsed but no interaction branch consumes them.
        self.send(2, struct.pack(">i", target) + bytes([0]))

    def collect_set_slots(self, seconds: float = 0.8) -> dict[int, dict]:
        """Drain Set Slot (0x2F) frames; map slot -> item, last frame wins.

        The server answers window-0 clicks with vanilla-style per-slot 0x2F
        packets rather than a full Window Items sync, so the click evidence
        must be read from this stream (slot -1 is the cursor)."""
        self.collect(seconds)
        out: dict[int, dict] = {}
        remaining: list[tuple[int, bytes]] = []
        for pid, p in self.backlog:
            if pid == 0x2F and len(p) >= 3:
                slot = struct.unpack(">h", p[1:3])[0]
                fake = b"\x00\x00\x01" + p[3:]
                out[slot] = parse_window_items(fake)["slots"][0]
            else:
                remaining.append((pid, p))
        self.backlog = remaining
        return out

    def window_items(self, window: int, timeout: float = 5.0) -> dict:
        payload = self.until(lambda pid, p: pid == 0x30 and p[0] == window,
                             timeout=timeout)
        assert payload is not None, f"no Window Items for window {window}"
        return parse_window_items(payload)

    def settled_window_items(self, window: int, settle: float = 0.6) -> dict:
        """Take the NEWEST Window Items for `window` after a quiet period.

        A grid-slot C10 now resyncs the derived craft result, so several
        0x30 frames may queue; the last one is authoritative. Consume
        every matching frame so a later read cannot see a stale sync."""
        self.collect(settle)
        newest = None
        remaining: list[tuple[int, bytes]] = []
        for pid, p in self.backlog:
            if pid == 0x30 and p and p[0] == window:
                newest = p
            else:
                remaining.append((pid, p))
        self.backlog = remaining
        assert newest is not None, f"no Window Items for window {window}"
        return parse_window_items(newest)

    def open_window(self, x: int, y: int, z: int) -> tuple[int, int, int, bytes]:
        """Right-click the container cell itself (empty hand)."""
        self.use_block(x, y, z, None)
        opened = self.until(lambda pid, _: pid == 0x2D, timeout=5.0)
        assert opened is not None, f"no Open Window at ({x},{y},{z})"
        window, kind = opened[0], opened[1]
        title_len = struct.unpack(">H", opened[2:4])[0]
        slots = opened[4 + title_len]
        items = self.until(
            lambda pid, p: pid == 0x30 and p[0] == window, timeout=5.0
        )
        assert items is not None, "Open Window not followed by Window Items"
        return window, kind, slots, items


# ---------------------------------------------------------------- server lifecycle
class Server:
    def __init__(self, binary: Path, directory: Path, port: int):
        self.binary = binary
        self.directory = directory
        self.port = port
        self.child: subprocess.Popen | None = None

    def start(self) -> None:
        assert self.child is None, "start called on a running server"
        stderr = open(self.directory / "server-stderr.log", "ab")
        self.child = subprocess.Popen(
            [
                str(self.binary),
                "--bind", f"127.0.0.1:{self.port}",
                "--world", str(self.directory / "flat.irw"),
                "--whitelist", str(self.directory / "whitelist.json"),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=stderr,
        )
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.3).close()
                return
            except OSError:
                if self.child.poll() is not None:
                    raise RuntimeError(
                        f"server exited {self.child.returncode} before binding "
                        "(see server-stderr.log)"
                    )
                time.sleep(0.1)
        raise RuntimeError("server never bound its isolated port")

    def command(self, text: str) -> None:
        """Console command line (used for /summon and the like)."""
        assert self.child is not None and self.child.stdin is not None
        self.child.stdin.write((text + "\n").encode("utf-8"))
        self.child.stdin.flush()

    def stop(self, timeout: float = 60.0) -> None:
        """Ask the server to shut down and confirm it is really gone.

        A shutdown flushes the world; under load that can take far longer
        than a few seconds.  Never leave a disposable child holding the
        port: a stale server would let the *next* boot silently reconnect
        to the old process and fake a PASS.
        """
        if self.child is None or self.child.poll() is not None:
            return
        try:
            if self.child.stdin is not None:
                self.child.stdin.write(b"/stop\n")
                self.child.stdin.flush()
        except OSError:
            pass
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and self.child.poll() is None:
            time.sleep(0.2)
        if self.child.poll() is None:
            self.child.kill()
            self.child.wait(timeout=timeout)
            raise RuntimeError("server did not stop within the grace period")
        # The port must refuse connections before a replacement binds it.
        while time.monotonic() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.3).close()
            except OSError:
                break
            time.sleep(0.1)
        # Reaped: allow a later start() of the replacement process.
        self.child = None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--server",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "target" / "release" / (
            "vanilla-server.exe" if sys.platform == "win32" else "vanilla-server"
        ),
    )
    parser.add_argument("--player", default="ProtoVerify",
                        help="throwaway account in the generated whitelist")
    parser.add_argument("--json-out", type=Path, help="write the JSON evidence here")
    args = parser.parse_args(argv)

    if args.player.lower() == OPERATOR:
        print("REFUSED: the operator account must not be driven by the probe",
              file=sys.stderr)
        return 2
    if not args.server.is_file():
        print(f"ERROR: server binary not found: {args.server}\n"
              "       build it first: cargo build --release -p vanilla-server",
              file=sys.stderr)
        return 2

    port = reserve_loopback_port()
    if port == LIVE_PORT:
        print("REFUSED: probed port equals the live server port", file=sys.stderr)
        return 2

    directory = Path(tempfile.mkdtemp(prefix="ir1710-p5matrix-"))
    (directory / "whitelist.json").write_text(
        json.dumps([{"name": args.player}]), encoding="utf-8"
    )

    report: dict = {"port": port, "steps": {}}
    ok = True

    def step(name: str, passed: bool, detail: str, kind: str = "check") -> None:
        """kind: check (counts toward exit status) or spec-deviation
        (documented divergence, reported but not a run failure)."""
        nonlocal ok
        if kind == "check":
            ok = ok and passed
        report["steps"][name] = {"pass": passed, "kind": kind, "detail": detail}
        tag = "FAIL" if not passed else ("DEVIATION" if kind == "spec-deviation" else "PASS")
        print(f"[{tag}] {name}: {detail}")

    server = Server(args.server, directory, port)
    client: P5Client | None = None
    grid: dict[str, tuple[int, int, int]] = {}
    cells = iter(GRID)
    try:
        server.start()
        step("boot", True, f"disposable server on 127.0.0.1:{port} in {directory.name}")

        client = P5Client(port, args.player)
        sx, sy, sz = client.spawn_position()
        gx, gz = math.floor(sx), math.floor(sz)
        step("join", True, f"spawn ({sx:.1f}, {sy - 1.62:.1f}, {sz:.1f})")

        # ---- window matrix ----------------------------------------------
        for index, (name, item, damage, kind, slots, deposit) in enumerate(WINDOW_SCENARIOS):
            dx, dz = next(cells)
            bx, bz = gx + dx, gz + dz
            top = 64  # flat surface: clicked at 63 with the top face -> block at 64
            try:
                client.place(bx, 63, bz, item, damage)
                window, seen_kind, seen_slots, _items = client.open_window(bx, top, bz)
                assert seen_kind == kind, f"window type {seen_kind}, want {kind}"
                assert seen_slots == slots, f"window slots {seen_slots}, want {slots}"
                detail = f"type {seen_kind} slots {seen_slots}"
                if deposit is not None:
                    # Stock the (now empty) hotbar cell with the item this
                    # window legitimately accepts, then move it: cursor,
                    # target slot. Leaves the cursor empty for the next
                    # scenario.
                    dep_id, dep_damage, dep_slot = deposit
                    client.creative_set(36, dep_id, 1, dep_damage)
                    click_slot = slots + 27  # creative hotbar index 36 in window coords
                    action = 100 + 2 * index
                    if name == "furnace":
                        # The furnace Shift-click (mode 1) must route the
                        # stack to its role slot on its own (fuel -> slot 1).
                        client.click(window, click_slot, action, mode=1)
                        detail += (f", shift-click moved item {dep_id}:{dep_damage} "
                                   f"into role slot {dep_slot}")
                    else:
                        client.click(window, click_slot, action)   # hotbar -> cursor
                        client.click(window, dep_slot, action + 1)  # cursor -> slot
                        detail += (f", item {dep_id}:{dep_damage} deposited "
                                   f"into slot {dep_slot}")
                else:
                    detail += ", opened and closed"
                client.send(0x0D, bytes([window]))
                grid[name] = (bx, top, bz)
                step(f"window.{name}", True, detail)
            except Exception as exc:
                if os.environ.get("P5_TRACEBACK"):
                    raise
                step(f"window.{name}", False, str(exc))

        # ---- GUI rejections the 1.7.10 rules demand ----------------------
        try:
            # This server's enchanting table has no vanilla result *slot*:
            # the selection is C11 (EnchantItem). A selection with an empty
            # input must mint nothing, and a priced top-row selection in
            # Creative must enchant the input in place (no XP debit, no
            # item consumption). Row pricing with zero bookshelves is this
            # server's documented workstations::enchanting_costs contract.
            bx, top, bz = grid["enchanting-table"]
            window, _kind, _slots, _items = client.open_window(bx, top, bz)
            client.send(0x11, bytes([window, 0]))  # empty input: refuse
            items = client.window_items(window)
            assert items["slots"][0].get("id", -1) == -1, \
                f"selection on empty input minted {items['slots'][0]}"
            client.creative_set(36, 267, 1, 0)
            client.click(window, 1 + 27, 600)  # sword to cursor
            client.click(window, 0, 601)       # cursor into the input
            client.send(0x11, bytes([window, 0]))  # top row: priced
            items = client.window_items(window)
            sword = items["slots"][0]
            assert sword.get("id") == 267 and sword.get("nbt"), \
                f"priced row must enchant the sword in Creative: {sword}"
            client.send(0x0D, bytes([window]))
            step("reject.enchant-selection", True,
                 "empty-input selection refused; priced row enchanted the sword")
        except Exception as exc:
            step("reject.enchant-selection", False, str(exc))

        try:
            # Anvil result with empty inputs: refuse.
            bx, top, bz = grid["anvil"]
            window, _kind, _slots, _items = client.open_window(bx, top, bz)
            client.expect_reject_click(window, 2, 610)
            client.send(0x0D, bytes([window]))
            step("reject.anvil-empty", True, "empty result slot refused")
        except Exception as exc:
            step("reject.anvil-empty", False, str(exc))

        try:
            # Gunpowder (a reagent) into brewing *potion* slot 0: refuse.
            bx, top, bz = grid["brewing-stand"]
            window, _kind, _slots, _items = client.open_window(bx, top, bz)
            client.creative_set(36, 344, 1, 0)
            client.click(window, 4 + 27, 620)  # reagent to cursor (n = 4 here)
            client.expect_reject_click(window, 0, 621)
            client.click(window, 4 + 27, 622)  # hand it back
            client.send(0x0D, bytes([window]))
            step("reject.brewing-slot-type", True, "reagent refused in potion slot 0")
        except Exception as exc:
            step("reject.brewing-slot-type", False, str(exc))

        try:
            # Command block: stricter-than-vanilla policy (A1/A3) - a
            # non-operator placement must be refused with an air resync.
            dx, dz = next(cells)
            client.expect_reject_place(gx + dx, 63, gz + dz, 137, 0)
            step("reject.command-block-nonop", True,
                 "non-operator command block placement refused (air resync)",
                 kind="spec-deviation")
        except Exception as exc:
            step("reject.command-block-nonop", False, str(exc))

        # ---- large chest: adjacent pair -> 54 slots, drag, deep slot ----
        # Both cells must sit inside the server's placement reach (squared
        # horizontal distance <= 64): (6,-3) -> 45, (7,-3) -> 58.
        large_pair = [(gx + 6, gz - 3), (gx + 7, gz - 3)]  # adjacent, in reach
        try:
            for (bx, bz) in large_pair:
                client.place(bx, 63, bz, 54, 0)
            window, kind, slots, _items = client.open_window(large_pair[0][0], 64, large_pair[0][1])
            assert kind == 0 and slots == 54, f"large chest window type {kind} slots {slots}"
            # Drag six diamonds across slots 0..2: two per slot.
            client.creative_set(36, 264, 6, 0)
            client.click(window, slots + 27, 630)  # 6 diamonds to the cursor
            items = parse_window_items(client.drag(window, [0, 1, 2]))
            for slot in (0, 1, 2):
                assert items["slots"][slot].get("count") == 2, \
                    f"drag slot {slot} holds {items['slots'][slot]}"
            # Deep-slot deposit into slot 50 survives the restart.
            client.click(window, 0, 631)   # pick slot 0's pair to the cursor
            # Right-click deposits exactly one: the deep-slot marker persists
            # as a single diamond. The second one must leave the cursor
            # before close or it would ride the cursor into later steps.
            client.click(window, 50, 632, button=1)  # one-diamond deposit
            client.click(window, 51, 633)  # park the last diamond in slot 51
            client.send(0x0D, bytes([window]))
            grid["large-chest"] = (large_pair[0][0], 64, large_pair[0][1])
            step("window.large-chest", True,
                 "type 0 slots 54, drag split 2/2/2 across slots 0-2, slot 50 deposited")
        except Exception as exc:
            step("window.large-chest", False, str(exc))

        # ---- player inventory (window 0): craft, exchange, drop ---------
        try:
            # 2x2 planks column -> 4 sticks (1.7.10 result). The server
            # resyncs the derived result after each grid C10, so read the
            # newest sync rather than the first queued one.
            client.creative_set(1, 5, 4, 0)
            client.creative_set(3, 5, 4, 0)
            items = client.settled_window_items(0)
            result = items["slots"][0]
            assert result.get("id") == 280 and result.get("count") == 4, \
                f"craft result {result}, want 4x stick (280)"
            # An accepted click always carries the authoritative Window
            # Items of its window; click() returns exactly that sync.
            taken = client.click(0, 0, 640)  # result -> cursor
            assert taken["slots"][1].get("count") == 3, \
                f"grid consumed exactly one plank per cell: {taken['slots'][1]}"
            updates = client.collect_set_slots()
            assert updates.get(-1, {}).get("id") == 280 and \
                updates.get(-1, {}).get("count") == 4, \
                f"sticks not carried by the cursor: {updates.get(-1)}"
            stored = client.click(0, 36, 641)  # put the sticks away
            assert stored["slots"][36].get("id") == 280 and \
                stored["slots"][36].get("count") == 4, \
                f"store result: {stored['slots'][36]}"
            # Slot-to-slot exchange: diamond (36) swaps with gold (37).
            client.creative_set(36, 264, 1, 0)
            client.creative_set(37, 265, 1, 0)
            client.click(0, 36, 642)
            client.click(0, 37, 643)
            swapped = client.click(0, 36, 644)
            assert swapped["slots"][36].get("id") == 265 and \
                swapped["slots"][37].get("id") == 264, \
                f"exchange left {swapped['slots'][36]} / {swapped['slots'][37]}"
            # Survival-style drop (mode 4): the stack leaves the inventory.
            dropped = client.click(0, 36, 645, mode=4)
            assert dropped["slots"][36].get("id", -1) == -1, \
                f"dropped slot still holds {dropped['slots'][36]}"
            # Second drop from slot 40 as the CROSS-RESTART marker: the
            # later sign/skull steps legitimately re-use hotbar slot 0, so
            # the "drop stayed dropped" evidence must ride an untouched one.
            client.creative_set(40, 266, 1, 0)
            gone = client.click(0, 40, 646, mode=4)
            assert gone["slots"][40].get("id", -1) == -1, \
                f"mode-4 drop from slot 40 failed: {gone['slots'][40]}"
            # Hotbar persistence marker for the restart pass.
            client.creative_set(38, 266, 1, 0)
            step("inventory.window0", True,
                 "2x2 craft -> 4x stick, slot exchange, mode-4 drop, persist marker")
        except Exception as exc:
            step("inventory.window0", False, str(exc))

        # ---- beacon: 3x3 iron pyramid, payment, MC|Beacon selection ------
        beacon_cell = (gx, gz + 6)
        try:
            for ox in (-1, 0, 1):
                for oz in (-1, 0, 1):
                    bx, bz = gx + ox, gz + 6 + oz
                    dist = ox * ox + (6 + oz) * (6 + oz)
                    if dist > 60:
                        continue
                    client.place(bx, 63, bz, 42, 0)  # iron block layer
            client.place(beacon_cell[0], 64, beacon_cell[1], 138, 0)
            window, kind, slots, _items = client.open_window(beacon_cell[0], 65, beacon_cell[1])
            assert kind == 7 and slots == 1, f"beacon window type {kind} slots {slots}"
            # Vanilla 1.7.10 announces the beacon through the 0x35 action-3
            # tile update: position, action 3, gzipped NBT with Primary,
            # Secondary and Levels as Ints (TileEntityBeacon.readFromNBT).
            announce = client.until(
                lambda pid, p: pid == 0x35 and len(p) > 13 and p[10] == 3,
                timeout=6.0,
            )
            assert announce is not None, "no 0x35 action-3 beacon announce on open"
            event = parse_tile_entity(announce)
            assert event["pos"] == (beacon_cell[0], 65, beacon_cell[1]), \
                f"beacon announce pos {event['pos']}"
            nbt = event["nbt"]
            got = (nbt.get("Primary"), nbt.get("Secondary"), nbt.get("Levels"))
            assert got == (0, 0, 1), f"beacon announce nbt {nbt}"
            client.creative_set(36, 264, 1, 0)
            client.click(window, 1 + 27, 650)  # diamond to cursor
            paid = client.click(window, 0, 651)  # payment slot
            assert paid["slots"][0].get("id") == 264, \
                f"payment slot sync shows {paid['slots'][0]}"
            # C17 MC|Beacon (Int primary, Int secondary, the window implicit
            # like vanilla; channel String in the server's UTF-16BE wire
            # convention) confirms the selection. Speed (1) is legal at level 1.
            sel = (struct.pack(">H", 18)
                   + "MC|Beacon".encode("utf-16-be")
                   + struct.pack(">h", 8)
                   + struct.pack(">i", 1) + struct.pack(">i", 0))
            client.send(0x17, sel)
            answer = client.until(
                lambda pid, p: pid == 0x35 and len(p) > 13 and p[10] == 3,
                timeout=6.0,
            )
            assert answer is not None, "no 0x35 answer after MC|Beacon"
            nbt = parse_tile_entity(answer)["nbt"]
            got = (nbt.get("Primary"), nbt.get("Secondary"), nbt.get("Levels"))
            assert got == (1, 0, 1), f"stored beacon selection nbt {nbt}"
            # Resistance (9) needs a complete level-4 pyramid: refused, and
            # the authoritative echo carries the stored pair back unchanged.
            gated = (struct.pack(">H", 18)
                     + "MC|Beacon".encode("utf-16-be")
                     + struct.pack(">h", 8)
                     + struct.pack(">i", 9) + struct.pack(">i", 0))
            client.send(0x17, gated)
            echo = client.until(
                lambda pid, p: pid == 0x35 and len(p) > 13 and p[10] == 3,
                timeout=6.0,
            )
            assert echo is not None, "no authoritative echo for a gated beacon pick"
            nbt = parse_tile_entity(echo)["nbt"]
            got = (nbt.get("Primary"), nbt.get("Secondary"), nbt.get("Levels"))
            assert got == (1, 0, 1), f"gated beacon selection must keep (1,0,1): {nbt}"
            client.send(0x0D, bytes([window]))
            grid["beacon"] = (beacon_cell[0], 65, beacon_cell[1])
            step("window.beacon", True,
                 "type 7 slots 1, diamond payment deposited, selection synced "
                 "over vanilla 0x17 MC|Beacon + 0x35 action 3 (gated pick kept (1,0,1))")
        except Exception as exc:
            step("window.beacon", False, str(exc))

        # ---- villager trade ----------------------------------------------
        try:
            # Summon within the server's 3.0-block merchant reach of the
            # spawn point the client will report.
            server.command(
                f"/summon Villager {gx} 65 {gz + 2} {{Profession:0, NoAI:1}}")
            villager_id = None
            deadline = time.monotonic() + 6.0
            while villager_id is None and time.monotonic() < deadline:
                client.collect(0.2)
                for pid, p in client.backlog:
                    if pid == 0x0F:
                        ent, mtype = parse_spawn_mob(p)
                        if mtype == 120:  # 1.7.10 Villager type id
                            villager_id = ent
                            break
                client.backlog = [(pid, p) for pid, p in client.backlog if pid != 0x0F]
            assert villager_id is not None, "summoned Villager never spawned into view"
            client.use_entity(villager_id, sx, sy, sz)
            opened = client.until(lambda pid, _: pid == 0x2D, timeout=6.0)
            assert opened is not None, "use-entity did not open a window"
            window, kind = opened[0], opened[1]
            title_len = struct.unpack(">H", opened[2:4])[0]
            slots = opened[4 + title_len]
            assert kind == 6 and slots == 3, f"merchant window type {kind} slots {slots}"
            listing = client.until(
                lambda pid, p: pid == 0x3F and len(p) >= 20, timeout=6.0)
            assert listing is not None, \
                "no merchant trade list (0x3F MC|TrList) delivered"
            trades = parse_tr_list(listing)
            assert trades["channel"] == "MC|TrList", trades["channel"]
            assert trades["window"] == window, "TrList window mismatch"
            assert trades["offers"], "trade list empty"
            buy_id, buy_count = trades["offers"][0]["buy1"]
            buy2_id, buy2_count = trades["offers"][0]["buy2"]
            sell_id, sell_count = trades["offers"][0]["sell"]
            client.creative_set(36, buy_id, max(buy_count, 1), 0)
            if buy2_id != -1:
                client.creative_set(37, buy2_id, max(buy2_count, 1), 0)
            # C17 MC|TrSel selects the row (ghost buy stacks land in the
            # display slots); taking result slot 2 via Click Window executes.
            # The channel string uses the server's UTF-16BE wire convention.
            sel = (struct.pack(">H", 16)
                   + "MC|TrSel".encode("utf-16-be")
                   + struct.pack(">h", 4) + struct.pack(">i", 0))
            client.send(0x17, sel)
            take = (struct.pack(">Bh", window, 2) + b"\x00"
                    + struct.pack(">h", 0) + b"\x00"
                    + struct.pack(">h", -1))
            client.send(0x0E, take)
            ack = client.until(
                lambda pid, p: pid == 0x32 and p[0] == window and p[3] == 1,
                timeout=6.0)
            assert ack is not None, "result-slot take was not accepted"

            def first_uses(p):
                try:
                    return parse_tr_list(p)["offers"][0]["uses"]
                except Exception:
                    return -1

            relist = client.until(
                lambda pid, p: pid == 0x3F and first_uses(p) >= 1,
                timeout=6.0)
            assert relist is not None, \
                "use count did not ride back on MC|TrList"
            client.send(0x0D, bytes([window]))
            step("window.villager", True,
                 f"type 6 slots 3, MC|TrList + MC|TrSel, traded "
                 f"{buy_id}x{buy_count} -> {sell_id}x{sell_count}, "
                 f"uses synced over vanilla 0x3F/0x17")
        except Exception as exc:
            step("window.villager", False, str(exc))

        # ---- horse family -------------------------------------------------
        try:
            # Also inside the 3.0-block storage-UI reach of the spawn point.
            server.command(
                f"/summon Donkey {gx - 2} 65 {gz + 1} "
                "{Tamed:1, ChestedHorse:1, NoAI:1}")
            donkey_id = None
            deadline = time.monotonic() + 6.0
            while donkey_id is None and time.monotonic() < deadline:
                client.collect(0.2)
                for pid, p in client.backlog:
                    if pid == 0x0F:
                        ent, mtype = parse_spawn_mob(p)
                        if mtype == 100:  # 1.7.10 EntityHorse type id
                            donkey_id = ent
                            break
                client.backlog = [(pid, p) for pid, p in client.backlog if pid != 0x0F]
            assert donkey_id is not None, "summoned chested donkey never spawned"
            # The storage window only opens with an empty hand; the trade
            # left buy stacks behind, so select an empty hotbar cell first
            # (the server's C09 handler reads a short slot index).
            client.send(9, struct.pack(">h", 8))
            client.collect(0.2)
            client.use_entity(donkey_id, sx, sy, sz)
            opened = client.until(lambda pid, _: pid == 0x2D, timeout=6.0)
            assert opened is not None, "donkey storage window did not open"
            window, kind = opened[0], opened[1]
            title_len = struct.unpack(">H", opened[2:4])[0]
            slots = opened[4 + title_len]
            assert kind == 11, f"horse window type {kind}, want 11"
            assert slots == 17, f"chested donkey slots {slots}, want 17 (15+2)"
            # This server maps the player inventory into the container at
            # window slot n + 27 for the hotbar (same engine as chests):
            # n = 17, so the hotbar row starts at window slot 44.
            hotbar = slots + 27
            # Saddle (item 329, the codebase-wide SADDLE_ITEM and the
            # vanilla 1.7.10 saddle) into slot 0: accepted. Chest slot 5:
            # accepted. (417 is leather HORSE ARMOUR, not a saddle.)
            client.creative_set(36, 329, 1, 0)
            client.click(window, hotbar, 660)   # saddle to cursor
            client.click(window, 0, 661)        # saddle slot
            client.creative_set(36, 264, 1, 0)
            client.click(window, hotbar, 662)
            client.click(window, 5, 663)        # chest contents slot 5
            # Horse armour (418) on a donkey must be refused (1.7.10 rules).
            client.creative_set(36, 418, 1, 0)
            client.click(window, hotbar, 664)   # armour to cursor
            client.expect_reject_click(window, 1, 665)
            client.click(window, hotbar, 666)   # swap the armour back off the cursor
            client.send(0x0D, bytes([window]))
            grid["donkey"] = (donkey_id, 0, 0)
            step("window.horse-chested", True,
                 "type 11 slots 17, saddle + chest accepted, donkey armour refused")
        except Exception as exc:
            step("window.horse-chested", False, str(exc))

        # ---- sign text: place -> editor -> C12 update -> 0x33 broadcast ---
        dx, dz = -6, 0
        sign_x, sign_z = gx + dx, gz + dz
        try:
            # The horse step leaves the selection on an empty hotbar cell;
            # placement compares the CLAIMED stack against the server-held
            # stack, so re-select slot 0 before anything is granted there.
            client.send(9, struct.pack(">h", 0))
            client.collect(0.2)
            client.place(sign_x, 63, sign_z, SIGN[1], SIGN[2], block=63)
            editor = client.until(lambda pid, _: pid == 0x36, timeout=5.0)
            assert editor is not None, "sign placement did not open the editor"
            body = struct.pack(">ihi", sign_x, 64, sign_z)
            for line in SIGN_LINES:
                body += mc_string(line)
            client.send(18, body)
            updated = client.until(lambda pid, _: pid == 0x33, timeout=5.0)
            assert updated is not None, "sign update not broadcast"
            packet = parse_sign_packet(updated)
            assert packet["pos"] == (sign_x, 64, sign_z), f"sign pos {packet['pos']}"
            assert packet["lines"] == SIGN_LINES, f"sign lines {packet['lines']}"
            grid["sign"] = (sign_x, 64, sign_z)
            step("sign.live", True, f"text {SIGN_LINES} broadcast at {packet['pos']}")
        except Exception as exc:
            step("sign.live", False, str(exc))

        # ---- skull: held damage must arrive as SkullType in 0x35 ---------
        skull_x, skull_z = gx + 6, gz + 0
        try:
            client.place(skull_x, 63, skull_z, SKULL[1], SKULL[2], block=144)
            tile = client.until(lambda pid, _: pid == 0x35, timeout=5.0)
            assert tile is not None, "skull placement did not sync a TileEntity"
            event = parse_tile_entity(tile)
            assert event["pos"] == (skull_x, 64, skull_z), f"skull pos {event['pos']}"
            assert event["action"] == 0, f"skull action {event['action']}"
            assert event["nbt"].get("id") == "Skull", f"tile id {event['nbt']}"
            assert event["nbt"].get("SkullType") == SKULL[2], \
                f"SkullType {event['nbt'].get('SkullType')}, want {SKULL[2]}"
            grid["skull"] = (skull_x, 64, skull_z)
            step("skull.live", True, f"SkullType {SKULL[2]} synced at {event['pos']}")
        except Exception as exc:
            step("skull.live", False, str(exc))

        client.close()
        client = None
        server.stop()
        step("stop", True, "graceful /stop, exit 0")

        # ---- restart: persistence evidence -------------------------------
        server.start()
        client = P5Client(port, args.player)
        client.spawn_position()
        step("restart.join", True, "rejoined after full process restart")

        for name, _item, _damage, _kind, _slots, deposit in WINDOW_SCENARIOS:
            if deposit is None:
                continue
            try:
                dep_id, dep_damage, dep_slot = deposit
                bx, by, bz = grid[name]
                # open_window already consumed the single Window Items frame.
                window, _kind, _seen, items_payload = client.open_window(bx, by, bz)
                items = parse_window_items(items_payload)
                seen_slots = items["slots"]
                first = seen_slots[dep_slot] if len(seen_slots) > dep_slot else {"id": -1}
                assert first.get("id") == dep_id and first.get("count") == 1 \
                    and first.get("damage") == dep_damage, \
                    f"slot {dep_slot} holds {first}"
                client.send(0x0D, bytes([window]))
                step(f"persist.{name}", True,
                     f"{dep_id}:{dep_damage} still in slot {dep_slot}")
            except Exception as exc:
                step(f"persist.{name}", False, str(exc))

        # ---- large chest deep slot + drag leftovers -----------------------
        try:
            bx, by, bz = grid["large-chest"]
            window, _kind, seen_slots, items_payload = client.open_window(bx, by, bz)
            items = parse_window_items(items_payload)
            assert seen_slots == 54, f"large chest after restart: {seen_slots} slots"
            held = items["slots"][50]
            assert held.get("id") == 264 and held.get("count") == 1, \
                f"deep slot 50 holds {held}"
            client.send(0x0D, bytes([window]))
            step("persist.large-chest", True, "54 slots, diamond still in slot 50")
        except Exception as exc:
            step("persist.large-chest", False, str(exc))

        # ---- beacon payment ------------------------------------------------
        try:
            bx, by, bz = grid["beacon"]
            window, _kind, _seen, items_payload = client.open_window(bx, by, bz)
            items = parse_window_items(items_payload)
            payment = items["slots"][0]
            assert payment.get("id") == 264, f"beacon payment slot holds {payment}"
            client.send(0x0D, bytes([window]))
            step("persist.beacon", True, "payment diamond survived restart")
        except Exception as exc:
            step("persist.beacon", False, str(exc))

        # ---- horse storage after restart -----------------------------------
        try:
            donkey_id = None
            deadline = time.monotonic() + 8.0
            while donkey_id is None and time.monotonic() < deadline:
                client.collect(0.3)
                for pid, p in client.backlog:
                    if pid == 0x0F:
                        ent, mtype = parse_spawn_mob(p)
                        if mtype == 100:
                            donkey_id = ent
                            break
                client.backlog = [(pid, p) for pid, p in client.backlog if pid != 0x0F]
            assert donkey_id is not None, "chested donkey did not respawn after restart"
            # The storage window needs an empty hand; after the restart the
            # selection resets to hotbar 0, so pick the untouched slot 8.
            client.send(9, struct.pack(">h", 8))
            client.collect(0.2)
            client.use_entity(donkey_id, sx, sy, sz)
            opened = client.until(lambda pid, _: pid == 0x2D, timeout=6.0)
            assert opened is not None, "donkey window did not reopen after restart"
            window = opened[0]
            items = client.window_items(window)
            saddle = items["slots"][0]
            chest = items["slots"][5]
            assert saddle.get("id") == 329, f"saddle slot holds {saddle}"
            assert chest.get("id") == 264, f"chest slot 5 holds {chest}"
            client.send(0x0D, bytes([window]))
            step("persist.horse", True, "saddle and chest item survived restart")
        except Exception as exc:
            step("persist.horse", False, str(exc))

        # ---- hotbar persistence -------------------------------------------
        try:
            items = client.window_items(0)
            marker = items["slots"][38]
            assert marker.get("id") == 266, f"hotbar slot 2 (window 38) holds {marker}"
            dropped = items["slots"][40]
            assert dropped.get("id", -1) == -1, f"dropped slot refilled: {dropped}"
            step("persist.inventory", True,
                 "hotbar marker survived, dropped stack did not")
        except Exception as exc:
            step("persist.inventory", False, str(exc))

        # ---- sign text re-delivered at join from the sidecar -------------
        try:
            sx2, sy2, sz2 = grid["sign"]
            deadline = time.monotonic() + 10.0
            packet = None
            while time.monotonic() < deadline and packet is None:
                payload = client.until(lambda pid, _: pid == 0x33, timeout=1.0)
                packet = parse_sign_packet(payload) if payload is not None else None
            assert packet is not None, "no sign packet after rejoin"
            assert packet["pos"] == (sx2, sy2, sz2), f"sign pos {packet['pos']}"
            assert packet["lines"] == SIGN_LINES, f"sign lines {packet['lines']}"
            step("persist.sign", True, "text re-delivered as join sync")
        except Exception as exc:
            step("persist.sign", False, str(exc))

        # ---- skull type re-delivered at join ------------------------------
        try:
            kx, ky, kz = grid["skull"]
            deadline = time.monotonic() + 10.0
            event = None
            while time.monotonic() < deadline and event is None:
                payload = client.until(lambda pid, _: pid == 0x35, timeout=1.0)
                event = parse_tile_entity(payload) if payload is not None else None
            assert event is not None, "no tile packet after rejoin"
            assert event["pos"] == (kx, ky, kz), f"skull pos {event['pos']}"
            assert event["nbt"].get("SkullType") == SKULL[2], \
                f"SkullType {event['nbt'].get('SkullType')}"
            step("persist.skull", True, f"SkullType {SKULL[2]} re-delivered at join")
        except Exception as exc:
            step("persist.skull", False, str(exc))

        # ---- protocol-5 range contract across the whole session pair -----
        client.collect(1.0)
        observed = sorted(client.seen)
        if not observed:
            step("protocol5.range", False, "no packets observed")
        else:
            illegal = [pid for pid in observed
                       if not PROTOCOL5_MIN <= pid <= PROTOCOL5_MAX
                       and pid not in KNOWN_LEGACY_CHANNELS]
            legacy = [pid for pid in observed if pid in KNOWN_LEGACY_CHANNELS]
            step("protocol5.range", not illegal,
                 f"observed ids {observed[0]:#04x}..{observed[-1]:#04x}"
                 + (f", outside the 1.7.10 table: {[hex(p) for p in illegal]}" if illegal
                    else ", all inside the authoritative 1.7.10 table")
                 + (f" (legacy CPP channels observed: {[hex(p) for p in legacy]})" if legacy else ""))

        # ---- W4 evidence: every GUI now rides the vanilla channels --------
        # The merchant list migrated to 0x3F MC|TrList and the beacon to 0x17
        # MC|Beacon plus the 0x35 action-3 tile update; KNOWN_LEGACY_CHANNELS
        # is empty, so the range gate above fails on any CPP/SPP packet.

        client.close()
        client = None
        server.stop()
    except Exception as exc:
        if os.environ.get("P5_TRACEBACK"):
            import traceback
            traceback.print_exc()
        step("fatal", False, f"{type(exc).__name__}: {exc}")
        if client is not None:
            client.close()
    finally:
        # Never leave a disposable server (or its port) behind, even when
        # the run crashed with an unexpected error type.
        if server.child is not None:
            try:
                server.child.kill()
                server.child.wait()
            except Exception:
                pass
        import shutil
        shutil.rmtree(directory, ignore_errors=True)

    # ---- W4 counters ------------------------------------------------------
    kinds = {"check_pass": 0, "check_fail": 0, "deviation": 0}
    for entry in report["steps"].values():
        if entry["kind"] == "spec-deviation":
            kinds["deviation"] += 1
        elif entry["pass"]:
            kinds["check_pass"] += 1
        else:
            kinds["check_fail"] += 1
    report["totals"] = {
        "checks": kinds["check_pass"] + kinds["check_fail"],
        "pass": kinds["check_pass"],
        "fail": kinds["check_fail"],
        "not_run": 0,
        "spec_deviation": kinds["deviation"],
        "verified": ok,
    }
    print(json.dumps({"totals": report["totals"]}, ensure_ascii=False))
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8"
        )
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
