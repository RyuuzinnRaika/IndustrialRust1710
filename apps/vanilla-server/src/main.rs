//! Vanilla-only Minecraft 1.7.10 / Protocol 5 server proof of concept.
//! Offline-mode by design: bind to loopback unless you trust every client on your LAN.
//! This is NOT a Forge server, public-server auth, survival engine or Anvil implementation.
mod achievements;
mod admin;
mod admin_state;
mod anvil_export;
mod anvil_import;
mod backup_rotation;
mod backup_world;
mod beacon;
mod books;
mod brewing;
mod chests;
mod chunk_pipeline;
mod clock;
mod command_blocks;
mod command_completion;
mod commands;
mod crafting;
mod death_log;
mod decorations;
mod dimensions;
mod disconnect_log;
mod dispensers;
mod enchanting;
mod experience;
mod fishing;
mod furnaces;
mod game_rules;
mod generator;
mod ground_items;
mod hanging;
mod hoppers;
mod inventory;
mod item_nbt;
mod items_1710;
#[cfg(test)]
mod join_partial_socket_tests;
mod journal;
#[allow(dead_code)] // E46: opt-in block-to-Anvil projection; live save switch gated.
mod legacy_chunk_patch;
mod legacy_chunk_store;
mod legacy_entity_nbt;
mod legacy_inventory_nbt;
mod legacy_nbt;
mod legacy_region;
#[allow(dead_code)] // FS08 offline copy-on-write stage; live Anvil writes disabled.
mod legacy_region_rewrite;
#[allow(dead_code)] // E47 safe opt-in TileEntity inventory COW; not wired to live IRW.
mod legacy_tile_rewrite;
mod legacy_world_inspect;
mod level_dat;
mod lightning;
mod maps;
mod migration_staging;
mod minecarts;
mod mobs;
mod multiplayer;
mod native_tile_export;
mod navigation;
mod online_auth;
mod packet_stats;
mod physics;
mod player;
#[cfg(test)]
mod qdrop_session_tests;
mod save_replace;
mod scoreboard;
mod security_limits;
mod server_config;
mod session_lock;
mod snapshot_entities;
mod snbt;
mod sounds;
mod spawn_protection;
mod spawnpoint;
mod survival;
mod survival_damage;
mod telemetry;
mod teleport_gate;
mod terrain;
mod throwables;
mod vehicles;
mod verify_world;
mod villager_trades;
mod vitals;
mod whitelist;
mod window_open;
mod workstations;
mod world;
mod world_spawn;
mod worldgen;

use achievements::Achievements;
use admin::Administration;
use beacon::{Beacon, Beacons, Position as BeaconPosition};
use brewing::{Brewer, Brewers, Position as BrewerPosition};
use chests::{Chests, Position as ChestPosition};
use clock::Clock;
use command_blocks::CommandBlocks;
use commands::PublicCommand;
use death_log::{DeathCause, DeathRecord, FatalHit};
use decorations::Decorations;
use dispensers::{Devices, Position as DevicePosition};
use experience::Experience;
use fishing::Fishing;
use furnaces::{Furnace, Furnaces, Position as FurnacePosition};
use game_rules::GameRules;
use ground_items::{DropSource, GroundItems};
use hanging::Hangings;
use hoppers::{Hoppers, Position as HopperPosition};
use inventory::{Inventory, Stack};
use legacy_protocol::{
    read_frame, read_varint, write_frame, write_string, write_varint, BufferedFrameReader,
    PROTOCOL_VERSION,
};
use maps::Maps;
use minecarts::Minecarts;
use mobs::{DamageOrigin, Mobs};
use multiplayer::{
    Event, Hub, JoinError, SessionEvents, ADMIN_CLEAR_EVENT, ADMIN_EFFECT_EVENT,
    ADMIN_ENCHANT_EVENT, ADMIN_GAMEMODE_EVENT, ADMIN_GIVE_EVENT, ADMIN_KICK_EVENT,
    ADMIN_SPAWNPOINT_EVENT, ADMIN_TELEPORT_EVENT, DISPENSER_ARROW_DAMAGE_EVENT, MAX_PLAYERS,
    PEARL_TELEPORT_EVENT, PISTON_PUSH_EVENT,
};
use online_auth::{Connection, ServerIdentity};
use physics::{FallTracker, IdleGravity};
use player::PlayerPosition;
use scoreboard::Scoreboard;
use security_limits::{ChatLimiter, ConnectionLimiter};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, ErrorKind, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use survival::MiningProgress;
use survival_damage::{HazardAttribution, HazardCause, Hazards};
use teleport_gate::TeleportGate;
use throwables::Throwables;
use vehicles::Boats;
use vitals::Vitals;
use whitelist::Whitelist;
use window_open::WindowKind;
use world::{World, MAX_CHUNK, MIN_CHUNK, VIEW_DISTANCE};

const MAX_CONNECTIONS: usize = 32;
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(40);
// Vanilla 1.7.10 EntityPlayer stores yOffset as a float before widening it.
const CLIENT_PLAYER_Y_OFFSET: f64 = 1.62_f32 as f64;

/// Client C03 (onGround only) and C05 (look only) have no authoritative
/// position. They must not indefinitely postpone the server's gravity
/// fallback for a player suspended in the air.
fn observe_position_packet_for_gravity(packet_id: i32, gravity: &mut IdleGravity, tick: u64) {
    if matches!(packet_id, 4 | 6) {
        gravity.observe_client(tick);
    }
}
// Internal to Hub; no such packet ID is ever sent on the Protocol 5 wire.
const CHUNK_RELIGHT_EVENT: u32 = u32::MAX;
fn bad(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}

fn keepalive_challenge_due(pending_ping: Option<i32>, last_ping: Instant, now: Instant) -> bool {
    pending_ping.is_none() && now.saturating_duration_since(last_ping) >= KEEPALIVE_INTERVAL
}

fn keepalive_challenge_expired(pending_ping: Option<i32>, sent_at: Instant, now: Instant) -> bool {
    pending_ping.is_some() && now.saturating_duration_since(sent_at) > KEEPALIVE_TIMEOUT
}

fn accept_keepalive_reply(
    pending_ping: &mut Option<i32>,
    ping_time: &mut Instant,
    pong_time: &mut Instant,
    reply: i32,
    received_at: Instant,
) -> bool {
    if *pending_ping != Some(reply) {
        return false;
    }
    *pending_ping = None;
    // Schedule the next challenge relative to this pong. Otherwise, a reply
    // that arrives near the ten-second boundary can trigger back-to-back pings.
    *ping_time = received_at;
    *pong_time = received_at;
    true
}

/// Classify failures without treating a normal EOF as a gameplay crash.
fn disconnect_category(error: &io::Error) -> &'static str {
    if error.to_string().contains("keepalive timeout") {
        return "keepalive_timeout";
    }
    if error.to_string().contains("chunk compression deadline")
        || error.to_string().contains("chunk compression queue busy")
    {
        return "chunk_timeout";
    }
    match error.kind() {
        ErrorKind::UnexpectedEof
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::BrokenPipe => "peer_closed",
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "io_timeout",
        ErrorKind::InvalidData | ErrorKind::InvalidInput => "invalid_packet_or_state",
        ErrorKind::PermissionDenied => "access_denied",
        _ => "server_io_or_state",
    }
}
struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let bytes = self.0.get(..n).ok_or_else(|| bad("short packet"))?;
        self.0 = &self.0[n..];
        Ok(bytes)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn i8(&mut self) -> io::Result<i8> {
        Ok(self.u8()? as i8)
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn i16(&mut self) -> io::Result<i16> {
        Ok(self.u16()? as i16)
    }
    fn i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.i32()? as u32))
    }
    fn f64(&mut self) -> io::Result<f64> {
        Ok(f64::from_bits(u64::from_be_bytes(
            self.take(8)?.try_into().unwrap(),
        )))
    }
    fn varint(&mut self) -> io::Result<i32> {
        Ok(read_varint(&mut self.0)? as i32)
    }
    fn string(&mut self, limit: usize) -> io::Result<String> {
        // Java 1.7.10 Netty: varshort byte length + UTF-16BE characters.
        let low = self.u16()?;
        let size = if low & 0x8000 == 0 {
            low as usize
        } else {
            let high = self.u8()? as usize;
            (high << 15) | (low as usize & 0x7FFF)
        };
        if size % 2 != 0 || size > limit.saturating_mul(2) {
            return Err(bad("invalid string size"));
        }
        let units: Vec<u16> = self
            .take(size)?
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        let s = String::from_utf16(&units).map_err(|_| bad("invalid utf16"))?;
        Ok(s)
    }
    /// Consume the vanilla Slot NBT tail: uncompressed, self-delimiting.
    /// A single TAG_End byte (0x00) means absent; otherwise the envelope
    /// walk locates the exact end of exactly one structure and that slice
    /// is returned without interning, so callers can validate the item
    /// identity *before* allocating an arena handle. Gzip-magic bytes are
    /// rejected: vanilla never compresses the Slot tail.
    fn raw_item_nbt(&mut self) -> io::Result<Option<&'a [u8]>> {
        if self.0.first().copied() == Some(0) {
            self.0 = &self.0[1..];
            return Ok(None);
        }
        let end = item_nbt::scan_nbt_wire(self.0).map_err(|_| bad("malformed item NBT"))?;
        self.take(end).map(Some)
    }
    fn slot(&mut self) -> io::Result<Option<Stack>> {
        let id = self.i16()?;
        if id == -1 {
            return Ok(None);
        }
        let count = self.u8()?;
        let damage = self.i16()?;
        // A client snapshot is parsed, but never authorizes inventory mutation.
        let tag = self.raw_item_nbt()?;
        let mut stack = Stack {
            id,
            count,
            damage,
            nbt: None,
        };
        if !stack.is_valid() {
            return Err(bad("invalid item ID, count or damage"));
        }
        if let Some(raw) = tag {
            // Interning re-validates length, recompression bounds and the
            // Compound root atomically; failure never mints a handle.
            stack.nbt = Some(item_nbt::intern_uncompressed(raw)?);
        }
        Ok(Some(stack))
    }
    /// Parse a C10 Creative Inventory Action without allowing invalid NBT
    /// to disconnect the session or silently discarding custom item tags.
    /// Outer None means reject-and-resync; Some(None) clears a valid slot.
    /// The caller MUST still enforce Creative mode and its permitted slots.
    fn creative_slot(&mut self) -> io::Result<Option<Option<Stack>>> {
        let id = self.i16()?;
        if id == -1 {
            return Ok(Some(None));
        }
        let count = self.u8()?;
        let damage = self.i16()?;
        // Consume exactly one vanilla envelope even when the item itself
        // is invalid, so a well-framed packet always resynchronizes. A
        // malformed or truncated envelope has no findable end: drop the
        // rest of this frame's untrusted tail, reject the claim and let
        // the caller resynchronize the window without disconnecting.
        let tag = match self.raw_item_nbt() {
            Ok(tag) => tag,
            Err(_) => {
                self.0 = &self.0[self.0.len()..];
                return Ok(None);
            }
        };
        // Validate the untagged identity BEFORE allocating an interned
        // NBT handle for an untrusted packet.
        let mut stack = Stack {
            id,
            count,
            damage,
            nbt: None,
        };
        if !stack.is_valid() {
            return Ok(None);
        }
        if let Some(raw) = tag {
            // Interning validates raw length, recompression bounds and
            // the NBT Compound root; invalid tags are rejected atomically.
            let Ok(handle) = item_nbt::intern_uncompressed(raw) else {
                return Ok(None);
            };
            stack.nbt = Some(handle);
        }
        Ok(Some(Some(stack)))
    }
    /// Protocol 5 Click Window carries a *client-reported* slot snapshot.
    /// The snapshot is never used to authorize a mutation, and may contain
    /// valid NBT even when the server-side Stack model cannot store tags yet.
    /// Consume exactly one vanilla envelope without converting or losing an
    /// item. Ok(false) reports a malformed or truncated snapshot whose
    /// unbounded tail was dropped: the caller must reject the whole packet,
    /// not merely ignore the tag.
    fn skip_untrusted_slot(&mut self) -> io::Result<bool> {
        let id = self.i16()?;
        if id == -1 {
            return Ok(true);
        }
        self.take(3)?; // count + damage
        match self.raw_item_nbt() {
            Ok(_) => Ok(true),
            Err(_) => {
                self.0 = &self.0[self.0.len()..];
                Ok(false)
            }
        }
    }
    fn finish(&self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(bad("unexpected packet bytes"))
        }
    }
}
#[cfg(test)]
mod server_input_utf16_tests {
    use super::*;

    /// NEXT-098 / #1081: Protocol 5 encodes item count in a single byte.
    /// Negative signed-byte values (0x80..0xff) are never valid stacks,
    /// even when the rest of the Creative packet is well-formed.
    #[test]
    fn next098_negative_creative_count_and_discard_slot_never_change_inventory() {
        let valid = Stack {
            id: 264, // diamond; a legitimate, stackable item
            count: 1,
            damage: 0,
            nbt: None,
        };
        let mut inventory = Inventory::default();
        let before = inventory.clone();
        for slot in [-1i16, i16::MIN] {
            assert!(!inventory.creative_set(slot, Some(valid)).unwrap());
            assert_eq!(inventory, before, "discard slot {slot}");
        }

        for count in [0x80u8, 0xffu8] {
            let mut wire = 264i16.to_be_bytes().to_vec();
            wire.push(count);
            wire.extend_from_slice(&0i16.to_be_bytes()); // metadata
            wire.push(0); // no NBT: single TAG_End byte
            let mut input = Input(&wire);
            assert_eq!(
                input.creative_slot().unwrap(),
                None,
                "negative signed-byte count {count:#04x} must be rejected"
            );
            input.finish().unwrap();
            assert_eq!(inventory, before);
        }
    }

    #[test]
    fn protocol5_server_input_uses_java_utf16_string_limits() {
        // Java String.length counts UTF-16 code units. Eight supplementary
        // characters have length 16, but nine have length 18, not nine.
        let accepted = "😀".repeat(8);
        let mut packet = Vec::new();
        write_string(&accepted, &mut packet).unwrap();
        let mut reader = Input(&packet);
        assert_eq!(reader.string(16).unwrap(), accepted);
        reader.finish().unwrap();

        let too_long = "😀".repeat(9);
        let mut packet = Vec::new();
        write_string(&too_long, &mut packet).unwrap();
        let mut reader = Input(&packet);
        assert_eq!(
            reader.string(16).unwrap_err().kind(),
            ErrorKind::InvalidData
        );

        // BMP code points, including a legacy formatting marker, consume
        // exactly one UTF-16 unit each and must remain compatible.
        let mut packet = Vec::new();
        write_string("§a世界", &mut packet).unwrap();
        assert_eq!(Input(&packet).string(4).unwrap(), "§a世界");
        assert_eq!(
            Input(&packet).string(3).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

/// Vanilla 1.7.10 sends a varshort-length UTF-16BE String in MC|ItemName.
fn parse_anvil_name(payload: &[u8]) -> Option<String> {
    let mut input = Input(payload);
    let name = input.string(30).ok()?;
    input.finish().ok()?;
    // The vanilla GUI limits the field to 30 UTF-16 code units.
    if name.encode_utf16().count() > 30 || name.chars().any(char::is_control) {
        return None;
    }
    Some(name)
}

fn receive(s: &mut Connection) -> io::Result<(i32, Vec<u8>)> {
    let data = match read_frame(s) {
        Ok(data) => data,
        Err(error) => {
            if error.kind() == ErrorKind::InvalidData {
                packet_stats::GLOBAL.rejected(packet_stats::Reject::MalformedFrame);
            }
            return Err(error);
        }
    };
    let mut r = Input(&data);
    let id = match r.varint() {
        Ok(id) => id,
        Err(error) => {
            if error.kind() == ErrorKind::InvalidData {
                packet_stats::GLOBAL.rejected(packet_stats::Reject::MalformedFrame);
            }
            return Err(error);
        }
    };
    packet_stats::GLOBAL.record(
        packet_stats::Direction::Inbound,
        i64::from(id),
        packet_stats::frame_wire_len(data.len()),
    );
    Ok((id, r.0.to_vec()))
}
#[derive(Debug)]
struct FrameWriteFailure(io::Error);

impl std::fmt::Display for FrameWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for FrameWriteFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

struct FrameWriter<'a, W> {
    inner: &'a mut W,
    attempted: bool,
}

impl<W: Write> Write for FrameWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.attempted = true;
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Debug)]
struct JoinInitializationFailure(io::Error);

impl std::fmt::Display for JoinInitializationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "join initialization: {}", self.0)
    }
}

impl std::error::Error for JoinInitializationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_PARTIAL_S21: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<()>>> = const { std::cell::RefCell::new(None) };
}

fn send(s: &mut impl Write, id: u32, body: &[u8]) -> io::Result<()> {
    let mut packet = Vec::with_capacity(5 + body.len());
    write_varint(id, &mut packet);
    packet.extend_from_slice(body);
    let wire_bytes = packet_stats::frame_wire_len(packet.len());
    let mut writer = FrameWriter {
        inner: s,
        attempted: false,
    };
    #[cfg(test)]
    let result = {
        let inject = if id == 0x21 {
            TEST_PARTIAL_S21.with(|slot| slot.borrow_mut().take())
        } else {
            None
        };
        if let Some(notify) = inject {
            (|| -> io::Result<()> {
                let mut length = Vec::new();
                write_varint(packet.len() as u32, &mut length);
                writer.write_all(&length)?;
                writer.write_all(&packet[..1])?;
                let _ = notify.try_send(());
                Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "injected after partial S21",
                ))
            })()
        } else {
            write_frame(&mut writer, &packet)
        }
    };
    #[cfg(not(test))]
    let result = write_frame(&mut writer, &packet);
    result.map_err(|error| {
        if writer.attempted {
            io::Error::new(error.kind(), FrameWriteFailure(error))
        } else {
            error
        }
    })?;
    packet_stats::GLOBAL.record(packet_stats::Direction::Outbound, i64::from(id), wire_bytes);
    Ok(())
}
fn as_chat(s: &mut Connection, message: &str) -> io::Result<()> {
    let mut bytes = Vec::new();
    write_string(&json!({"text": message}).to_string(), &mut bytes)?;
    send(s, 0x02, &bytes)
}
fn chat_event(message: &str) -> io::Result<Event> {
    let mut body = Vec::new();
    write_string(&json!({"text": message}).to_string(), &mut body)?;
    Ok(Event { id: 0x02, body })
}
fn login_disconnect(s: &mut Connection, reason: &str) -> io::Result<()> {
    packet_stats::GLOBAL.rejected(packet_stats::Reject::Login);
    let mut payload = Vec::new();
    write_string(&json!({"text":reason}).to_string(), &mut payload)?;
    send(s, 0x00, &payload)
}
/// Initial chunk transfer occurs after Login Success, so an incomplete
/// world join must use the Protocol 5 Play Disconnect (0x40), not Login
/// Disconnect (0x00). Never expose internal paths or backend error strings.
fn join_failure_reason(error: &io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::TimedOut => "World loading timed out. Please reconnect.",
        ErrorKind::WouldBlock => "World loading is busy. Please reconnect.",
        _ => "World loading failed. Please reconnect.",
    }
}

fn reject_failed_join(s: &mut impl Write, error: io::Error) -> io::Error {
    // A dead socket cannot receive an explanation. Preserve the root error
    // while ensuring the admission guard is dropped on return from handle().
    let frame_write_failed = error
        .get_ref()
        .is_some_and(|cause| cause.is::<FrameWriteFailure>());
    if !frame_write_failed
        && !matches!(
            error.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::BrokenPipe
        )
    {
        let mut body = Vec::new();
        if write_string(
            &json!({"text": join_failure_reason(&error)}).to_string(),
            &mut body,
        )
        .is_ok()
        {
            let _ = send(s, 0x40, &body);
        }
    }
    io::Error::new(error.kind(), JoinInitializationFailure(error))
}

fn offline_uuid(name: &str) -> String {
    let mut digest = md5::compute(format!("OfflinePlayer:{name}").as_bytes()).0;
    digest[6] = digest[6] & 0x0f | 0x30;
    digest[8] = digest[8] & 0x3f | 0x80;
    let hex: String = digest.iter().map(|v| format!("{v:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
fn status(s: &mut Connection, hub: &Hub) -> io::Result<()> {
    let (id, body) = receive(s)?;
    if id != 0 || !body.is_empty() {
        return Err(bad("invalid status request"));
    }
    let status = json!({
        "version":{"name":"1.7.10","protocol":PROTOCOL_VERSION},
        "players":{"max":MAX_PLAYERS,"online":hub.count()?,"sample":[]},
        "description":{"text":"IndustrialRust1710 vanilla-only prototype"}
    });
    let mut bytes = Vec::new();
    write_string(&status.to_string(), &mut bytes)?;
    send(s, 0, &bytes)?;
    match receive(s) {
        Ok((1, data)) if data.len() == 8 => send(s, 1, &data),
        Err(e) if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::TimedOut) => Ok(()),
        _ => Err(bad("bad status ping")),
    }
}
struct InitialPlayer<'a> {
    position: &'a PlayerPosition,
    inventory: &'a Inventory,
    vitals: Vitals,
    survival: bool,
    hardcore: bool,
    difficulty: u8,
}
fn primed_tnt_spawn_precise_body(entity_id: i32, position_fp: [i32; 3]) -> Vec<u8> {
    let mut body = Vec::new();
    write_varint(entity_id as u32, &mut body);
    body.push(50); // Protocol 5 Spawn Object: primed TNT.
    for coordinate in position_fp {
        body.extend_from_slice(&coordinate.div_euclid(128).to_be_bytes());
    }
    body.extend_from_slice(&[0, 0]);
    body.extend_from_slice(&0i32.to_be_bytes());
    body
}

fn primed_tnt_spawn_body(entity_id: i32, pos: (i32, i32, i32)) -> Vec<u8> {
    primed_tnt_spawn_precise_body(
        entity_id,
        [pos.0 * 4096 + 2048, pos.1 * 4096, pos.2 * 4096 + 2048],
    )
}

/// Protocol 5 (1.7.10) S18 Entity Teleport: Int entity ID, Int x/y/z in
/// 1/32-block units, Yaw byte, Pitch byte. No on-ground boolean in 1.7.
fn primed_tnt_teleport_body(entity_id: i32, position_fp: [i32; 3]) -> Vec<u8> {
    let mut body = Vec::with_capacity(18);
    body.extend_from_slice(&entity_id.to_be_bytes());
    for coordinate in position_fp {
        body.extend_from_slice(&coordinate.div_euclid(128).to_be_bytes());
    }
    body.extend_from_slice(&[0, 0]);
    body
}

fn join(
    s: &mut Connection,
    world: &Mutex<World>,
    root_world_path: &Path,
    clock: &Clock,
    entity_id: i32,
    initial: InitialPlayer<'_>,
) -> io::Result<()> {
    let InitialPlayer {
        position,
        inventory,
        vitals,
        survival,
        hardcore,
        difficulty,
    } = initial;
    // S01 Join Game: entity i32, gamemode u8 (1=creative), dimension i8,
    // difficulty u8, maxPlayers u8, levelType string.
    let mut join = Vec::new();
    join.extend_from_slice(&entity_id.to_be_bytes());
    let dimension_id = world
        .lock()
        .map_err(|_| bad("world mutex poisoned"))?
        .extended_identity()
        .map_or(0, |(_, dim)| dim.protocol_id());
    join.extend_from_slice(&[
        u8::from(!survival) | if hardcore { 0x08 } else { 0 },
        dimension_id as u8,
        difficulty, // explicitly configured difficulty
        MAX_PLAYERS as u8,
    ]);
    write_string("default", &mut join)?;
    send(s, 0x01, &join)?;

    let mut abilities = vec![if survival { 0 } else { 0x0d }]; // Survival has no fly
    abilities.extend_from_slice(&0.05f32.to_be_bytes());
    abilities.extend_from_slice(&0.1f32.to_be_bytes());
    send(s, 0x39, &abilities)?;

    let spawn = {
        let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
        world_spawn::effective(root_world_path, &state)?
    };
    send(s, 0x05, &spawn.packet())?;
    send(s, 0x06, &health_packet(vitals))?;
    let mut time = Vec::new();
    time.extend_from_slice(&(clock.ticks() as i64).to_be_bytes());
    time.extend_from_slice(&clock.day_time().to_be_bytes());
    send(s, 0x03, &time)?;
    for weather in clock.weather_packets() {
        send(s, 0x2b, &weather)?;
    }

    // Bound per-session outstanding compression jobs, including simultaneous
    // logins. Encoding is done off the world tick mutex by shared workers.
    send_chunk_batch(
        s,
        world,
        chunk_center(position),
        view_chunks(chunk_center(position)),
    )?;
    // Send nearby persistent TNT entities to players joining after ignition.
    let primed = world
        .lock()
        .map_err(|_| bad("world mutex poisoned"))?
        .visible_primed_tnt_precise(*position);
    for (id, position_fp) in primed {
        send(s, 0x0e, &primed_tnt_spawn_precise_body(id, position_fp))?;
    }

    // Clientbound 0x30 / 0x09: authoritative Creative inventory and hotbar.
    send(s, 0x30, &inventory.window_items())?;
    send(s, 0x2f, &inventory.cursor_packet())?;
    send(s, 0x09, &[inventory.selected()])?;
    // Player starts at their last safely persisted position.
    send_player_position(s, position, 0.0, 0.0)?;
    as_chat(
        s,
        if survival {
            "Rust survival: mobs, ranged combat, XP, hazards, crafting, collision."
        } else {
            "Rust vanilla prototype: creative flat world. /help for commands."
        },
    )?;
    Ok(())
}

/// REG-120 / #756: collapse a burst of consecutive administrative
/// teleports before sending any intermediate destination's chunk columns.
/// Preserve the first non-admin event for the next iteration: a pearl
/// teleport applies damage and must never be discarded or reordered.
fn next_session_event(events: &SessionEvents, deferred: &mut Option<Event>) -> Option<Event> {
    let mut event = deferred.take().or_else(|| events.try_recv().ok())?;
    if event.id != ADMIN_TELEPORT_EVENT {
        return Some(event);
    }
    while let Ok(next) = events.try_recv() {
        if next.id == ADMIN_TELEPORT_EVENT {
            event = next;
        } else {
            *deferred = Some(next);
            break;
        }
    }
    Some(event)
}

fn safe_spawn(world: &Mutex<World>, root_world_path: &Path) -> io::Result<PlayerPosition> {
    let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
    world_spawn::player_spawn(root_world_path, &state)
}

/// Respawn position for a claimed bed at (x, y, z). Prefer standing
/// on the bed itself (the historical behavior); when that cell is
/// obstructed, take the first adjacent column — in a fixed order —
/// whose feet and head cells are air over solid, non-fluid ground
/// at bed level, as vanilla does before giving up to world spawn.
/// `None` means every candidate is obstructed.
fn bed_respawn_position(world: &World, x: i32, y: i32, z: i32) -> Option<PlayerPosition> {
    if world::in_bounds(x, y + 1, z) && world.get(x, y + 1, z) == 0 {
        return Some(PlayerPosition {
            x: f64::from(x) + 0.5,
            y: f64::from(y) + 1.0,
            z: f64::from(z) + 0.5,
        });
    }
    for (dx, dz) in [
        (0, -1),
        (0, 1),
        (-1, 0),
        (1, 0),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (1, 1),
    ] {
        let (nx, nz) = (x + dx, z + dz);
        if !world::in_bounds(nx, y, nz) || !world::in_bounds(nx, y + 1, nz) {
            continue;
        }
        let ground = world.get(nx, y - 1, nz) >> 4;
        if ground == 0 || matches!(ground, 8..=11) {
            continue;
        }
        if world.get(nx, y, nz) == 0 && world.get(nx, y + 1, nz) == 0 {
            return Some(PlayerPosition {
                x: f64::from(nx) + 0.5,
                y: f64::from(y),
                z: f64::from(nz) + 0.5,
            });
        }
    }
    None
}
fn chunk_center(player: &PlayerPosition) -> (i32, i32) {
    (
        (player.x.floor() as i32).div_euclid(16),
        (player.z.floor() as i32).div_euclid(16),
    )
}
fn view_chunks(center: (i32, i32)) -> BTreeSet<(i32, i32)> {
    let mut chunks = BTreeSet::new();
    for cz in center.1 - VIEW_DISTANCE..=center.1 + VIEW_DISTANCE {
        for cx in center.0 - VIEW_DISTANCE..=center.0 + VIEW_DISTANCE {
            if (MIN_CHUNK..=MAX_CHUNK).contains(&cx) && (MIN_CHUNK..=MAX_CHUNK).contains(&cz) {
                chunks.insert((cx, cz));
            }
        }
    }
    chunks
}
fn queue_chunk(world: &Mutex<World>, cx: i32, cz: i32) -> io::Result<chunk_pipeline::PendingChunk> {
    // Only copy the small, relevant edit halo under the shared lock.
    // Noise generation, light propagation and packet construction are CPU
    // heavy and can safely operate on this immutable snapshot outside it.
    let snapshot = {
        let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
        w.observe_weather_chunk(cx, cz);
        w.chunk_read_snapshot(cx, cz)
    };
    let (mask, data) = snapshot.chunk_data(cx, cz);
    chunk_pipeline::submit(cx, cz, mask, data)
}
/// Send the chunk under the player first so the loading screen can display
/// usable terrain before remote columns. Deterministic for any arrival order
/// and safe at signed-coordinate limits.
fn prioritize_chunk_view(
    coords: impl IntoIterator<Item = (i32, i32)>,
    center: (i32, i32),
) -> Vec<(i32, i32)> {
    let mut chunks: Vec<_> = coords.into_iter().collect();
    chunks.sort_unstable_by_key(|&(x, z)| {
        let dx = (i64::from(x) - i64::from(center.0)).abs();
        let dz = (i64::from(z) - i64::from(center.1)).abs();
        (dx + dz, dz, dx, z, x)
    });
    chunks
}

/// Submit at most eight chunks per session before draining them in wire order.
/// This avoids a large per-client raw-chunk backlog when players join together.
fn send_chunk_batch(
    s: &mut impl Write,
    world: &Mutex<World>,
    center: (i32, i32),
    coords: impl IntoIterator<Item = (i32, i32)>,
) -> io::Result<()> {
    let mut pending = Vec::with_capacity(chunk_pipeline::SESSION_BATCH_LIMIT);
    let mut deadline = Instant::now() + chunk_pipeline::BATCH_DEADLINE;
    for (cx, cz) in prioritize_chunk_view(coords, center) {
        let chunk = queue_chunk(world, cx, cz).map_err(|error| {
            io::Error::new(error.kind(), format!("prepare chunk ({cx}, {cz}): {error}"))
        })?;
        pending.push(((cx, cz), chunk));
        if pending.len() == chunk_pipeline::SESSION_BATCH_LIMIT {
            for ((cx, cz), chunk) in pending.drain(..) {
                let data = chunk.finish_before(deadline).map_err(|error| {
                    io::Error::new(error.kind(), format!("encode chunk ({cx}, {cz}): {error}"))
                })?;
                send(s, 0x21, &data)?;
            }
            // Reset only after the bounded batch has drained, not for each chunk.
            deadline = Instant::now() + chunk_pipeline::BATCH_DEADLINE;
        }
    }
    for ((cx, cz), chunk) in pending {
        let data = chunk.finish_before(deadline).map_err(|error| {
            io::Error::new(error.kind(), format!("encode chunk ({cx}, {cz}): {error}"))
        })?;
        send(s, 0x21, &data)?;
    }
    Ok(())
}

fn send_chunk(s: &mut Connection, world: &Mutex<World>, cx: i32, cz: i32) -> io::Result<()> {
    send(s, 0x21, &queue_chunk(world, cx, cz)?.finish()?)
}
/// Protocol 5 S33/S35 sign and flower-pot packets share a 10-byte
/// signed block coordinate header. Only decode server-generated payloads.
fn tile_packet_position(body: &[u8]) -> Option<(i32, i32, i32)> {
    let x = i32::from_be_bytes(body.get(0..4)?.try_into().ok()?);
    let y = i16::from_be_bytes(body.get(4..6)?.try_into().ok()?);
    let z = i32::from_be_bytes(body.get(6..10)?.try_into().ok()?);
    Some((x, i32::from(y), z))
}

/// Capture tile records, release the decorations lock, and check each against
/// the authoritative World. Never replay orphan sign/pot packets after a
/// chunk unload/reload, even when a legacy sidecar contains stale entries.
fn visible_decoration_events(
    world: &Mutex<World>,
    decorations: &Mutex<Decorations>,
    chunks: &BTreeSet<(i32, i32)>,
) -> io::Result<Vec<Event>> {
    let (signs, pots, skulls) = {
        let storage = decorations
            .lock()
            .map_err(|_| bad("decorations lock poisoned"))?;
        (
            storage.sign_packets_in(chunks)?,
            storage.pot_packets_in(chunks)?,
            storage.skulls_in(chunks)?,
        )
    };
    let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
    let mut events = Vec::with_capacity(signs.len() + pots.len());
    for body in signs {
        if tile_packet_position(&body)
            .is_some_and(|(x, y, z)| matches!(state.get(x, y, z) >> 4, 63 | 68))
        {
            events.push(Event { id: 0x33, body });
        }
    }
    for body in pots {
        if tile_packet_position(&body).is_some_and(|(x, y, z)| state.get(x, y, z) >> 4 == 140) {
            events.push(Event { id: 0x35, body });
        }
    }
    for ((x, y, z), kind) in skulls {
        let block = state.get(x, y, z);
        if block >> 4 == 144 {
            // The body rotation is block metadata, the type the record.
            events.push(Event {
                id: 0x35,
                body: decorations::skull_packet((x, y, z), kind, (block & 15) as u8)?,
            });
        }
    }
    Ok(events)
}

fn send_visible_signs(
    s: &mut Connection,
    world: &Mutex<World>,
    decorations: &Mutex<Decorations>,
    chunks: &BTreeSet<(i32, i32)>,
) -> io::Result<()> {
    for event in visible_decoration_events(world, decorations, chunks)? {
        send(s, event.id, &event.body)?;
    }
    Ok(())
}

/// Keep hanging entities in sync with the client's chunk set. A chunk unload
/// destroys client-side entities; they must be spawned again on re-entry.
fn send_hanging_delta(
    s: &mut Connection,
    hangings: &Mutex<Hangings>,
    previous: &BTreeSet<(i32, i32)>,
    current: &BTreeSet<(i32, i32)>,
) -> io::Result<()> {
    let events = {
        let state = hangings.lock().map_err(|_| bad("hanging lock poisoned"))?;
        let leaving = previous.difference(current).copied().collect();
        let entering = current.difference(previous).copied().collect();
        let mut events = state.destroy_events_in(&leaving);
        events.extend(state.spawn_events_in(&entering)?);
        events
    };
    // Never hold the hanging-world mutex while writing to a network socket.
    for event in events {
        send(s, event.id, &event.body)?;
    }
    Ok(())
}
fn unload_chunk(s: &mut Connection, cx: i32, cz: i32) -> io::Result<()> {
    // Protocol 5: full column with zero section bitmap and no data.
    let mut packet = Vec::with_capacity(17);
    packet.extend_from_slice(&cx.to_be_bytes());
    packet.extend_from_slice(&cz.to_be_bytes());
    packet.push(1);
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0i32.to_be_bytes());
    send(s, 0x21, &packet)
}
fn sync_chunks(
    s: &mut Connection,
    world: &Mutex<World>,
    loaded: &mut BTreeSet<(i32, i32)>,
    center: (i32, i32),
) -> io::Result<()> {
    let desired = view_chunks(center);
    // Publish new columns first: dropping the old edge of the view before
    // preparing replacements exposes holes and can flicker during movement.
    // Mutate the known-loaded set only after the complete transition succeeds.
    let entering: Vec<_> = desired.difference(loaded).copied().collect();
    let leaving: Vec<_> = loaded.difference(&desired).copied().collect();
    send_chunk_batch(s, world, center, entering)?;
    for (cx, cz) in leaving {
        unload_chunk(s, cx, cz)?;
    }
    *loaded = desired;
    Ok(())
}

fn health_packet(vitals: Vitals) -> Vec<u8> {
    let mut packet = Vec::with_capacity(10);
    packet.extend_from_slice(&vitals.health.to_be_bytes());
    packet.extend_from_slice(&(vitals.food as i16).to_be_bytes());
    packet.extend_from_slice(&vitals.saturation.to_be_bytes());
    packet
}
/// Base dispenser arrow impact is two health points; armor absorbs the
/// same fraction as other server-owned physical damage.
fn dispenser_arrow_health_after_hit(health: f32, armor_points: u8) -> f32 {
    let armor = f32::from(armor_points.min(20));
    (health - 2.0 * (25.0 - armor) / 25.0).max(0.0)
}

fn arrow_damage_due(previous: Option<u64>, now: u64) -> bool {
    previous.is_none_or(|last| now.saturating_sub(last) >= 10)
}

#[cfg(test)]
mod dispenser_arrow_damage_tests {
    use super::{arrow_damage_due, dispenser_arrow_health_after_hit};

    #[test]
    fn armor_reduces_arrow_damage_and_health_never_goes_negative() {
        assert_eq!(dispenser_arrow_health_after_hit(20.0, 0), 18.0);
        assert_eq!(dispenser_arrow_health_after_hit(20.0, 20), 19.6);
        assert_eq!(dispenser_arrow_health_after_hit(1.0, 0), 0.0);
    }

    #[test]
    fn repeat_arrow_hits_respect_ten_tick_invulnerability() {
        assert!(arrow_damage_due(None, 20));
        assert!(!arrow_damage_due(Some(20), 20));
        assert!(!arrow_damage_due(Some(20), 29));
        assert!(arrow_damage_due(Some(20), 30));
    }
}

#[cfg(test)]
mod reg112_view_distance_regression_tests {
    use super::*;

    /// REG-112 / #748: the server-authoritative view window is a fixed
    /// (2*VIEW_DISTANCE+1)^2 set clamped to the world border. A column that
    /// leaves the window (client shrinks its view or walks away -> server
    /// sends unload) and later re-enters it must be rebuilt from the
    /// authoritative world with byte-identical edited blocks and lighting;
    /// out-of-world columns are never queued.
    #[test]
    fn chunks_re_entering_the_view_rebuild_identically_and_bounds_reject() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-reg112-view-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("flat.irw");
        let mut world = World::new();
        // Edited blocks plus a torch inside chunk (1, 0): the torch forces
        // real BlockLight bytes into every later rebuild of that column.
        world.update_and_save(&path, 17, 64, 3, 1 << 4).unwrap();
        world.update_and_save(&path, 20, 64, 5, 50 << 4).unwrap();
        let world = std::sync::Mutex::new(world);
        let build = |cx: i32, cz: i32| {
            let pending = queue_chunk(&world, cx, cz).unwrap();
            pending.finish().unwrap()
        };

        // The window is exactly 5x5 at an interior center.
        let home = view_chunks((4, 4));
        assert_eq!(
            home.len(),
            ((2 * VIEW_DISTANCE + 1) * (2 * VIEW_DISTANCE + 1)) as usize
        );
        assert!(home.contains(&(4, 4)) && home.contains(&(2, 2)) && home.contains(&(6, 6)));
        assert!(!home.contains(&(7, 4)));
        // Walking far enough away drops the column (sync_chunks would send
        // an unload packet for it)...
        let away = view_chunks((4 + 2 * VIEW_DISTANCE + 2, 4));
        assert!(!away.contains(&(4, 4)));
        // ... and walking back rebuilds it byte-identically: the resend
        // carries the same edited blocks and lighting because every build
        // reads only the authoritative world, never a client cache.
        let before = build(4, 4);
        let after = build(4, 4);
        assert_eq!(before, after);
        // The rebuild really embeds the edits and torch light: a virgin
        // world's packet for the same column differs.
        let virgin = World::new();
        let virgin_path = root.join("empty.irw");
        virgin.save(&virgin_path).unwrap();
        let virgin = std::sync::Mutex::new(virgin);
        let virgin_pending = queue_chunk(&virgin, 1, 0).unwrap();
        assert_ne!(build(1, 0), virgin_pending.finish().unwrap());

        // Rejection: window entries beyond the border are dropped, and an
        // entirely external center queues nothing at all.
        let edge = view_chunks((MAX_CHUNK - 1, MIN_CHUNK));
        assert!(edge
            .iter()
            .all(|&(cx, cz)| (MIN_CHUNK..=MAX_CHUNK).contains(&cx)
                && (MIN_CHUNK..=MAX_CHUNK).contains(&cz)));
        assert!(view_chunks((MAX_CHUNK + 2 * VIEW_DISTANCE + 5, 0)).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn send_player_position(
    s: &mut Connection,
    location: &PlayerPosition,
    yaw: f32,
    pitch: f32,
) -> io::Result<()> {
    // The 1.7.10 client applies S08 Y to Entity.posY, then reports its
    // bounding-box feet Y in C04/C06. Account for the player's yOffset so a
    // server feet position is not placed 1.62 blocks inside the ground.
    let mut bytes = Vec::with_capacity(33);
    bytes.extend_from_slice(&location.x.to_be_bytes());
    bytes.extend_from_slice(&(location.y + CLIENT_PLAYER_Y_OFFSET).to_be_bytes());
    bytes.extend_from_slice(&location.z.to_be_bytes());
    bytes.extend_from_slice(&yaw.to_be_bytes());
    bytes.extend_from_slice(&pitch.to_be_bytes());
    bytes.push(0);
    send(s, 0x08, &bytes)
}
fn chunk_relight_event(cx: i32, cz: i32) -> Event {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&cx.to_be_bytes());
    body.extend_from_slice(&cz.to_be_bytes());
    Event {
        id: CHUNK_RELIGHT_EVENT,
        body,
    }
}

/// Legacy 1.7.10 S24 Block Action: X:Int, Y:Short, Z:Int,
/// action (0=extend, 1=retract), facing, and block-id VarInt.
fn piston_action_event(action: world::PistonAction) -> Event {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&action.pos.0.to_be_bytes());
    body.extend_from_slice(&(action.pos.1 as i16).to_be_bytes());
    body.extend_from_slice(&action.pos.2.to_be_bytes());
    body.push(u8::from(!action.extending));
    body.push(action.facing);
    write_varint(u32::from(action.block_id), &mut body);
    Event { id: 0x24, body }
}

/// Keep the final authoritative block-change packets from replacing the
/// client's own 1.7.10 S24 piston animation before its three-tick move ends.
/// This is visual synchronization only: IRW still commits the resulting blocks
/// atomically before S24 is published. The queue is bounded; overflow falls
/// back to sending the final block state immediately.
#[derive(Default)]
struct PistonClientUpdates {
    tick: u64,
    pending: BTreeMap<(i32, i32, i32), u64>,
}

impl PistonClientUpdates {
    fn advance(
        &mut self,
        world: &World,
        changed: &[(i32, i32, i32)],
        actions: &[world::PistonAction],
    ) -> Vec<Event> {
        self.tick = self.tick.saturating_add(1);
        let bases: BTreeSet<_> = actions.iter().map(|action| action.pos).collect();
        let mut events = Vec::new();
        for &(x, y, z) in changed {
            let pos = (x, y, z);
            if bases.contains(&pos) || world.piston_sweep_at(x, y, z) {
                if self.pending.len() < 4096 || self.pending.contains_key(&pos) {
                    self.pending.insert(pos, self.tick.saturating_add(3));
                } else {
                    events.push(block_change_event(world, x, y, z));
                }
            } else if let Some(deadline) = self.pending.get_mut(&pos) {
                *deadline = self.tick.saturating_add(3);
            } else {
                events.push(block_change_event(world, x, y, z));
            }
        }
        let ready: Vec<_> = self
            .pending
            .iter()
            .filter_map(|(&pos, &deadline)| (deadline <= self.tick).then_some(pos))
            .collect();
        for (x, y, z) in ready {
            self.pending.remove(&(x, y, z));
            events.push(block_change_event(world, x, y, z));
        }
        events
    }
}

fn block_change_event(world: &World, x: i32, y: i32, z: i32) -> Event {
    let block = world.get(x, y, z);
    let mut data = Vec::new();
    data.extend_from_slice(&x.to_be_bytes());
    data.push(y as u8);
    data.extend_from_slice(&z.to_be_bytes());
    write_varint((block >> 4) as u32, &mut data);
    data.push((block & 15) as u8);
    Event {
        id: 0x23,
        body: data,
    }
}
/// Legacy 1.7.10 chest/furnace/piston front faces (BlockFurnace,
/// BlockChest and BlockPistonBase#onBlockPlacedBy).
/// Preserve the horizontal metadata through unlit (61) <-> lit (62)
/// transitions. Only genuine furnace blocks may change.
fn furnace_lit_state(current: u16, lit: bool) -> Option<u16> {
    matches!(current >> 4, 61 | 62)
        .then_some(((if lit { 62u16 } else { 61u16 }) << 4) | (current & 15))
}

fn horizontal_placement_facing(yaw: f32) -> u16 {
    let quadrant = ((f64::from(yaw) * 4.0 / 360.0 + 0.5).floor() as i32).rem_euclid(4);
    match quadrant {
        0 => 2, // north
        1 => 5, // east
        2 => 3, // south
        _ => 4, // west
    }
}

/// The block a held item becomes when right-clicked into a face, per the
/// Java Edition 1.7.10 item registry. Items whose numeric item and block
/// ids differ are listed explicitly (the vanilla ItemBlock/Item special
/// cases); a raw block item places itself; everything else - tools, food,
/// materials, spawn egg 344, 1.8+ ids like the iron door 427 - maps to its
/// own id, which the `world::is_placeable` gate then refuses with the
/// visible air resync. String 287 is deliberately NOT mapped to tripwire
/// 132: vanilla has no item that places tripwire line. The tripwire hook
/// is its own automatic ItemBlock 131 and places through the raw-id
/// branch below; 407 is the TNT minecart and 401 the firework rocket, so
/// neither may map to the hook (docs/58 records the misidentification).
fn placement_block_for(item: i16, damage: i16, face: i8) -> u16 {
    match item {
        331 => 55,                 // redstone dust -> wire
        379 => 117,                // brewing stand item
        326 => 8,                  // water bucket
        327 => 10,                 // lava bucket (server fluid id 10; docs/57)
        295 => 59,                 // wheat seeds
        391 => 141,                // carrot
        392 => 142,                // potato
        356 => 93,                 // repeater
        404 => 149,                // comparator
        338 => 83,                 // sugar cane
        361 => 104,                // pumpkin seeds
        362 => 105,                // melon seeds
        372 => 115,                // Nether wart
        397 => 144,                // skull item -> Skull block
        351 if damage == 3 => 127, // cocoa beans only (not other dyes)
        323 => {
            if face == 1 {
                63
            } else if (2..=5).contains(&face) {
                68
            } else {
                0
            }
        } // standing/wall sign
        354 => 92,                 // cake
        390 => 140,                // flower pot
        324 => 64,                 // oak door item
        330 => 71,                 // iron door item
        355 => 26,                 // bed
        _ => item as u16,          // raw block item - or nothing placeable
    }
}

/// 1.7.10 pistons use the placer, not the clicked block face. If the
/// player's eyes are sufficiently above/below a nearby piston, it faces
/// vertically; otherwise it faces back toward the placer.
fn piston_placement_facing(yaw: f32, player: (f64, f64, f64), target: (i32, i32, i32)) -> u16 {
    if (player.0 - f64::from(target.0)).abs() < 2.0 && (player.2 - f64::from(target.2)).abs() < 2.0
    {
        let eye_y = player.1 + 1.82;
        if eye_y - f64::from(target.1) > 2.0 {
            return 1;
        }
        if f64::from(target.1) - eye_y > 0.0 {
            return 0;
        }
    }
    horizontal_placement_facing(yaw)
}

/// End portal frames (120) face the player who placed them, using the
/// legacy metadata convention 0=S, 1=W, 2=N, 3=E. The direction is the
/// dominant horizontal axis from the placed cell toward the player, so
/// a ring built from its center faces inward on every side — the only
/// orientation `end_eye_changes` accepts when the last eye completes
/// the portal. Before this, frames always landed with metadata 0 and
/// no client-built ring could ever activate.
fn end_frame_placement_facing(player: (f64, f64, f64), target: (i32, i32, i32)) -> u16 {
    let dx = player.0 - (f64::from(target.0) + 0.5);
    let dz = player.2 - (f64::from(target.2) + 0.5);
    if dx.abs() > dz.abs() {
        if dx > 0.0 {
            3 // player is east of the frame: it faces east
        } else {
            1 // west
        }
    } else if dz > 0.0 {
        0 // south
    } else {
        2 // north
    }
}

/// Protocol 5 clicked-face -> 1.7.10 wall/floor torch metadata.
/// Undersides cannot support vanilla or redstone torches.
fn torch_attachment_metadata(face: i8) -> Option<u16> {
    // Vanilla 1.7.10 BlockTorch#onBlockPlaced: metadata points *toward*
    // the mounting block, opposite the clicked face's outward normal.
    match face {
        1 => Some(5), // floor: support at Y-1
        2 => Some(4), // clicked north face: support at Z+1
        3 => Some(3), // clicked south face: support at Z-1
        4 => Some(2), // clicked west face: support at X+1
        5 => Some(1), // clicked east face: support at X-1
        _ => None,    // torches cannot hang from ceilings
    }
}

/// Legacy 1.7.10 lever facing (lower 3 metadata bits). Unlike wall torches,
/// levers support ceilings as well as walls and floors. The clicked face
/// selects the mounting block; yaw only rotates ceiling/floor levers.
/// The powered flag (bit 3) is set by interaction, never by placement.
fn lever_attachment_metadata(face: i8, yaw: f32) -> Option<u16> {
    let yaw_quadrant = (f64::from(yaw) * 4.0 / 360.0 + 0.5).floor() as i32;
    let north_south = (yaw_quadrant.rem_euclid(4) & 1) == 0;
    match face {
        0 => Some(if north_south { 7 } else { 0 }), // ceiling
        1 => Some(if north_south { 5 } else { 6 }), // floor
        // North wall: support on the block at Z+1.
        2 => Some(4),
        // South wall: support on the block at Z-1.
        3 => Some(3),
        // West wall: support on the block at X+1.
        4 => Some(2),
        // East wall: support on the block at X-1.
        5 => Some(1),
        _ => None,
    }
}

fn near(player: (f64, f64, f64), x: i32, y: i32, z: i32) -> bool {
    let dx = player.0 - (x as f64 + 0.5);
    let dy = player.1 - (y as f64 + 0.5);
    let dz = player.2 - (z as f64 + 0.5);
    dx * dx + dy * dy + dz * dz <= 64.0
}
/// Double chests are two adjacent, independently persisted 27-slot halves.
/// Pair only identical chest types: trapped (146) and normal (54) never mix.
/// Canonical ordering is shared by all viewers regardless of clicked side.
fn chest_neighbor(world: &World, pos: ChestPosition) -> Option<ChestPosition> {
    let (x, y, z) = pos;
    let chest_id = world.get(x, y, z) >> 4;
    if !matches!(chest_id, 54 | 146) {
        return None;
    }
    [(x - 1, y, z), (x + 1, y, z), (x, y, z - 1), (x, y, z + 1)]
        .into_iter()
        .find(|&(x, y, z)| world.get(x, y, z) >> 4 == chest_id)
}
fn can_place_chest(world: &World, pos: ChestPosition, chest_id: u16) -> bool {
    if !matches!(chest_id, 54 | 146) {
        return false;
    }
    let (x, y, z) = pos;
    // Trapped chests obey the same no-triple-chest rule as normal chests,
    // but the two kinds must never be paired with each other.
    let neighbors: Vec<_> = [(x - 1, y, z), (x + 1, y, z), (x, y, z - 1), (x, y, z + 1)]
        .into_iter()
        .filter(|&(x, y, z)| world.get(x, y, z) >> 4 == chest_id)
        .collect();
    if neighbors.len() > 1 {
        return false;
    }
    neighbors
        .first()
        .is_none_or(|&neighbor| chest_neighbor(world, neighbor).is_none())
}
fn chest_window_state(
    storage: &Chests,
    pos: ChestPosition,
    partner: Option<ChestPosition>,
) -> Vec<Option<Stack>> {
    let mut data = Vec::with_capacity(if partner.is_some() { 54 } else { 27 });
    if let Some(other) = partner {
        let (first, second) = if pos < other {
            (pos, other)
        } else {
            (other, pos)
        };
        data.extend_from_slice(&storage.slots(first));
        data.extend_from_slice(&storage.slots(second));
    } else {
        data.extend_from_slice(&storage.slots(pos));
    }
    data
}
fn stage_chest_window(
    storage: &Chests,
    pos: ChestPosition,
    partner: Option<ChestPosition>,
    slots: &[Option<Stack>],
) -> io::Result<Chests> {
    if slots.len() != if partner.is_some() { 54 } else { 27 } {
        return Err(bad("wrong chest slot count"));
    }
    let mut first = [None; 27];
    first.copy_from_slice(&slots[..27]);
    if let Some(other) = partner {
        let mut second = [None; 27];
        second.copy_from_slice(&slots[27..]);
        let (left, right) = if pos < other {
            (pos, other)
        } else {
            (other, pos)
        };
        storage
            .staged_update(left, first)?
            .staged_update(right, second)
    } else {
        storage.staged_update(pos, first)
    }
}

/// The client receives all potion-effect packets; health-bearing effects are
/// also enforced server-side rather than trusting client-reported HP.
#[derive(Clone, Copy)]
struct ActiveEffect {
    kind: u8,
    amplifier: u8,
    expires_at: u64,
    next_periodic: u64,
}
/// Legacy status effects tick faster at higher amplifiers. A Potion II must
/// never heal or poison at the level-I interval.
/// Non-cryptographic server-side roll for probabilistic food effects.
/// Clients never provide this number or choose the inflicted effects.
fn food_effect_roll(now_tick: u64, entity_id: i32) -> u8 {
    let mut x = now_tick ^ (entity_id as u32 as u64).wrapping_mul(0x9e3779b97f4a7c15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d049bb133111eb);
    x ^= x >> 31;
    (x % 100) as u8
}

fn periodic_effect_interval(kind: u8, amplifier: u8) -> u64 {
    let base = match kind {
        10 => 50_u64, // regeneration
        19 => 25_u64, // poison
        20 => 40_u64, // wither
        _ => return u64::MAX,
    };
    (base.checked_shr(u32::from(amplifier)).unwrap_or(0)).max(1)
}

/// Recover multi-dimension player transactions from the journal loaded
/// during server startup, not a new journal in DIM-1/DIM1. The persistent
/// player identity files live under the Overworld save root in every dimension.
fn food_journal_path(world_path: &Path, player_path: &Path) -> io::Result<PathBuf> {
    let player_dir = player_path
        .parent()
        .ok_or_else(|| bad("player save without parent"))?;
    let players_dir = if player_dir.file_name().is_some_and(|s| s == "verified") {
        player_dir
            .parent()
            .ok_or_else(|| bad("verified player save without players root"))?
    } else {
        player_dir
    };
    if players_dir.file_name().is_none_or(|name| name != "players") {
        return Err(bad("player save must be inside players directory"));
    }
    let root = players_dir
        .parent()
        .ok_or_else(|| bad("player save missing world root"))?;
    if world_path.parent() == Some(root) {
        return Ok(world_path.with_extension("pending-txn.json"));
    }
    let dimension_folder = world_path
        .parent()
        .ok_or_else(|| bad("dimension world missing parent"))?;
    if dimension_folder.parent() != Some(root)
        || !matches!(
            dimension_folder.file_name().and_then(|x| x.to_str()),
            Some("DIM-1" | "DIM1")
        )
    {
        return Err(bad("player save outside dimension root"));
    }
    Ok(root.join("overworld.pending-txn.json"))
}

/// Publish the food-item debit and its resulting Health/Food NBT in one
/// recoverable redo generation. Never swap live state or send client packets
/// until both files have been committed. Journal replay resolves interrupted
/// file replacement before the next player session is admitted.
struct FoodSave<'a> {
    world_path: &'a Path,
    player_path: &'a Path,
    inventory_path: &'a Path,
    player: &'a PlayerPosition,
    dimension: i32,
}

fn commit_food_consumption(
    save: FoodSave<'_>,
    inventory: &mut Inventory,
    vitals: &mut Vitals,
    staged_inventory: Inventory,
    staged_vitals: Vitals,
) -> io::Result<()> {
    let inventory_bytes = staged_inventory.encoded()?;
    let player_bytes = save
        .player
        .encoded_state_in_dimension(staged_vitals, save.dimension)?;
    let log_path = food_journal_path(save.world_path, save.player_path)?;
    journal::commit(
        &log_path,
        &[
            (save.inventory_path, inventory_bytes),
            (save.player_path, player_bytes),
        ],
    )?;
    *inventory = staged_inventory;
    *vitals = staged_vitals;
    Ok(())
}

/// Finish the pending 32-tick meal exactly once. The 1.7.10 client sends
/// one Use Item packet at the START of eating; the server owns the duration
/// and must debit and apply the food on the 32nd tick, never earlier and
/// never twice. Cancelling (release, damage interruption, dimension or
/// game-mode change) simply clears the slot, so an interrupted meal consumes
/// nothing and a completed meal applies once.
fn finish_pending_meal(eating: &mut Option<(u64, Stack)>, now: u64) -> Option<Stack> {
    let (began, stack) = eating.take()?;
    if now.saturating_sub(began) >= 32 {
        Some(stack)
    } else {
        *eating = Some((began, stack));
        None
    }
}

/// Protocol 5 Entity Action 3/4 starts and stops sprinting. Other actions
/// (sneaking, waking up, horse controls) never alter the sprint flag.
/// Use the live server difficulty, including administrative changes made
/// after a player joined. The legacy Vitals::tick convenience method always
/// assumes Normal and must not be used by gameplay sessions.
fn tick_survival_vitals(vitals: &mut Vitals, steps: u64, difficulty: &AtomicU8) -> bool {
    vitals.tick_with_difficulty(steps, difficulty.load(Ordering::Acquire))
}

fn sprint_action(current: bool, action: i32, food: i32) -> bool {
    // Hunger can drop during a sprint (or due to status effects), without
    // any corresponding client Stop Sprinting action. Invalidate that state
    // immediately; eating must not silently rearm the old sprint flag.
    if food <= 6 {
        return false;
    }
    match action {
        3 => true,
        4 => false,
        _ => current,
    }
}

/// With keepInventory enabled, vanilla keeps both held items and earned XP;
/// the respawn path must neither erase XP nor create a death XP orb.
fn death_xp_drop_amount(experience: &Experience, keep_inventory: bool) -> Option<u16> {
    if keep_inventory {
        None
    } else {
        Some((u32::from(experience.level_and_fraction().0) * 7).min(100) as u16)
    }
}

/// Commit the XP half of a Survival death with the real save file and the real
/// orb store: clear the live account, persist the cleared account, then spawn
/// and broadcast the death orb at the death site. With keepInventory the whole
/// step is skipped, so neither the saved XP file nor the orb store is touched.
/// The returned amount is the orb that was actually created: `None` means the
/// rule kept the XP, or the orb store refused a zero-amount/oversized orb.
/// A failed save propagates so the session aborts instead of continuing with an
/// unpersisted account.
fn commit_death_experience(
    experience: &mut Experience,
    experience_path: &Path,
    mobs: &Mutex<Mobs>,
    hub: &Hub,
    death_position: PlayerPosition,
    keep_inventory: bool,
) -> io::Result<Option<u16>> {
    let drop_amount = match death_xp_drop_amount(experience, keep_inventory) {
        Some(amount) => amount,
        None => return Ok(None),
    };
    *experience = Experience::default();
    experience.save(experience_path)?;
    let orb = mobs
        .lock()
        .map_err(|_| bad("mob mutex poisoned"))?
        .spawn_xp(death_position, drop_amount);
    match orb {
        Some(event) => {
            hub.broadcast(event);
            Ok(Some(drop_amount))
        }
        None => Ok(None),
    }
}

/// World-changing packets must not reach gameplay logic while a Survival
/// player is on the death screen (including held-slot saves and GUI close
/// input reclamation). Client Status (22) is intentionally allowed
/// so the authoritative respawn path remains reachable.
fn blocked_while_dead(id: i32) -> bool {
    matches!(
        id,
        2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 16 | 17 | 18 | 19 | 23 | 133
    )
}

#[cfg(test)]
mod dead_session_packet_tests {
    use super::blocked_while_dead;

    #[test]
    fn dead_players_cannot_attack_move_place_or_mutate_containers() {
        for id in [
            2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 18, 19, 23,
        ] {
            assert!(blocked_while_dead(id), "packet {id} must be ignored");
        }
    }

    /// ADD-029 / #453: an obstructed bed falls back to an adjacent
    /// safe column before world spawn is even considered.
    #[test]
    fn add029_bed_respawn_searches_adjacent_columns_when_obstructed() {
        use crate::world::World;
        let mut world = World::new();
        // Ground slab at y=69, bed at (10, 70, 10).
        for x in 8..=12 {
            for z in 8..=12 {
                world.import_block(x, 69, z, 1 << 4).unwrap();
            }
        }
        world.import_block(10, 70, 10, 26 << 4).unwrap();
        // Unobstructed: stand on the bed itself.
        let pos = super::bed_respawn_position(&world, 10, 70, 10).unwrap();
        assert_eq!((pos.x, pos.y, pos.z), (10.5, 71.0, 10.5));
        // Obstruct the cell above the bed: the first adjacent column
        // in the fixed search order wins.
        world.import_block(10, 71, 10, 1 << 4).unwrap();
        let pos = super::bed_respawn_position(&world, 10, 70, 10).unwrap();
        assert_eq!((pos.x, pos.y, pos.z), (10.5, 70.0, 9.5));
        // Obstruct every adjacent feet cell too: no bed-side respawn.
        for x in 9..=11 {
            for z in 9..=11 {
                if (x, z) != (10, 10) {
                    world.import_block(x, 70, z, 1 << 4).unwrap();
                }
            }
        }
        assert!(super::bed_respawn_position(&world, 10, 70, 10).is_none());
    }

    /// REG-146 / #782: the active chest's cursor is player-owned even
    /// while the chest window is open. Death drops it exactly once, while
    /// delayed container clicks are blocked until respawn resets the GUI.
    #[test]
    fn reg146_open_chest_cursor_death_preserves_total_and_blocks_stale_clicks() {
        use super::{Inventory, Stack};
        let item = Stack {
            id: 17,
            count: 9,
            damage: 0,
            nbt: None,
        };
        let mut inv = Inventory::default();
        let mut chest = [None; 27];
        chest[0] = Some(item);
        assert!(inv.chest_click_window(1, &mut chest, 0, 0, 0).is_some());
        assert_eq!(chest[0], None);
        assert_eq!(inv.possessions(), vec![item]);

        // C0E stale Click Window, C0D Close Window and C09 Held Item Change
        // may arrive after lethal damage but before C16 respawn.
        for id in [14, 13, 9, 7, 8, 23] {
            assert!(super::blocked_while_dead(id));
        }
        assert!(!super::blocked_while_dead(22)); // respawn remains possible

        let drops = inv.possessions();
        inv.clear_possessions(); // production death-drop path, one pass
        assert!(inv.possessions().is_empty());
        assert_eq!(drops.iter().map(|s| u32::from(s.count)).sum::<u32>(), 9);
        assert_eq!(
            drops.iter().map(|s| u32::from(s.count)).sum::<u32>()
                + chest
                    .iter()
                    .flatten()
                    .map(|s| u32::from(s.count))
                    .sum::<u32>(),
            9
        );
        assert!(inv.possessions().is_empty()); // no second death drop
        let saved = inv.encoded().unwrap();
        let reloaded: Inventory = serde_json::from_slice(&saved).unwrap();
        assert!(reloaded.possessions().is_empty());
        assert_eq!(chest[0], None); // same storage cannot be dropped again
    }

    #[test]
    fn keepalive_chat_transaction_ack_and_respawn_remain_available() {
        for id in [0, 1, 15, 20, 21, 22] {
            assert!(!blocked_while_dead(id), "packet {id} must remain available");
        }
    }
}

fn potion_effect_packet(entity: i32, kind: u8, amplifier: u8, duration: u16) -> Vec<u8> {
    let mut packet = entity.to_be_bytes().to_vec();
    packet.push(kind);
    packet.push(amplifier);
    packet.extend_from_slice(&(duration as i16).to_be_bytes());
    packet
}
struct PlayerSession<'a> {
    position: &'a mut PlayerPosition,
    vitals: &'a mut Vitals,
    experience: &'a mut Experience,
    experience_path: &'a Path,
    achievements: &'a mut Achievements,
    achievements_path: &'a Path,
    save_path: &'a Path,
    inventory: &'a mut Inventory,
    inventory_path: &'a mut PathBuf,
    ground_items: &'a Mutex<GroundItems>,
    ground_path: &'a Path,
    mobs: &'a Mutex<Mobs>,
    throwables: &'a Mutex<Throwables>,
    boats: &'a Mutex<Boats>,
    minecarts: &'a Mutex<Minecarts>,
    fishing: &'a Mutex<Fishing>,
    chests: &'a Mutex<Chests>,
    chest_path: &'a Path,
    furnaces: &'a Mutex<Furnaces>,
    furnace_path: &'a Path,
    hoppers: &'a Mutex<Hoppers>,
    hopper_path: &'a Path,
    devices: &'a Mutex<Devices>,
    device_path: &'a Path,
    command_blocks: &'a Mutex<CommandBlocks>,
    command_block_path: &'a Path,
    brewers: &'a Mutex<Brewers>,
    brewer_path: &'a Path,
    beacons: &'a Mutex<Beacons>,
    beacon_path: &'a Path,
    decorations: &'a Mutex<Decorations>,
    decoration_path: &'a Path,
    maps: &'a Mutex<Maps>,
    map_path: &'a Path,
    hangings: &'a Mutex<Hangings>,
    hanging_path: &'a Path,
    dimension_worlds: Option<&'a dimensions::DimensionWorlds>,
    session_dimension: &'a mut dimensions::Dimension,
    survival: bool,
    hardcore: bool,
    /// server.properties `spawn-protection` radius (0..=65535, 0 disables).
    spawn_protection: i32,
    difficulty: &'a AtomicU8,
    game_rules: &'a Mutex<GameRules>,
    scoreboard: &'a Mutex<Scoreboard>,
    scoreboard_path: &'a Path,
    root_world_path: &'a Path,
    hub: &'a Hub,
    entity_id: i32,
    events: &'a SessionEvents,
    administration: &'a Administration,
    peer_ip: IpAddr,
    verified_uuid: Option<&'a str>,
}
/// Apply server-authoritative special item uses; return None for a normal
/// right-click, Some(changes) when this interaction was handled (including no-op).
fn use_special_item(
    w: &mut World,
    world_path: &Path,
    inventory: &mut Inventory,
    inventory_path: &Path,
    survival: bool,
    pos: (i32, i32, i32),
) -> io::Result<Option<Vec<(i32, i32, i32)>>> {
    let (x, y, z) = pos;
    let Some(held) = inventory.held() else {
        return Ok(None);
    };
    let Some((staged_world, changed, replacement, wears_tool)) =
        w.stage_special_item(x, y, z, held)?
    else {
        return Ok(None);
    };
    // Invalid uses and blocked tree generation never debit or damage an item.
    if changed.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if survival {
        let mut staged_inventory = inventory.clone();
        let spent = if let Some(result) = replacement {
            staged_inventory.exchange_one_held(result)
        } else if wears_tool {
            staged_inventory.wear_flint_steel()
        } else {
            staged_inventory.consume_held()
        };
        if !spent {
            return Ok(Some(Vec::new()));
        }
        // Existing E45 redo journal atomically publishes both durable files.
        // Do not swap either live state until the journal completes.
        journal::commit(
            &world_path.with_extension("pending-txn.json"),
            &[
                (world_path, staged_world.encoded()?),
                (inventory_path, staged_inventory.encoded()?),
            ],
        )?;
        *inventory = staged_inventory;
    } else {
        staged_world.save(world_path)?;
    }
    *w = staged_world;
    Ok(Some(changed))
}
/// Drive 1.7.10 tripwire collision from server-authoritative Mob/drop
/// locations on the existing world worker. Bounded entity registries are
/// sampled periodically, deduplicating touching entities into block cells.
fn refresh_entity_tripwires(
    world: &mut World,
    path: &Path,
    mob_positions: &[PlayerPosition],
    drop_positions: &[[i32; 3]],
) -> io::Result<Vec<(i32, i32, i32)>> {
    let mut feet = BTreeSet::new();
    for position in mob_positions {
        if position.is_valid() {
            feet.insert((
                position.x.floor() as i32,
                position.y.floor() as i32,
                position.z.floor() as i32,
            ));
        }
    }
    for &[x, y, z] in drop_positions {
        feet.insert((x.div_euclid(32), y.div_euclid(32), z.div_euclid(32)));
    }
    let mut changed = BTreeSet::new();
    for (x, y, z) in feet {
        for ty in [y, y.saturating_add(1)] {
            if world::in_bounds(x, ty, z) && world.get(x, ty, z) >> 4 == 132 {
                changed.extend(world.touch_tripwire(path, x, ty, z)?);
            }
        }
    }
    Ok(changed.into_iter().collect())
}

/// Classic Java 1.7.10 mining penalties apply when the player's *head*
/// is underwater, not merely when their feet touch a water block.
fn mining_environment(world: &World, player: &PlayerPosition) -> (bool, bool) {
    let x = player.x.floor() as i32;
    let z = player.z.floor() as i32;
    let head_y = (player.y + 1.62).floor() as i32;
    let submerged = matches!(world.get(x, head_y, z) >> 4, 8 | 9);
    (submerged, physics::supported(world, player))
}

/// Highest amplifier of a still-active Haste effect (status effect ID 3),
/// or None when no Haste is running. Expired effects never accelerate mining,
/// and the value is read from the server-owned effect registry only, never
/// from a client claim.
fn active_haste_amplifier(effects: &[ActiveEffect], now_tick: u64) -> Option<u8> {
    effects
        .iter()
        .filter(|effect| effect.kind == 3 && effect.expires_at > now_tick)
        .map(|effect| effect.amplifier)
        .max()
}

fn play(
    s: &mut Connection,
    world: &Mutex<World>,
    world_path: &Path,
    name: &str,
    whitelist_path: &Path,
    clock: &Clock,
    session: PlayerSession<'_>,
) -> io::Result<()> {
    let PlayerSession {
        position: player,
        vitals,
        experience,
        experience_path,
        achievements,
        achievements_path,
        save_path: player_path,
        inventory,
        inventory_path,
        ground_items,
        ground_path,
        mobs,
        throwables,
        boats,
        minecarts,
        fishing,
        chests,
        chest_path,
        furnaces,
        furnace_path,
        hoppers,
        hopper_path,
        devices,
        device_path,
        command_blocks,
        command_block_path,
        brewers,
        brewer_path,
        beacons,
        beacon_path,
        decorations,
        decoration_path,
        maps,
        map_path,
        hangings,
        hanging_path,
        dimension_worlds,
        session_dimension,
        mut survival,
        hardcore,
        spawn_protection,
        difficulty,
        game_rules,
        scoreboard,
        scoreboard_path,
        root_world_path,
        hub,
        entity_id,
        events,
        administration,
        peer_ip,
        verified_uuid,
    } = session;
    s.set_read_timeout(Some(Duration::from_millis(50)))?;
    // Rebind these borrows after an actual cross-dimension transition.
    let mut world = world;
    let mut world_path = world_path;
    let mut portal_since: Option<(dimensions::Dimension, u64)> = None;
    let mut portal_cooldown_until = 0u64;
    let mut location = (player.x, player.y, player.z);
    let mut fall = FallTracker::new(player.y);
    let mut idle_gravity = IdleGravity::new(clock.ticks());
    let mut loaded_chunks = view_chunks(chunk_center(player));
    let mut pending_teleport: Option<TeleportGate> = None;
    // The mailbox can contain a burst of /tp commands. Keep only the
    // latest consecutive admin target without crossing unrelated events.
    let mut deferred_session_event: Option<Event> = None;
    let mut pending_chunk_relights = BTreeSet::new();
    let mut last_chunk_relight = Instant::now() - Duration::from_millis(200);
    let mut yaw: f32 = 0.0;
    let mut pitch: f32 = 0.0;
    let trace_movement = std::env::var_os("IR_TRACE_MOVEMENT").is_some();
    let trace_mining = std::env::var_os("IR_TRACE_MINING").is_some();
    let mut last_movement_trace = Instant::now() - Duration::from_secs(2);
    let mut last_look_trace = Instant::now() - Duration::from_secs(2);
    let mut last_movement_broadcast = Instant::now() - Duration::from_millis(50);
    // The Hub replays equipment to observers that arrive later; the first
    // publish primes the cache and every later publish is a silent diff.
    let mut last_equipment_publish: Option<u64> = None;
    // Derived riding truth across all three mount registries. The Hub's
    // tracked mount must mirror the server's authoritative state exactly,
    // so view-entry Attach replays never resurrect a finished ride.
    let current_mount = || -> io::Result<Option<i32>> {
        let creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
        if let Some(vehicle) = creatures.mount_of(entity_id) {
            return Ok(Some(vehicle));
        }
        drop(creatures);
        let water = boats.lock().map_err(|_| bad("boats mutex poisoned"))?;
        if let Some(vehicle) = water.boat_for(entity_id) {
            return Ok(Some(vehicle));
        }
        drop(water);
        let carts = minecarts
            .lock()
            .map_err(|_| bad("minecarts mutex poisoned"))?;
        Ok(carts.cart_for(entity_id))
    };
    // Keep the final accepted pose when packet fanout is throttled. Snapshot
    // the angles too: a rejected C06 can change the parsing locals below.
    let mut pending_movement_broadcast: Option<(PlayerPosition, f32, f32)> = None;
    let started = Instant::now();
    let mut ping_time = started;
    let mut pong_time = started;
    // Per-session unpredictable IDs prevent another TCP session's pong from
    // authenticating the current session's heartbeat by accident.
    let mut ping_id: i32 = rand::random();
    // Only one outstanding server-issued KeepAlive may refresh liveness.
    // An unsolicited, replayed or cross-session ID must never count as a pong.
    let mut pending_ping: Option<i32> = None;
    let trace_keepalive = std::env::var_os("IR_TRACE_KEEPALIVE").is_some();
    let mut last_client_packet_at = started;
    let mut last_client_packet_id = None;
    let mut last_time_tick: u64 = clock.ticks();
    let mut last_vitals_tick = clock.ticks();
    let mut admission_check = started;
    let mut permissions = administration.permission(name)?;
    // #1318: resolve the vanilla spawn-protection square once at admission
    // and refresh it on the same bounded interval as permissions, so the
    // first configured operator (auto-enable) or an OP grant/revoke takes
    // effect quickly. Per packet enforcement is pure integer math with no
    // disk access; resolution reads only the small ops/worldspawn files.
    let admission_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
    let mut spawn_guard = spawn_protection::Policy::resolve(
        spawn_protection,
        administration,
        name,
        verified_uuid,
        root_world_path,
        &admission_world,
    );
    drop(admission_world);
    let mut chat_limiter = ChatLimiter::default();
    let mut saved_at = started;
    // Keep fragmented TCP frames across short receive timeouts.
    let mut packet_reader = BufferedFrameReader::new();
    let mut mining: Option<MiningProgress> = None;
    // Only the same player who placed a sign may submit the next C12 edit.
    let mut pending_sign: Option<(i32, i32, i32)> = None;
    let mut active_window: u8 = 0;
    let mut active_chest: Option<ChestPosition> = None;
    let mut active_chest_partner: Option<ChestPosition> = None;
    // Chest minecart container window: keyed by the cart entity id.
    let mut active_cart: Option<i32> = None;
    // Entity ID of the villager whose merchant window is currently open.
    let mut active_merchant: Option<i32> = None;
    // Selected trade row of the open merchant window (1.7.10 MC|TrSel).
    // The ghost buy stacks shown in slots 0/1 derive from this row; the
    // trade executes when the player takes the result slot.
    let mut merchant_offer: Option<usize> = None;
    let mut active_ender_chest: Option<ChestPosition> = None;
    let mut active_furnace: Option<FurnacePosition> = None;
    let mut active_hopper: Option<HopperPosition> = None;
    let mut active_device: Option<DevicePosition> = None;
    let mut last_device_view = [None; dispensers::DEVICE_SLOTS];
    let mut active_brewer: Option<BrewerPosition> = None;
    let mut active_beacon: Option<BeaconPosition> = None;
    let mut active_anvil: Option<(i32, i32, i32)> = None;
    let mut active_enchant: Option<(i32, i32, i32)> = None;
    // Entity ID of the horse whose Protocol 5 window type 11 is open, plus
    // the last storage view sent to this session for change-detection.
    let mut active_horse: Option<i32> = None;
    let mut last_horse_view: Vec<Option<Stack>> = Vec::new();
    let mut enchant_shelves: u8 = 0;
    let mut enchant_offers: [u8; 3] = [0; 3];
    let mut enchant_seed: u64 = rand::random();
    let mut last_brewer_view = Brewer::default();
    let mut last_beacon_view = Beacon::default();
    let mut last_beacon_level: u8 = 0;
    let mut last_furnace_view = Furnace::default();
    let mut observed_chest_revision: u64 = 0;
    let mut observed_hopper_revision: u64 = 0;
    let mut next_window: u8 = 1;
    let mut last_pickup = Instant::now();
    let mut eating: Option<(u64, Stack)> = None;
    let mut bow_start: Option<u64> = None;
    let mut sprinting = false;
    let mut hazards = Hazards::new();
    let mut last_hazards_tick = clock.ticks();
    let mut active_effects: Vec<ActiveEffect> = Vec::new();
    let mut last_effect_tick = clock.ticks();
    let mut death_recorded = vitals.health <= 0.0;
    let mut fatal_hit: Option<FatalHit> = None;
    let mut last_carrot_wear = 0u64;
    let mut last_beacon_tick = clock.ticks();
    let mut last_plate_refresh_tick = clock.ticks();
    let mut last_map_tick = clock.ticks();
    let mut last_arrow_damage_tick: Option<u64> = None;
    loop {
        // The Hub mutex atomically resolves the Overworld sleep quorum.
        // One player sleeping never advances time while another stays awake.
        // This also handles a sleeping player's peer disconnecting mid-night.
        if survival
            && *session_dimension == dimensions::Dimension::Overworld
            && (12542..=23458).contains(&clock.day_time())
        {
            if let Some(waking) = hub.complete_night_sleep()? {
                clock.skip_to_morning();
                for sleeper_id in waking {
                    let mut body = Vec::new();
                    write_varint(sleeper_id as u32, &mut body);
                    body.push(2); // Protocol 5 wake/leave bed animation
                    hub.broadcast_in_dimension(
                        dimensions::Dimension::Overworld,
                        Event { id: 0x0b, body },
                    );
                }
            }
        }
        // Food may have changed due to exhaustion, a potion, or a meal on
        // the previous iteration. A stale sprint flag must not survive
        // across the <=6 hunger threshold.
        if survival {
            sprinting = sprint_action(sprinting, 0, vitals.food);
        }
        if pending_teleport
            .as_ref()
            .is_some_and(|gate| gate.timed_out(Instant::now()))
        {
            let mut reason = Vec::new();
            write_string(
                &json!({"text":"Teleport synchronization timed out."}).to_string(),
                &mut reason,
            )?;
            let _ = send(s, 0x40, &reason);
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "teleport acknowledgement timeout",
            ));
        }
        if !hub.is_healthy(entity_id) {
            return Err(io::Error::other(
                "outbound packet overflow or session removed",
            ));
        }
        while let Some(event) = next_session_event(events, &mut deferred_session_event) {
            if event.id == ADMIN_SPAWNPOINT_EVENT {
                if event.body.len() != 12 {
                    return Err(bad("invalid internal spawnpoint payload"));
                }
                let point = spawnpoint::Spawnpoint::new(
                    i32::from_be_bytes(event.body[0..4].try_into().unwrap()),
                    i32::from_be_bytes(event.body[4..8].try_into().unwrap()),
                    i32::from_be_bytes(event.body[8..12].try_into().unwrap()),
                )?;
                if *session_dimension != dimensions::Dimension::Overworld {
                    as_chat(s, "Spawnpoint rejected: Overworld only.")?;
                    continue;
                }
                let is_safe = {
                    let current_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    point.safe_in(&current_world)
                };
                if !is_safe {
                    as_chat(
                        s,
                        "Spawnpoint rejected: choose a clear, supported location.",
                    )?;
                    continue;
                }
                // Only the player's session writes its own UUID/name-scoped
                // data. A failed save cannot publish a successful result.
                spawnpoint::save(player_path, point)?;
                let (x, y, z) = point.coords();
                as_chat(s, &format!("Spawnpoint set to {x} {y} {z}."))?;
                continue;
            }
            if event.id == ADMIN_GAMEMODE_EVENT {
                if event.body.len() != 1 || event.body[0] > 1 {
                    return Err(bad("invalid internal gamemode"));
                }
                let mode = event.body[0];
                let next_survival = mode == 0;
                if survival == next_survival {
                    continue;
                }
                // Inventory stores are mode-specific: load the destination
                // before changing the player mode or client-visible state.
                let next_file = if next_survival {
                    player_path.with_extension("survival.inventory.json")
                } else {
                    Inventory::location(player_path)
                };
                let next_inventory = Inventory::load(&next_file)?;
                inventory.save(inventory_path.as_path())?;
                admin_state::write(&player_path.with_extension("gamemode"), mode, 1)?;
                *inventory = next_inventory;
                *inventory_path = next_file;
                survival = next_survival;
                mining = None;
                eating = None;
                bow_start = None;
                sprinting = false;
                if active_window != 0 {
                    send(s, 0x2e, &[active_window])?;
                }
                active_window = 0;
                active_chest = None;
                active_cart = None;
                active_ender_chest = None;
                active_chest_partner = None;
                active_furnace = None;
                active_hopper = None;
                active_device = None;
                active_brewer = None;
                active_beacon = None;
                active_anvil = None;
                active_enchant = None;
                active_horse = None;
                // Game State 3 is Protocol 5's gamemode notification.
                let mut state = vec![3u8];
                state.extend_from_slice(&(mode as f32).to_be_bytes());
                send(s, 0x2b, &state)?;
                let mut abilities = vec![if survival { 0 } else { 0x0d }];
                abilities.extend_from_slice(&0.05f32.to_be_bytes());
                abilities.extend_from_slice(&0.1f32.to_be_bytes());
                send(s, 0x39, &abilities)?;
                send(s, 0x30, &inventory.window_items())?;
                send(s, 0x2f, &inventory.cursor_packet())?;
                send(s, 0x09, &[inventory.selected()])?;
                if survival {
                    send(s, 0x1f, &experience.packet())?;
                }
                continue;
            }
            if event.id == ADMIN_EFFECT_EVENT {
                if event.body.len() != 5 {
                    return Err(bad("invalid internal effect payload"));
                }
                let action = event.body[0];
                let kind = event.body[1];
                let amplifier = event.body[2];
                let seconds = u16::from_be_bytes(event.body[3..5].try_into().unwrap());
                if action > 2
                    || (action != 0 && !commands::valid_effect_kind(kind))
                    || amplifier > 3
                    || seconds > 1200
                    || (action == 2 && seconds == 0)
                {
                    return Err(bad("invalid internal effect parameters"));
                }
                if action == 0 || action == 1 {
                    let mut removed = Vec::new();
                    active_effects.retain(|old| {
                        if action == 0 || old.kind == kind {
                            removed.push(old.kind);
                            false
                        } else {
                            true
                        }
                    });
                    for removed_kind in removed {
                        let mut packet = entity_id.to_be_bytes().to_vec();
                        packet.push(removed_kind);
                        send(s, 0x1e, &packet)?;
                    }
                } else if commands::instant_effect_kind(kind) {
                    // 6/7/23 apply once and are never stored or expired.
                    // Save before the client sees the new health so a crash
                    // cannot resurrect a command-granted heal.
                    vitals.apply_instant(kind, amplifier);
                    player.save_state_in_dimension(
                        player_path,
                        *vitals,
                        session_dimension.protocol_id() as i32,
                    )?;
                    send(s, 0x06, &health_packet(*vitals))?;
                } else {
                    let now = clock.ticks();
                    active_effects.retain(|old| old.kind != kind);
                    let duration_ticks = u64::from(seconds) * 20;
                    active_effects.push(ActiveEffect {
                        kind,
                        amplifier,
                        expires_at: now.saturating_add(duration_ticks),
                        next_periodic: now
                            .saturating_add(periodic_effect_interval(kind, amplifier)),
                    });
                    send(
                        s,
                        0x1d,
                        &potion_effect_packet(entity_id, kind, amplifier, duration_ticks as u16),
                    )?;
                }
                as_chat(s, "Effect command applied.")?;
                continue;
            }
            if event.id == ADMIN_ENCHANT_EVENT {
                if event.body.len() != 4 {
                    return Err(bad("invalid internal enchant payload"));
                }
                let id = i16::from_be_bytes(event.body[0..2].try_into().unwrap());
                let level = i16::from_be_bytes(event.body[2..4].try_into().unwrap());
                let mut candidate = inventory.clone();
                if !candidate.command_enchant_held(id, level)? {
                    as_chat(
                        s,
                        "Enchant rejected: incompatible item/enchantment or level.",
                    )?;
                    continue;
                }
                // Save before changing state visible to the client.
                candidate.save(inventory_path.as_path())?;
                *inventory = candidate;
                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                as_chat(s, &format!("Enchanted held item: {id} level {level}."))?;
                continue;
            }
            if event.id == ADMIN_CLEAR_EVENT {
                if event.body.len() != 8 {
                    return Err(bad("invalid internal clear event"));
                }
                let id = i16::from_be_bytes(event.body[0..2].try_into().unwrap());
                let data = i16::from_be_bytes(event.body[2..4].try_into().unwrap());
                let max = i32::from_be_bytes(event.body[4..8].try_into().unwrap());
                if (id != -1 && !items_1710::exists(id)) || data < -1 || !(-1..=4096).contains(&max)
                {
                    return Err(bad("invalid internal clear arguments"));
                }
                let mut next = inventory.clone();
                let (found, removed) =
                    next.clear_matching((id >= 0).then_some(id), (data >= 0).then_some(data), max);
                if removed > 0 {
                    next.save(inventory_path.as_path())?;
                    *inventory = next;
                    send(s, 0x30, &inventory.window_items())?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                }
                as_chat(
                    s,
                    &format!("Clear: found {found} item(s); removed {removed}."),
                )?;
                continue;
            }
            if event.id == ADMIN_GIVE_EVENT {
                if event.body.len() != 5 {
                    return Err(bad("invalid internal give event"));
                }
                let id = i16::from_be_bytes(event.body[0..2].try_into().unwrap());
                let total = event.body[2];
                let damage = i16::from_be_bytes(event.body[3..5].try_into().unwrap());
                if !(1..=64).contains(&total) || !items_1710::valid_damage(id, damage) {
                    return Err(bad("invalid internal give item"));
                }
                // Prepare every stack first; failure leaves the original
                // inventory unchanged. Only the owning session may modify it.
                let mut candidate = inventory.clone();
                let mut remaining = total;
                let mut fits = true;
                while remaining > 0 {
                    let count = remaining.min(items_1710::max_count(id));
                    if candidate
                        .receive_stack(commands::stack(id, count, damage))
                        .is_none()
                    {
                        fits = false;
                        break;
                    }
                    remaining -= count;
                }
                if !fits {
                    as_chat(s, "Give failed: not enough free inventory space.")?;
                    continue;
                }
                candidate.save(inventory_path.as_path())?;
                *inventory = candidate;
                // Client inventory window 0 is authoritative even when another
                // container is open. Opening inventory again shows saved items.
                send(s, 0x30, &inventory.window_items())?;
                as_chat(s, &format!("Received {total} item(s) (ID {id})."))?;
                continue;
            }
            if event.id == ADMIN_KICK_EVENT {
                let reason = std::str::from_utf8(&event.body)
                    .map_err(|_| bad("invalid administrator kick event"))?;
                let mut payload = Vec::new();
                write_string(&json!({"text":reason}).to_string(), &mut payload)?;
                send(s, 0x40, &payload)?;
                return Ok(());
            }
            if event.id == DISPENSER_ARROW_DAMAGE_EVENT {
                if !event.body.is_empty() {
                    return Err(bad("invalid internal arrow damage payload"));
                }
                let tick = clock.ticks();
                if survival
                    && *session_dimension == dimensions::Dimension::Overworld
                    && vitals.health > 0.0
                    && arrow_damage_due(last_arrow_damage_tick, tick)
                {
                    let mut next = *vitals;
                    next.health =
                        dispenser_arrow_health_after_hit(next.health, inventory.armor_points());
                    death_log::record_fatal(
                        &mut fatal_hit,
                        vitals.health,
                        next.health,
                        DeathCause::DispenserArrow,
                    );
                    // The owning session persists health before any client notification.
                    player.save_state_in_dimension(
                        player_path,
                        next,
                        session_dimension.protocol_id() as i32,
                    )?;
                    *vitals = next;
                    last_arrow_damage_tick = Some(tick);
                    send(s, 0x06, &health_packet(*vitals))?;
                    let mut hurt = entity_id.to_be_bytes().to_vec();
                    hurt.push(2); // Protocol 5 Entity Status: hurt animation.
                    hub.broadcast_in_view(
                        *player,
                        Event {
                            id: 0x1a,
                            body: hurt,
                        },
                    );
                }
                continue;
            }
            if matches!(event.id, ADMIN_TELEPORT_EVENT | PEARL_TELEPORT_EVENT) {
                if event.body.len() != 24 {
                    return Err(bad("invalid internal teleport payload"));
                }
                let target = PlayerPosition {
                    x: f64::from_be_bytes(event.body[0..8].try_into().unwrap()),
                    y: f64::from_be_bytes(event.body[8..16].try_into().unwrap()),
                    z: f64::from_be_bytes(event.body[16..24].try_into().unwrap()),
                };
                if !target.is_valid() {
                    return Err(bad("invalid internal teleport coordinates"));
                }
                // Distinguish command teleport from a paid ender-pearl impact:
                // the latter costs 5 health (2.5 hearts), exactly once, in
                // the owning player session before its new location is saved.
                let pearl_impact = event.id == PEARL_TELEPORT_EVENT;
                if pearl_impact && vitals.health <= 0.0 {
                    continue;
                }
                let mut next_vitals = *vitals;
                if pearl_impact {
                    next_vitals.apply_ender_pearl_damage();
                    death_log::record_fatal(
                        &mut fatal_hit,
                        vitals.health,
                        next_vitals.health,
                        DeathCause::EnderPearl,
                    );
                }
                target.save_state_in_dimension(
                    player_path,
                    next_vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                *vitals = next_vitals;
                *player = target;
                location = (target.x, target.y, target.z);
                fall = FallTracker::new(target.y);
                idle_gravity = IdleGravity::new(clock.ticks());
                mining = None;
                eating = None;
                bow_start = None;
                let old_chunks = loaded_chunks.clone();
                sync_chunks(s, world, &mut loaded_chunks, chunk_center(player))?;
                let entering = loaded_chunks.difference(&old_chunks).copied().collect();
                send_visible_signs(s, world, decorations, &entering)?;
                send_hanging_delta(s, hangings, &old_chunks, &loaded_chunks)?;
                send_player_position(s, player, yaw, pitch)?;
                pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                if pearl_impact {
                    send(s, 0x06, &health_packet(*vitals))?;
                }
                hub.move_player(entity_id, *player, yaw, pitch);
                last_movement_broadcast = Instant::now();
                pending_movement_broadcast = None;
                continue;
            }
            if event.id == PISTON_PUSH_EVENT {
                if event.body.len() != 13 {
                    return Err(bad("invalid internal piston push payload"));
                }
                // The owning session computes displacement using its CURRENT
                // player coordinates. Hub's last position is merely a cache
                // and could be stale when the worker's event is delivered.
                if *session_dimension == dimensions::Dimension::Overworld && vitals.health > 0.0 {
                    let base = (
                        i32::from_be_bytes(event.body[0..4].try_into().unwrap()),
                        i32::from_be_bytes(event.body[4..8].try_into().unwrap()),
                        i32::from_be_bytes(event.body[8..12].try_into().unwrap()),
                    );
                    let facing = event.body[12];
                    let next = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        physics::piston_push_candidate(&w, player, base, facing)
                    };
                    if let Some(next) = next {
                        next.save_state_in_dimension(
                            player_path,
                            *vitals,
                            session_dimension.protocol_id() as i32,
                        )?;
                        *player = next;
                        location = (next.x, next.y, next.z);
                        fall = FallTracker::new(next.y);
                        idle_gravity = IdleGravity::new(clock.ticks());
                        let old_chunks = loaded_chunks.clone();
                        sync_chunks(s, world, &mut loaded_chunks, chunk_center(player))?;
                        let entering = loaded_chunks.difference(&old_chunks).copied().collect();
                        send_visible_signs(s, world, decorations, &entering)?;
                        send_hanging_delta(s, hangings, &old_chunks, &loaded_chunks)?;
                        send_player_position(s, player, yaw, pitch)?;
                        pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                        hub.move_player(entity_id, *player, yaw, pitch);
                        last_movement_broadcast = Instant::now();
                        pending_movement_broadcast = None;
                    }
                }
                continue;
            }
            if event.id == CHUNK_RELIGHT_EVENT {
                if event.body.len() == 8 {
                    let cx = i32::from_be_bytes(event.body[0..4].try_into().unwrap());
                    let cz = i32::from_be_bytes(event.body[4..8].try_into().unwrap());
                    if loaded_chunks.contains(&(cx, cz)) {
                        pending_chunk_relights.insert((cx, cz));
                    }
                }
                continue;
            }
            send(s, event.id, &event.body)?;
        }
        // Full chunk resend re-synchronizes both sky and block light; limit
        // each peer to one per 200 ms and drop refreshes for unloaded chunks.
        if last_chunk_relight.elapsed() >= Duration::from_millis(200) {
            if let Some(chunk) = pending_chunk_relights.pop_first() {
                if loaded_chunks.contains(&chunk) {
                    send_chunk(s, world, chunk.0, chunk.1)?;
                }
                last_chunk_relight = Instant::now();
            }
        }
        // Poll the single shared chest revision to synchronize viewers.
        // Do not send a chest's window-id to unrelated players.
        if let Some(pos) = active_chest {
            let guard = chests.lock().map_err(|_| bad("chest lock poisoned"))?;
            if guard.revision() != observed_chest_revision {
                let data = inventory.chest_window_items(
                    active_window,
                    &chest_window_state(&guard, pos, active_chest_partner),
                );
                observed_chest_revision = guard.revision();
                drop(guard);
                send(s, 0x30, &data)?;
            }
        }
        if let Some(pos) = active_brewer {
            let guard = brewers.lock().map_err(|_| bad("brewer lock poisoned"))?;
            let current = guard.get(pos);
            if current != last_brewer_view {
                let changed_slots = current.slots != last_brewer_view.slots;
                last_brewer_view = current;
                drop(guard);
                if changed_slots {
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &current.slots),
                    )?;
                }
                send(s, 0x31, &current.property(active_window))?;
            }
        }
        if let Some(pos) = active_beacon {
            // A second session editing the same beacon must never let this
            // viewer keep a stale GUI: the vanilla 0x35 action-3 tile update
            // carries the stored selection and the pyramid level (GuiBeacon
            // enables effect buttons from Levels), and the payment slot
            // rides the normal window items. The level is recomputed from
            // a value snapshot; the world lock is released before the
            // beacon store lock (world -> storage).
            let level = {
                let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                terrain.beacon_level(pos.0, pos.1, pos.2)
            };
            let current = beacons
                .lock()
                .map_err(|_| bad("beacon lock poisoned"))?
                .get(pos);
            if current != last_beacon_view || level != last_beacon_level {
                let payment_changed = current.payment != last_beacon_view.payment;
                let view_changed = (current.primary, current.secondary)
                    != (last_beacon_view.primary, last_beacon_view.secondary)
                    || level != last_beacon_level;
                last_beacon_view = current;
                last_beacon_level = level;
                if payment_changed {
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &[current.payment]),
                    )?;
                }
                if view_changed {
                    send(
                        s,
                        0x35,
                        &beacon::tile_update(pos, current.primary, current.secondary, level)?,
                    )?;
                }
            }
        }
        if let Some(vehicle) = active_horse {
            // A second session editing the same horse must never let this
            // viewer keep a stale grid: resend whenever the authoritative
            // storage differs from the last view this session was given.
            let current = mobs
                .lock()
                .map_err(|_| bad("mob mutex poisoned"))?
                .horse_window(vehicle, *player)
                .map(|(_, _, slots)| slots);
            if let Some(current) = current {
                if current != last_horse_view {
                    last_horse_view = current.clone();
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &current),
                    )?;
                }
            }
        }
        if let Some(pos) = active_device {
            let guard = devices.lock().map_err(|_| bad("device lock poisoned"))?;
            let current = guard.slots(pos);
            if current != last_device_view {
                last_device_view = current;
                drop(guard);
                send(
                    s,
                    0x30,
                    &inventory.chest_window_items(active_window, &current),
                )?;
            }
        }
        if let Some(pos) = active_hopper {
            let guard = hoppers.lock().map_err(|_| bad("hopper lock poisoned"))?;
            if guard.revision() != observed_hopper_revision {
                let data = inventory.chest_window_items(active_window, &guard.slots(pos));
                observed_hopper_revision = guard.revision();
                drop(guard);
                send(s, 0x30, &data)?;
            }
        }
        if let Some(pos) = active_furnace {
            let guard = furnaces.lock().map_err(|_| bad("furnace lock poisoned"))?;
            let current = guard.get(pos);
            if current != last_furnace_view {
                let contents = (current.slots != last_furnace_view.slots)
                    .then(|| inventory.furnace_window_items(active_window, &current));
                let properties = current.properties(active_window);
                last_furnace_view = current;
                drop(guard);
                if let Some(contents) = contents {
                    send(s, 0x30, &contents)?;
                }
                for property in properties {
                    send(s, 0x31, &property)?;
                }
            }
        }
        if saved_at.elapsed() >= Duration::from_secs(5) {
            player.save_state_in_dimension(
                player_path,
                *vitals,
                session_dimension.protocol_id() as i32,
            )?;
            inventory.save(inventory_path)?;
            saved_at = Instant::now();
        }
        if survival && vitals.health > 0.0 && last_pickup.elapsed() >= Duration::from_millis(200) {
            let mut ground = ground_items
                .lock()
                .map_err(|_| io::Error::other("ground items lock poisoned"))?;
            if let Some((item, (candidate, count, slots))) =
                ground.nearby_ready_with(location, |drop| {
                    let mut next = inventory.clone();
                    next.receive_stack_partial(drop.stack)
                        .map(|(accepted, changed)| (next, accepted, changed))
                })
            {
                if let Some((staged_ground, collected, remainder)) =
                    ground.stage_take_amount(item.id, count)?
                {
                    journal::commit(
                        &world_path.with_extension("pending-txn.json"),
                        &[
                            (ground_path, staged_ground.encoded()?),
                            (inventory_path, candidate.encoded()?),
                        ],
                    )?;
                    *ground = staged_ground;
                    *inventory = candidate;
                    if let Some(remaining) = remainder {
                        // A partial pickup keeps the same ground entity;
                        // update DataWatcher item count instead of
                        // destroying an entity with items still inside it.
                        hub.broadcast(remaining.spawn()[1].clone());
                    } else {
                        for packet in collected.collected(entity_id) {
                            hub.broadcast(packet);
                        }
                    }
                    for slot in slots {
                        send(s, 0x2f, &inventory.set_slot(slot)?)?;
                    }
                    // A grant is sent only after the inventory and ground
                    // item transaction commits successfully.
                    if let Some(key) = Achievements::collected_item_trigger(item.stack.id) {
                        let mut next_achievements = achievements.clone();
                        if let Some(packet) = next_achievements.award(key)? {
                            next_achievements.save(achievements_path)?;
                            *achievements = next_achievements;
                            send(s, packet.id, &packet.body)?;
                        }
                    }
                }
            }
            // Dispenser-fired arrows are projectile entities, not ground items.
            // Hold the projectile lock through the durable inventory write so
            // two sessions cannot collect the same arrow. On process failure
            // after commit, non-persistent projectiles vanish on restart.
            drop(ground);
            if session_dimension.protocol_id() == 0 {
                let mut arrows = throwables
                    .lock()
                    .map_err(|_| bad("throwables mutex poisoned"))?;
                if let Some(arrow_id) = arrows.nearby_embedded_arrow(location) {
                    let mut candidate = inventory.clone();
                    if let Some(slots) = candidate.receive_stack(Stack {
                        id: 262,
                        count: 1,
                        damage: 0,
                        nbt: None,
                    }) {
                        journal::commit(
                            &world_path.with_extension("pending-txn.json"),
                            &[(inventory_path, candidate.encoded()?)],
                        )?;
                        let packets = arrows
                            .take_embedded_arrow(arrow_id, entity_id)
                            .ok_or_else(|| bad("embedded arrow changed during pickup"))?;
                        *inventory = candidate;
                        for packet in packets {
                            hub.broadcast(packet);
                        }
                        for slot in slots {
                            send(s, 0x2f, &inventory.set_slot(slot)?)?;
                        }
                    }
                }
            }
            last_pickup = Instant::now();
        }
        if admission_check.elapsed() >= Duration::from_secs(2) {
            // Reload on a bounded interval: file removal, corruption or revocation
            // causes active sessions to be disconnected (fail closed).
            let allowed = Whitelist::load(whitelist_path).is_ok_and(|list| list.allows(name))
                && administration
                    .banned_identity(name, verified_uuid, peer_ip)
                    .is_ok_and(|reason| reason.is_none());
            if !allowed {
                let mut reason = Vec::new();
                write_string(
                    &json!({"text":"Whitelist access revoked or unavailable"}).to_string(),
                    &mut reason,
                )?;
                send(s, 0x40, &reason)?;
                return Ok(());
            }
            permissions = administration.permission(name)?;
            // #1318: operators appearing for the first time (or being
            // revoked) flip spawn protection within the same refresh tick.
            let refresh_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            spawn_guard = spawn_protection::Policy::resolve(
                spawn_protection,
                administration,
                name,
                verified_uuid,
                root_world_path,
                &refresh_world,
            );
            drop(refresh_world);
            admission_check = Instant::now();
        }
        let now_tick = clock.ticks();
        let boat_mount = boats
            .lock()
            .map_err(|_| bad("boats mutex poisoned"))?
            .rider_position(entity_id);
        let minecart_mount = minecarts
            .lock()
            .map_err(|_| bad("minecarts mutex poisoned"))?
            .rider_position(entity_id);
        let animal_mount = mobs
            .lock()
            .map_err(|_| bad("mob mutex poisoned"))?
            .rider_position(entity_id);
        if let Some(mounted) = minecart_mount.or(boat_mount).or(animal_mount) {
            if mounted.is_valid() && *player != mounted {
                *player = mounted;
                location = (mounted.x, mounted.y, mounted.z);
                fall.reset(mounted.y);
                idle_gravity.observe_client(now_tick);
                sync_chunks(s, world, &mut loaded_chunks, chunk_center(player))?;
                hub.move_player(entity_id, mounted, yaw, pitch);
                last_movement_broadcast = Instant::now();
                pending_movement_broadcast = None;
            }
        }
        // Vanilla integrates mining speed from the environment of each game
        // tick. While a dig is active, feed the player's current airborne/
        // submerged state into the progress accumulator at loop cadence so a
        // penalty only discounts the wall time actually spent in that state
        // (jump-mining, bobbing in water), never the whole dig retroactively.
        if let Some(dig) = mining.as_mut() {
            let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let (submerged, grounded) = mining_environment(&terrain, player);
            drop(terrain);
            dig.accumulate(
                Instant::now(),
                survival::environment_penalty_with_affinity(
                    submerged,
                    grounded,
                    survival::helmet_has_aqua_affinity(inventory.mining_helmet()),
                ),
            );
        }
        if now_tick > last_map_tick && now_tick.is_multiple_of(4) {
            last_map_tick = now_tick;
            if let Some(Stack {
                id: 358, damage, ..
            }) = inventory.held()
            {
                let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                let packet = maps.lock().map_err(|_| bad("map lock poisoned"))?.refresh(
                    map_path,
                    &terrain,
                    damage,
                    (player.x.floor() as i32, player.z.floor() as i32),
                    yaw,
                    now_tick / 4,
                )?;
                if let Some(packet) = packet {
                    send(s, 0x34, &packet)?;
                }
            }
        }
        // XP orbs belong to the world and are collected by proximity, not
        // client claims. Hold the shared Mob lock until the receiver's XP save
        // succeeds; a failed disk write must leave the orb available for retry.
        if survival && vitals.health > 0.0 {
            let collected = mobs
                .lock()
                .map_err(|_| bad("mob mutex poisoned"))?
                .collect_xp_committed(*player, entity_id, |amount| {
                    let mut next = *experience;
                    if !next.grant(amount) {
                        return Err(bad("invalid XP orb grant"));
                    }
                    next.save(experience_path)?;
                    *experience = next;
                    Ok(())
                })?;
            if let Some((_, packets)) = collected {
                send(s, 0x1f, &experience.packet())?;
                for packet in packets {
                    hub.broadcast(packet);
                }
            }
        }
        // Keep the Hub's equipment and mount caches fresh (≤0.5s) so any
        // observer that enters view distance right after a window click, a
        // consume, a durability break or a remote boat break still replays
        // the true state. The diffs send nothing while nothing changed.
        if last_equipment_publish.is_none_or(|published| now_tick.saturating_sub(published) >= 10) {
            hub.set_equipment(entity_id, inventory.equipment());
            hub.set_mount(entity_id, current_mount()?);
            last_equipment_publish = Some(now_tick);
        }
        // The first active session advances the shared mob simulation.
        if vitals.health > 0.0 {
            let participants = hub.participants()?;
            let players = hub.positions()?;
            // Read the rule before taking world/mob locks to preserve lock order.
            let allow_natural_spawning = game_rules
                .lock()
                .map_err(|_| bad("game rules mutex poisoned"))?
                .mob_spawning();
            let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
            creatures.set_natural_spawning(allow_natural_spawning);
            // Tamed wolves follow the player this session authenticates; every
            // active session refreshes its own owner UUID at packet rate.
            creatures.note_owner(&offline_uuid(name), *player);
            // The 1.7.10 sky and /time commands follow the displayed
            // 0..23999 day clock, which is not the server uptime tick.
            let mut updates =
                creatures.tick_at_daytime(now_tick, clock.day_time() as u64, &w, &players);
            // Preserve main's grazing and Group I's leash simulation.
            let mut grazed_blocks = Vec::new();
            for (metadata, at) in creatures.graze(&mut w, world_path, now_tick)? {
                if let Some(packet) = metadata {
                    updates.push(packet);
                }
                grazed_blocks.push(at);
            }
            updates.extend(creatures.advance_leashes(&w, now_tick, &participants));
            // Publish both door halves only after the paired world write
            // commits; all clients observe the same server-owned destruction.
            let broken_doors =
                creatures.break_wooden_doors(&mut w, world_path, now_tick, &players)?;
            let explosions = creatures.take_explosions();
            updates.extend(creatures.queue_explosion_hits(&w, &explosions, &participants));
            let effects = creatures.take_player_effects(entity_id, *player, now_tick);
            if survival {
                updates.extend(effects);
            }
            let incoming =
                creatures.hurt_player_detailed(entity_id, *player, now_tick, vitals.health);
            // Preserve the existing authoritative melee animation synchronization.
            updates.extend(creatures.take_melee_animations());
            let hurt = if survival { incoming.amount } else { 0 };
            let mut drops = creatures.take_drops();
            let mut blast_loot = Vec::new();
            let button_presses = creatures.take_button_presses();
            drop(creatures);
            for (x, y, z) in grazed_blocks.into_iter().chain(broken_doors) {
                hub.broadcast(block_change_event(&w, x, y, z));
            }
            // Arrows borrowed the mob sweep read-only; apply each wooden
            // button they touched now that the session owns the world, and
            // publish the press. The 1200-tick release runs through the
            // same pending_buttons expiry path as a hand press.
            for (x, y, z) in button_presses {
                if w.press_button_by_arrow(world_path, x, y, z)? {
                    hub.broadcast(block_change_event(&w, x, y, z));
                }
            }
            let damage = f32::from(hurt) * (25.0 - f32::from(inventory.armor_points())) / 25.0;
            for explosion in explosions {
                let center = (
                    explosion.position.x.floor() as i32,
                    explosion.position.y.floor() as i32,
                    explosion.position.z.floor() as i32,
                );
                // Save once per blast, not once per destroyed block. Publish
                // no block updates or explosion graphics before durable state.
                let (changed, blast_drops) =
                    w.creeper_blast_and_save(world_path, center, explosion.radius)?;
                for drop in blast_drops {
                    blast_loot.push((drop.stack, drop.pos));
                }
                hub.broadcast_in_view(explosion.position, explosion.packet());
                for (x, y, z) in changed {
                    hub.broadcast_in_view(explosion.position, block_change_event(&w, x, y, z));
                }
            }
            drop(w);
            drops.extend(blast_loot);
            for update in updates {
                hub.broadcast(update);
            }
            if !drops.is_empty() {
                let mut ground = ground_items
                    .lock()
                    .map_err(|_| bad("ground items mutex poisoned"))?;
                for (stack, at) in drops {
                    if ground.is_full() {
                        break;
                    }
                    let item = ground.put(ground_path, stack, at, DropSource::BlockBreak)?;
                    for event in item.spawn() {
                        hub.broadcast(event);
                    }
                }
            }
            if damage > 0.0 {
                // Only armor-blockable Mob/explosion hits wear equipment. Do
                // not charge armor for hunger, falling, or poison. Persist
                // wear before advertising the hit to prevent an equipment
                // rollback from minting durability on reconnect.
                let mut worn = inventory.clone();
                let armor_changed = worn.wear_armor_on_hit(hurt);
                if armor_changed {
                    worn.save(inventory_path)?;
                    *inventory = worn;
                }
                let previous_health = vitals.health;
                vitals.health = (vitals.health - damage.ceil()).max(0.0);
                let cause = match incoming.origin {
                    DamageOrigin::Mob { kind, entity_id } => DeathCause::Mob { kind, entity_id },
                    DamageOrigin::Projectile {
                        kind,
                        shooter_kind,
                        shooter_id,
                    } => DeathCause::Projectile {
                        kind,
                        shooter_kind,
                        shooter_id,
                    },
                    DamageOrigin::Explosion { kind, source_id } => {
                        DeathCause::Explosion { kind, source_id }
                    }
                    DamageOrigin::WitherEffect => DeathCause::WitherEffect,
                    DamageOrigin::Lightning => DeathCause::Lightning,
                    DamageOrigin::Mixed => DeathCause::Mixed,
                    DamageOrigin::Unknown => DeathCause::CombatOrExplosion,
                };
                death_log::record_fatal(&mut fatal_hit, previous_health, vitals.health, cause);
                player.save_state_in_dimension(
                    player_path,
                    *vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                if armor_changed {
                    send(s, 0x30, &inventory.window_items())?;
                }
                send(s, 0x06, &health_packet(*vitals))?;
            }
        }
        // A real 1.7.10 client predicts gravity while sending movement.
        // After six silent server ticks we integrate vertical gravity here.
        // Do not integrate server-side idle gravity while a teleport or
        // collision correction is pending acknowledgement. Ordinary silent
        // airborne clients still fall under the regular 20TPS fallback.
        if survival && vitals.health > 0.0 && pending_teleport.is_none() {
            let gravity_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let simulated = idle_gravity.advance(&gravity_world, player, now_tick);
            let grounded = simulated
                .as_ref()
                .is_some_and(|candidate| physics::supported(&gravity_world, candidate));
            let wet = simulated.as_ref().is_some_and(|candidate| {
                physics::in_water(&gravity_world, candidate)
                    || physics::on_ladder(&gravity_world, candidate)
                    || physics::in_cobweb(&gravity_world, candidate)
            });
            drop(gravity_world);
            if let Some(candidate) = simulated {
                let damage = if wet {
                    fall.reset(candidate.y);
                    0
                } else {
                    fall.update(candidate.y, grounded)
                };
                let landed_distance = fall.take_landing_distance();
                let mut next_vitals = *vitals;
                let previous_health = next_vitals.health;
                next_vitals.health = (next_vitals.health - f32::from(damage)).max(0.0);
                death_log::record_fatal(
                    &mut fatal_hit,
                    previous_health,
                    next_vitals.health,
                    DeathCause::Fall,
                );
                // Save accepted position and HP before sending an update.
                candidate.save_state_in_dimension(
                    player_path,
                    next_vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                *player = candidate;
                *vitals = next_vitals;
                location = (candidate.x, candidate.y, candidate.z);
                if survival && landed_distance >= 1.0 {
                    let (fx, fy, fz) = (
                        candidate.x.floor() as i32,
                        // Same 1/16 support tolerance as the client-path
                        // trample probe: a silent landing on farmland rests
                        // at cell + 0.9375, not on the integer boundary.
                        (candidate.y + physics::GROUND_TOLERANCE).floor() as i32 - 1,
                        candidate.z.floor() as i32,
                    );
                    let mut soil = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    if soil.get(fx, fy, fz) >> 4 == 60
                        && soil.update_and_save(world_path, fx, fy, fz, 3 << 4)?
                    {
                        hub.broadcast(block_change_event(&soil, fx, fy, fz));
                    }
                }
                // Continue simulating silent airborne clients until landing.
                // The position ACK gate is used for rejected client movement,
                // not for each step of continuous server-side gravity.
                send_player_position(s, player, yaw, pitch)?;
                if damage != 0 {
                    send(s, 0x06, &health_packet(*vitals))?;
                }
                // Server-driven gravity changes the real player position
                // even when the look-only packet rate limit has not expired.
                // Keep Hub targeting/collision consumers synchronized.
                if last_movement_broadcast.elapsed() >= Duration::from_millis(50) {
                    hub.move_player(entity_id, *player, yaw, pitch);
                    last_movement_broadcast = Instant::now();
                    pending_movement_broadcast = None;
                } else {
                    hub.record_player_position(entity_id, *player);
                    pending_movement_broadcast = Some((*player, yaw, pitch));
                }
            }
        }
        if survival && now_tick > last_vitals_tick {
            let steps = (now_tick - last_vitals_tick).min(20);
            last_vitals_tick = now_tick;
            let mut next = *vitals;
            let changed = tick_survival_vitals(&mut next, steps, difficulty);
            death_log::record_fatal(
                &mut fatal_hit,
                vitals.health,
                next.health,
                DeathCause::Starvation,
            );
            if changed {
                player.save_state_in_dimension(
                    player_path,
                    next,
                    session_dimension.protocol_id() as i32,
                )?;
                *vitals = next;
                send(s, 0x06, &health_packet(*vitals))?;
            } else {
                *vitals = next;
            }
        }
        if survival && vitals.health > 0.0 && now_tick > last_hazards_tick {
            let mut total = 0.0f32;
            let mut sources = HazardAttribution::None;
            let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let steps = (now_tick - last_hazards_tick).min(4);
            for t in last_hazards_tick + 1..=last_hazards_tick + steps {
                let (damage, source) = hazards.tick_detailed(&w, *player, t, inventory);
                total += damage;
                if damage > 0.0 {
                    sources = sources.combine(source);
                }
            }
            last_hazards_tick = now_tick;
            drop(w);
            if total > 0.0 {
                let previous_health = vitals.health;
                vitals.health = (vitals.health - total).max(0.0);
                let cause = match sources {
                    HazardAttribution::Single(HazardCause::Drowning) => DeathCause::Drowning,
                    HazardAttribution::Single(HazardCause::Suffocation) => DeathCause::Suffocation,
                    HazardAttribution::Single(HazardCause::Lava) => DeathCause::Lava,
                    HazardAttribution::Single(HazardCause::Fire) => DeathCause::Fire,
                    HazardAttribution::Single(HazardCause::Burning) => DeathCause::Burning,
                    HazardAttribution::Single(HazardCause::Void) => DeathCause::Void,
                    HazardAttribution::Mixed => DeathCause::MixedHazards,
                    HazardAttribution::None => DeathCause::Unknown,
                };
                death_log::record_fatal(&mut fatal_hit, previous_health, vitals.health, cause);
                player.save_state_in_dimension(
                    player_path,
                    *vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                send(s, 0x06, &health_packet(*vitals))?;
            }
        }
        // A stationary player continues pressing a plate. Refresh its timer
        // at most every five existing server ticks; do not resave an unchanged
        // analog value or create a second physics/tick scheduler.
        if vitals.health > 0.0 && now_tick.saturating_sub(last_plate_refresh_tick) >= 5 {
            last_plate_refresh_tick = now_tick;
            let (bx, by, bz) = (
                player.x.floor() as i32,
                player.y.floor() as i32 - 1,
                player.z.floor() as i32,
            );
            if world::in_bounds(bx, by, bz) {
                let plate_id = world
                    .lock()
                    .map_err(|_| bad("world mutex poisoned"))?
                    .get(bx, by, bz)
                    >> 4;
                if matches!(plate_id, 70 | 72 | 147 | 148) {
                    let count = 1 + hub
                        .participants()?
                        .into_iter()
                        .filter(|(other_id, at)| {
                            *other_id != entity_id
                                && at.x.floor() as i32 == bx
                                && at.y.floor() as i32 - 1 == by
                                && at.z.floor() as i32 == bz
                        })
                        .count();
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let changed = if matches!(w.get(bx, by, bz) >> 4, 147 | 148) {
                        w.press_weighted_plate(world_path, bx, by, bz, count)?
                    } else {
                        w.press_plate(world_path, bx, by, bz)?
                    };
                    if changed {
                        hub.broadcast(block_change_event(&w, bx, by, bz));
                    }
                }
            }
        }
        // Beacon activation on the existing 20TPS clock: a beacon with an
        // intact pyramid and a clear beam (level >= 1) plus a stored payment
        // activates once, consuming that payment and applying the stored
        // primary effect to this session's player when they stand inside
        // `10 + 10 × level` blocks. The amplifier table is documented in
        // [`beacon`]. One payment buys one bounded burst; the duration is
        // re-applied fresh on every activation.
        if survival
            && vitals.health > 0.0
            && now_tick.saturating_sub(last_beacon_tick) >= beacon::ACTIVATION_TICKS
        {
            last_beacon_tick = now_tick;
            let candidates = beacons
                .lock()
                .map_err(|_| bad("beacon lock poisoned"))?
                .with_payment();
            let mut activations = Vec::new();
            if !candidates.is_empty() {
                let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                for (pos, stored) in candidates {
                    let level = terrain.beacon_level(pos.0, pos.1, pos.2);
                    if beacon::activation_effect(stored.primary, level).is_some()
                        && beacon::in_range(pos, level, (player.x, player.y, player.z))
                    {
                        activations.push((pos, stored, level));
                    }
                }
            }
            for (pos, stored, level) in activations {
                let mut storage = beacons.lock().map_err(|_| bad("beacon lock poisoned"))?;
                let mut spent = stored;
                spent.payment = None;
                let staged = storage.staged_update(pos, spent)?;
                journal::commit(
                    &world_path.with_extension("pending-txn.json"),
                    &[(beacon_path, staged.encoded()?)],
                )?;
                *storage = staged;
                drop(storage);
                // activation_effect above guarantees this selection resolves.
                if let Some((kind, amplifier)) = beacon::activation_effect(stored.primary, level) {
                    active_effects.retain(|effect| effect.kind != kind);
                    active_effects.push(ActiveEffect {
                        kind,
                        amplifier,
                        expires_at: now_tick
                            .saturating_add(u64::from(beacon::EFFECT_DURATION_TICKS)),
                        next_periodic: now_tick
                            .saturating_add(periodic_effect_interval(kind, amplifier)),
                    });
                    send(
                        s,
                        0x1d,
                        &potion_effect_packet(
                            entity_id,
                            kind,
                            amplifier,
                            beacon::EFFECT_DURATION_TICKS,
                        ),
                    )?;
                }
            }
        }
        // A food right-click starts a 32 tick use animation. The server owns
        // completion, selection, consumption, and the resulting food values.
        if survival && vitals.health > 0.0 && now_tick > last_effect_tick {
            last_effect_tick = now_tick;
            let old_health = vitals.health;
            let old_food = vitals.food;
            let old_saturation = vitals.saturation;
            let old_exhaustion = vitals.exhaustion;
            for effect in &mut active_effects {
                if effect.kind == 17 && now_tick < effect.expires_at {
                    vitals.apply_hunger_effect_tick(effect.amplifier);
                }
                if now_tick >= effect.next_periodic && now_tick < effect.expires_at {
                    // Periodic heal/damage rules live in Vitals: regen heals,
                    // poison floors at 1 HP, wither is lethal.
                    vitals.apply_periodic(effect.kind, effect.amplifier);
                    effect.next_periodic = now_tick
                        .saturating_add(periodic_effect_interval(effect.kind, effect.amplifier));
                }
            }
            for effect in &active_effects {
                if now_tick >= effect.expires_at {
                    let mut removed = entity_id.to_be_bytes().to_vec();
                    removed.push(effect.kind);
                    send(s, 0x1e, &removed)?;
                }
            }
            active_effects.retain(|effect| now_tick < effect.expires_at);
            let visible_changed = vitals.health != old_health
                || vitals.food != old_food
                || vitals.saturation != old_saturation;
            // Persist hidden exhaustion at most once per second to avoid
            // 20 sync writes/sec/player while a Hunger effect is active.
            if visible_changed
                || (vitals.exhaustion != old_exhaustion && now_tick.is_multiple_of(20))
            {
                player.save_state_in_dimension(
                    player_path,
                    *vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                if visible_changed {
                    send(s, 0x06, &health_packet(*vitals))?;
                }
            }
        }
        // Food and drink consumption both finish after 32 server ticks.
        if survival && vitals.health > 0.0 {
            let completed = finish_pending_meal(&mut eating, now_tick);
            if let Some(stack) = completed {
                if inventory.held() == Some(stack) && stack.id == 373 {
                    if let Some((kind, amplifier, duration)) = brewing::effect(stack) {
                        let mut remaining = inventory.clone();
                        if remaining.consume_held()
                            && remaining
                                .receive_stack(Stack {
                                    id: 374,
                                    count: 1,
                                    damage: 0,
                                    nbt: None,
                                })
                                .is_some()
                        {
                            // Instant healing/harming and the bottle debit must
                            // survive a crash together. Timed effects remain a
                            // separate follow-up requiring persisted effect state.
                            let mut after = *vitals;
                            if kind == 6 {
                                after.health =
                                    (after.health + 4.0 * f32::from(amplifier + 1)).min(20.0);
                            } else if kind == 7 {
                                after.health =
                                    (after.health - 6.0 * f32::from(amplifier + 1)).max(0.0);
                            }
                            commit_food_consumption(
                                FoodSave {
                                    world_path,
                                    player_path,
                                    inventory_path,
                                    player,
                                    dimension: session_dimension.protocol_id() as i32,
                                },
                                inventory,
                                vitals,
                                remaining,
                                after,
                            )?;
                            if kind != 6 && kind != 7 {
                                active_effects.retain(|effect| effect.kind != kind);
                                active_effects.push(ActiveEffect {
                                    kind,
                                    amplifier,
                                    expires_at: now_tick + u64::from(duration),
                                    next_periodic: now_tick
                                        .saturating_add(periodic_effect_interval(kind, amplifier)),
                                });
                            }
                            send(s, 0x30, &inventory.window_items())?;
                            send(s, 0x06, &health_packet(*vitals))?;
                            send(
                                s,
                                0x1d,
                                &potion_effect_packet(entity_id, kind, amplifier, duration),
                            )?;
                        }
                    }
                } else if inventory.held() == Some(stack) && stack.id == 335 {
                    // In 1.7.10 drinking milk clears all effects even when
                    // the player is at full hunger. Charge the milk and
                    // return one empty bucket before removing any effects.
                    let mut remaining = inventory.clone();
                    if remaining.consume_held()
                        && remaining
                            .receive_stack(Stack {
                                id: 325,
                                count: 1,
                                damage: 0,
                                nbt: None,
                            })
                            .is_some()
                    {
                        remaining.save(inventory_path)?;
                        *inventory = remaining;
                        for effect in active_effects.drain(..) {
                            let mut removed = entity_id.to_be_bytes().to_vec();
                            removed.push(effect.kind);
                            send(s, 0x1e, &removed)?;
                        }
                        send(s, 0x30, &inventory.window_items())?;
                        send(s, 0x2f, &inventory.cursor_packet())?;
                    }
                } else if inventory.held() == Some(stack) && vitals.can_eat(stack) {
                    let mut remaining = inventory.clone();
                    if remaining.consume_held() {
                        let mut after = *vitals;
                        if after.eat(stack) {
                            // Mushroom stew is a nonstackable bowl meal in
                            // Java 1.7.10. Reserve the returned bowl in the
                            // same staged inventory BEFORE persisting the
                            // debit, otherwise a full bag could erase it.
                            let container_returned = stack.id != 282
                                || remaining
                                    .receive_stack(Stack {
                                        id: 281,
                                        count: 1,
                                        damage: 0,
                                        nbt: None,
                                    })
                                    .is_some();
                            if container_returned {
                                // Food debit, returned bowl and Health/Food NBT
                                // must commit in one durable redo generation.
                                commit_food_consumption(
                                    FoodSave {
                                        world_path,
                                        player_path,
                                        inventory_path,
                                        player,
                                        dimension: session_dimension.protocol_id() as i32,
                                    },
                                    inventory,
                                    vitals,
                                    remaining,
                                    after,
                                )?;
                                for effect in vitals::food_side_effects(
                                    stack,
                                    food_effect_roll(now_tick, entity_id),
                                ) {
                                    let expires_at =
                                        now_tick.saturating_add(u64::from(effect.duration_ticks));
                                    // Weaker/shorter food effects cannot erase an
                                    // existing stronger or longer potion effect.
                                    let replace = active_effects
                                        .iter()
                                        .find(|old| old.kind == effect.kind)
                                        .is_none_or(|old| {
                                            effect.amplifier > old.amplifier
                                                || (effect.amplifier == old.amplifier
                                                    && expires_at > old.expires_at)
                                        });
                                    if replace {
                                        active_effects.retain(|old| old.kind != effect.kind);
                                        active_effects.push(ActiveEffect {
                                            kind: effect.kind,
                                            amplifier: effect.amplifier,
                                            expires_at,
                                            next_periodic: now_tick.saturating_add(
                                                periodic_effect_interval(
                                                    effect.kind,
                                                    effect.amplifier,
                                                ),
                                            ),
                                        });
                                        send(
                                            s,
                                            0x1d,
                                            &potion_effect_packet(
                                                entity_id,
                                                effect.kind,
                                                effect.amplifier,
                                                effect.duration_ticks,
                                            ),
                                        )?;
                                    }
                                }
                                if stack.id == 282 {
                                    send(s, 0x30, &inventory.window_items())?;
                                } else {
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                }
                                send(s, 0x06, &health_packet(*vitals))?;
                            }
                        }
                    }
                }
            }
        }
        if survival && vitals.health <= 0.0 {
            hub.leave_bed(entity_id);
            eating = None;
            let newly_dead = !death_recorded;
            let death_record = if newly_dead {
                Some(DeathRecord {
                    player: name,
                    hit: fatal_hit.take(),
                    position: *player,
                    dimension: session_dimension.protocol_id() as i32,
                    tick: now_tick,
                })
            } else {
                None
            };
            // Audit the fatal event before either scoreboard saving or the
            // item-drop redo transaction can fail and close the session.
            if let Some(record) = death_record.as_ref() {
                let event_id = format!("d2-{:032x}", rand::random::<u128>());
                println!("{} event_id={event_id}", record.console_summary());
                if let Err(error) = record.append_with_event_id(world_path, &event_id) {
                    // Diagnostic I/O is deliberately nonfatal for gameplay.
                    eprintln!("DEATH LOG WRITE ERROR event_id={event_id}: {error}");
                }
            }
            if newly_dead {
                // A death is counted exactly once in this session. Save the
                // scoreboard before broadcasting its new values or death chat.
                // A crash-safe multi-file transaction remains future work.
                let changes = {
                    let mut board = scoreboard
                        .lock()
                        .map_err(|_| bad("scoreboard lock poisoned"))?;
                    let mut candidate = board.clone();
                    let changes = candidate.record_death(name)?;
                    candidate.save(scoreboard_path)?;
                    *board = candidate;
                    changes
                };
                for change in changes {
                    hub.broadcast(change);
                }
                death_recorded = true;
            }
            let (keep_inventory, show_death_messages) = {
                let rules = game_rules
                    .lock()
                    .map_err(|_| bad("game rules mutex poisoned"))?;
                (rules.keep_inventory(), rules.show_death_messages())
            };
            if show_death_messages {
                if let Some(record) = death_record.as_ref() {
                    hub.broadcast(chat_event(&record.chat_message())?);
                }
            }
            if !keep_inventory {
                commit_death_drops(
                    inventory,
                    inventory_path,
                    ground_items,
                    ground_path,
                    world_path,
                    hub,
                    location,
                )?;
            }
            if hardcore {
                // Persist the dead state before ending the connection. Future
                // logins reject this player even after server restart.
                player.save_state_in_dimension(
                    player_path,
                    *vitals,
                    session_dimension.protocol_id() as i32,
                )?;
                return Ok(());
            }
        }
        if now_tick.saturating_sub(last_time_tick) >= 20 {
            let mut time = Vec::with_capacity(16);
            time.extend_from_slice(&(now_tick as i64).to_be_bytes());
            time.extend_from_slice(&clock.day_time().to_be_bytes());
            send(s, 0x03, &time)?;
            last_time_tick = now_tick;
        }
        let now = Instant::now();
        if keepalive_challenge_due(pending_ping, ping_time, now) {
            ping_id = ping_id.wrapping_add(1);
            // ID 0 is emitted unsolicited by the vanilla terrain-loading GUI,
            // so never use it as an actual server-issued heartbeat challenge.
            if ping_id == 0 {
                ping_id = 1;
            }
            send(s, 0, &ping_id.to_be_bytes())?;
            pending_ping = Some(ping_id);
            ping_time = Instant::now();
            if trace_keepalive {
                eprintln!("keepalive trace: sent challenge id={ping_id}");
            }
        }
        if keepalive_challenge_expired(pending_ping, ping_time, Instant::now()) {
            if trace_keepalive {
                eprintln!(
                    "keepalive trace: timeout pending={pending_ping:?} since_last_pong={}ms since_last_ping={}ms",
                    pong_time.elapsed().as_millis(),
                    ping_time.elapsed().as_millis()
                );
                eprintln!(
                    "keepalive trace: last_client_packet_id={last_client_packet_id:?} age={}ms",
                    last_client_packet_at.elapsed().as_millis()
                );
            }
            return Err(bad("keepalive timeout"));
        }
        // A quiet client still reaches this point after each receive timeout.
        // Flush its last accepted pose without waiting for another movement
        // packet, while preserving the normal 50 ms fanout interval.
        if last_movement_broadcast.elapsed() >= Duration::from_millis(50) {
            if let Some((position, accepted_yaw, accepted_pitch)) =
                pending_movement_broadcast.take()
            {
                hub.move_player(entity_id, position, accepted_yaw, accepted_pitch);
                last_movement_broadcast = Instant::now();
            }
        }
        let data = match packet_reader.poll(s) {
            Ok(Some(packet)) => packet,
            Ok(None) => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => {
                if e.kind() == ErrorKind::InvalidData {
                    packet_stats::GLOBAL.rejected(packet_stats::Reject::MalformedFrame);
                }
                return Err(e);
            }
        };
        let mut input = Input(&data);
        let id = match input.varint() {
            Ok(id) => id,
            Err(error) => {
                if error.kind() == ErrorKind::InvalidData {
                    packet_stats::GLOBAL.rejected(packet_stats::Reject::MalformedFrame);
                }
                return Err(error);
            }
        };
        packet_stats::GLOBAL.record(
            packet_stats::Direction::Inbound,
            i64::from(id),
            packet_stats::frame_wire_len(data.len()),
        );
        if trace_keepalive {
            last_client_packet_at = Instant::now();
            last_client_packet_id = Some(id);
        }
        // Dead players cannot attack Mobs, mutate inventory, or act in the
        // world before a Protocol 5 Client Status respawn request succeeds.
        // KeepAlive, chat, transaction acknowledgement and respawn still work.
        if survival && vitals.health <= 0.0 && blocked_while_dead(id) {
            continue;
        }
        // Before C04/C06 confirms the authoritative destination, ignore
        // every location-sensitive action from the old client view.
        if pending_teleport.is_some() && TeleportGate::blocks_world_action(id) {
            if id == 7 {
                // A client may have already predicted an instant block break
                // from the stale position. Never mutate while S08 is pending,
                // but send the authoritative block back to clear ghost blocks.
                let action = input.i8()?;
                let x = input.i32()?;
                let y = input.u8()? as i32;
                let z = input.i32()?;
                input.i8()?;
                input.finish()?;
                if matches!(action, 0..=2) && world::in_bounds(x, y, z) && near(location, x, y, z) {
                    let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let event = block_change_event(&state, x, y, z);
                    send(s, event.id, &event.body)?;
                }
                if trace_mining {
                    eprintln!("mining trace: packet ignored while position correction is pending; server={player:?}");
                }
            }
            mining = None;
            continue;
        }
        match id {
            20 => {
                // Protocol 5 C14 Tab Complete is one string. Reply with
                // S3A's VarInt count and last-token replacement strings.
                // Completion never executes a command or grants OP access.
                let query = input.string(command_completion::MAX_REQUEST_CHARS)?;
                input.finish()?;
                let level = administration.operator_level(name, verified_uuid)?;
                let online_names = hub.names()?;
                let suggestions = command_completion::complete(&query, level, &online_names);
                send(s, 0x3a, &command_completion::response_packet(&suggestions)?)?;
            }
            18 => {
                // Protocol 5 C12: Int X, Short Y, Int Z, four Strings.
                // Reject unsolicited edits; only the placing player gets S36.
                let pos = (input.i32()?, input.i16()? as i32, input.i32()?);
                let lines = [
                    input.string(15)?,
                    input.string(15)?,
                    input.string(15)?,
                    input.string(15)?,
                ];
                input.finish()?;
                if pending_sign.take() == Some(pos)
                    && world::in_bounds(pos.0, pos.1, pos.2)
                    && near(location, pos.0, pos.1, pos.2)
                {
                    let sign_block = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(pos.0, pos.1, pos.2)
                        >> 4;
                    if matches!(sign_block, 63 | 68) {
                        decorations
                            .lock()
                            .map_err(|_| bad("decorations lock poisoned"))?
                            .set_sign(decoration_path, pos, lines.clone())?;
                        hub.broadcast(Event {
                            id: 0x33,
                            body: decorations::sign_packet(pos, &lines)?,
                        });
                    }
                }
            }
            2 => {
                if !permissions.interact {
                    continue;
                }
                // Minecraft Java 1.7.10 C02 Use Entity: target Int, action Byte.
                // Interact-at (action 2) also carries three Float coordinates.
                let target_id = input.i32()?;
                let action = input.i8()?;
                if action == 2 {
                    input.f32()?;
                    input.f32()?;
                    input.f32()?;
                }
                input.finish()?;
                // Frame/painting IDs are disjoint from mobs. Server owns all
                // insertions, rotations, destruction and resulting item drops.
                let mut hanging_state =
                    hangings.lock().map_err(|_| bad("hanging lock poisoned"))?;
                if let Some(entity) = hanging_state.get(target_id).cloned() {
                    let at = (
                        player.x.floor() as i32,
                        player.y.floor() as i32,
                        player.z.floor() as i32,
                    );
                    if !entity.near(at) {
                        continue;
                    }
                    if action == 1 {
                        if let Some((next, removed)) = hanging_state.stage_remove(target_id)? {
                            if survival {
                                let drops = removed.drops();
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| bad("ground items lock poisoned"))?;
                                if !ground.has_capacity_for(drops.len()) {
                                    continue;
                                }
                                let (staged_ground, spawned) = ground.stage_put_many(
                                    &drops,
                                    removed.drop_position(),
                                    DropSource::BlockBreak,
                                )?;
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (hanging_path, next.encoded()?),
                                        (ground_path, staged_ground.encoded()?),
                                    ],
                                )?;
                                *ground = staged_ground;
                                *hanging_state = next;
                                hub.broadcast(removed.destroy());
                                for dropped in spawned {
                                    for event in dropped.spawn() {
                                        hub.broadcast(event);
                                    }
                                }
                            } else {
                                next.save(hanging_path)?;
                                *hanging_state = next;
                                hub.broadcast(removed.destroy());
                            }
                        }
                    } else if action == 0 && entity.is_frame() {
                        if let Some((next, debit, event)) =
                            hanging_state.stage_frame_use(target_id, inventory.held())?
                        {
                            if debit && survival {
                                let mut candidate = inventory.clone();
                                if candidate.consume_held() {
                                    journal::commit(
                                        &world_path.with_extension("pending-txn.json"),
                                        &[
                                            (inventory_path, candidate.encoded()?),
                                            (hanging_path, next.encoded()?),
                                        ],
                                    )?;
                                    *inventory = candidate;
                                    *hanging_state = next;
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                    hub.broadcast(event);
                                }
                            } else {
                                next.save(hanging_path)?;
                                *hanging_state = next;
                                hub.broadcast(event);
                            }
                        }
                    }
                    continue;
                }
                drop(hanging_state);
                if vitals.health > 0.0 && action == 0 {
                    if minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?
                        .cart_for(entity_id)
                        .is_some()
                    {
                        continue;
                    }
                    let already_riding = boats
                        .lock()
                        .map_err(|_| bad("boats mutex poisoned"))?
                        .boat_for(entity_id)
                        .is_some()
                        || mobs
                            .lock()
                            .map_err(|_| bad("mob mutex poisoned"))?
                            .is_riding(entity_id);
                    // A chest minecart opens its 27-slot container instead of
                    // accepting a rider (Java 1.7.10 EntityMinecartChest).
                    // The guard must drop before the body re-locks, so the
                    // pre-check is bound to a value first.
                    let cart_container = minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?
                        .slots(target_id);
                    if let Some(slots) = cart_container {
                        let reachable = minecarts
                            .lock()
                            .map_err(|_| bad("minecarts mutex poisoned"))?
                            .cart_position(target_id)
                            .is_some_and(|at| {
                                near(
                                    location,
                                    at.x.floor() as i32,
                                    at.y.floor() as i32,
                                    at.z.floor() as i32,
                                )
                            });
                        if reachable {
                            active_window = next_window;
                            next_window = if next_window >= 100 {
                                1
                            } else {
                                next_window + 1
                            };
                            active_cart = Some(target_id);
                            active_chest = None;
                            active_chest_partner = None;
                            active_ender_chest = None;
                            active_furnace = None;
                            active_hopper = None;
                            active_device = None;
                            active_brewer = None;
                            active_beacon = None;
                            active_anvil = None;
                            active_enchant = None;
                            active_horse = None;
                            let opened = window_open::encode(
                                active_window,
                                WindowKind::Chest,
                                "Minecart with Chest",
                                27,
                            )?;
                            send(s, 0x2d, &opened)?;
                            send(
                                s,
                                0x30,
                                &inventory.chest_window_items(active_window, &slots),
                            )?;
                            send(s, 0x2f, &inventory.cursor_packet())?;
                        }
                        continue;
                    }
                    if !already_riding {
                        if let Some(attach) = minecarts
                            .lock()
                            .map_err(|_| bad("minecarts mutex poisoned"))?
                            .mount(target_id, entity_id, *player)
                        {
                            hub.broadcast(attach);
                            hub.set_mount(entity_id, Some(target_id));
                            continue;
                        }
                    }
                    if let Some(attach) = boats
                        .lock()
                        .map_err(|_| bad("boats mutex poisoned"))?
                        .mount(target_id, entity_id, *player)
                    {
                        hub.broadcast(attach);
                        hub.set_mount(entity_id, Some(target_id));
                        continue;
                    }
                    let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                    // Feeding works in both modes; Creative gets the effect
                    // without consuming the selected food item.
                    let mut candidate = inventory.clone();
                    let can_pay = !survival || candidate.consume_held();
                    if can_pay {
                        if let Some(events) =
                            creatures.feed(target_id, *player, inventory.held(), now_tick)
                        {
                            if survival {
                                candidate.save(inventory_path)?;
                                *inventory = candidate;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                            }
                            for event in events {
                                hub.broadcast(event);
                            }
                            continue;
                        }
                    }
                    // Java 1.7.10 EntityWolf/EntityOcelot: a bone tames a wolf
                    // and fish tames an ocelot, binding it to the player's
                    // offline UUID; the owner's interaction then toggles
                    // sitting. Both work in Creative; the item is only debited
                    // in Survival from the real held slot.
                    if inventory
                        .held()
                        .is_some_and(|item| creatures.can_tame_with(target_id, item.id))
                    {
                        let mut candidate = inventory.clone();
                        let can_pay = !survival || candidate.consume_held();
                        if can_pay {
                            if let Some(events) = creatures.tame(target_id, &offline_uuid(name)) {
                                if survival {
                                    candidate.save(inventory_path)?;
                                    *inventory = candidate;
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                }
                                for event in events {
                                    hub.broadcast(event);
                                }
                                continue;
                            }
                        }
                    }
                    if let Some(event) = creatures.pet_sit_toggle(target_id, &offline_uuid(name)) {
                        hub.broadcast(event);
                        continue;
                    }
                    // Java 1.7.10 EntityVillager: right-click opens the
                    // numeric Villager window (type 6, three display slots)
                    // and the server answers with the trade list as the
                    // 0x3F custom payload MC|TrList. Trading works in both
                    // game modes, so this precedes the Creative gate on
                    // item-consuming animal interactions. The snapshot binds
                    // to a value, so no borrow of the registry guard escapes
                    // into this body.
                    if let Some((profession, uses, _)) =
                        creatures.merchant_snapshot(target_id, *player)
                    {
                        active_window = next_window;
                        next_window = if next_window >= 100 {
                            1
                        } else {
                            next_window + 1
                        };
                        active_merchant = Some(target_id);
                        merchant_offer = None;
                        active_chest = None;
                        active_chest_partner = None;
                        active_cart = None;
                        active_ender_chest = None;
                        active_furnace = None;
                        active_hopper = None;
                        active_device = None;
                        active_brewer = None;
                        active_beacon = None;
                        active_anvil = None;
                        active_enchant = None;
                        active_horse = None;
                        let opened = window_open::encode(
                            active_window,
                            WindowKind::Villager,
                            "Villager",
                            3,
                        )?;
                        send(s, 0x2d, &opened)?;
                        send(
                            s,
                            0x30,
                            &inventory.chest_window_items(active_window, &[None, None, None]),
                        )?;
                        send(s, 0x2f, &inventory.cursor_packet())?;
                        send(
                            s,
                            0x3f,
                            &villager_trades::encode_tr_list(active_window, &uses, profession),
                        )?;
                        continue;
                    }
                    // A chested donkey or mule can never be ridden (1.7.10
                    // keeps saddle and chest mutually exclusive), so its
                    // empty-hand right-click opens the storage window instead
                    // — the closest Protocol 5 signal to vanilla's
                    // sneak-interact. Riders additionally use C0B action 4.
                    if inventory.held().is_none() {
                        let view = creatures
                            .horse_window(target_id, *player)
                            .filter(|(_, has_chest, _)| *has_chest);
                        if let Some((_variant, _chested, slots)) = view {
                            active_window = next_window;
                            next_window = if next_window >= 100 {
                                1
                            } else {
                                next_window + 1
                            };
                            active_horse = Some(target_id);
                            active_chest = None;
                            active_chest_partner = None;
                            active_ender_chest = None;
                            active_cart = None;
                            active_furnace = None;
                            active_hopper = None;
                            active_device = None;
                            active_brewer = None;
                            active_beacon = None;
                            active_anvil = None;
                            active_enchant = None;
                            last_horse_view = slots;
                            let opened = window_open::encode_horse(
                                active_window,
                                "Horse",
                                last_horse_view.len() as u8,
                                target_id,
                            )?;
                            send(s, 0x2d, &opened)?;
                            send(
                                s,
                                0x30,
                                &inventory.chest_window_items(active_window, &last_horse_view),
                            )?;
                            send(s, 0x2f, &inventory.cursor_packet())?;
                            continue;
                        }
                    }
                    // Other animal interactions debit items or wear tools,
                    // and remain unavailable in Creative.
                    if !survival {
                        continue;
                    }
                    // Leashes and saddles must debit a real held item before
                    // changing the shared entity. Never trust the client slot.
                    if inventory.held().is_some_and(|item| item.id == 420)
                        && creatures.can_leash(target_id, entity_id, *player)
                    {
                        let mut candidate = inventory.clone();
                        if candidate.consume_held() {
                            candidate.save(inventory_path)?;
                            if let Some(event) = creatures.leash(target_id, entity_id, *player) {
                                *inventory = candidate;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                hub.broadcast(event);
                            }
                        }
                        continue;
                    }
                    if inventory.held().is_some_and(|item| item.id == 329)
                        && creatures.can_saddle(target_id, *player)
                    {
                        let mut candidate = inventory.clone();
                        if candidate.consume_held() {
                            candidate.save(inventory_path)?;
                            if let Some(event) = creatures.saddle(target_id, *player) {
                                *inventory = candidate;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                hub.broadcast(event);
                            }
                        }
                        continue;
                    }
                    // 1.7.10 EntityHorse: a chest onto a tamed donkey or mule
                    // permanently attaches the 15-slot chest region. The same
                    // debit-before-mutate discipline as the saddle applies.
                    if inventory.held().is_some_and(|item| item.id == 54)
                        && creatures.can_chest(target_id, 54, *player)
                    {
                        let mut candidate = inventory.clone();
                        if candidate.consume_held() {
                            candidate.save(inventory_path)?;
                            if let Some(event) = creatures.equip_chest(target_id, 54, *player) {
                                *inventory = candidate;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                hub.broadcast(event);
                            }
                        }
                        continue;
                    }
                    if boats
                        .lock()
                        .map_err(|_| bad("boats mutex poisoned"))?
                        .boat_for(entity_id)
                        .is_none()
                    {
                        if let Some(events) = creatures.use_mount(target_id, entity_id, *player) {
                            for event in events {
                                hub.broadcast(event);
                            }
                            hub.set_mount(entity_id, Some(target_id));
                            continue;
                        }
                    }
                    // Protocol 5 Use Entity: adult cow + held empty bucket.
                    // Inventory is cloned, exchanged and persisted before the
                    // authoritative window refresh. On a full inventory, the
                    // action has no effect and cannot consume a bucket.
                    if creatures.can_milk(target_id, *player, inventory.held()) {
                        let mut candidate = inventory.clone();
                        if candidate.fill_milk_bucket() {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                            send(s, 0x30, &inventory.window_items())?;
                        }
                        continue;
                    }
                    // Protocol 5 Use Entity: adult mooshroom + held bowl
                    // (281). 1.7.10 EntityMooshroom#interact swaps in
                    // mushroom stew (282); `exchange_one_held` is the same
                    // atomic bowl-for-stew rule as the bucket milk path, so
                    // a stacked bowl is never consumed on a full inventory.
                    if creatures.can_mushroom_stew(target_id, *player, inventory.held()) {
                        let mut candidate = inventory.clone();
                        if candidate.exchange_one_held(Stack {
                            id: 282,
                            count: 1,
                            damage: 0,
                            nbt: None,
                        }) {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                            send(s, 0x30, &inventory.window_items())?;
                        }
                        continue;
                    }
                    // Shears, a sheep's shared metadata, inventory durability and
                    // spawned wool are all decided by the server.
                    if inventory.held().is_some_and(|item| item.id == 359) {
                        if let Some((wool, event)) =
                            creatures.shear(target_id, *player, inventory.held())
                        {
                            let mut next_inventory = inventory.clone();
                            if next_inventory.wear_held_tool() {
                                next_inventory.save(inventory_path)?;
                                *inventory = next_inventory;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| bad("ground items mutex poisoned"))?;
                                if !ground.is_full() {
                                    let at = (
                                        player.x.floor() as i32,
                                        player.y.floor() as i32,
                                        player.z.floor() as i32,
                                    );
                                    let dropped = ground.put(
                                        ground_path,
                                        wool,
                                        at,
                                        DropSource::BlockBreak,
                                    )?;
                                    for packet in dropped.spawn() {
                                        hub.broadcast(packet);
                                    }
                                }
                                hub.broadcast(event);
                            }
                            continue;
                        }
                        // Protocol 5 Use Entity: adult mooshroom + shears.
                        // 1.7.10 EntityMooshroom#interact kills the
                        // mooshroom, places a fresh cow with the same
                        // health at the same spot, and pops five red
                        // mushrooms (block item 40). The mob swap is
                        // persisted before broadcast, mirroring the
                        // lightning pig conversion.
                        if let Some((events, mushrooms)) =
                            creatures.shear_mooshroom(target_id, *player, inventory.held())
                        {
                            let mut next_inventory = inventory.clone();
                            if next_inventory.wear_held_tool() {
                                next_inventory.save(inventory_path)?;
                                *inventory = next_inventory;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                let guard =
                                    world.lock().map_err(|_| bad("world mutex poisoned"))?;
                                creatures.save(&guard)?;
                                for event in events {
                                    hub.broadcast(event);
                                }
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| bad("ground items mutex poisoned"))?;
                                let at = (
                                    player.x.floor() as i32,
                                    player.y.floor() as i32,
                                    player.z.floor() as i32,
                                );
                                for mushroom in mushrooms {
                                    if !ground.is_full() {
                                        break;
                                    }
                                    let dropped = ground.put(
                                        ground_path,
                                        mushroom,
                                        at,
                                        DropSource::BlockBreak,
                                    )?;
                                    for packet in dropped.spawn() {
                                        hub.broadcast(packet);
                                    }
                                }
                            }
                            continue;
                        }
                    }
                }
                if vitals.health > 0.0 && action == 1 {
                    let boat_break = {
                        let mut boats = boats.lock().map_err(|_| bad("boats mutex poisoned"))?;
                        let mut staged = boats.clone();
                        if let Some((events, position)) = staged.break_boat(target_id, *player) {
                            let boat_file = Boats::location(world_path);
                            let journal_path = world_path.with_extension("pending-txn.json");
                            let dropped = if survival {
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| bad("ground items mutex poisoned"))?;
                                if !ground.has_capacity_for(1) {
                                    None
                                } else {
                                    let at = (
                                        position.x.floor() as i32,
                                        position.y.floor() as i32,
                                        position.z.floor() as i32,
                                    );
                                    let (staged_ground, spawned) = ground.stage_put_many(
                                        &[Stack {
                                            id: 333,
                                            count: 1,
                                            damage: 0,
                                            nbt: None,
                                        }],
                                        at,
                                        DropSource::BlockBreak,
                                    )?;
                                    journal::commit(
                                        &journal_path,
                                        &[
                                            (boat_file.as_path(), staged.encoded()?),
                                            (ground_path, staged_ground.encoded()?),
                                        ],
                                    )?;
                                    *ground = staged_ground;
                                    Some(spawned)
                                }
                            } else {
                                journal::commit(
                                    &journal_path,
                                    &[(boat_file.as_path(), staged.encoded()?)],
                                )?;
                                Some(Vec::new())
                            };
                            if let Some(dropped) = dropped {
                                *boats = staged;
                                Some((events, dropped))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    if let Some((events, dropped)) = boat_break {
                        for event in events {
                            hub.broadcast(event);
                        }
                        for item in dropped {
                            for event in item.spawn() {
                                hub.broadcast(event);
                            }
                        }
                        continue;
                    }
                    // Attack also breaks a minecart within reach. Survival
                    // yields the cart item plus chest contents; Creative only
                    // destroys the entity. One journal transaction covers the
                    // cart sidecar and the ground pool, mirroring boats.
                    let cart_break = {
                        let mut carts = minecarts
                            .lock()
                            .map_err(|_| bad("minecarts mutex poisoned"))?;
                        let mut staged = carts.clone();
                        if let Some((events, position, drops)) =
                            staged.break_cart(target_id, *player)
                        {
                            let cart_file = Minecarts::location(world_path);
                            let journal_path = world_path.with_extension("pending-txn.json");
                            let dropped = if survival && !drops.is_empty() {
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| bad("ground items mutex poisoned"))?;
                                if !ground.has_capacity_for(drops.len()) {
                                    None
                                } else {
                                    let at = (
                                        position.x.floor() as i32,
                                        position.y.floor() as i32,
                                        position.z.floor() as i32,
                                    );
                                    let (staged_ground, spawned) = ground.stage_put_many(
                                        &drops,
                                        at,
                                        DropSource::BlockBreak,
                                    )?;
                                    journal::commit(
                                        &journal_path,
                                        &[
                                            (cart_file.as_path(), staged.encoded()?),
                                            (ground_path, staged_ground.encoded()?),
                                        ],
                                    )?;
                                    *ground = staged_ground;
                                    Some(spawned)
                                }
                            } else {
                                journal::commit(
                                    &journal_path,
                                    &[(cart_file.as_path(), staged.encoded()?)],
                                )?;
                                Some(Vec::new())
                            };
                            if dropped.is_some() {
                                *carts = staged;
                            }
                            dropped.map(|spawned| (events, spawned))
                        } else {
                            None
                        }
                    };
                    if let Some((events, dropped)) = cart_break {
                        for event in events {
                            hub.broadcast(event);
                        }
                        for item in dropped {
                            for event in item.spawn() {
                                hub.broadcast(event);
                            }
                        }
                        continue;
                    }
                    // 1.7.10 EntityFireball.attackEntityFrom: swinging at
                    // an incoming Ghast fireball bats it back along the
                    // attacker's look vector. The deflected shot ignores
                    // the shooter exclusion, so the Ghast is fair game.
                    let deflected = {
                        let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                        creatures.reflect_fireball(target_id, yaw, pitch, player)
                    };
                    if deflected {
                        continue;
                    }
                    let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                    let result =
                        creatures.player_attack(target_id, *player, inventory.held(), now_tick);
                    if result.is_some() {
                        // 1.7.10: tamed wolves join the fight against whatever
                        // their owner just punched.
                        creatures.order_wolves(&offline_uuid(name), target_id);
                    }
                    drop(creatures);
                    if let Some(hit) = result {
                        if survival {
                            let mut next_inventory = inventory.clone();
                            // Java 1.7.10 combat wears a pickaxe/axe/shovel
                            // by 2 uses, a sword by 1, and not a hoe. This
                            // differs from the one-use block mining path.
                            if next_inventory.wear_held_tool_on_mob_attack() {
                                next_inventory.save(inventory_path)?;
                                *inventory = next_inventory;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                            }
                        }
                        if hit.experience > 0 {
                            let at = hit
                                .drop
                                .map(|(_, at)| PlayerPosition {
                                    x: at.0 as f64 + 0.5,
                                    y: at.1 as f64,
                                    z: at.2 as f64 + 0.5,
                                })
                                .unwrap_or(*player);
                            if let Some(orb) = mobs
                                .lock()
                                .map_err(|_| bad("mob mutex poisoned"))?
                                .spawn_xp(at, hit.experience as u16)
                            {
                                hub.broadcast(orb);
                            }
                        }
                        if let Some((stack, at)) = hit.drop {
                            let mut ground = ground_items
                                .lock()
                                .map_err(|_| bad("ground items mutex poisoned"))?;
                            if !ground.is_full() {
                                let dropped =
                                    ground.put(ground_path, stack, at, DropSource::BlockBreak)?;
                                for packet in dropped.spawn() {
                                    hub.broadcast(packet);
                                }
                            }
                        }
                        for event in hit.events {
                            hub.broadcast(event);
                        }
                    }
                }
            }
            0 => {
                let reply = input.i32()?;
                input.finish()?;
                if trace_keepalive {
                    eprintln!(
                        "keepalive trace: received reply id={reply} pending={pending_ping:?}"
                    );
                }
                let accepted = accept_keepalive_reply(
                    &mut pending_ping,
                    &mut ping_time,
                    &mut pong_time,
                    reply,
                    Instant::now(),
                );
                if !accepted && reply != 0 {
                    return Err(bad("unexpected or replayed keepalive ID"));
                }
                // Vanilla 1.7.10's terrain-loading screen emits unsolicited
                // C00 KeepAlive packets with the default ID 0. Ignore them
                // without marking a server challenge answered or refreshing
                // the liveness timeout; still reject other unsolicited IDs.
            }
            1 => {
                let message = input.string(100)?;
                input.finish()?;
                if let Err(disconnect) = chat_limiter.check(&message) {
                    packet_stats::GLOBAL.rejected(packet_stats::Reject::Chat);
                    if disconnect {
                        let mut reason = Vec::new();
                        write_string(
                            &json!({"text":"Repeated chat spam"}).to_string(),
                            &mut reason,
                        )?;
                        send(s, 0x40, &reason)?;
                        return Ok(());
                    }
                    as_chat(s, "Chat message rejected by spam filter.")?;
                    continue;
                }
                if let Some(parsed) = commands::parse_public(&message) {
                    match parsed {
                        Err(usage) => as_chat(s, usage)?,
                        Ok(PublicCommand::Help(page)) => {
                            if let Some(lines) = commands::player_help_page(page) {
                                as_chat(
                                    s,
                                    &format!(
                                        "Commands page {page}/{}:",
                                        commands::player_help_page_count()
                                    ),
                                )?;
                                for line in lines {
                                    as_chat(s, &line)?;
                                }
                            } else {
                                as_chat(s, "Usage: /help [page]")?;
                            }
                        }
                        Ok(PublicCommand::List) => as_chat(
                            s,
                            &format!("Online ({}): {}", hub.count()?, hub.names()?.join(", ")),
                        )?,
                        Ok(PublicCommand::Me(action)) => {
                            if !permissions.chat {
                                as_chat(s, "Chat permission denied.")?;
                            } else {
                                hub.broadcast(chat_event(&format!("* {name} {action}"))?);
                            }
                        }
                        Ok(PublicCommand::Tell {
                            target,
                            message: body,
                        }) => {
                            if !permissions.chat {
                                as_chat(s, "Chat permission denied.")?;
                            } else if !hub.send_to_name(
                                target,
                                chat_event(&format!("[{name} -> you] {body}"))?,
                            )? {
                                as_chat(s, "That player is not online.")?;
                            } else {
                                as_chat(s, &format!("[you -> {target}] {body}"))?;
                            }
                        }
                    }
                } else if message.starts_with('/') {
                    // Offline names never supply a verified UUID. Refuse all
                    // administrative mutations before attempting an audit log.
                    if !administration.is_operator(name, verified_uuid)? {
                        as_chat(s, "Permission denied: verified operator required.")?;
                        continue;
                    }
                    if administration.audit(name, &message, "attempt").is_err() {
                        as_chat(s, "Admin audit unavailable; operation refused.")?;
                        continue;
                    }
                    let services = PlayerAdminServices {
                        hub,
                        world,
                        world_path,
                        clock,
                        administration,
                        hardcore,
                        dimension: *session_dimension,
                        mobs,
                        ground_items,
                        ground_path,
                        root_world_path,
                        game_rules,
                        difficulty_state: difficulty,
                    };
                    let result = run_player_admin_command(
                        &message,
                        administration.operator_level(name, verified_uuid)?,
                        &services,
                        name,
                    );
                    let outcome = if result.is_ok() { "success" } else { "failure" };
                    if administration.audit(name, &message, outcome).is_err() {
                        eprintln!(
                            "CRITICAL: player administrative action could not be audited: {name}"
                        );
                        as_chat(s, "Administrative audit write failed.")?;
                        continue;
                    }
                    match result {
                        Ok(outcome) => as_chat(s, &outcome)?,
                        Err(error) => {
                            as_chat(s, &format!("Administrative command rejected: {error}"))?
                        }
                    }
                } else if !permissions.chat {
                    as_chat(s, "Chat permission denied.")?;
                } else {
                    let mut bytes = Vec::new();
                    write_string(
                        &json!({"text":format!("<{name}> {message}")}).to_string(),
                        &mut bytes,
                    )?;
                    hub.broadcast(Event {
                        id: 0x02,
                        body: bytes,
                    });
                }
            }
            3 => {
                input.u8()?;
                input.finish()?;
                observe_position_packet_for_gravity(id, &mut idle_gravity, now_tick);
            } // flying/onGround
            4 | 6 => {
                // Vanilla 1.7.10 C04/C06 wire order is X, feet Y, stance, Z.
                // C03PacketPlayer.C04/C06 writePacketData serializes Y *before*
                // stance. Reversing these values causes Survival to see the eye
                // height as feet Y and reject normal movement as a collision.
                let x = input.f64()?;
                let y = input.f64()?;
                let stance = input.f64()?;
                let z = input.f64()?;
                if id == 6 {
                    yaw = input.f32()?;
                    pitch = input.f32()?;
                    if !yaw.is_finite() || !pitch.is_finite() {
                        return Err(bad("invalid player look angles"));
                    }
                }
                input.u8()?;
                input.finish()?;
                if !x.is_finite()
                    || !y.is_finite()
                    || !stance.is_finite()
                    || !z.is_finite()
                    || !(-512.0..256.0).contains(&y)
                {
                    return Err(bad("invalid player coordinates"));
                }
                let candidate = PlayerPosition { x, y, z };
                if !candidate.is_valid_for_movement() {
                    // Sparse world positions are validated against the global
                    // world limit. A bounded void fall is legal movement (see
                    // REG-150); the hazard loop converts it into a real death.
                    send_player_position(s, player, yaw, pitch)?;
                    pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                    idle_gravity.observe_client(now_tick);
                    if trace_movement {
                        eprintln!("movement trace: out-of-bounds correction pending_ack received={candidate:?} target={player:?}");
                    }
                    continue;
                }
                if let Some(gate) = pending_teleport.as_mut() {
                    if gate.acknowledges(candidate) {
                        pending_teleport = None;
                        idle_gravity.observe_client(now_tick);
                        if trace_movement {
                            eprintln!("movement trace: correction acknowledged received={candidate:?} server={player:?}");
                        }
                        // The destination is already authoritative and persisted.
                        // A matching position report is only its acknowledgement,
                        // not another move that should trigger collision/fall damage.
                        continue;
                    }
                    if gate.should_resend(Instant::now()) {
                        send_player_position(s, player, yaw, pitch)?;
                        if trace_movement {
                            eprintln!("movement trace: correction resent received={candidate:?} target={player:?}");
                        }
                    }
                    continue;
                }
                if boats
                    .lock()
                    .map_err(|_| bad("boats mutex poisoned"))?
                    .boat_for(entity_id)
                    .is_some()
                    || minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?
                        .cart_for(entity_id)
                        .is_some()
                    || mobs
                        .lock()
                        .map_err(|_| bad("mob mutex poisoned"))?
                        .is_riding(entity_id)
                {
                    // Riding position comes from server-side boat physics, never C04/C06.
                    continue;
                }
                let mut landing_distance = 0.0;
                if survival {
                    let collision_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    if !physics::valid_movement(&collision_world, player, &candidate) {
                        let trace_rejection = trace_movement
                            && last_movement_trace.elapsed() >= Duration::from_secs(2);
                        // Sample local terrain only for rate-limited movement
                        // diagnostics. Normal gameplay keeps the cheap path.
                        let diagnostic = trace_rejection.then(|| {
                            let (bx, by, bz) = (
                                candidate.x.floor() as i32,
                                candidate.y.floor() as i32,
                                candidate.z.floor() as i32,
                            );
                            (
                                physics::collides(&collision_world, player),
                                physics::collides(&collision_world, &candidate),
                                collision_world.get(bx, by - 1, bz),
                                collision_world.get(bx, by, bz),
                                collision_world.get(bx, by + 1, bz),
                            )
                        });
                        drop(collision_world);
                        if let Some(details) = diagnostic {
                            let (from_collision, to_collision, below, feet, head) = details;
                            eprintln!(
                                "movement trace: rejected from={player:?} to={candidate:?} delta=({:.4},{:.4},{:.4}) stance_delta={:.4} from_collision={from_collision} to_collision={to_collision} block_below={below:#06x} block_feet={feet:#06x} block_head={head:#06x} yaw={yaw} pitch={pitch}",
                                candidate.x - player.x,
                                candidate.y - player.y,
                                candidate.z - player.z,
                                stance - y
                            );
                            last_movement_trace = Instant::now();
                        }
                        // A rejected movement is a server-authoritative
                        // correction, just like /tp. Wait for the client's
                        // C04/C06 acknowledgement before accepting another
                        // input position or a position-dependent world action.
                        // Otherwise queued stale movement can repeatedly
                        // overwrite or reject the position after S08.
                        send_player_position(s, player, yaw, pitch)?;
                        pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                        idle_gravity.observe_client(now_tick);
                        if trace_movement {
                            eprintln!(
                                "movement trace: correction pending_ack from={player:?} received={candidate:?}"
                            );
                        }
                        continue;
                    }
                    let landed = physics::supported(&collision_world, &candidate);
                    let safe_fall = physics::in_water(&collision_world, &candidate)
                        || physics::on_ladder(&collision_world, &candidate)
                        || physics::in_cobweb(&collision_world, &candidate);
                    drop(collision_world);
                    let damage = if safe_fall {
                        fall.reset(y);
                        0
                    } else {
                        fall.update(y, landed)
                    };
                    landing_distance = fall.take_landing_distance();
                    if damage != 0 {
                        let previous_health = vitals.health;
                        vitals.health = (vitals.health - f32::from(damage)).max(0.0);
                        death_log::record_fatal(
                            &mut fatal_hit,
                            previous_health,
                            vitals.health,
                            DeathCause::Fall,
                        );
                        player.save_state_in_dimension(
                            player_path,
                            *vitals,
                            session_dimension.protocol_id() as i32,
                        )?;
                        send(s, 0x06, &health_packet(*vitals))?;
                    }
                }
                if survival {
                    let old_food = vitals.food;
                    let old_saturation = vitals.saturation;
                    let distance = (x - player.x).hypot(z - player.z);
                    if sprinting && vitals.food > 6 {
                        vitals.travel_with_sprint(distance, true);
                    } else {
                        vitals.travel(distance);
                    }
                    // A movement packet can consume the last food point
                    // above the sprint threshold. Drop the state before
                    // any later food restore, even if no client stop event
                    // arrived in the meantime.
                    sprinting = sprint_action(sprinting, 0, vitals.food);
                    if vitals.food != old_food || vitals.saturation != old_saturation {
                        player.save_state_in_dimension(
                            player_path,
                            *vitals,
                            session_dimension.protocol_id() as i32,
                        )?;
                        send(s, 0x06, &health_packet(*vitals))?;
                    }
                }
                observe_position_packet_for_gravity(id, &mut idle_gravity, now_tick);
                if survival {
                    let fx = x.floor() as i32;
                    let fz = z.floor() as i32;
                    // Farmland's collision top is 15/16, so a supported
                    // landing can rest at cell + 0.9375. Include the same
                    // 1/16 tolerance as support_top so the soil cell the
                    // feet actually stand on is probed, not its basement.
                    let fy = (y + physics::GROUND_TOLERANCE).floor() as i32 - 1;
                    // A fall of at least one block onto farmland tramples it.
                    if fy >= 0 && landing_distance >= 1.0 {
                        let mut soil = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        if soil.get(fx, fy, fz) >> 4 == 60
                            && soil.update_and_save(world_path, fx, fy, fz, 3 << 4)?
                        {
                            hub.broadcast(block_change_event(&soil, fx, fy, fz));
                        }
                    }
                }
                // A player standing on a pressure plate powers it. Releasing
                // is managed by the bounded 20TPS device timer.
                {
                    let bx = x.floor() as i32;
                    let by = y.floor() as i32 - 1;
                    let bz = z.floor() as i32;
                    // Snapshot peers outside the world lock to preserve ordering.
                    let count = 1 + hub
                        .participants()?
                        .into_iter()
                        .filter(|(other_id, at)| {
                            *other_id != entity_id
                                && at.x.floor() as i32 == bx
                                && at.y.floor() as i32 - 1 == by
                                && at.z.floor() as i32 == bz
                        })
                        .count();
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    if world::in_bounds(bx, by, bz) {
                        let activated = if matches!(w.get(bx, by, bz) >> 4, 147 | 148) {
                            w.press_weighted_plate(world_path, bx, by, bz, count)?
                        } else {
                            w.press_plate(world_path, bx, by, bz)?
                        };
                        if activated {
                            hub.broadcast(block_change_event(&w, bx, by, bz));
                        }
                    }
                    // Tripwire triggers are evaluated at feet and body height,
                    // never from untrusted client onGround flags.
                    for ty in [by + 1, by + 2] {
                        if world::in_bounds(bx, ty, bz) {
                            for (tx, hy, tz) in w.touch_tripwire(world_path, bx, ty, bz)? {
                                hub.broadcast(block_change_event(&w, tx, hy, tz));
                            }
                        }
                    }
                }
                if trace_movement && last_movement_trace.elapsed() >= Duration::from_secs(2) {
                    eprintln!("movement trace: accepted from={player:?} to={candidate:?} yaw={yaw} pitch={pitch}");
                    last_movement_trace = Instant::now();
                }
                // A normal movement packet can arrive many times within one
                // chunk. Avoid reconstructing/diffing the 5x5 viewport unless
                // the player actually crosses a 16-block boundary.
                let previous_chunk_center = chunk_center(player);
                let position_changed = *player != candidate;
                location = (x, y, z);
                *player = candidate;
                // A10: server-authoritative source-frame and destination validation.
                // Nether requires 4 seconds' contact; End gateways activate in either direction.
                if let Some(worlds) = dimension_worlds {
                    let px = x.floor() as i32;
                    let py = y.floor() as i32;
                    let pz = z.floor() as i32;
                    let source_portal = {
                        let guard = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        [(px, py, pz), (px, py + 1, pz), (px, py - 1, pz)]
                            .into_iter()
                            .find_map(|(bx, by, bz)| {
                                dimensions::portal_target(&guard, bx, by, bz)
                                    .map(|target| ((bx, by, bz), target))
                            })
                    };
                    if now_tick >= portal_cooldown_until {
                        if let Some(((bx, by, bz), target)) = source_portal {
                            let entered_at = match portal_since {
                                Some((current, since)) if current == target => since,
                                _ => now_tick,
                            };
                            portal_since = Some((target, entered_at));
                            let is_ready = dimensions::portal_contact_ready(
                                *session_dimension,
                                target,
                                now_tick.saturating_sub(entered_at),
                            );
                            if is_ready {
                                if let Some(arrival) =
                                    worlds.resolve_portal(*session_dimension, bx, by, bz)?
                                {
                                    let destination = PlayerPosition {
                                        x: arrival.x,
                                        y: arrival.y,
                                        z: arrival.z,
                                    };
                                    // A10: record the durable intent BEFORE the
                                    // first player-file write. A crash between
                                    // here and the re-sync below leaves exactly
                                    // one recoverable marker for the next login.
                                    worlds.begin_travel(player_path, arrival)?;
                                    // Persist player inventory and checkpoint first.
                                    inventory.save(inventory_path.as_path())?;
                                    experience.save(experience_path)?;
                                    achievements.save(achievements_path)?;
                                    destination.save_state_in_dimension(
                                        player_path,
                                        *vitals,
                                        arrival.dimension.protocol_id() as i32,
                                    )?;
                                    if !hub.change_dimension(
                                        entity_id,
                                        arrival.dimension,
                                        destination,
                                    )? {
                                        return Err(bad("portal traveler was removed from hub"));
                                    }
                                    if active_window != 0 {
                                        send(s, 0x2e, &[active_window])?;
                                        active_window = 0;
                                    }
                                    active_chest = None;
                                    active_cart = None;
                                    active_ender_chest = None;
                                    active_chest_partner = None;
                                    active_furnace = None;
                                    active_hopper = None;
                                    active_device = None;
                                    active_brewer = None;
                                    active_beacon = None;
                                    active_anvil = None;
                                    active_enchant = None;
                                    active_horse = None;
                                    *session_dimension = arrival.dimension;
                                    world = worlds.world_ref(arrival.dimension);
                                    world_path = worlds.path_ref(arrival.dimension);
                                    *player = destination;
                                    location = (destination.x, destination.y, destination.z);
                                    fall = FallTracker::new(destination.y);
                                    idle_gravity = IdleGravity::new(now_tick);
                                    mining = None;
                                    eating = None;
                                    bow_start = None;
                                    portal_since = None;
                                    portal_cooldown_until = now_tick.saturating_add(100);
                                    let mut respawn = (arrival.dimension.protocol_id() as i32)
                                        .to_be_bytes()
                                        .to_vec();
                                    respawn.extend_from_slice(&[
                                        difficulty.load(Ordering::Acquire),
                                        u8::from(!survival) | if hardcore { 0x08 } else { 0 },
                                    ]);
                                    write_string("default", &mut respawn)?;
                                    send(s, 0x07, &respawn)?;
                                    loaded_chunks.clear();
                                    pending_chunk_relights.clear();
                                    sync_chunks(
                                        s,
                                        world,
                                        &mut loaded_chunks,
                                        chunk_center(player),
                                    )?;
                                    send_player_position(s, player, yaw, pitch)?;
                                    // Transition committed and re-synced: the
                                    // intent has served its purpose.
                                    worlds.finish_travel(player_path);
                                    pending_teleport =
                                        Some(TeleportGate::new(*player, Instant::now()));
                                    last_movement_broadcast = Instant::now();
                                    pending_movement_broadcast = None;
                                    continue;
                                }
                            }
                        } else {
                            portal_since = None;
                        }
                    }
                }
                pending_movement_broadcast = Some((candidate, yaw, pitch));
                let new_chunk_center = chunk_center(&candidate);
                if new_chunk_center != previous_chunk_center {
                    // Publish authoritative position BEFORE expensive chunk
                    // generation/compression/socket writes can block this
                    // session. Otherwise a creeper may hit a stale Hub point.
                    hub.move_player(entity_id, candidate, yaw, pitch);
                    last_movement_broadcast = Instant::now();
                    pending_movement_broadcast = None;
                    let old_chunks = loaded_chunks.clone();
                    sync_chunks(s, world, &mut loaded_chunks, new_chunk_center)?;
                    if loaded_chunks != old_chunks {
                        let entering = loaded_chunks.difference(&old_chunks).copied().collect();
                        send_visible_signs(s, world, decorations, &entering)?;
                        send_hanging_delta(s, hangings, &old_chunks, &loaded_chunks)?;
                    }
                } else if position_changed {
                    // The Hub owns the position consulted by Mob targeting,
                    // explosions, pickups and other sessions. Throttle only
                    // peer packet fanout, never authoritative state updates.
                    if last_movement_broadcast.elapsed() >= Duration::from_millis(50) {
                        hub.move_player(entity_id, candidate, yaw, pitch);
                        last_movement_broadcast = Instant::now();
                        pending_movement_broadcast = None;
                    } else {
                        hub.record_player_position(entity_id, candidate);
                    }
                } else if last_movement_broadcast.elapsed() >= Duration::from_millis(50) {
                    hub.move_player(entity_id, candidate, yaw, pitch);
                    last_movement_broadcast = Instant::now();
                    pending_movement_broadcast = None;
                }
            }
            5 => {
                yaw = input.f32()?;
                pitch = input.f32()?;
                input.u8()?;
                input.finish()?;
                if !yaw.is_finite() || !pitch.is_finite() {
                    return Err(bad("invalid player look angles"));
                }
                if trace_movement && last_look_trace.elapsed() >= Duration::from_secs(2) {
                    eprintln!("movement trace: look yaw={yaw} pitch={pitch}");
                    last_look_trace = Instant::now();
                }
                observe_position_packet_for_gravity(id, &mut idle_gravity, now_tick);
                pending_movement_broadcast = Some((*player, yaw, pitch));
                if last_movement_broadcast.elapsed() >= Duration::from_millis(50) {
                    hub.move_player(entity_id, *player, yaw, pitch);
                    last_movement_broadcast = Instant::now();
                    pending_movement_broadcast = None;
                }
            }
            12 => {
                // Protocol 5 Steer Vehicle: float sideways, float forward,
                // bool jump, bool dismount. No client-supplied vehicle ID.
                let sideways = input.f32()?;
                let forward = input.f32()?;
                let _jump = input.u8()? != 0;
                let dismount = input.u8()? != 0;
                input.finish()?;
                if !sideways.is_finite() || !forward.is_finite() {
                    return Err(bad("non-finite vehicle controls"));
                }
                let mut state = boats.lock().map_err(|_| bad("boats mutex poisoned"))?;
                if dismount {
                    if let Some(event) = state.dismount(entity_id) {
                        hub.broadcast(event);
                    }
                    drop(state);
                    let collision_world = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let mut cart_state = minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?;
                    let cart_dismount = if let Some(position) =
                        cart_state.safe_dismount_position(&collision_world, entity_id)
                    {
                        cart_state
                            .dismount(entity_id)
                            .map(|event| (event, Some(position)))
                    } else {
                        cart_state
                            .rider_attachment(entity_id)
                            .map(|event| (event, None))
                    };
                    drop(cart_state);
                    drop(collision_world);
                    match cart_dismount {
                        Some((event, Some(position))) => {
                            *player = position;
                            location = (position.x, position.y, position.z);
                            fall.reset(position.y);
                            idle_gravity.observe_client(now_tick);
                            player.save_state_in_dimension(
                                player_path,
                                *vitals,
                                session_dimension.protocol_id() as i32,
                            )?;
                            let old_chunks = loaded_chunks.clone();
                            sync_chunks(s, world, &mut loaded_chunks, chunk_center(player))?;
                            if loaded_chunks != old_chunks {
                                let entering =
                                    loaded_chunks.difference(&old_chunks).copied().collect();
                                send_visible_signs(s, world, decorations, &entering)?;
                                send_hanging_delta(s, hangings, &old_chunks, &loaded_chunks)?;
                            }
                            // Keep this connection's detach and position
                            // correction in one ordered stream; other peers
                            // receive the same detach through the hub.
                            send(s, event.id, &event.body)?;
                            hub.broadcast_except(entity_id, event);
                            send_player_position(s, player, yaw, pitch)?;
                            pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                            hub.move_player(entity_id, position, yaw, pitch);
                            last_movement_broadcast = Instant::now();
                            pending_movement_broadcast = None;
                        }
                        Some((event, None)) => {
                            // The client predicts Shift-dismount. Reattach it
                            // when every bounded candidate is blocked or unsupported.
                            hub.broadcast(event);
                        }
                        None => {}
                    }
                    if let Some(event) = mobs
                        .lock()
                        .map_err(|_| bad("mob mutex poisoned"))?
                        .dismount(entity_id)
                    {
                        hub.broadcast(event);
                    }
                    // Re-derive rather than assume: a cart whose every safe
                    // candidate was blocked re-attaches the rider, so the
                    // Hub must track the surviving ride, not None.
                    hub.set_mount(entity_id, current_mount()?);
                } else if !state.control(entity_id, sideways, forward, yaw) {
                    drop(state);
                    if minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?
                        .control(entity_id, forward, yaw)
                    {
                        continue;
                    }
                    let carrot = inventory.held().is_some_and(|item| item.id == 398);
                    let collision = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let events = mobs
                        .lock()
                        .map_err(|_| bad("mob mutex poisoned"))?
                        .steer_rider(entity_id, &collision, forward, yaw, carrot, now_tick);
                    drop(collision);
                    let moved = !events.is_empty();
                    for event in events {
                        hub.broadcast(event);
                    }
                    if moved && carrot && now_tick.saturating_sub(last_carrot_wear) >= 40 {
                        let mut candidate = inventory.clone();
                        if candidate.wear_carrot_stick() {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                            send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                            last_carrot_wear = now_tick;
                        }
                    }
                }
            }
            11 => {
                // Java 1.7.10 C0B Entity Action: Int entity ID, Byte action,
                // Int horse jump boost (9 bytes). None are VarInts here.
                let _reported_entity_id = input.i32()?;
                let action = i32::from(input.i8()?);
                let _jump_boost = input.i32()?;
                input.finish()?;
                // A real 1.7.10 client presses its inventory key while riding
                // a tamed horse and sends this action; the server answers with
                // Open Window type 11 carrying the horse entity ID. The repo's
                // sprint mapping for this action stays authoritative whenever
                // the rider is not on a tamed horse.
                if action == 4 {
                    let view = {
                        let creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                        creatures.horse_vehicle_of(entity_id).and_then(|vehicle| {
                            creatures
                                .horse_window(vehicle, *player)
                                .map(|view| (vehicle, view))
                        })
                    };
                    if let Some((vehicle, (_variant, _chested, slots))) = view {
                        active_window = next_window;
                        next_window = if next_window >= 100 {
                            1
                        } else {
                            next_window + 1
                        };
                        active_horse = Some(vehicle);
                        active_chest = None;
                        active_chest_partner = None;
                        active_ender_chest = None;
                        active_cart = None;
                        active_furnace = None;
                        active_hopper = None;
                        active_device = None;
                        active_brewer = None;
                        active_beacon = None;
                        active_anvil = None;
                        active_enchant = None;
                        last_horse_view = slots;
                        let opened = window_open::encode_horse(
                            active_window,
                            "Horse",
                            last_horse_view.len() as u8,
                            vehicle,
                        )?;
                        send(s, 0x2d, &opened)?;
                        send(
                            s,
                            0x30,
                            &inventory.chest_window_items(active_window, &last_horse_view),
                        )?;
                        send(s, 0x2f, &inventory.cursor_packet())?;
                        continue;
                    }
                }
                if survival {
                    sprinting = sprint_action(sprinting, action, vitals.food);
                    if action == 2 {
                        hub.leave_bed(entity_id); // leave-bed Entity Action
                    }
                }
            }
            7 => {
                if !permissions.build {
                    if trace_mining {
                        eprintln!(
                            "mining trace: packet refused because build permission is disabled"
                        );
                    }
                    continue;
                }
                let action = input.i8()?;
                let x = input.i32()?;
                let y = input.u8()? as i32;
                let z = input.i32()?;
                input.i8()?; // face
                input.finish()?;
                // #1318: vanilla spawn protection. Start-dig (0) and
                // finish-dig (2) inside the protected square are refused
                // for non-operators: nothing mutates, any pending mining
                // progress is dropped, and the authoritative block is sent
                // back as a single-block change (0x23). Abort (1) and the
                // inventory-drop actions (3/4) carry no block mutation and
                // must stay available. Never a kick.
                if matches!(action, 0 | 2) && world::in_bounds(x, y, z) && spawn_guard.blocks(x, z)
                {
                    mining = None;
                    let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let event = block_change_event(&w, x, y, z);
                    drop(w);
                    send(s, event.id, &event.body)?;
                    continue;
                }
                if survival {
                    if action == 5 {
                        eating = None; // Release Use Item.
                        if let Some(start) = bow_start.take() {
                            let duration = now_tick.saturating_sub(start) as f64 / 20.0;
                            let charge = ((duration * duration + duration * 2.0) / 3.0).min(1.0);
                            if charge >= 0.1 && inventory.held().is_some_and(|item| item.id == 261)
                            {
                                let mut candidate = inventory.clone();
                                if candidate.consume_item(262) {
                                    let mut creatures =
                                        mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                                    if let Some(arrow) = creatures.fire_arrow(
                                        Some(entity_id),
                                        *player,
                                        yaw,
                                        pitch,
                                        charge * 3.0,
                                        (charge * 2.0).ceil() as u8 + 1,
                                    ) {
                                        candidate.save(inventory_path)?;
                                        *inventory = candidate;
                                        send(s, 0x30, &inventory.window_items())?;
                                        hub.broadcast_in_view(*player, arrow);
                                    }
                                }
                            }
                        }
                    }
                    let target = (x, y, z);
                    match action {
                        3 | 4 => {
                            // Protocol 5: 3 = full-stack drop; 4 = one item.
                            // These packets do not contain a real mining target.
                            let mut candidate = inventory.clone();
                            if let Some(stack) = candidate.drop_held(action == 3) {
                                let mut ground = ground_items
                                    .lock()
                                    .map_err(|_| io::Error::other("ground items lock poisoned"))?;
                                if !ground.is_full() {
                                    let target = (
                                        location.0.floor() as i32,
                                        (location.1.floor() as i32).clamp(0, 254),
                                        location.2.floor() as i32,
                                    );
                                    // Inventory debit before entity persistence prevents
                                    // duplication; failure between saves may lose items.
                                    candidate.save(inventory_path)?;
                                    *inventory = candidate;
                                    let item = ground.put(
                                        ground_path,
                                        stack,
                                        target,
                                        DropSource::PlayerThrow,
                                    )?;
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                    for packet in item.spawn() {
                                        hub.broadcast(packet);
                                    }
                                } else {
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                }
                            }
                        }
                        0 | 2 => {
                            if action == 0 {
                                let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                                if w.get(x, y, z) >> 4 == 25
                                    && w.get(x, y + 1, z) == 0
                                    && world::in_bounds(x, y, z)
                                    && near(location, x, y, z)
                                {
                                    let pos = (x, y, z);
                                    let pitch = decorations
                                        .lock()
                                        .map_err(|_| bad("decorations lock poisoned"))?
                                        .note(pos);
                                    hub.broadcast(Event {
                                        id: 0x24,
                                        body: decorations::note_action(
                                            pos,
                                            decorations::instrument(w.get(x, y - 1, z) >> 4),
                                            pitch,
                                        ),
                                    });
                                }
                                let in_reach = world::in_bounds(x, y, z) && near(location, x, y, z);
                                mining = if in_reach {
                                    let (submerged, grounded) = mining_environment(&w, player);
                                    let held = inventory.held();
                                    MiningProgress::start_with_modifiers(
                                        target,
                                        w.get(x, y, z),
                                        held,
                                        &survival::MiningModifiers {
                                            head_submerged: submerged,
                                            on_ground: grounded,
                                            aqua_affinity: survival::helmet_has_aqua_affinity(
                                                inventory.mining_helmet(),
                                            ),
                                            efficiency: survival::tool_efficiency_level(held),
                                            haste_amplifier: active_haste_amplifier(
                                                &active_effects,
                                                now_tick,
                                            ),
                                        },
                                    )
                                } else {
                                    None
                                };
                                if trace_mining && mining.is_none() {
                                    eprintln!(
                                        "mining trace: start refused target={target:?} server={player:?} in_reach={in_reach} block={} held={:?}",
                                        w.get(x, y, z) >> 4,
                                        inventory.held().map(|item| item.id)
                                    );
                                }
                            }
                            // Protocol 5 instant-mined blocks send only Start.
                            // Complete them using the SAME drop/durability/save
                            // path as ordinary client Finish packets.
                            let instant = action == 0
                                && mining.as_ref().is_some_and(MiningProgress::is_instant);
                            if action == 2 || instant {
                                let attempt = mining.take();
                                let had_start = attempt.is_some();
                                let mut w =
                                    world.lock().map_err(|_| bad("world mutex poisoned"))?;
                                let (submerged, grounded) = mining_environment(&w, player);
                                let held = inventory.held();
                                let haste = active_haste_amplifier(&active_effects, now_tick);
                                let result = attempt.and_then(|m| {
                                    m.finish_with_modifiers(
                                        target,
                                        w.get(x, y, z),
                                        held,
                                        &survival::MiningModifiers {
                                            head_submerged: submerged,
                                            on_ground: grounded,
                                            aqua_affinity: survival::helmet_has_aqua_affinity(
                                                inventory.mining_helmet(),
                                            ),
                                            efficiency: survival::tool_efficiency_level(held),
                                            haste_amplifier: haste,
                                        },
                                    )
                                });
                                if trace_mining && result.is_none() {
                                    eprintln!(
                                        "mining trace: finish refused target={target:?} server={player:?} had_start={had_start} block={} held={:?} head_submerged={submerged} grounded={grounded}",
                                        w.get(x, y, z) >> 4,
                                        inventory.held().map(|item| item.id)
                                    );
                                }
                                let mut changed = false;
                                let mut companion_changed = None;
                                let mut decoration_disc_cleared = false;
                                let mut decoration_pot_cleared = false;
                                if world::in_bounds(x, y, z) && near(location, x, y, z) {
                                    if let Some(result) = result {
                                        let current_block = w.get(x, y, z);
                                        let block = current_block >> 4;
                                        // Read the other half before editing the world.
                                        let mining_partner = w.mining_partner(x, y, z);
                                        // Safely refuse tile-entity mining until
                                        // their contents can become proper drops.
                                        let occupied = (matches!(block, 54 | 146)
                                            && chests
                                                .lock()
                                                .map_err(|_| bad("chest lock poisoned"))?
                                                .is_nonempty(target))
                                            || ((block == 61 || block == 62)
                                                && furnaces
                                                    .lock()
                                                    .map_err(|_| bad("furnace lock poisoned"))?
                                                    .get(target)
                                                    .occupied())
                                            || (matches!(block, 23 | 158)
                                                && devices
                                                    .lock()
                                                    .map_err(|_| bad("device lock poisoned"))?
                                                    .slots(target)
                                                    .iter()
                                                    .any(Option::is_some))
                                            || (block == 154
                                                && hoppers
                                                    .lock()
                                                    .map_err(|_| bad("hopper lock poisoned"))?
                                                    .has_contents(target))
                                            || (block == 117
                                                && brewers
                                                    .lock()
                                                    .map_err(|_| bad("brewer lock poisoned"))?
                                                    .is_nonempty(target))
                                            || (matches!(block, 84 | 140)
                                                && decorations
                                                    .lock()
                                                    .map_err(|_| bad("decorations lock poisoned"))?
                                                    .occupied(target));
                                        if matches!(
                                            block,
                                            54 | 146 | 61 | 62 | 154 | 23 | 158 | 117 | 138
                                        ) {
                                            // Mine a populated container without destroying
                                            // any inventory first. Keep the live World, tile
                                            // inventory, ground pool and held tool untouched
                                            // until a single recoverable journal commits.
                                            // Match the hopper worker's world -> storage lock
                                            // order, then hold the ground pool through commit.
                                            let mut chest_guard = if matches!(block, 54 | 146) {
                                                Some(
                                                    chests
                                                        .lock()
                                                        .map_err(|_| bad("chest lock poisoned"))?,
                                                )
                                            } else {
                                                None
                                            };
                                            let mut furnace_guard =
                                                if matches!(block, 61 | 62) {
                                                    Some(furnaces.lock().map_err(|_| {
                                                        bad("furnace lock poisoned")
                                                    })?)
                                                } else {
                                                    None
                                                };
                                            let mut hopper_guard = if block == 154 {
                                                Some(
                                                    hoppers
                                                        .lock()
                                                        .map_err(|_| bad("hopper lock poisoned"))?,
                                                )
                                            } else {
                                                None
                                            };
                                            let mut device_guard = if matches!(block, 23 | 158) {
                                                Some(
                                                    devices
                                                        .lock()
                                                        .map_err(|_| bad("device lock poisoned"))?,
                                                )
                                            } else {
                                                None
                                            };
                                            let mut brewer_guard = if block == 117 {
                                                Some(
                                                    brewers
                                                        .lock()
                                                        .map_err(|_| bad("brewer lock poisoned"))?,
                                                )
                                            } else {
                                                None
                                            };
                                            let mut beacon_guard = if block == 138 {
                                                Some(
                                                    beacons
                                                        .lock()
                                                        .map_err(|_| bad("beacon lock poisoned"))?,
                                                )
                                            } else {
                                                None
                                            };
                                            let mut drops = Vec::new();
                                            if let Some(drop) = result.drop {
                                                drops.push(Stack {
                                                    id: drop.id,
                                                    count: 1,
                                                    damage: drop.damage,
                                                    nbt: None,
                                                });
                                            }
                                            if let Some(storage) = chest_guard.as_ref() {
                                                drops.extend(
                                                    storage.slots(target).into_iter().flatten(),
                                                );
                                            }
                                            if let Some(storage) = furnace_guard.as_ref() {
                                                drops.extend(
                                                    storage.get(target).slots.into_iter().flatten(),
                                                );
                                            }
                                            if let Some(storage) = hopper_guard.as_ref() {
                                                drops.extend(
                                                    storage.slots(target).into_iter().flatten(),
                                                );
                                            }
                                            if let Some(storage) = device_guard.as_ref() {
                                                drops.extend(
                                                    storage.slots(target).into_iter().flatten(),
                                                );
                                            }
                                            if let Some(storage) = brewer_guard.as_ref() {
                                                drops.extend(
                                                    storage.get(target).slots.into_iter().flatten(),
                                                );
                                            }
                                            if let Some(payment) = beacon_guard
                                                .as_ref()
                                                .and_then(|storage| storage.get(target).payment)
                                            {
                                                drops.push(payment);
                                            }
                                            let mut ground = ground_items
                                                .lock()
                                                .map_err(|_| bad("ground items lock poisoned"))?;
                                            // Insufficient entity capacity refuses the whole
                                            // break and sends an authoritative S23 below.
                                            if ground.has_capacity_for(drops.len()) {
                                                let (next_ground, spawned) = ground
                                                    .stage_put_many(
                                                        &drops,
                                                        target,
                                                        DropSource::BlockBreak,
                                                    )?;
                                                if let Some(next_world) =
                                                    w.stage_mining_removal(x, y, z)?
                                                {
                                                    let mut next_chests = None;
                                                    let mut next_furnaces = None;
                                                    let mut next_hoppers = None;
                                                    let mut next_devices = None;
                                                    let mut next_brewers = None;
                                                    let mut next_beacons = None;
                                                    let (storage_path, storage_bytes) =
                                                        if let Some(storage) = chest_guard.as_ref()
                                                        {
                                                            let staged = storage.staged_update(
                                                                target,
                                                                [None; chests::CHEST_SLOTS],
                                                            )?;
                                                            let bytes = staged.encoded()?;
                                                            next_chests = Some(staged);
                                                            (chest_path, bytes)
                                                        } else if let Some(storage) =
                                                            furnace_guard.as_ref()
                                                        {
                                                            let staged = storage.staged_update(
                                                                target,
                                                                Furnace::default(),
                                                            )?;
                                                            let bytes = staged.encoded()?;
                                                            next_furnaces = Some(staged);
                                                            (furnace_path, bytes)
                                                        } else if let Some(storage) =
                                                            hopper_guard.as_ref()
                                                        {
                                                            let staged =
                                                                storage.staged_remove(target)?;
                                                            let bytes = staged.encoded()?;
                                                            next_hoppers = Some(staged);
                                                            (hopper_path, bytes)
                                                        } else if let Some(storage) =
                                                            device_guard.as_ref()
                                                        {
                                                            let staged = storage.staged_update(
                                                                target,
                                                                [None; dispensers::DEVICE_SLOTS],
                                                            )?;
                                                            let bytes = staged.encoded()?;
                                                            next_devices = Some(staged);
                                                            (device_path, bytes)
                                                        } else if let Some(storage) =
                                                            brewer_guard.as_ref()
                                                        {
                                                            let staged = storage.staged_update(
                                                                target,
                                                                Brewer::default(),
                                                            )?;
                                                            let bytes = staged.encoded()?;
                                                            next_brewers = Some(staged);
                                                            (brewer_path, bytes)
                                                        } else if let Some(storage) =
                                                            beacon_guard.as_ref()
                                                        {
                                                            let staged = storage.staged_update(
                                                                target,
                                                                Beacon::default(),
                                                            )?;
                                                            let bytes = staged.encoded()?;
                                                            next_beacons = Some(staged);
                                                            (beacon_path, bytes)
                                                        } else {
                                                            unreachable!("container branch has one tile storage")
                                                        };
                                                    let mut next_inventory = inventory.clone();
                                                    let wore = result.wear_tool
                                                        && next_inventory.wear_held_tool();
                                                    let mut writes = vec![
                                                        (world_path, next_world.encoded()?),
                                                        (storage_path, storage_bytes),
                                                        (ground_path, next_ground.encoded()?),
                                                    ];
                                                    if wore {
                                                        writes.push((
                                                            inventory_path,
                                                            next_inventory.encoded()?,
                                                        ));
                                                    }
                                                    journal::commit(
                                                        &world_path
                                                            .with_extension("pending-txn.json"),
                                                        &writes,
                                                    )?;
                                                    // Publish every in-memory state only once
                                                    // the redo transaction is durable.
                                                    *w = next_world;
                                                    *ground = next_ground;
                                                    if let (Some(storage), Some(staged)) =
                                                        (chest_guard.as_mut(), next_chests)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if let (Some(storage), Some(staged)) =
                                                        (furnace_guard.as_mut(), next_furnaces)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if let (Some(storage), Some(staged)) =
                                                        (hopper_guard.as_mut(), next_hoppers)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if let (Some(storage), Some(staged)) =
                                                        (device_guard.as_mut(), next_devices)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if let (Some(storage), Some(staged)) =
                                                        (brewer_guard.as_mut(), next_brewers)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if let (Some(storage), Some(staged)) =
                                                        (beacon_guard.as_mut(), next_beacons)
                                                    {
                                                        **storage = staged;
                                                    }
                                                    if wore {
                                                        *inventory = next_inventory;
                                                        send(
                                                            s,
                                                            0x2f,
                                                            &inventory
                                                                .set_slot(inventory.held_slot())?,
                                                        )?;
                                                    }
                                                    for item in spawned {
                                                        for packet in item.spawn() {
                                                            hub.broadcast(packet);
                                                        }
                                                    }
                                                    changed = true;
                                                }
                                            } else if trace_mining {
                                                eprintln!(
                                                    "mining trace: container refused; ground item capacity {} needed at {target:?}",
                                                    drops.len()
                                                );
                                            }
                                        } else if matches!(block, 25 | 63 | 68 | 84 | 140) {
                                            // A decorative block and its sidecar belong to
                                            // the same durable change. Dropping a record or
                                            // potted plant must not precede their removal.
                                            let mut stored = decorations
                                                .lock()
                                                .map_err(|_| bad("decorations lock poisoned"))?;
                                            let disc = if block == 84 {
                                                stored.record(target)
                                            } else {
                                                None
                                            };
                                            let plant = if block == 140 {
                                                stored.pot(target)
                                            } else {
                                                None
                                            };
                                            let mut drops = Vec::with_capacity(3);
                                            if let Some(item) = result.drop {
                                                drops.push(Stack {
                                                    id: item.id,
                                                    count: 1,
                                                    damage: item.damage,
                                                    nbt: None,
                                                });
                                            }
                                            if let Some(id) = disc {
                                                drops.push(Stack {
                                                    id,
                                                    count: 1,
                                                    damage: 0,
                                                    nbt: None,
                                                });
                                            }
                                            if let Some(stack) = plant {
                                                drops.push(stack);
                                            }
                                            let mut ground = ground_items
                                                .lock()
                                                .map_err(|_| bad("ground items lock poisoned"))?;
                                            if ground.has_capacity_for(drops.len()) {
                                                let (staged_ground, spawned) = ground
                                                    .stage_put_many(
                                                        &drops,
                                                        target,
                                                        DropSource::BlockBreak,
                                                    )?;
                                                if let Some(staged_world) =
                                                    w.stage_mining_removal(x, y, z)?
                                                {
                                                    let staged_decorations =
                                                        stored.staged_remove(target)?;
                                                    let mut staged_inventory = inventory.clone();
                                                    let wore = result.wear_tool
                                                        && staged_inventory.wear_held_tool();
                                                    let mut writes = vec![
                                                        (world_path, staged_world.encoded()?),
                                                        (
                                                            decoration_path,
                                                            staged_decorations.encoded()?,
                                                        ),
                                                        (ground_path, staged_ground.encoded()?),
                                                    ];
                                                    if wore {
                                                        writes.push((
                                                            inventory_path,
                                                            staged_inventory.encoded()?,
                                                        ));
                                                    }
                                                    journal::commit(
                                                        &world_path
                                                            .with_extension("pending-txn.json"),
                                                        &writes,
                                                    )?;
                                                    *w = staged_world;
                                                    *stored = staged_decorations;
                                                    *ground = staged_ground;
                                                    if wore {
                                                        *inventory = staged_inventory;
                                                        send(
                                                            s,
                                                            0x2f,
                                                            &inventory
                                                                .set_slot(inventory.held_slot())?,
                                                        )?;
                                                    }
                                                    for item in spawned {
                                                        for packet in item.spawn() {
                                                            hub.broadcast(packet);
                                                        }
                                                    }
                                                    decoration_disc_cleared = disc.is_some();
                                                    decoration_pot_cleared = plant.is_some();
                                                    changed = true;
                                                }
                                            } else if trace_mining {
                                                eprintln!(
                                                    "mining trace: decorative break rejected: ground capacity {} at {target:?}",
                                                    drops.len()
                                                );
                                            }
                                        } else if !occupied {
                                            let bonus = survival::additional_drop(
                                                w.get(x, y, z),
                                                target,
                                                now_tick,
                                            );
                                            // Collect ordinary and bonus drops before any
                                            // irreversible world edit. Two drops now require
                                            // one durable ground-item snapshot, not two.
                                            let mut drop_stacks = Vec::with_capacity(2);
                                            // Mined upper/head halves yield the item from
                                            // their intact lower/foot half exactly once.
                                            let harvested_drop = if current_block & 8 != 0 {
                                                mining_partner
                                                    .and_then(|(px, py, pz)| {
                                                        survival::mine_rule(
                                                            w.get(px, py, pz),
                                                            inventory.held(),
                                                        )
                                                        .and_then(|(_, harvest)| harvest.drop)
                                                    })
                                                    .or(result.drop)
                                            } else {
                                                result.drop
                                            };
                                            if let Some(drop) = harvested_drop {
                                                drop_stacks.push(Stack {
                                                    id: drop.id,
                                                    count: 1,
                                                    damage: drop.damage,
                                                    nbt: None,
                                                });
                                            }
                                            if let Some(stack) = bonus {
                                                drop_stacks.push(stack);
                                            }
                                            let mut ground = ground_items.lock().map_err(|_| {
                                                io::Error::other("ground items lock poisoned")
                                            })?;
                                            // Never break a block unless ALL item entities can
                                            // be saved; an almost-full pool must not lose bonus
                                            // drops on the next world update.
                                            if drop_stacks.is_empty()
                                                || ground.has_capacity_for(drop_stacks.len())
                                            {
                                                let staged_drops = if drop_stacks.is_empty() {
                                                    None
                                                } else {
                                                    Some(ground.stage_put_many(
                                                        &drop_stacks,
                                                        target,
                                                        DropSource::BlockBreak,
                                                    )?)
                                                };
                                                let mut candidate = inventory.clone();
                                                let wore =
                                                    result.wear_tool && candidate.wear_held_tool();
                                                // Commit durability consumption before
                                                // changing the world, not vice-versa.
                                                if wore {
                                                    candidate.save(inventory_path)?;
                                                }
                                                let saved =
                                                    if let Some((px, py, pz)) = mining_partner {
                                                        w.update_many_and_save(
                                                            world_path,
                                                            &[(x, y, z, 0), (px, py, pz, 0)],
                                                        )
                                                    } else {
                                                        w.update_and_save(world_path, x, y, z, 0)
                                                    };
                                                match saved {
                                                    Ok(true) => {
                                                        decorations
                                                            .lock()
                                                            .map_err(|_| {
                                                                bad("decorations lock poisoned")
                                                            })?
                                                            .remove(decoration_path, target)?;
                                                        if wore {
                                                            *inventory = candidate;
                                                            send(
                                                                s,
                                                                0x2f,
                                                                &inventory.set_slot(
                                                                    inventory.held_slot(),
                                                                )?,
                                                            )?;
                                                        }
                                                        if let Some(staged) = staged_drops {
                                                            // One fsync/rename for every drop
                                                            // created by this mining action.
                                                            // Publish only after successful save.
                                                            let items = ground.commit_staged_put(
                                                                ground_path,
                                                                staged,
                                                            )?;
                                                            for item in items {
                                                                for packet in item.spawn() {
                                                                    hub.broadcast(packet);
                                                                }
                                                            }
                                                        }
                                                        changed = true;
                                                        companion_changed = mining_partner;
                                                        let reward = match block {
                                                            16 => 2,
                                                            21 => 4,
                                                            56 => 5,
                                                            73 | 74 => 3,
                                                            129 => 5,
                                                            153 => 3,
                                                            _ => 0,
                                                        };
                                                        if reward > 0 {
                                                            if let Some(orb) = mobs
                                                                .lock()
                                                                .map_err(|_| {
                                                                    bad("mob mutex poisoned")
                                                                })?
                                                                .spawn_xp(*player, reward)
                                                            {
                                                                hub.broadcast(orb);
                                                            }
                                                        }
                                                    }
                                                    Ok(false) => {
                                                        if wore {
                                                            inventory.save(inventory_path)?;
                                                        }
                                                    }
                                                    Err(error) => {
                                                        if wore {
                                                            inventory.save(inventory_path)?;
                                                        }
                                                        return Err(error);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                let event = block_change_event(&w, x, y, z);
                                if changed {
                                    hub.broadcast(event);
                                    if decoration_disc_cleared {
                                        hub.broadcast(Event {
                                            id: 0x28,
                                            body: decorations::disc_event(target, None),
                                        });
                                    }
                                    if decoration_pot_cleared {
                                        hub.broadcast(Event {
                                            id: 0x35,
                                            body: decorations::pot_packet(target, None)?,
                                        });
                                    }
                                    if let Some((px, py, pz)) = companion_changed {
                                        hub.broadcast(block_change_event(&w, px, py, pz));
                                    }
                                } else {
                                    send(s, event.id, &event.body)?;
                                }
                            }
                        }
                        1 => mining = None,
                        _ => mining = None,
                    }
                } else {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let mut companion_changed = None;
                    let mut decoration_disc_cleared = false;
                    let mut decoration_pot_cleared = false;
                    let mut decoration_handled = false;
                    let changed = if (action == 0 || action == 2)
                        && world::in_bounds(x, y, z)
                        && near(location, x, y, z)
                    {
                        // Refuse breaking a nonempty chest until contents
                        // can be safely dropped as item entities.
                        let block = w.get(x, y, z) >> 4;
                        let occupied = (matches!(block, 54 | 146)
                            && chests
                                .lock()
                                .map_err(|_| bad("chest lock poisoned"))?
                                .is_nonempty((x, y, z)))
                            || ((block == 61 || block == 62)
                                && furnaces
                                    .lock()
                                    .map_err(|_| bad("furnace lock poisoned"))?
                                    .get((x, y, z))
                                    .occupied())
                            || (matches!(block, 23 | 158)
                                && devices
                                    .lock()
                                    .map_err(|_| bad("device lock poisoned"))?
                                    .slots((x, y, z))
                                    .iter()
                                    .any(Option::is_some))
                            || (block == 154
                                && hoppers
                                    .lock()
                                    .map_err(|_| bad("hopper lock poisoned"))?
                                    .has_contents((x, y, z)))
                            || (block == 117
                                && brewers
                                    .lock()
                                    .map_err(|_| bad("brewer lock poisoned"))?
                                    .is_nonempty((x, y, z)))
                            || (matches!(block, 84 | 140)
                                && decorations
                                    .lock()
                                    .map_err(|_| bad("decorations lock poisoned"))?
                                    .occupied((x, y, z)));
                        if block == 138 {
                            // Beacon block and its sidecar tile are one durable
                            // change. A stored payment is player property and
                            // refuses the creative break until withdrawn (the
                            // established brewer/container rule); a selection
                            // record alone is journal-removed with the block so
                            // no orphan entry can survive the delete.
                            let mut beacon_storage =
                                beacons.lock().map_err(|_| bad("beacon lock poisoned"))?;
                            if beacon_storage.get((x, y, z)).payment.is_some() {
                                false
                            } else if let Some(staged_world) = w.stage_mining_removal(x, y, z)? {
                                let staged_beacons =
                                    beacon_storage.staged_update((x, y, z), Beacon::default())?;
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (world_path, staged_world.encoded()?),
                                        (beacon_path, staged_beacons.encoded()?),
                                    ],
                                )?;
                                *w = staged_world;
                                *beacon_storage = staged_beacons;
                                true
                            } else {
                                false
                            }
                        } else if matches!(block, 25 | 63 | 68 | 84 | 140) {
                            // Creative deletes decorative contents without drops,
                            // but the world and its sidecar must still change
                            // together to prevent orphaned tile data on restart.
                            let pos = (x, y, z);
                            let mut stored = decorations
                                .lock()
                                .map_err(|_| bad("decorations lock poisoned"))?;
                            if let Some(staged_world) = w.stage_mining_removal(x, y, z)? {
                                let staged_decorations = stored.staged_remove(pos)?;
                                let disc = stored.record(pos).is_some();
                                let pot = stored.pot(pos).is_some();
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (world_path, staged_world.encoded()?),
                                        (decoration_path, staged_decorations.encoded()?),
                                    ],
                                )?;
                                *w = staged_world;
                                *stored = staged_decorations;
                                decoration_handled = true;
                                decoration_disc_cleared = disc;
                                decoration_pot_cleared = pot;
                                true
                            } else {
                                false
                            }
                        } else if occupied {
                            false
                        } else {
                            let partner = w.mining_partner(x, y, z);
                            let saved = if let Some((px, py, pz)) = partner {
                                w.update_many_and_save(
                                    world_path,
                                    &[(x, y, z, 0), (px, py, pz, 0)],
                                )?
                            } else {
                                w.update_and_save(world_path, x, y, z, 0)?
                            };
                            if saved {
                                companion_changed = partner;
                            }
                            saved
                        }
                    } else {
                        false
                    };
                    let event = block_change_event(&w, x, y, z);
                    if changed {
                        if !decoration_handled {
                            // Other blocks retain their existing cleanup path.
                            decorations
                                .lock()
                                .map_err(|_| bad("decorations lock poisoned"))?
                                .remove(decoration_path, (x, y, z))?;
                        }
                        hub.broadcast(event);
                        if decoration_disc_cleared {
                            hub.broadcast(Event {
                                id: 0x28,
                                body: decorations::disc_event((x, y, z), None),
                            });
                        }
                        if decoration_pot_cleared {
                            hub.broadcast(Event {
                                id: 0x35,
                                body: decorations::pot_packet((x, y, z), None)?,
                            });
                        }
                        if let Some((px, py, pz)) = companion_changed {
                            hub.broadcast(block_change_event(&w, px, py, pz));
                        }
                    } else {
                        send(s, event.id, &event.body)?;
                    }
                }
            }
            8 => {
                if !permissions.build {
                    continue;
                }
                let x = input.i32()?;
                let y = input.u8()? as i32;
                let z = input.i32()?;
                let face = input.i8()?;
                // add007-style policy: the held-item snapshot is untrusted
                // and never authoritative. A malformed envelope inside this
                // length-delimited frame rejects only the frame; the session
                // stays alive for the next packet.
                let held = match input.slot() {
                    Ok(held) => held,
                    Err(error) if error.kind() == ErrorKind::InvalidData => continue,
                    Err(error) => return Err(error),
                };
                input.take(3)?; // cursor x/y/z
                input.finish()?;
                // #1318: vanilla spawn protection for every block-targeted
                // click that rides packet 8: placement, chest/furnace/
                // hopper/brewing/anvil opening, button/lever/door/note-block
                // use and decoration interaction. Inside the protected
                // square a non-operator gets the authoritative clicked
                // block back (0x23) and nothing mutates. Both the clicked
                // column (covers use/open actions on a protected block) and
                // the face-adjacent column where a new block would land
                // (covers reaching into the square from outside) are tested.
                // The air-use sentinel (face -1 at -1,255,-1) is not a
                // block action, so eating, bow-draw, fishing and throwing
                // stay available. Never a kick.
                let place_target = match face {
                    0 => Some((x, y - 1, z)),
                    1 => Some((x, y + 1, z)),
                    2 => Some((x, y, z - 1)),
                    3 => Some((x, y, z + 1)),
                    4 => Some((x - 1, y, z)),
                    5 => Some((x + 1, y, z)),
                    _ => None,
                };
                let touches_protection = spawn_guard.blocks(x, z)
                    || place_target.is_some_and(|(tx, _, tz)| spawn_guard.blocks(tx, tz));
                if (0..=5).contains(&face) && world::in_bounds(x, y, z) && touches_protection {
                    let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let event = block_change_event(&w, x, y, z);
                    drop(w);
                    send(s, event.id, &event.body)?;
                    continue;
                }

                // Protocol 5 Use Item: air target is (-1,255,-1), face -1.
                // Only an authenticated, selected inventory stack can be used.
                if x == -1 && y == 255 && z == -1 && face == -1 {
                    if inventory.can_place(held) && inventory.held().is_some_and(|s| s.id == 395) {
                        let mut map_storage = maps.lock().map_err(|_| bad("map lock poisoned"))?;
                        let current_x = player.x.floor() as i32;
                        let current_z = player.z.floor() as i32;
                        if let Some((next_maps, new_id)) =
                            map_storage.stage_new(current_x, current_z)?
                        {
                            let mut remaining = inventory.clone();
                            let _ = remaining.consume_held();
                            if remaining
                                .receive_stack(Stack {
                                    id: 358,
                                    count: 1,
                                    damage: new_id,
                                    nbt: None,
                                })
                                .is_some()
                            {
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (inventory_path, remaining.encoded()?),
                                        (map_path, next_maps.encoded()?),
                                    ],
                                )?;
                                *inventory = remaining;
                                *map_storage = next_maps;
                                send(s, 0x30, &inventory.window_items())?;
                            }
                        }
                    }
                    if !survival {
                        continue;
                    }
                    if let Some(stack) = inventory.held() {
                        if inventory.can_place(held) {
                            if stack.id == 261 {
                                bow_start = Some(now_tick);
                            } else if stack.id == 346 {
                                let mut state =
                                    fishing.lock().map_err(|_| bad("fishing mutex poisoned"))?;
                                if state.has_float(entity_id) {
                                    let mut candidate_state = state.clone();
                                    if let Some(reel) = candidate_state.reel(entity_id, now_tick) {
                                        let mut candidate = inventory.clone();
                                        if candidate.wear_fishing_rod() {
                                            let mut spawned = Vec::new();
                                            if let Some(loot) = reel.loot {
                                                if candidate.receive_stack(loot).is_none() {
                                                    // Never silently discard a caught item when
                                                    // the inventory is full. Stage it as a
                                                    // real ground entity and commit both files.
                                                    let mut ground =
                                                        ground_items.lock().map_err(|_| {
                                                            bad("ground items mutex poisoned")
                                                        })?;
                                                    if !ground.has_capacity_for(1) {
                                                        // Preserve the active bobber and rod:
                                                        // no item is created or consumed.
                                                        continue;
                                                    }
                                                    let at = (
                                                        player.x.floor() as i32,
                                                        player.y.floor() as i32,
                                                        player.z.floor() as i32,
                                                    );
                                                    let (staged, dropped) = ground.stage_put_many(
                                                        &[loot],
                                                        at,
                                                        DropSource::BlockBreak,
                                                    )?;
                                                    journal::commit(
                                                        &world_path
                                                            .with_extension("pending-txn.json"),
                                                        &[
                                                            (inventory_path, candidate.encoded()?),
                                                            (ground_path, staged.encoded()?),
                                                        ],
                                                    )?;
                                                    *ground = staged;
                                                    spawned = dropped;
                                                } else {
                                                    candidate.save(inventory_path)?;
                                                }
                                            } else {
                                                candidate.save(inventory_path)?;
                                            }
                                            *inventory = candidate;
                                            *state = candidate_state;
                                            drop(state);
                                            send(s, 0x30, &inventory.window_items())?;
                                            for drop in spawned {
                                                for packet in drop.spawn() {
                                                    hub.broadcast(packet);
                                                }
                                            }
                                            for event in reel.events {
                                                hub.broadcast(event);
                                            }
                                        }
                                    }
                                } else if let Some(event) =
                                    state.cast(entity_id, *player, yaw, pitch, now_tick)
                                {
                                    drop(state);
                                    hub.broadcast_in_view(*player, event);
                                }
                            } else if throwables::Kind::from_item(stack.id).is_some() {
                                let mut state = throwables
                                    .lock()
                                    .map_err(|_| bad("throwables lock poisoned"))?;
                                // Under the bounded lock the item is paid for
                                // before the newly spawned entity is public.
                                let mut next = inventory.clone();
                                if state.can_launch(stack.id, entity_id, name, *player, yaw, pitch)
                                    && next.consume_held()
                                {
                                    // Persist first: failure never leaves an unpaid
                                    // projectile. The same lock covers preflight + launch.
                                    next.save(inventory_path)?;
                                    let event = state
                                        .launch(stack.id, entity_id, name, *player, yaw, pitch)
                                        .ok_or_else(|| {
                                            bad("projectile launch after preflight failed")
                                        })?;
                                    *inventory = next;
                                    drop(state);
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                    hub.broadcast_in_view(*player, event);
                                }
                            } else if vitals.can_eat(stack)
                                || (stack.id == 373 && brewing::effect(stack).is_some())
                                || stack.id == 335
                            // milk is drinkable at full hunger
                            {
                                eating = Some((now_tick, stack));
                            }
                        }
                    }
                    continue;
                }
                // A fence click ties all of this player's nearby lead endpoints.
                // Re-clicking a tied knot releases the anchored animals.
                if survival
                    && (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 85
                {
                    let anchor = [x, y, z];
                    let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                    let mut effects = creatures.tie_fence(entity_id, anchor);
                    if effects.is_empty() {
                        effects = creatures.untie_fence(anchor);
                    }
                    for effect in effects {
                        hub.broadcast(effect);
                    }
                    continue;
                }
                // Minecart item 328 places a bounded rideable cart on rails;
                // chest minecart item 342 places the same cart with a
                // persistent 27-slot container.
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && inventory
                        .held()
                        .is_some_and(|item| matches!(item.id, 328 | 342))
                    && inventory.can_place(held)
                {
                    let is_chest_cart = inventory.held().is_some_and(|item| item.id == 342);
                    let railway = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let position = PlayerPosition {
                        x: f64::from(x) + 0.5,
                        y: f64::from(y) + 0.5,
                        z: f64::from(z) + 0.5,
                    };
                    let mut carts = minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?;
                    if carts.can_place(&railway, position) {
                        let candidate = if survival {
                            let mut candidate = inventory.clone();
                            if !candidate.consume_held() {
                                continue;
                            }
                            Some(candidate)
                        } else {
                            None
                        };
                        let mut staged_carts = carts.clone();
                        let new_id = staged_carts.next_cart_id();
                        let spawned = staged_carts
                            .place(&railway, position, now_tick, is_chest_cart)
                            .ok_or_else(|| bad("minecart vanished after preflight"))?;
                        let metadata = new_id.and_then(|id| staged_carts.metadata_event(id));
                        let cart_file = Minecarts::location(world_path);
                        let debited = if let Some(candidate) = candidate {
                            // Survival debit and placement must be one transaction.
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (cart_file.as_path(), staged_carts.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            true
                        } else {
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[(cart_file.as_path(), staged_carts.encoded()?)],
                            )?;
                            false
                        };
                        *carts = staged_carts;
                        drop(carts);
                        drop(railway);
                        if debited {
                            send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                        }
                        hub.broadcast_in_view(position, spawned);
                        if let Some(metadata) = metadata {
                            hub.broadcast_in_view(position, metadata);
                        }
                    }
                    continue;
                }
                // Boat item 333 places a bounded entity on a water block.
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && inventory.held().is_some_and(|item| item.id == 333)
                    && inventory.can_place(held)
                {
                    let water = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let spawn_at = PlayerPosition {
                        x: f64::from(x) + 0.5,
                        y: f64::from(y) + 0.45,
                        z: f64::from(z) + 0.5,
                    };
                    let mut state = boats.lock().map_err(|_| bad("boats mutex poisoned"))?;
                    if state.can_place(&water, spawn_at) {
                        let candidate = if survival {
                            let mut candidate = inventory.clone();
                            if !candidate.consume_held() {
                                continue;
                            }
                            Some(candidate)
                        } else {
                            None
                        };
                        let mut staged = state.clone();
                        let spawned = staged
                            .place(&water, spawn_at, now_tick)
                            .ok_or_else(|| bad("boat vanished between preflight and placement"))?;
                        let boat_file = Boats::location(world_path);
                        if let Some(candidate) = candidate {
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (boat_file.as_path(), staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                        } else {
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[(boat_file.as_path(), staged.encoded()?)],
                            )?;
                        }
                        *state = staged;
                        drop(state);
                        drop(water);
                        hub.broadcast_in_view(spawn_at, spawned);
                    }
                    continue;
                }
                // Cauldrons, End eyes and bone meal use the authoritative
                // selected slot. Multi-block trees/portals use one world commit.
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && inventory.can_place(held)
                {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    if let Some(changes) = use_special_item(
                        &mut w,
                        world_path,
                        inventory,
                        inventory_path,
                        survival,
                        (x, y, z),
                    )? {
                        for (cx, cy, cz) in changes {
                            hub.broadcast(block_change_event(&w, cx, cy, cz));
                        }
                        if survival {
                            send(s, 0x30, &inventory.window_items())?;
                        }
                        continue;
                    }
                }
                // Item frames and paintings are hanging entities, not blocks.
                if (2..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && inventory.can_place(held)
                    && inventory
                        .held()
                        .is_some_and(|stack| matches!(stack.id, 321 | 389))
                {
                    let stack = inventory
                        .held()
                        .ok_or_else(|| bad("missing hanging item"))?;
                    let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let mut hanging_state =
                        hangings.lock().map_err(|_| bad("hanging lock poisoned"))?;
                    if let Some((next, placed)) =
                        hanging_state.stage_place(&terrain, (x, y, z), face, stack.id)?
                    {
                        if survival {
                            let mut candidate = inventory.clone();
                            if candidate.consume_held() {
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (inventory_path, candidate.encoded()?),
                                        (hanging_path, next.encoded()?),
                                    ],
                                )?;
                                *inventory = candidate;
                                *hanging_state = next;
                                send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                for event in placed.spawn()? {
                                    hub.broadcast(event);
                                }
                            }
                        } else {
                            next.save(hanging_path)?;
                            *hanging_state = next;
                            for event in placed.spawn()? {
                                hub.broadcast(event);
                            }
                        }
                    }
                    continue;
                }
                // World-owned decoration interactions precede ordinary item placement.
                if (0..=5).contains(&face) && world::in_bounds(x, y, z) && near(location, x, y, z) {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let block = w.get(x, y, z);
                    let pos = (x, y, z);
                    match block >> 4 {
                        25 => {
                            let pitch = decorations
                                .lock()
                                .map_err(|_| bad("decorations lock poisoned"))?
                                .next_note(decoration_path, pos)?;
                            if w.get(x, y + 1, z) == 0 {
                                let instrument = decorations::instrument(w.get(x, y - 1, z) >> 4);
                                hub.broadcast(Event {
                                    id: 0x24,
                                    body: decorations::note_action(pos, instrument, pitch),
                                });
                            }
                            continue;
                        }
                        92 => {
                            if survival && vitals.health > 0.0 && vitals.food < 20 {
                                let bites = block & 7;
                                if bites <= 5 {
                                    let next = if bites == 5 {
                                        0
                                    } else {
                                        (92 << 4) | (bites + 1)
                                    };
                                    if w.update_and_save(world_path, x, y, z, next)? {
                                        vitals.food = (vitals.food + 2).min(20);
                                        vitals.saturation =
                                            (vitals.saturation + 0.4).min(vitals.food as f32);
                                        player.save_state_in_dimension(
                                            player_path,
                                            *vitals,
                                            session_dimension.protocol_id() as i32,
                                        )?;
                                        send(s, 0x06, &health_packet(*vitals))?;
                                        hub.broadcast(block_change_event(&w, x, y, z));
                                    }
                                }
                            }
                            continue;
                        }
                        84 => {
                            let mut stored = decorations
                                .lock()
                                .map_err(|_| bad("decorations lock poisoned"))?;
                            if let Some(disc) = stored.record(pos) {
                                let mut candidate = inventory.clone();
                                if !survival
                                    || candidate
                                        .receive_stack(Stack {
                                            id: disc,
                                            count: 1,
                                            damage: 0,
                                            nbt: None,
                                        })
                                        .is_some()
                                {
                                    let staged = stored.stage_record(pos, None)?;
                                    let mut changes = vec![(decoration_path, staged.encoded()?)];
                                    if survival {
                                        changes.push((inventory_path, candidate.encoded()?));
                                    }
                                    journal::commit(
                                        &world_path.with_extension("pending-txn.json"),
                                        &changes,
                                    )?;
                                    *stored = staged;
                                    w.update_and_save(world_path, x, y, z, 84 << 4)?;
                                    if survival {
                                        *inventory = candidate;
                                        send(s, 0x30, &inventory.window_items())?;
                                    }
                                    hub.broadcast(block_change_event(&w, x, y, z));
                                    hub.broadcast(Event {
                                        id: 0x28,
                                        body: decorations::disc_event(pos, None),
                                    });
                                }
                            } else if inventory.can_place(held)
                                && inventory
                                    .held()
                                    .is_some_and(|item| (2256..=2267).contains(&item.id))
                            {
                                let disc = inventory.held().unwrap().id;
                                let mut candidate = inventory.clone();
                                if !survival || candidate.consume_held() {
                                    let staged = stored.stage_record(pos, Some(disc))?;
                                    let mut changes = vec![(decoration_path, staged.encoded()?)];
                                    if survival {
                                        changes.push((inventory_path, candidate.encoded()?));
                                    }
                                    journal::commit(
                                        &world_path.with_extension("pending-txn.json"),
                                        &changes,
                                    )?;
                                    *stored = staged;
                                    if survival {
                                        *inventory = candidate;
                                        send(s, 0x30, &inventory.window_items())?;
                                    }
                                    w.update_and_save(world_path, x, y, z, (84 << 4) | 1)?;
                                    hub.broadcast(block_change_event(&w, x, y, z));
                                    hub.broadcast(Event {
                                        id: 0x28,
                                        body: decorations::disc_event(pos, Some(disc)),
                                    });
                                }
                            }
                            continue;
                        }
                        140 => {
                            let mut stored = decorations
                                .lock()
                                .map_err(|_| bad("decorations lock poisoned"))?;
                            if let Some(stack) = stored.pot(pos) {
                                let mut candidate = inventory.clone();
                                if !survival || candidate.receive_stack(stack).is_some() {
                                    let staged = stored.stage_pot(pos, None)?;
                                    let mut changes = vec![(decoration_path, staged.encoded()?)];
                                    if survival {
                                        changes.push((inventory_path, candidate.encoded()?));
                                    }
                                    journal::commit(
                                        &world_path.with_extension("pending-txn.json"),
                                        &changes,
                                    )?;
                                    *stored = staged;
                                    if survival {
                                        *inventory = candidate;
                                        send(s, 0x30, &inventory.window_items())?;
                                    }
                                    hub.broadcast(Event {
                                        id: 0x35,
                                        body: decorations::pot_packet(pos, None)?,
                                    });
                                }
                            } else if inventory.can_place(held)
                                && inventory
                                    .held()
                                    .is_some_and(decorations::pot_item_supported)
                            {
                                let item = inventory.held().unwrap();
                                let plant = Stack { count: 1, ..item };
                                let mut candidate = inventory.clone();
                                if !survival || candidate.consume_held() {
                                    let staged = stored.stage_pot(pos, Some(plant))?;
                                    let mut changes = vec![(decoration_path, staged.encoded()?)];
                                    if survival {
                                        changes.push((inventory_path, candidate.encoded()?));
                                    }
                                    journal::commit(
                                        &world_path.with_extension("pending-txn.json"),
                                        &changes,
                                    )?;
                                    *stored = staged;
                                    if survival {
                                        *inventory = candidate;
                                        send(s, 0x30, &inventory.window_items())?;
                                    }
                                    hub.broadcast(Event {
                                        id: 0x35,
                                        body: decorations::pot_packet(pos, Some(plant))?,
                                    });
                                }
                            }
                            continue;
                        }
                        63 | 68 => continue, // signs are editable only immediately after placement
                        _ => {}
                    }
                }
                // Hoe -> farmland. In Survival, commit tool wear first;
                // no item is consumed for tilling soil.
                if face == 1
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && inventory.can_place(held)
                    && inventory
                        .held()
                        .is_some_and(|stack| matches!(stack.id, 290..=294))
                {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    if matches!(w.get(x, y, z) >> 4, 2 | 3) && w.get(x, y + 1, z) == 0 {
                        let mut after = inventory.clone();
                        if !survival || after.wear_held_tool() {
                            if survival {
                                after.save(inventory_path)?;
                            }
                            if w.update_and_save(world_path, x, y, z, 60 << 4)? {
                                if survival {
                                    *inventory = after;
                                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                                }
                                hub.broadcast(block_change_event(&w, x, y, z));
                            }
                        }
                        continue;
                    }
                }
                // Server-owned switch/button/door/repeater interaction.
                if (0..=5).contains(&face) && world::in_bounds(x, y, z) && near(location, x, y, z) {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let id = w.get(x, y, z) >> 4;
                    if matches!(id, 69 | 77 | 143 | 64 | 71 | 96 | 93 | 94 | 107 | 149 | 150) {
                        let changed = w.interact_device(world_path, x, y, z)?;
                        for (cx, cy, cz) in changed {
                            let event = block_change_event(&w, cx, cy, cz);
                            // Apply the saved door/device state to the clicking
                            // player immediately; other clients get exactly one
                            // matching change through their Hub mailboxes.
                            send(s, event.id, &event.body)?;
                            hub.broadcast_except(entity_id, event);
                        }
                        continue;
                    }
                }
                if (0..=5).contains(&face) && world::in_bounds(x, y, z) && near(location, x, y, z) {
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let old = w.get(x, y, z);
                    if old >> 4 == 69 {
                        if w.update_and_save(world_path, x, y, z, old ^ 8)? {
                            hub.broadcast(block_change_event(&w, x, y, z));
                        }
                        continue;
                    }
                }
                // Two-part bed placement runs through the ordinary block
                // path below: item 355 maps to block 26, the horizontal
                // facing follows vanilla's ItemBed#onItemUse
                // (floor(yaw * 4 / 360 + 0.5) & 3), and World::place_bed
                // commits the foot and head cells in one save with the
                // survival item consumed beforehand.
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 26
                {
                    let time = clock.day_time();
                    if survival && (12542..=23458).contains(&time) {
                        let mut candidate = inventory.clone();
                        candidate.set_bed_spawn(x, y, z)?;
                        candidate.save(inventory_path)?;
                        // A newly claimed bed supersedes an earlier /spawnpoint.
                        // The override is kept separately from mode inventories.
                        spawnpoint::clear(player_path)?;
                        *inventory = candidate;
                        let mut packet = Vec::new();
                        packet.extend_from_slice(&entity_id.to_be_bytes());
                        packet.extend_from_slice(&x.to_be_bytes());
                        packet.push(y as u8);
                        packet.extend_from_slice(&z.to_be_bytes());
                        send(s, 0x0a, &packet)?;
                        // Each session votes only after successfully using a
                        // valid bed. Time advances when *all* Overworld
                        // sessions have voted, not merely on the first use.
                        hub.enter_bed(entity_id)?;
                    } else if survival {
                        as_chat(s, "You can only sleep at night.")?;
                    }
                    continue;
                }
                // A1/A3: Command block GUI. Vanilla 1.7.10 requires the
                // creative capability plus permission level 2 to open the
                // editor; project policy additionally requires a *verified*
                // operator (documented stricter deviation, docs/28 A3).
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == command_blocks::COMMAND_BLOCK_ID
                {
                    if survival || administration.operator_level(name, verified_uuid)? < 2 {
                        as_chat(s, "You do not have permission to edit this command block.")?;
                    } else {
                        let position = (x, y, z);
                        let stored = command_blocks
                            .lock()
                            .map_err(|_| bad("command block lock poisoned"))?;
                        let body = command_blocks::gui_packet(
                            position,
                            stored.command_block(position).as_ref(),
                        )?;
                        drop(stored);
                        // S35 action 2 makes a creative 1.7.10 client open
                        // GuiCommandBlock with the stored command prefilled.
                        send(s, 0x35, &body)?;
                    }
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && matches!(
                        world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(x, y, z)
                            >> 4,
                        61 | 62
                    )
                {
                    let pos = (x, y, z);
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = Some(pos);
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    let guard = furnaces.lock().map_err(|_| bad("furnace lock poisoned"))?;
                    last_furnace_view = guard.get(pos);
                    drop(guard);
                    let opened =
                        window_open::encode(active_window, WindowKind::Furnace, "Furnace", 3)?;
                    send(s, 0x2d, &opened)?;
                    send(
                        s,
                        0x30,
                        &inventory.furnace_window_items(active_window, &last_furnace_view),
                    )?;
                    for property in last_furnace_view.properties(active_window) {
                        send(s, 0x31, &property)?;
                    }
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                // Ender Chest storage follows the player, not the block:
                // all Ender Chests in every dimension open the same 27 slots.
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 130
                {
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_chest = None;
                    active_cart = None;
                    active_chest_partner = None;
                    active_ender_chest = Some((x, y, z));
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    let opened =
                        window_open::encode(active_window, WindowKind::Chest, "Ender Chest", 27)?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &inventory.ender_chest_window_items(active_window))?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && matches!(
                        world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(x, y, z)
                            >> 4,
                        54 | 146
                    )
                {
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    let pos = (x, y, z);
                    active_chest = Some(pos);
                    active_ender_chest = None;
                    active_cart = None;
                    active_chest_partner = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))
                        .map(|w| chest_neighbor(&w, pos))?;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    let generated_loot = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .generated_dungeon_loot(pos.0, pos.1, pos.2);
                    let mut guard = chests.lock().map_err(|_| bad("chest lock poisoned"))?;
                    if let Some(loot) = generated_loot {
                        guard.initialize_generated(chest_path, pos, loot)?;
                    }
                    let items = inventory.chest_window_items(
                        active_window,
                        &chest_window_state(&guard, pos, active_chest_partner),
                    );
                    observed_chest_revision = guard.revision();
                    drop(guard);
                    let slots = if active_chest_partner.is_some() {
                        54
                    } else {
                        27
                    };
                    let opened =
                        window_open::encode(active_window, WindowKind::Chest, "Chest", slots)?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &items)?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 117
                {
                    let pos = (x, y, z);
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_brewer = Some(pos);
                    active_beacon = None;
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    let guard = brewers.lock().map_err(|_| bad("brewer lock poisoned"))?;
                    last_brewer_view = guard.get(pos);
                    drop(guard);
                    let opened = window_open::encode(
                        active_window,
                        WindowKind::BrewingStand,
                        "Brewing Stand",
                        4,
                    )?;
                    send(s, 0x2d, &opened)?;
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &last_brewer_view.slots),
                    )?;
                    send(s, 0x31, &last_brewer_view.property(active_window))?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 138
                {
                    // Server-owned Beacon GUI: one payment slot. The stored
                    // selection and pyramid level are announced with the
                    // vanilla 0x35 action-3 tile update right after the
                    // window items; GuiBeacon gates its buttons on Levels.
                    let pos = (x, y, z);
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_beacon = Some(pos);
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    last_beacon_view = beacons
                        .lock()
                        .map_err(|_| bad("beacon lock poisoned"))?
                        .get(pos);
                    last_beacon_level = {
                        let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        terrain.beacon_level(x, y, z)
                    };
                    let opened =
                        window_open::encode(active_window, WindowKind::Beacon, "Beacon", 1)?;
                    send(s, 0x2d, &opened)?;
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &[last_beacon_view.payment]),
                    )?;
                    send(
                        s,
                        0x35,
                        &beacon::tile_update(
                            pos,
                            last_beacon_view.primary,
                            last_beacon_view.secondary,
                            last_beacon_level,
                        )?,
                    )?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && matches!(
                        world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(x, y, z)
                            >> 4,
                        23 | 158
                    )
                {
                    // Resolve the block before locking device storage, keeping
                    // the world/device lock ordering unchanged.
                    let block_id = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4;
                    let Some(title) = dispensers::window_title(block_id) else {
                        // The block may have been replaced after the initial check.
                        continue;
                    };
                    let pos = (x, y, z);
                    let guard = devices.lock().map_err(|_| bad("device lock poisoned"))?;
                    last_device_view = guard.slots(pos);
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_device = Some(pos);
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    let items = inventory.chest_window_items(active_window, &last_device_view);
                    drop(guard);
                    let kind = if block_id == 158 {
                        WindowKind::Dropper
                    } else {
                        WindowKind::Dispenser
                    };
                    let opened = window_open::encode(
                        active_window,
                        kind,
                        title,
                        dispensers::DEVICE_SLOTS as u8,
                    )?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &items)?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 154
                {
                    let pos = (x, y, z);
                    let mut guard = hoppers.lock().map_err(|_| bad("hopper lock poisoned"))?;
                    guard.register(hopper_path, pos)?;
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_hopper = Some(pos);
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    observed_hopper_revision = guard.revision();
                    let items = inventory.chest_window_items(active_window, &guard.slots(pos));
                    drop(guard);
                    let opened =
                        window_open::encode(active_window, WindowKind::Hopper, "Hopper", 5)?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &items)?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 116
                {
                    // Enchanting table is a one-slot, non-storage window.
                    // Offers are seeded per opening (and per input change);
                    // the C11 handler applies them through enchanting::apply,
                    // which preserves unknown ItemStack NBT fields.
                    let shelves = {
                        let guard = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        workstations::bookshelf_count(|dx, dy, dz| {
                            let (bx, by, bz) = (x + dx, y + dy, z + dz);
                            if world::in_bounds(bx, by, bz) {
                                guard.get(bx, by, bz) >> 4
                            } else {
                                0
                            }
                        })
                    };
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = Some((x, y, z));
                    enchant_shelves = shelves;
                    enchant_seed = rand::random();
                    enchant_offers = if inventory.enchanting_available() {
                        workstations::enchanting_costs(enchant_shelves, enchant_seed)
                    } else {
                        [0; 3]
                    };
                    let opened = window_open::encode(
                        active_window,
                        WindowKind::EnchantingTable,
                        "Enchant",
                        0,
                    )?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &inventory.enchanting_window_items(active_window))?;
                    for (property, cost) in enchant_offers.iter().copied().enumerate() {
                        let mut update = vec![active_window];
                        update.extend_from_slice(&(property as i16).to_be_bytes());
                        update.extend_from_slice(&(cost as i16).to_be_bytes());
                        send(s, 0x31, &update)?;
                    }
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 145
                {
                    active_window = next_window;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = Some((x, y, z));
                    inventory.clear_anvil_name();
                    active_enchant = None;
                    active_horse = None;
                    let opened =
                        window_open::encode(active_window, WindowKind::Anvil, "Repair & Name", 0)?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &inventory.anvil_window_items(active_window))?;
                    send(s, 0x31, &inventory.anvil_cost_property(active_window))?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face)
                    && world::in_bounds(x, y, z)
                    && near(location, x, y, z)
                    && world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(x, y, z)
                        >> 4
                        == 58
                {
                    // The 1.7.10 crafting table is a non-storage window.
                    // Window 0 is always the player's personal 2x2 grid.
                    active_window = next_window;
                    active_chest = None;
                    active_cart = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    next_window = if next_window >= 100 {
                        1
                    } else {
                        next_window + 1
                    };
                    let opened = window_open::encode(
                        active_window,
                        WindowKind::CraftingTable,
                        "Crafting",
                        0,
                    )?;
                    send(s, 0x2d, &opened)?;
                    send(s, 0x30, &inventory.window_items_for(active_window))?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    continue;
                }
                if (0..=5).contains(&face) && world::in_bounds(x, y, z) && near(location, x, y, z) {
                    let (nx, ny, nz) = match face {
                        0 => (x, y - 1, z),
                        1 => (x, y + 1, z),
                        2 => (x, y, z - 1),
                        3 => (x, y, z + 1),
                        4 => (x - 1, y, z),
                        _ => (x + 1, y, z),
                    };
                    let mut w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let mut changed = false;
                    // The skull type is erased the moment the held item is
                    // consumed; capture it at the commit points below and
                    // publish after the block-change broadcast.
                    let mut placed_skull: Option<u8> = None;
                    // Only the selected server-held stack may place blocks.
                    if inventory.can_place(held) {
                        if let Some(stack) = inventory.held() {
                            // Item -> block conversion is the pure 1.7.10
                            // placement table (unit-tested). Items with no
                            // block mapping keep their own id and fail the
                            // placeability gate below, which answers with the
                            // visible air resync instead of minting a block.
                            let block_id = placement_block_for(stack.id, stack.damage, face);
                            let invalid_chest_merge = matches!(block_id, 54 | 146)
                                && !can_place_chest(&w, (nx, ny, nz), block_id);
                            // A double chest must share one front direction.
                            // The front is perpendicular to the adjoining axis.
                            let chest_partner = if matches!(block_id, 54 | 146) {
                                [
                                    (nx - 1, ny, nz),
                                    (nx + 1, ny, nz),
                                    (nx, ny, nz - 1),
                                    (nx, ny, nz + 1),
                                ]
                                .into_iter()
                                .find(|&(cx, cy, cz)| w.get(cx, cy, cz) >> 4 == block_id)
                            } else {
                                None
                            };
                            let metadata = if matches!(block_id, 54 | 146) {
                                let preferred = horizontal_placement_facing(yaw);
                                match chest_partner {
                                    Some((cx, _, _)) if cx != nx => {
                                        if matches!(preferred, 2 | 3) {
                                            preferred
                                        } else if location.2 > f64::from(nz) + 0.5 {
                                            3
                                        } else {
                                            2
                                        }
                                    }
                                    Some(_) => {
                                        if matches!(preferred, 4 | 5) {
                                            preferred
                                        } else if location.0 > f64::from(nx) + 0.5 {
                                            5
                                        } else {
                                            4
                                        }
                                    }
                                    None => preferred,
                                }
                            } else if matches!(block_id, 61 | 62) {
                                horizontal_placement_facing(yaw)
                            } else if block_id == 120 {
                                end_frame_placement_facing(location, (nx, ny, nz))
                            } else if block_id == 63 {
                                ((yaw.rem_euclid(360.0) * 16.0 / 360.0).round() as u16) & 15
                            } else if block_id == 68 {
                                face as u16
                            } else if block_id == 131 {
                                // Hook orientation is its outward face (0=S,
                                // 1=W, 2=N, 3=E), not the wall-torch metadata.
                                match face {
                                    2 => 2,
                                    3 => 0,
                                    4 => 1,
                                    5 => 3,
                                    _ => 0,
                                }
                            } else if block_id == 69 {
                                lever_attachment_metadata(face, yaw)
                                    .expect("valid clicked face must map to a lever mounting face")
                            } else if matches!(block_id, 50 | 75 | 76 | 77 | 143) {
                                torch_attachment_metadata(face).unwrap_or(0)
                            } else if matches!(block_id, 29 | 33) {
                                piston_placement_facing(yaw, location, (nx, ny, nz))
                            } else if block_id == 96 {
                                match face {
                                    2 => 1,
                                    3 => 0,
                                    4 => 3,
                                    5 => 2,
                                    _ => 0,
                                }
                            } else if matches!(block_id, 64 | 71 | 93 | 149 | 26) {
                                // Beds and doors take the horizontal facing
                                // the player looks toward; the head half gets
                                // the upper-bit inside place_bed.
                                ((yaw.rem_euclid(360.0) / 90.0).round() as u16) & 3
                            } else if block_id == 127 {
                                // Cocoa attaches to the side of a jungle log.
                                match face {
                                    2 => 0,
                                    3 => 2,
                                    4 => 3,
                                    5 => 1,
                                    _ => 0,
                                }
                            } else if block_id == 144 {
                                // BlockSkull#onBlockPlaced: floor(yaw*4/360 + 0.5) & 3
                                // body rotation; the type lives in the tile entity.
                                ((yaw.rem_euclid(360.0) * 4.0 / 360.0).round() as u16) & 3
                            } else if matches!(
                                block_id,
                                53 | 67 | 108 | 109 | 114 | 128 | 134 | 135 | 136 | 156 | 163 | 164
                            ) {
                                // 1.7.10 stair orientation and inverted-half bit.
                                let direction = ((yaw.rem_euclid(360.0) / 90.0).round() as u16) & 3;
                                direction | if face == 0 { 4 } else { 0 }
                            } else if block_id == 107 {
                                ((yaw.rem_euclid(360.0) / 90.0).round() as u16) & 3
                            } else if matches!(
                                block_id,
                                59 | 141 | 142 | 104 | 105 | 81 | 83 | 115 | 8 | 10
                            ) {
                                0
                            } else {
                                stack.damage as u16 & 15
                            };
                            // Vanilla's canPlaceBlockAt aborts when the new
                            // collision box would overlap the placer itself;
                            // jumping and placing on the clicked ground face
                            // must not bury the player in the fresh block.
                            let hits_placer = physics::block_hits_player(
                                (nx, ny, nz),
                                block_id,
                                metadata,
                                &PlayerPosition {
                                    x: location.0,
                                    y: location.1,
                                    z: location.2,
                                },
                            );
                            // World#checkNoEntityCollision tests *every*
                            // collidable entity, not just the placer: a third
                            // party must not be able to bury another player
                            // inside the fresh block. Peers' live foot
                            // positions come from the session hub; the placer
                            // is checked above via its authoritative location.
                            let peers: Vec<PlayerPosition> = hub
                                .participants()?
                                .into_iter()
                                .filter(|(id, _)| *id != entity_id)
                                .map(|(_, position)| position)
                                .collect();
                            let hits_peer = physics::block_hits_any_entity(
                                (nx, ny, nz),
                                block_id,
                                metadata,
                                &peers,
                            );
                            // A1/A3: command blocks place only in creative for a
                            // verified level-2 operator (stricter than vanilla
                            // 1.7.10, which gates placement not at all).
                            let command_block_allowed = block_id
                                == command_blocks::COMMAND_BLOCK_ID
                                && !survival
                                && administration.operator_level(name, verified_uuid)? >= 2;
                            if block_id == command_blocks::COMMAND_BLOCK_ID
                                && !command_block_allowed
                            {
                                // A1/A3: the block never enters the world, and the
                                // refusal is visible instead of a silent echo.
                                as_chat(s, "You do not have permission to place a command block.")?;
                            }
                            if (world::is_placeable(block_id)
                                || block_id == 61
                                || command_block_allowed)
                                && w.can_support(nx, ny, nz, (block_id << 4) | metadata)
                                && block_id != 7
                                && (block_id != 131 || (2..=5).contains(&face))
                                && (!matches!(block_id, 50 | 75 | 76)
                                    || torch_attachment_metadata(face).is_some())
                                && !invalid_chest_merge
                                && !hits_placer
                                && !hits_peer
                                && w.get(x, y, z) != 0
                                && w.get(nx, ny, nz) == 0
                                && near(location, nx, ny, nz)
                            {
                                if survival {
                                    let mut remaining = inventory.clone();
                                    let removed = remaining.consume_held();
                                    let bucket_ok = if matches!(stack.id, 326 | 327) {
                                        remaining
                                            .receive_stack(Stack {
                                                id: 325,
                                                count: 1,
                                                damage: 0,
                                                nbt: None,
                                            })
                                            .is_some()
                                    } else {
                                        true
                                    };
                                    if removed && bucket_ok {
                                        // Persist item consumption before the world edit so a
                                        // crash cannot grant a free block on restart.
                                        remaining.save(inventory_path)?;
                                        match if matches!(block_id, 64 | 71) {
                                            w.place_door(world_path, nx, ny, nz, block_id, metadata)
                                        } else if block_id == 26 {
                                            w.place_bed(world_path, nx, ny, nz, metadata)
                                        } else if let Some(partner) = chest_partner {
                                            w.update_many_and_save(
                                                world_path,
                                                &[
                                                    (nx, ny, nz, (block_id << 4) | metadata),
                                                    (
                                                        partner.0,
                                                        partner.1,
                                                        partner.2,
                                                        (block_id << 4) | metadata,
                                                    ),
                                                ],
                                            )
                                        } else {
                                            w.update_and_save(
                                                world_path,
                                                nx,
                                                ny,
                                                nz,
                                                (block_id << 4) | metadata,
                                            )
                                        } {
                                            Ok(true) => {
                                                *inventory = remaining;
                                                changed = true;
                                                send(s, 0x30, &inventory.window_items())?;
                                            }
                                            Ok(false) => {
                                                inventory.save(inventory_path)?;
                                            }
                                            Err(error) => {
                                                inventory.save(inventory_path)?;
                                                return Err(error);
                                            }
                                        }
                                    }
                                } else {
                                    changed = if matches!(block_id, 64 | 71) {
                                        w.place_door(world_path, nx, ny, nz, block_id, metadata)?
                                    } else if block_id == 26 {
                                        w.place_bed(world_path, nx, ny, nz, metadata)?
                                    } else if let Some(partner) = chest_partner {
                                        w.update_many_and_save(
                                            world_path,
                                            &[
                                                (nx, ny, nz, (block_id << 4) | metadata),
                                                (
                                                    partner.0,
                                                    partner.1,
                                                    partner.2,
                                                    (block_id << 4) | metadata,
                                                ),
                                            ],
                                        )?
                                    } else {
                                        w.update_and_save(
                                            world_path,
                                            nx,
                                            ny,
                                            nz,
                                            (block_id << 4) | metadata,
                                        )?
                                    };
                                }
                                if changed && block_id == 154 {
                                    hoppers
                                        .lock()
                                        .map_err(|_| bad("hopper lock poisoned"))?
                                        .register(hopper_path, (nx, ny, nz))?;
                                }
                                if changed && block_id == 144 {
                                    placed_skull = Some(stack.damage.min(6) as u8);
                                }
                            }
                        }
                    } else {
                        send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                    }
                    if world::in_bounds(nx, ny, nz) {
                        let event = block_change_event(&w, nx, ny, nz);
                        if changed {
                            // Vanilla plays the block's step-sound place
                            // sample at the block centre; the 1.7.10 client
                            // does not synthesize it from C08, so without
                            // this the placement is silent.
                            let placed = w.get(nx, ny, nz) >> 4;
                            let sound = sounds::named_sound_body(
                                sounds::placement_sound(placed),
                                nx as f64 + 0.5,
                                ny as f64 + 0.5,
                                nz as f64 + 0.5,
                                sounds::placement_volume(placed),
                                sounds::placement_pitch(placed),
                            )?;
                            hub.broadcast(event);
                            hub.broadcast(Event {
                                id: sounds::NAMED_SOUND,
                                body: sound,
                            });
                            if let Some(partner) = if matches!(w.get(nx, ny, nz) >> 4, 54 | 146) {
                                chest_neighbor(&w, (nx, ny, nz))
                            } else {
                                None
                            } {
                                hub.broadcast(block_change_event(
                                    &w, partner.0, partner.1, partner.2,
                                ));
                            }
                            if matches!(w.get(nx, ny, nz) >> 4, 63 | 68) {
                                let pos = (nx, ny, nz);
                                // A block change must precede S36 sign editor.
                                pending_sign = Some(pos);
                                decorations
                                    .lock()
                                    .map_err(|_| bad("decorations lock poisoned"))?
                                    .set_sign(decoration_path, pos, Default::default())?;
                                send(s, 0x36, &decorations::sign_editor_packet(pos))?;
                            }
                            if let Some(kind) = placed_skull {
                                // BlockSkull: the 1.7.10 SkullType survives
                                // only inside the tile record; sync it so
                                // the client renders the right head.
                                decorations
                                    .lock()
                                    .map_err(|_| bad("decorations lock poisoned"))?
                                    .set_skull(decoration_path, (nx, ny, nz), kind)?;
                                hub.broadcast(Event {
                                    id: 0x35,
                                    body: decorations::skull_packet(
                                        (nx, ny, nz),
                                        kind,
                                        (w.get(nx, ny, nz) & 15) as u8,
                                    )?,
                                });
                            }
                            if matches!(w.get(nx, ny, nz) >> 4, 64 | 71)
                                && world::in_bounds(nx, ny + 1, nz)
                            {
                                hub.broadcast(block_change_event(&w, nx, ny + 1, nz));
                            }
                            if w.get(nx, ny, nz) >> 4 == 26 {
                                // The bed head half is the second cell; real
                                // clients need its Block Change too or the
                                // bed renders as a lone foot piece. The foot
                                // cell's own metadata carries the facing.
                                let (dx, dz) = match w.get(nx, ny, nz) & 3 {
                                    0 => (0, 1),
                                    1 => (-1, 0),
                                    2 => (0, -1),
                                    _ => (1, 0),
                                };
                                if world::in_bounds(nx + dx, ny, nz + dz) {
                                    hub.broadcast(block_change_event(&w, nx + dx, ny, nz + dz));
                                }
                            }
                        } else {
                            send(s, event.id, &event.body)?;
                        }
                    }
                }
            }
            9 => {
                let selected = input.i16()?;
                input.finish()?;
                inventory.select(selected)?;
                inventory.save(inventory_path)?;
                // The held item is visible equipment: peers in view must see
                // the swap without waiting for the periodic refresh.
                hub.set_equipment(entity_id, inventory.equipment());
            }
            16 => {
                let slot = input.i16()?;
                if survival {
                    // Survival must never allocate Creative-supplied NBT.
                    // Consume untrusted bytes without interning or minting.
                    input.skip_untrusted_slot()?;
                    input.finish()?;
                    send(s, 0x30, &inventory.window_items())?;
                } else {
                    let requested = input.creative_slot()?;
                    input.finish()?;
                    if let Some(stack) = requested {
                        if inventory.creative_set(slot, stack)? {
                            // Persist only an accepted inventory mutation.
                            inventory.save(inventory_path)?;
                            send(s, 0x2f, &inventory.set_slot(slot)?)?;
                            // A 2x2 grid mutation changes the derived craft
                            // result slot; the server owns that result, so
                            // resync the full window with it.
                            if (1..=4).contains(&slot) {
                                send(s, 0x30, &inventory.window_items())?;
                            }
                            // A granted stack may land in the held slot or an
                            // armor slot: publish equipment immediately.
                            hub.set_equipment(entity_id, inventory.equipment());
                        } else {
                            send(s, 0x30, &inventory.window_items())?;
                        }
                    } else {
                        // Invalid or unrepresentable NBT cannot mint an item.
                        // Keep the session alive and restore server state.
                        send(s, 0x30, &inventory.window_items())?;
                    }
                }
            }
            14 => {
                let window = input.i8()?;
                let slot = input.i16()?;
                let button = input.i8()?;
                let action = input.i16()?;
                let mode = input.i8()?;
                // Client-provided clicked-item snapshots must never authorize
                // an inventory change: all modifications are server-owned.
                // add007-style policy: a malformed snapshot consumes the rest
                // of this length-delimited frame and rejects the click; the
                // authoritative window is resynchronized, not disconnected.
                let snapshot_ok = input.skip_untrusted_slot()?;
                input.finish()?;
                if !snapshot_ok {
                    send(s, 0x30, &inventory.window_items())?;
                    continue;
                }
                let mut requested_window = window >= 0 && window as u8 == active_window;
                let mut accepted = false;
                let response_items;
                // C0E mode 4 (Q/Ctrl+Q) drops the server-owned slot rather
                // than the cursor. Persist the slot and ground entity in the
                // same journal transaction before broadcasting any spawn.
                // This path covers the personal inventory and chest windows.
                // Other GUI types stay rejected until they have equivalent
                // container-aware atomic transactions.
                if requested_window
                    && slot >= 0
                    && mode == 4
                    && matches!(button, 0 | 1)
                    && (active_window == 0 || active_chest.is_some() || active_cart.is_some())
                {
                    let mut candidate = inventory.clone();
                    let mut staged_chests = None;
                    let mut staged_carts = None;
                    let mut chest_guard = None;
                    let mut removed = None;
                    if let Some(cart_id) = active_cart {
                        // Q from a chest-minecart window: the same container
                        // throw as chest blocks, journaled with the cart file.
                        let (still_open, original) = {
                            let carts = minecarts
                                .lock()
                                .map_err(|_| bad("minecarts mutex poisoned"))?;
                            let still_open = carts.cart_position(cart_id).is_some_and(|at| {
                                near(
                                    location,
                                    at.x.floor() as i32,
                                    at.y.floor() as i32,
                                    at.z.floor() as i32,
                                )
                            });
                            (still_open, carts.slots(cart_id))
                        };
                        if let (true, Some(original)) = (still_open, original) {
                            let mut next = original.clone();
                            let drop = candidate.drop_gui_chest_slot(&mut next, slot, button);
                            if drop.is_some() && original != next {
                                let carts = minecarts
                                    .lock()
                                    .map_err(|_| bad("minecarts mutex poisoned"))?;
                                let mut staged = carts.clone();
                                if staged.set_slots(cart_id, &next) {
                                    staged_carts = Some(staged);
                                }
                            }
                            removed = drop;
                        }
                    } else if let Some(pos) = active_chest {
                        let still_open = {
                            let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                            w.get(pos.0, pos.1, pos.2) >> 4 == 54
                                && near(location, pos.0, pos.1, pos.2)
                                && active_chest_partner
                                    .is_none_or(|other| w.get(other.0, other.1, other.2) >> 4 == 54)
                        };
                        if still_open {
                            let guard = chests.lock().map_err(|_| bad("chest lock poisoned"))?;
                            let original = chest_window_state(&guard, pos, active_chest_partner);
                            let mut next = original.clone();
                            let drop = candidate.drop_gui_chest_slot(&mut next, slot, button);
                            if drop.is_some() && original != next {
                                staged_chests = Some(stage_chest_window(
                                    &guard,
                                    pos,
                                    active_chest_partner,
                                    &next,
                                )?);
                            }
                            chest_guard = Some(guard);
                            removed = drop;
                        }
                    } else {
                        removed = candidate.drop_gui_inventory_slot(slot, button);
                    }
                    if let Some(stack) = removed {
                        let mut ground = ground_items
                            .lock()
                            .map_err(|_| bad("ground item lock poisoned"))?;
                        if ground.has_capacity_for(1) {
                            let at = (
                                (location.0.floor() as i32)
                                    .clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
                                (location.1.floor() as i32).clamp(0, 254),
                                (location.2.floor() as i32)
                                    .clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
                            );
                            let (next_ground, spawned) =
                                ground.stage_put_many(&[stack], at, DropSource::PlayerThrow)?;
                            let mut writes = vec![
                                (inventory_path.as_path(), candidate.encoded()?),
                                (ground_path, next_ground.encoded()?),
                            ];
                            if let Some(staged) = staged_chests.as_ref() {
                                writes.push((chest_path, staged.encoded()?));
                            }
                            let cart_file = Minecarts::location(world_path);
                            if let Some(staged) = staged_carts.as_ref() {
                                writes.push((cart_file.as_path(), staged.encoded()?));
                            }
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &writes,
                            )?;
                            *inventory = candidate;
                            *ground = next_ground;
                            if let (Some(guard), Some(staged)) =
                                (chest_guard.as_mut(), staged_chests)
                            {
                                **guard = staged;
                            }
                            if let Some(staged) = staged_carts {
                                *minecarts
                                    .lock()
                                    .map_err(|_| bad("minecarts mutex poisoned"))? = staged;
                            }
                            accepted = true;
                            drop(ground);
                            drop(chest_guard);
                            for item in spawned {
                                for event in item.spawn() {
                                    hub.broadcast(event);
                                }
                            }
                        }
                    }
                    // Never fall through to the ordinary click handlers:
                    // a rejected mode-4 request must not debit a second time.
                    requested_window = false;
                }
                // A left/right click outside the window is an inventory-to-world
                // transaction, NOT an ordinary window slot. First stage both
                // snapshots, then persist together through the redo journal.
                // Afterwards refresh whichever container GUI was open without
                // reprocessing this click as a second transaction.
                if requested_window && slot == -999 && mode == 0 && matches!(button, 0 | 1) {
                    let mut candidate = inventory.clone();
                    if let Some(stack) = candidate.drop_cursor(button) {
                        let mut ground = ground_items
                            .lock()
                            .map_err(|_| bad("ground item lock poisoned"))?;
                        if ground.has_capacity_for(1) {
                            let at = (
                                (location.0.floor() as i32)
                                    .clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
                                (location.1.floor() as i32).clamp(0, 254),
                                (location.2.floor() as i32)
                                    .clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
                            );
                            let (next_ground, spawned) =
                                ground.stage_put_many(&[stack], at, DropSource::PlayerThrow)?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (ground_path, next_ground.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *ground = next_ground;
                            for item in spawned {
                                for event in item.spawn() {
                                    hub.broadcast(event);
                                }
                            }
                            accepted = true;
                        }
                    } else {
                        // Clicking outside with an empty cursor is a valid no-op.
                        accepted = true;
                    }
                    requested_window = false;
                }
                if let Some(pos) = active_ender_chest {
                    let still_open = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(pos.0, pos.1, pos.2)
                        >> 4
                        == 130
                        && near(location, pos.0, pos.1, pos.2);
                    let mut candidate = inventory.clone();
                    accepted |= still_open
                        && requested_window
                        && candidate
                            .ender_chest_click_window(active_window, slot, button, mode)
                            .is_some();
                    if accepted && candidate != *inventory {
                        candidate.save(inventory_path)?;
                        *inventory = candidate;
                    }
                    response_items = inventory.ender_chest_window_items(active_window);
                } else if let Some(pos) = active_enchant {
                    let still_open = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(pos.0, pos.1, pos.2)
                        >> 4
                        == 116
                        && near(location, pos.0, pos.1, pos.2);
                    let mut candidate = inventory.clone();
                    accepted |= still_open
                        && requested_window
                        && candidate.enchanting_click_window(slot, button, mode);
                    if accepted && candidate != *inventory {
                        if candidate.enchanting_input() != inventory.enchanting_input() {
                            enchant_seed = rand::random();
                            enchant_offers = if candidate.enchanting_available() {
                                workstations::enchanting_costs(enchant_shelves, enchant_seed)
                            } else {
                                [0; 3]
                            };
                        }
                        candidate.save(inventory_path)?;
                        *inventory = candidate;
                    }
                    response_items = inventory.enchanting_window_items(active_window);
                } else if let Some(pos) = active_anvil {
                    let still_open = world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .get(pos.0, pos.1, pos.2)
                        >> 4
                        == 145
                        && near(location, pos.0, pos.1, pos.2);
                    let mut candidate = inventory.clone();
                    let mut next_xp = *experience;
                    accepted |= still_open
                        && requested_window
                        && candidate.anvil_click_window(slot, button, mode, &mut next_xp, survival);
                    if accepted {
                        let inventory_changed = candidate != *inventory;
                        let xp_changed = next_xp != *experience;
                        if inventory_changed && xp_changed {
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (
                                        experience_path,
                                        serde_json::to_vec(&next_xp)
                                            .map_err(|_| bad("encode anvil XP"))?,
                                    ),
                                ],
                            )?;
                            *inventory = candidate;
                            *experience = next_xp;
                        } else if inventory_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        } else if xp_changed {
                            next_xp.save(experience_path)?;
                            *experience = next_xp;
                        }
                        if xp_changed {
                            send(s, 0x1f, &experience.packet())?;
                        }
                    }
                    response_items = inventory.anvil_window_items(active_window);
                } else if let Some(pos) = active_furnace {
                    let still_open = matches!(
                        world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(pos.0, pos.1, pos.2)
                            >> 4,
                        61 | 62
                    ) && near(location, pos.0, pos.1, pos.2);
                    let mut machines = furnaces.lock().map_err(|_| bad("furnace lock poisoned"))?;
                    let previous = machines.get(pos);
                    let mut next = previous;
                    let mut candidate = inventory.clone();
                    let direction = if still_open && requested_window {
                        candidate.furnace_click(&mut next, slot, button, mode)
                    } else {
                        None
                    };
                    if let Some(direction) = direction {
                        accepted = true;
                        let inv_changed = candidate != *inventory;
                        let furnace_changed = next != previous;
                        if inv_changed && furnace_changed {
                            let staged = machines.staged_update(pos, next)?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (furnace_path, staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *machines = staged;
                        } else if furnace_changed {
                            machines.update(furnace_path, pos, next)?;
                        } else if inv_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                        let _ = direction;
                    }
                    last_furnace_view = machines.get(pos);
                    response_items =
                        inventory.furnace_window_items(active_window, &last_furnace_view);
                    // Smelt XP is created only after an actual server-owned output withdrawal.
                    if accepted
                        && slot == 2
                        && previous.slots[2].is_some()
                        && last_furnace_view.slots[2].is_none()
                    {
                        let output = previous.slots[2].unwrap();
                        let per_item: u16 = match output.id {
                            265 | 266 | 320 | 364 | 366 | 393 | 336 | 172 | 405 => 1,
                            263 if output.damage == 1 => 1,
                            _ => 0,
                        };
                        let earned = per_item.saturating_mul(u16::from(output.count));
                        if earned > 0 {
                            let orb_at = PlayerPosition {
                                x: pos.0 as f64 + 0.5,
                                y: pos.1 as f64 + 1.0,
                                z: pos.2 as f64 + 0.5,
                            };
                            if let Some(orb) = mobs
                                .lock()
                                .map_err(|_| bad("mob mutex poisoned"))?
                                .spawn_xp(orb_at, earned)
                            {
                                hub.broadcast(orb);
                            }
                        }
                    }
                    drop(machines);
                } else if let Some(cart_id) = active_cart {
                    // Chest-minecart clicks reuse the chest slot engine;
                    // only the storage (the cart sidecar) differs.
                    let (still_open, original) = {
                        let carts = minecarts
                            .lock()
                            .map_err(|_| bad("minecarts mutex poisoned"))?;
                        let still_open = carts.cart_position(cart_id).is_some_and(|at| {
                            near(
                                location,
                                at.x.floor() as i32,
                                at.y.floor() as i32,
                                at.z.floor() as i32,
                            )
                        });
                        (still_open, carts.slots(cart_id).unwrap_or_default())
                    };
                    let mut changed_slots = original.clone();
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut changed_slots,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    if change.is_some() {
                        accepted = true;
                        let inventory_changed = candidate != *inventory;
                        let storage_changed = original != changed_slots;
                        let cart_file = Minecarts::location(world_path);
                        if inventory_changed && storage_changed {
                            let mut carts = minecarts
                                .lock()
                                .map_err(|_| bad("minecarts mutex poisoned"))?;
                            let mut staged = carts.clone();
                            if !staged.set_slots(cart_id, &changed_slots) {
                                return Err(bad("chest minecart vanished mid-click"));
                            }
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (cart_file.as_path(), staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *carts = staged;
                        } else if storage_changed {
                            let mut carts = minecarts
                                .lock()
                                .map_err(|_| bad("minecarts mutex poisoned"))?;
                            let mut staged = carts.clone();
                            if !staged.set_slots(cart_id, &changed_slots) {
                                return Err(bad("chest minecart vanished mid-click"));
                            }
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[(cart_file.as_path(), staged.encoded()?)],
                            )?;
                            *carts = staged;
                        } else if inventory_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                    }
                    // A cart destroyed remotely leaves the viewer a valid,
                    // empty container; every later click re-validates reach
                    // and the live registry, so no item can be conjured.
                    response_items = minecarts
                        .lock()
                        .map_err(|_| bad("minecarts mutex poisoned"))?
                        .slots(cart_id)
                        .map(|slots| inventory.chest_window_items(active_window, &slots))
                        .unwrap_or_else(|| {
                            inventory.chest_window_items(active_window, &vec![None; 27])
                        });
                } else if let Some(pos) = active_chest {
                    let still_open = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        w.get(pos.0, pos.1, pos.2) >> 4 == 54
                            && near(location, pos.0, pos.1, pos.2)
                            && active_chest_partner.is_none_or(|partner| {
                                w.get(partner.0, partner.1, partner.2) >> 4 == 54
                            })
                    };
                    let mut storage = chests.lock().map_err(|_| bad("chest lock poisoned"))?;
                    let original = chest_window_state(&storage, pos, active_chest_partner);
                    let mut changed_slots = original.clone();
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut changed_slots,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    if let Some(direction) = change {
                        accepted = true;
                        let inventory_changed = candidate != *inventory;
                        let storage_changed = original != changed_slots;
                        if inventory_changed && storage_changed {
                            let staged = stage_chest_window(
                                &storage,
                                pos,
                                active_chest_partner,
                                &changed_slots,
                            )?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (chest_path, staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *storage = staged;
                        } else if storage_changed {
                            let staged = stage_chest_window(
                                &storage,
                                pos,
                                active_chest_partner,
                                &changed_slots,
                            )?;
                            storage.commit_staged(chest_path, staged)?;
                        } else if inventory_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                        let _ = direction;
                    }
                    observed_chest_revision = storage.revision();
                    response_items = inventory.chest_window_items(
                        active_window,
                        &chest_window_state(&storage, pos, active_chest_partner),
                    );
                    drop(storage);
                } else if let Some(pos) = active_brewer {
                    let still_open = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        w.get(pos.0, pos.1, pos.2) >> 4 == 117
                            && near(location, pos.0, pos.1, pos.2)
                    };
                    let mut storage = brewers.lock().map_err(|_| bad("brewer lock poisoned"))?;
                    let original = storage.get(pos);
                    let mut changed = original.slots;
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut changed,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    let mut next = original;
                    next.slots = changed;
                    if change.is_some() && next.valid() {
                        accepted = true;
                        let inv_changed = candidate != *inventory;
                        let brewer_changed = next != original;
                        if inv_changed && brewer_changed {
                            let staged = storage.staged_update(pos, next)?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (brewer_path, staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *storage = staged;
                        } else if brewer_changed {
                            let staged = storage.staged_update(pos, next)?;
                            storage.commit_staged(brewer_path, staged)?;
                        } else if inv_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                    }
                    last_brewer_view = storage.get(pos);
                    response_items =
                        inventory.chest_window_items(active_window, &last_brewer_view.slots);
                    drop(storage);
                } else if let Some(pos) = active_device {
                    let still_open = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        matches!(w.get(pos.0, pos.1, pos.2) >> 4, 23 | 158)
                            && near(location, pos.0, pos.1, pos.2)
                    };
                    let mut storage = devices.lock().map_err(|_| bad("device lock poisoned"))?;
                    let original = storage.slots(pos);
                    let mut next_slots = original;
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut next_slots,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    if change.is_some() {
                        accepted = true;
                        let item_changed = next_slots != original;
                        let player_changed = candidate != *inventory;
                        if item_changed {
                            let staged = storage.staged_update(pos, next_slots)?;
                            if player_changed {
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (inventory_path, candidate.encoded()?),
                                        (device_path, staged.encoded()?),
                                    ],
                                )?;
                            } else {
                                staged.save(device_path)?;
                            }
                            *storage = staged;
                        } else if player_changed {
                            candidate.save(inventory_path)?;
                        }
                        if player_changed {
                            *inventory = candidate;
                        }
                    }
                    last_device_view = storage.slots(pos);
                    response_items = inventory.chest_window_items(active_window, &last_device_view);
                    drop(storage);
                } else if let Some(pos) = active_hopper {
                    let still_open = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        w.get(pos.0, pos.1, pos.2) >> 4 == 154
                            && near(location, pos.0, pos.1, pos.2)
                    };
                    let mut storage = hoppers.lock().map_err(|_| bad("hopper lock poisoned"))?;
                    let original = storage.slots(pos);
                    let mut changed = original;
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut changed,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    if change.is_some() {
                        accepted = true;
                        let inv_changed = candidate != *inventory;
                        let hopper_changed = changed != original;
                        if inv_changed && hopper_changed {
                            let staged = storage.staged_update(pos, changed)?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (hopper_path, staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *storage = staged;
                        } else if hopper_changed {
                            let staged = storage.staged_update(pos, changed)?;
                            storage.commit_staged(hopper_path, staged)?;
                        } else if inv_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                    }
                    observed_hopper_revision = storage.revision();
                    response_items =
                        inventory.chest_window_items(active_window, &storage.slots(pos));
                    drop(storage);
                } else if let Some(pos) = active_beacon {
                    let still_open = {
                        let w = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        w.get(pos.0, pos.1, pos.2) >> 4 == 138
                            && near(location, pos.0, pos.1, pos.2)
                    };
                    let mut storage = beacons.lock().map_err(|_| bad("beacon lock poisoned"))?;
                    let original = storage.get(pos);
                    // Reuse the shared one-slot container engine; the beacon
                    // slot validator inside it only accepts single payment
                    // items, and Beacon::valid() re-checks the final tile so
                    // a rejected click changes neither file.
                    let mut payment = [original.payment];
                    let mut candidate = inventory.clone();
                    let change = if still_open && requested_window {
                        candidate.chest_click_window(
                            active_window,
                            &mut payment,
                            slot,
                            button,
                            mode,
                        )
                    } else {
                        None
                    };
                    let mut next = original;
                    next.payment = payment[0];
                    if change.is_some() && next.valid() {
                        accepted = true;
                        let inv_changed = candidate != *inventory;
                        let beacon_changed = next != original;
                        if inv_changed && beacon_changed {
                            let staged = storage.staged_update(pos, next)?;
                            journal::commit(
                                &world_path.with_extension("pending-txn.json"),
                                &[
                                    (inventory_path, candidate.encoded()?),
                                    (beacon_path, staged.encoded()?),
                                ],
                            )?;
                            *inventory = candidate;
                            *storage = staged;
                        } else if beacon_changed {
                            let staged = storage.staged_update(pos, next)?;
                            storage.commit_staged(beacon_path, staged)?;
                        } else if inv_changed {
                            candidate.save(inventory_path)?;
                            *inventory = candidate;
                        }
                        last_beacon_view = storage.get(pos);
                    }
                    response_items =
                        inventory.chest_window_items(active_window, &[storage.get(pos).payment]);
                    drop(storage);
                } else if let Some(vehicle) = active_horse {
                    // The shared container engine mutates a copy of the
                    // authoritative slots; the HorsePack re-validation then
                    // decides whether the whole click stands. Client-side
                    // layout is never trusted, and a rejected click only ever
                    // resynchronizes the viewer with the stored state.
                    let mut update = None;
                    {
                        let mut creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                        if let Some((variant, chested, stored)) =
                            creatures.horse_window(vehicle, *player)
                        {
                            let mut clicked = stored.clone();
                            let mut candidate = inventory.clone();
                            let change = if requested_window {
                                candidate.chest_click_window(
                                    active_window,
                                    &mut clicked,
                                    slot,
                                    button,
                                    mode,
                                )
                            } else {
                                None
                            };
                            if change.is_some()
                                && mobs::HorsePack::validate(variant, chested, &clicked)
                            {
                                accepted = true;
                                // Debit-first, like the villager trade: the
                                // player's inventory is persisted before the
                                // horse slot accepts the item, so a crash
                                // between the two writes can never duplicate.
                                if candidate != *inventory {
                                    candidate.save(inventory_path)?;
                                    *inventory = candidate;
                                }
                                if clicked != stored {
                                    update = creatures.horse_store(vehicle, &clicked, *player);
                                }
                            }
                        }
                    }
                    // The mob snapshot save needs the world lock; background
                    // threads own world before mobs, so the mob lock is
                    // released here and re-acquired in that same order.
                    if let Some(event) = update {
                        let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        if let Ok(store) = mobs.lock() {
                            store.save(&terrain)?;
                        }
                        drop(terrain);
                        hub.broadcast(event);
                    }
                    let current = mobs
                        .lock()
                        .map_err(|_| bad("mob mutex poisoned"))?
                        .horse_window(vehicle, *player)
                        .map(|(_, _, slots)| slots);
                    match current {
                        Some(slots) => {
                            last_horse_view = slots.clone();
                            response_items = inventory.chest_window_items(active_window, &slots);
                        }
                        None => {
                            // The horse died, was untamed or walked out of
                            // reach: release the stale window to the plain view.
                            active_horse = None;
                            last_horse_view = Vec::new();
                            response_items = inventory.window_items_for(active_window);
                        }
                    }
                } else if let Some(villager) = active_merchant {
                    // Vanilla 1.7.10 ContainerMerchant: the MC|TrSel row
                    // shows ghost buy stacks in slots 0/1, and taking the
                    // result slot 2 executes exactly one trade. The real
                    // inputs are always debited from the player inventory,
                    // the display stacks are never real items, and a row
                    // stays selected so the client can keep taking until
                    // the inventory runs out. A rejected click debits
                    // nothing and only resynchronizes the display.
                    let mut display = vec![None, None, None];
                    if slot == 2 && requested_window {
                        if let Some(index) = merchant_offer {
                            let offer = {
                                let creatures =
                                    mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                                creatures.merchant_terms(villager, *player, index)
                            };
                            if let Some(offer) = offer {
                                let mut candidate = inventory.clone();
                                let sold = Stack {
                                    id: offer.sell.0,
                                    count: offer.sell.1,
                                    damage: 0,
                                    nbt: None,
                                };
                                if candidate.consume_id_count(offer.buy1.0, offer.buy1.1)
                                    && offer.buy2.is_none_or(|(id, count)| {
                                        candidate.consume_id_count(id, count)
                                    })
                                    && candidate.receive_stack(sold).is_some()
                                {
                                    // Commit the inventory exchange first; a
                                    // crash can then only lose a use counter,
                                    // never duplicate or destroy items.
                                    candidate.save(inventory_path)?;
                                    *inventory = candidate;
                                    {
                                        let mut creatures =
                                            mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                                        creatures.merchant_record(villager, index);
                                        let guard = world
                                            .lock()
                                            .map_err(|_| bad("world mutex poisoned"))?;
                                        creatures.save(&guard)?;
                                    }
                                    // The player earns the same XP the
                                    // villager accumulates.
                                    if experience.grant(u32::from(offer.xp)) {
                                        experience.save(experience_path)?;
                                    }
                                    send(s, 0x1f, &experience.packet())?;
                                    // Fresh use counts ride back on a new
                                    // MC|TrList, as vanilla re-sends the
                                    // list after a completed trade.
                                    let list = {
                                        let creatures =
                                            mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                                        creatures.merchant_snapshot(villager, *player)
                                    };
                                    if let Some((profession, uses, _)) = list {
                                        send(
                                            s,
                                            0x3f,
                                            &villager_trades::encode_tr_list(
                                                active_window,
                                                &uses,
                                                profession,
                                            ),
                                        )?;
                                    }
                                    display = vec![
                                        Some(Stack {
                                            id: offer.buy1.0,
                                            count: offer.buy1.1,
                                            damage: 0,
                                            nbt: None,
                                        }),
                                        offer.buy2.map(|(id, count)| Stack {
                                            id,
                                            count,
                                            damage: 0,
                                            nbt: None,
                                        }),
                                        Some(sold),
                                    ];
                                    accepted = true;
                                }
                            }
                        }
                    }
                    response_items = inventory.chest_window_items(active_window, &display);
                } else {
                    let mut candidate = inventory.clone();
                    accepted |= requested_window
                        && candidate.click_window(active_window, slot, button, mode);
                    if accepted && candidate != *inventory {
                        candidate.save(inventory_path)?;
                        *inventory = candidate;
                    }
                    response_items = inventory.window_items_for(active_window);
                }
                let mut reply = vec![window as u8];
                reply.extend_from_slice(&action.to_be_bytes());
                reply.push(u8::from(accepted));
                send(s, 0x32, &reply)?;
                send(s, 0x30, &response_items)?;
                if active_furnace.is_some() {
                    for property in last_furnace_view.properties(active_window) {
                        send(s, 0x31, &property)?;
                    }
                }
                if active_brewer.is_some() {
                    send(s, 0x31, &last_brewer_view.property(active_window))?;
                }
                if active_anvil.is_some() {
                    send(s, 0x31, &inventory.anvil_cost_property(active_window))?;
                }
                if active_enchant.is_some() {
                    for (property, cost) in enchant_offers.iter().copied().enumerate() {
                        let mut update = vec![active_window];
                        update.extend_from_slice(&(property as i16).to_be_bytes());
                        update.extend_from_slice(&(cost as i16).to_be_bytes());
                        send(s, 0x31, &update)?;
                    }
                }
                send(s, 0x2f, &inventory.cursor_packet())?;
            }
            15 => {
                // Acknowledgement for rejected Click Window transactions.
                input.i8()?; // window
                input.i16()?; // action
                input.u8()?; // accepted
                input.finish()?;
            }
            13 => {
                let closed = input.u8()?;
                input.finish()?;
                if active_window == closed {
                    // Recover both unused anvil inputs before releasing the
                    // GUI. If both cannot fit, keep them persisted in the
                    // session inventory for a future anvil reopen.
                    if active_anvil.is_some() {
                        let mut staged = inventory.clone();
                        if staged.reclaim_anvil_inputs() && staged != *inventory {
                            staged.save(inventory_path)?;
                            *inventory = staged;
                        }
                    }
                    if active_enchant.is_some() {
                        let mut staged = inventory.clone();
                        if staged.reclaim_enchanting_input() && staged != *inventory {
                            staged.save(inventory_path)?;
                            *inventory = staged;
                        }
                    }
                    // Keep unused crafting ingredients saved rather than
                    // deleting them when the player closes a crafting window.
                    active_window = 0;
                    active_chest = None;
                    active_cart = None;
                    active_merchant = None;
                    merchant_offer = None;
                    active_ender_chest = None;
                    active_chest_partner = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    send(s, 0x30, &inventory.window_items())?;
                }
            }
            17 => {
                // Protocol 5 Enchant Item (C11) contains window and selected row.
                // Never use a client-supplied stack, candidate or experience total.
                let window = input.i8()?;
                let choice = input.i8()?;
                input.finish()?;
                if let Some(pos) = active_enchant {
                    if window == active_window as i8 && (0..=2).contains(&choice) {
                        let still_open = world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(pos.0, pos.1, pos.2)
                            >> 4
                            == 116
                            && near(location, pos.0, pos.1, pos.2);
                        if still_open {
                            let mut candidate = inventory.clone();
                            let mut next_xp = *experience;
                            if candidate.enchant_choice(
                                choice,
                                enchant_offers,
                                enchant_seed,
                                &mut next_xp,
                                survival,
                            ) {
                                journal::commit(
                                    &world_path.with_extension("pending-txn.json"),
                                    &[
                                        (inventory_path, candidate.encoded()?),
                                        (
                                            experience_path,
                                            serde_json::to_vec(&next_xp)
                                                .map_err(|_| bad("encode enchanting XP"))?,
                                        ),
                                    ],
                                )?;
                                *inventory = candidate;
                                *experience = next_xp;
                                enchant_offers = [0; 3]; // enchanted input stays withdrawable
                                send(s, 0x1f, &experience.packet())?;
                            }
                        }
                        send(s, 0x30, &inventory.enchanting_window_items(active_window))?;
                        for (property, cost) in enchant_offers.iter().copied().enumerate() {
                            let mut update = vec![active_window];
                            update.extend_from_slice(&(property as i16).to_be_bytes());
                            update.extend_from_slice(&(cost as i16).to_be_bytes());
                            send(s, 0x31, &update)?;
                        }
                        send(s, 0x2f, &inventory.cursor_packet())?;
                    }
                }
            }
            22 => {
                // Protocol 5 C16 Client Status: 0 = Perform Respawn.
                let action = input.i8()?;
                input.finish()?;
                if survival && action == 2 {
                    // Vanilla 1.7.10 Client Status: 2 = Open Inventory
                    // Achievement. Never trust an arbitrary client stat name.
                    let mut candidate = achievements.clone();
                    if let Some(event) = candidate.award("openInventory")? {
                        candidate.save(achievements_path)?;
                        *achievements = candidate;
                        send(s, event.id, &event.body)?;
                    }
                }
                if survival && action == 0 && vitals.health <= 0.0 {
                    if hardcore {
                        player.save_state_in_dimension(
                            player_path,
                            *vitals,
                            session_dimension.protocol_id() as i32,
                        )?;
                        return Ok(());
                    }
                    let keep_inventory = game_rules
                        .lock()
                        .map_err(|_| bad("game rules mutex poisoned"))?
                        .keep_inventory();
                    if !keep_inventory {
                        commit_death_drops(
                            inventory,
                            inventory_path,
                            ground_items,
                            ground_path,
                            world_path,
                            hub,
                            location,
                        )?;
                    }
                    // Preserve the death site before changing the saved player
                    // position. XP orbs belong beside the dropped inventory,
                    // never at a distant bed or fallback world spawn.
                    let death_position = *player;
                    // Death in the Nether or End must respawn in the Overworld.
                    let respawn_dimension = if dimension_worlds.is_some() {
                        dimensions::Dimension::Overworld
                    } else {
                        *session_dimension
                    };
                    let respawn_world = if let Some(worlds) = dimension_worlds {
                        worlds.world_ref(respawn_dimension)
                    } else {
                        world
                    };
                    let origin = {
                        let fallback = safe_spawn(respawn_world, root_world_path)?;
                        if let Some(point) = spawnpoint::load(player_path)? {
                            let guard = respawn_world
                                .lock()
                                .map_err(|_| bad("world mutex poisoned"))?;
                            if point.safe_in(&guard) {
                                point.position()
                            } else {
                                fallback
                            }
                        } else if let Some((x, y, z)) = inventory.bed_spawn() {
                            let guard = respawn_world
                                .lock()
                                .map_err(|_| bad("world mutex poisoned"))?;
                            if guard.get(x, y, z) >> 4 == 26 {
                                bed_respawn_position(&guard, x, y, z).unwrap_or(fallback)
                            } else {
                                fallback
                            }
                        } else {
                            fallback
                        }
                    };
                    let fresh_vitals = Vitals::default();
                    // A10: a cross-dimension death respawn is the same durable
                    // transition as portal travel: write the intent, commit the
                    // save, re-sync, then clear. Same-dimension deaths need no
                    // checkpoint because no world switch follows.
                    let crossing_dimensions = respawn_dimension != *session_dimension;
                    if let (Some(worlds), true) = (dimension_worlds, crossing_dimensions) {
                        worlds.begin_travel(
                            player_path,
                            dimensions::PortalDestination {
                                dimension: respawn_dimension,
                                x: origin.x,
                                y: origin.y,
                                z: origin.z,
                            },
                        )?;
                    }
                    origin.save_state_in_dimension(
                        player_path,
                        fresh_vitals,
                        respawn_dimension.protocol_id() as i32,
                    )?;
                    if respawn_dimension != *session_dimension {
                        if !hub.change_dimension(entity_id, respawn_dimension, origin)? {
                            return Err(bad("respawning player no longer in hub"));
                        }
                        if let Some(worlds) = dimension_worlds {
                            world = worlds.world_ref(respawn_dimension);
                            world_path = worlds.path_ref(respawn_dimension);
                        }
                        *session_dimension = respawn_dimension;
                        portal_since = None;
                        portal_cooldown_until = now_tick.saturating_add(100);
                    }
                    // The client discards its old window during respawn.
                    // Never allow a delayed C0E click from the pre-death
                    // furnace/chest/workbench to mutate storage in this life.
                    if active_window != 0 {
                        send(s, 0x2e, &[active_window])?;
                    }
                    active_window = 0;
                    active_chest = None;
                    active_cart = None;
                    active_chest_partner = None;
                    active_ender_chest = None;
                    active_furnace = None;
                    active_hopper = None;
                    active_device = None;
                    active_brewer = None;
                    active_beacon = None;
                    active_anvil = None;
                    active_enchant = None;
                    active_horse = None;
                    pending_sign = None;
                    mining = None;

                    *vitals = fresh_vitals;
                    *player = origin;
                    death_recorded = false;
                    fatal_hit = None;
                    fall = FallTracker::new(origin.y);
                    idle_gravity = IdleGravity::new(now_tick);
                    eating = None;
                    bow_start = None;
                    sprinting = false; // fresh client session has no sprint flag
                                       // Death clears every temporary potion effect; stale
                                       // regeneration must never resurrect a dead player before
                                       // the server has committed death drops and respawn.
                    active_effects.clear();
                    last_effect_tick = now_tick;
                    hazards = Hazards::new();
                    last_hazards_tick = now_tick;
                    // In vanilla, death loses XP and may leave up to 100 XP in orbs.
                    commit_death_experience(
                        experience,
                        experience_path,
                        mobs,
                        hub,
                        death_position,
                        keep_inventory,
                    )?;
                    location = (origin.x, origin.y, origin.z);
                    let mut respawn = (respawn_dimension.protocol_id() as i32)
                        .to_be_bytes()
                        .to_vec();
                    respawn.extend_from_slice(&[difficulty.load(Ordering::Acquire), 0]); // current difficulty, survival
                    write_string("default", &mut respawn)?;
                    send(s, 0x07, &respawn)?;
                    loaded_chunks.clear(); // the client forgets chunks and entities on respawn
                    sync_chunks(s, world, &mut loaded_chunks, chunk_center(player))?;
                    send_visible_signs(s, world, decorations, &loaded_chunks)?;
                    send_hanging_delta(s, hangings, &BTreeSet::new(), &loaded_chunks)?;
                    for mob in mobs
                        .lock()
                        .map_err(|_| bad("mob mutex poisoned"))?
                        .spawn_events()
                    {
                        send(s, mob.id, &mob.body)?;
                    }
                    send(s, 0x06, &health_packet(*vitals))?;
                    send(s, 0x1f, &experience.packet())?;
                    send(s, 0x30, &inventory.window_items())?;
                    send(s, 0x2f, &inventory.cursor_packet())?;
                    // Death dropped (or kept) every worn piece: overwrite the
                    // observers' stale equipment state for all five slots.
                    hub.set_equipment(entity_id, inventory.equipment());
                    send_player_position(s, player, yaw, pitch)?;
                    if let (Some(worlds), true) = (dimension_worlds, crossing_dimensions) {
                        worlds.finish_travel(player_path);
                    }
                    pending_teleport = Some(TeleportGate::new(*player, Instant::now()));
                    hub.move_player(entity_id, *player, yaw, pitch);
                    last_movement_broadcast = Instant::now();
                    pending_movement_broadcast = None;
                }
            }
            23 => {
                // Protocol 5 C17 Custom Payload: String channel, Short length,
                // bytes. Client NBT is untrusted; books::process validates
                // held item identity, compressed NBT and page/title bounds.
                let channel = input.string(20)?;
                let length = input.i16()?;
                if length < 0 {
                    return Err(bad("negative plugin payload size"));
                }
                let payload = input.take(length as usize)?;
                input.finish()?;
                if channel == "MC|ItemName" {
                    // Never apply a name from a closed, remote or stale anvil.
                    // This updates only the transient preview, not disk or XP;
                    // taking the output is the authoritative transaction.
                    if let (Some(pos), Some(requested)) = (active_anvil, parse_anvil_name(payload))
                    {
                        let valid_anvil = world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(pos.0, pos.1, pos.2)
                            >> 4
                            == 145
                            && near(location, pos.0, pos.1, pos.2);
                        if active_window != 0 && valid_anvil && inventory.set_anvil_name(requested)
                        {
                            send(s, 0x30, &inventory.anvil_window_items(active_window))?;
                            send(s, 0x31, &inventory.anvil_cost_property(active_window))?;
                        }
                    }
                } else if channel == villager_trades::TR_SEL_CHANNEL {
                    // C17 MC|TrSel carries exactly one Int: the clicked
                    // trade row; the window is implicit in the server-side
                    // open container, like vanilla. The row is re-validated
                    // against the live registry (reach, liveness, unlock),
                    // then its buy stacks land in the display slots. Taking
                    // slot 2 through Click Window executes the trade.
                    let Some(index) = payload
                        .try_into()
                        .ok()
                        .map(i32::from_be_bytes)
                        .and_then(|raw| usize::try_from(raw).ok())
                    else {
                        continue;
                    };
                    let Some(villager) = active_merchant else {
                        continue;
                    };
                    let offer = {
                        let creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                        creatures.merchant_terms(villager, *player, index)
                    };
                    let Some(offer) = offer else {
                        continue;
                    };
                    merchant_offer = Some(index);
                    let display = vec![
                        Some(Stack {
                            id: offer.buy1.0,
                            count: offer.buy1.1,
                            damage: 0,
                            nbt: None,
                        }),
                        offer.buy2.map(|(id, count)| Stack {
                            id,
                            count,
                            damage: 0,
                            nbt: None,
                        }),
                        Some(Stack {
                            id: offer.sell.0,
                            count: offer.sell.1,
                            damage: 0,
                            nbt: None,
                        }),
                    ];
                    send(
                        s,
                        0x30,
                        &inventory.chest_window_items(active_window, &display),
                    )?;
                } else if channel == beacon::SELECTION_CHANNEL {
                    // Vanilla GuiBeacon sends exactly Int primary and Int
                    // secondary; the window is implicit, like vanilla. Only
                    // this session's own open Beacon window may store. The
                    // family is speed/haste/regen/strength; the resistance
                    // alternative (9) requires a complete level-4 pyramid
                    // (see beacon::selection_allowed). Every answer is the
                    // authoritative 0x35 action-3 tile update of the stored
                    // pair, so a rejected selection resynchronizes the
                    // client instead of desyncing it.
                    let pair = if payload.len() == 8 {
                        Some((
                            i32::from_be_bytes(payload[0..4].try_into().unwrap()),
                            i32::from_be_bytes(payload[4..8].try_into().unwrap()),
                        ))
                    } else {
                        None
                    };
                    let Some((primary, secondary)) = pair else {
                        continue;
                    };
                    let Some(pos) = active_beacon else {
                        continue;
                    };
                    let level = {
                        let terrain = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                        if terrain.get(pos.0, pos.1, pos.2) >> 4 != 138
                            || !near(location, pos.0, pos.1, pos.2)
                        {
                            continue;
                        }
                        terrain.beacon_level(pos.0, pos.1, pos.2)
                    };
                    if beacon::selection_allowed(primary, secondary, level) {
                        let mut storage =
                            beacons.lock().map_err(|_| bad("beacon lock poisoned"))?;
                        let mut next = storage.get(pos);
                        next.primary = primary;
                        next.secondary = secondary;
                        let staged = storage.staged_update(pos, next)?;
                        journal::commit(
                            &world_path.with_extension("pending-txn.json"),
                            &[(beacon_path, staged.encoded()?)],
                        )?;
                        *storage = staged;
                        drop(storage);
                        last_beacon_view = next;
                        last_beacon_level = level;
                    }
                    let stored = beacons
                        .lock()
                        .map_err(|_| bad("beacon lock poisoned"))?
                        .get(pos);
                    send(
                        s,
                        0x35,
                        &beacon::tile_update(pos, stored.primary, stored.secondary, level)?,
                    )?;
                } else if matches!(channel.as_str(), "MC|BEdit" | "MC|BSign")
                    && books::process(
                        &channel,
                        payload,
                        inventory,
                        inventory_path,
                        world_path,
                        name,
                    )?
                {
                    send(s, 0x2f, &inventory.set_slot(inventory.held_slot())?)?;
                    send(s, 0x30, &inventory.window_items())?;
                } else if channel == "MC|AdvCdm" {
                    // A1/A3: GuiCommandBlock save. Same permission model as
                    // GUI open: creative plus verified operator level >= 2.
                    // Minecart command blocks (mode 1) have no entity backing
                    // on this server and fail visibly, not silently.
                    if survival || administration.operator_level(name, verified_uuid)? < 2 {
                        as_chat(s, "You do not have permission to edit this command block.")?;
                    } else {
                        match command_blocks::parse_advcdm(payload) {
                            Err(error) => {
                                as_chat(s, &format!("Invalid command block update: {error}"))?;
                            }
                            Ok(command_blocks::AdvCdm::Minecart { .. }) => {
                                as_chat(s, "Minecart command blocks are not supported.")?;
                            }
                            Ok(command_blocks::AdvCdm::Block {
                                position,
                                command,
                                track_output,
                            }) => {
                                let present = world
                                    .lock()
                                    .map_err(|_| bad("world mutex poisoned"))?
                                    .get(position.0, position.1, position.2)
                                    >> 4
                                    == command_blocks::COMMAND_BLOCK_ID;
                                if !present {
                                    as_chat(s, "That command block is no longer present.")?;
                                } else {
                                    let mut stored = command_blocks
                                        .lock()
                                        .map_err(|_| bad("command block lock poisoned"))?;
                                    // Success closes the client GUI silently,
                                    // like vanilla; failures must stay visible.
                                    if let Err(error) = stored
                                        .set_command(position, &command, track_output)
                                        .and_then(|()| stored.save(command_block_path))
                                    {
                                        as_chat(s, &format!("Could not save command: {error}"))?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            // Other packets are not trusted inventory or world mutations.
            10..=12 | 17..=21 => {}
            _ => return Err(bad("invalid play packet ID")),
        }
    }
}
/// Commit both the debited inventory and all spawned death drops as one
/// redo-journaled transaction. Until both snapshots are durable, neither
/// state is visible to players.
fn commit_death_drops(
    inventory: &mut Inventory,
    inventory_path: &Path,
    ground_items: &Mutex<GroundItems>,
    ground_path: &Path,
    world_path: &Path,
    hub: &Hub,
    location: (f64, f64, f64),
) -> io::Result<()> {
    let possessions = inventory.possessions();
    if possessions.is_empty() {
        return Ok(());
    }
    let mut ground = ground_items
        .lock()
        .map_err(|_| io::Error::other("ground items lock poisoned"))?;
    if !ground.has_capacity_for(possessions.len()) {
        return Err(bad("death-drop capacity exhausted"));
    }
    let mut empty = inventory.clone();
    empty.clear_possessions();
    let block = (
        (location.0.floor() as i32).clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
        (location.1.floor() as i32).clamp(0, 254),
        (location.2.floor() as i32).clamp(-world::WORLD_LIMIT, world::WORLD_LIMIT - 1),
    );
    let (staged_ground, spawned) =
        ground.stage_put_many(&possessions, block, DropSource::BlockBreak)?;
    journal::commit(
        &world_path.with_extension("pending-txn.json"),
        &[
            (inventory_path, empty.encoded()?),
            (ground_path, staged_ground.encoded()?),
        ],
    )?;
    *inventory = empty;
    *ground = staged_ground;
    for item in spawned {
        for packet in item.spawn() {
            hub.broadcast(packet);
        }
    }
    Ok(())
}

/// Serializes authenticated identity across player-file I/O and gameplay.
/// Hub::add_in_dimension runs too late to protect pre-admission player saves.
#[derive(Default)]
struct LoginIdentityRegistry {
    names: Mutex<BTreeSet<String>>,
}

struct LoginIdentityLease {
    registry: Arc<LoginIdentityRegistry>,
    name: String,
}

impl LoginIdentityRegistry {
    fn reserve(self: &Arc<Self>, name: &str) -> io::Result<Option<LoginIdentityLease>> {
        let key = name.to_ascii_lowercase();
        let mut names = self
            .names
            .lock()
            .map_err(|_| bad("pending login registry poisoned"))?;
        if !names.insert(key.clone()) {
            return Ok(None);
        }
        Ok(Some(LoginIdentityLease {
            registry: Arc::clone(self),
            name: key,
        }))
    }
}

impl Drop for LoginIdentityLease {
    fn drop(&mut self) {
        if let Ok(mut names) = self.registry.names.lock() {
            names.remove(&self.name);
        }
    }
}

struct PlayerAdmission {
    hub: Arc<Hub>,
    entity_id: i32,
}
impl Drop for PlayerAdmission {
    fn drop(&mut self) {
        self.hub.remove(self.entity_id);
    }
}
struct ConnectionGuard(Arc<AtomicUsize>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
struct ServerContext {
    hub: Arc<Hub>,
    login_names: Arc<LoginIdentityRegistry>,
    world: Arc<Mutex<World>>,
    dimension_worlds: Option<Arc<dimensions::DimensionWorlds>>,
    path: Arc<PathBuf>,
    whitelist_path: Arc<PathBuf>,
    administration: Arc<Administration>,
    clock: Arc<Clock>,
    ground_items: Arc<Mutex<GroundItems>>,
    ground_path: Arc<PathBuf>,
    mobs: Arc<Mutex<Mobs>>,
    throwables: Arc<Mutex<Throwables>>,
    boats: Arc<Mutex<Boats>>,
    minecarts: Arc<Mutex<Minecarts>>,
    fishing: Arc<Mutex<Fishing>>,
    chests: Arc<Mutex<Chests>>,
    chest_path: Arc<PathBuf>,
    furnaces: Arc<Mutex<Furnaces>>,
    furnace_path: Arc<PathBuf>,
    hoppers: Arc<Mutex<Hoppers>>,
    hopper_path: Arc<PathBuf>,
    devices: Arc<Mutex<Devices>>,
    device_path: Arc<PathBuf>,
    command_blocks: Arc<Mutex<CommandBlocks>>,
    command_block_path: Arc<PathBuf>,
    brewers: Arc<Mutex<Brewers>>,
    brewer_path: Arc<PathBuf>,
    beacons: Arc<Mutex<Beacons>>,
    beacon_path: Arc<PathBuf>,
    decorations: Arc<Mutex<Decorations>>,
    decoration_path: Arc<PathBuf>,
    maps: Arc<Mutex<Maps>>,
    map_path: Arc<PathBuf>,
    hangings: Arc<Mutex<Hangings>>,
    hanging_path: Arc<PathBuf>,
    survival: bool,
    hardcore: bool,
    /// #1318 `spawn-protection` radius (0..=65535, 0 disables). Applied to
    /// all dimensions; the operators list auto-disables it when empty.
    spawn_protection: i32,
    difficulty: Arc<AtomicU8>,
    game_rules: Arc<Mutex<GameRules>>,
    scoreboard: Arc<Mutex<Scoreboard>>,
    scoreboard_path: Arc<PathBuf>,
    online_mode: bool,
    auth_key: Option<Arc<ServerIdentity>>,
}
/// Resolve the live world for the *current* player dimension. The admission
/// world is not necessarily the world active when the session disconnects.
fn session_world(
    admission: &Arc<Mutex<World>>,
    dimensions: Option<&dimensions::DimensionWorlds>,
    current: dimensions::Dimension,
) -> Arc<Mutex<World>> {
    dimensions.map_or_else(|| Arc::clone(admission), |worlds| worlds.world(current))
}

/// Player data remains rooted at the original world path, but gameplay writes
/// must use the IRW file for the player's actual dimension.
fn session_world_path<'a>(
    initial: &'a Path,
    dimensions: Option<&'a dimensions::DimensionWorlds>,
    current: dimensions::Dimension,
) -> &'a Path {
    dimensions.map_or(initial, |worlds| worlds.path_ref(current))
}

fn handle(
    s: TcpStream,
    context: ServerContext,
    login_permit: security_limits::Permit,
) -> io::Result<()> {
    let ServerContext {
        hub,
        login_names,
        world,
        dimension_worlds,
        path,
        whitelist_path,
        administration,
        clock,
        ground_items,
        ground_path,
        mobs,
        throwables,
        boats,
        minecarts,
        fishing,
        chests,
        chest_path,
        furnaces,
        furnace_path,
        hoppers,
        hopper_path,
        devices,
        device_path,
        command_blocks,
        command_block_path,
        brewers,
        brewer_path,
        beacons,
        beacon_path,
        decorations,
        decoration_path,
        maps,
        map_path,
        hangings,
        hanging_path,
        survival,
        hardcore,
        spawn_protection,
        difficulty,
        game_rules,
        scoreboard,
        scoreboard_path,
        online_mode,
        auth_key,
    } = context;
    let mut s = Connection::new(s);
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let peer_ip = s.peer_addr()?.ip();
    let (id, data) = receive(&mut s)?;
    if id != 0 {
        return Err(bad("expected handshake"));
    }
    let mut handshake = Input(&data);
    let version = handshake.varint()?;
    let _hostname = handshake.string(255)?;
    handshake.u16()?;
    let next = handshake.varint()?;
    handshake.finish()?;
    if next == 1 {
        return status(&mut s, &hub);
    }
    if next != 2 {
        return Err(bad("unsupported handshake state"));
    }
    // Rate-limit login attempts, not harmless server-list status handshakes.
    // The pending unauthenticated connection itself remains slot-limited.
    if !login_permit.login_attempt() {
        login_disconnect(&mut s, "Too many login attempts. Please try again later.")?;
        return Ok(());
    }
    if version != PROTOCOL_VERSION {
        login_disconnect(
            &mut s,
            "Use an unmodified Minecraft Java 1.7.10 (protocol 5) client.",
        )?;
        return Ok(());
    }
    let (id, data) = receive(&mut s)?;
    if id != 0 {
        return Err(bad("expected login start"));
    }
    let mut login = Input(&data);
    let name = login.string(16)?;
    login.finish()?;
    if !whitelist::valid_name(&name) {
        login_disconnect(&mut s, "Invalid player name.")?;
        return Ok(());
    }
    // Recheck bans at Login Start. Missing/corrupt DBs are fail-closed.
    match administration.banned(&name, peer_ip) {
        Ok(Some(reason)) => {
            login_disconnect(&mut s, &reason)?;
            return Ok(());
        }
        Err(error) => {
            eprintln!("admin database unavailable: {error}");
            login_disconnect(&mut s, "Administration database unavailable.")?;
            return Ok(());
        }
        Ok(None) => {}
    }
    // Every new login reads the whitelist from disk: no implicit public access.
    let allowed = match Whitelist::load(&whitelist_path) {
        Ok(list) => list.allows(&name),
        Err(error) => {
            eprintln!("whitelist access denied due to read/parse error: {error}");
            false
        }
    };
    if !allowed {
        login_disconnect(&mut s, "You are not on the server whitelist.")?;
        return Ok(());
    }
    // Authenticate before loading or admitting a player. Online failures
    // must never be turned into offline UUIDs, even on Mojang timeout.
    let (name, uuid) = if online_mode {
        let key = auth_key
            .as_ref()
            .ok_or_else(|| bad("missing online-mode RSA identity"))?;
        let profile = key.authenticate(&mut s, &name)?;
        (profile.name, profile.uuid)
    } else {
        let uuid = offline_uuid(&name);
        (name, uuid)
    };
    // A ban or whitelist can change while session verification is in flight.
    // Recheck the authenticated identity before opening any player data.
    let still_allowed = Whitelist::load(&whitelist_path).is_ok_and(|list| list.allows(&name))
        && administration
            .banned_identity(&name, online_mode.then_some(uuid.as_str()), peer_ip)
            .is_ok_and(|reason| reason.is_none());
    if !still_allowed {
        login_disconnect(&mut s, "Login denied: whitelist or ban updated.")?;
        return Ok(());
    }
    // Hold this lease until all player-data writes and Hub removal finish.
    // Otherwise two verified sessions can rewrite one player before Hub.add.
    let _login_identity_lease = match login_names.reserve(&name)? {
        Some(lease) => lease,
        None => {
            login_disconnect(&mut s, "That username is already connecting or connected.")?;
            return Ok(());
        }
    };
    let player_file = if online_mode {
        PlayerPosition::authenticated_location(&path, &uuid)?
    } else {
        PlayerPosition::location(&path, &name)
    };
    let survival = admin_state::read(&player_file.with_extension("gamemode"), 1)?
        .map_or(survival, |mode| mode == 0);
    if hardcore && !survival {
        login_disconnect(&mut s, "Hardcore mode cannot be Creative.")?;
        return Ok(());
    }
    let (mut player_state, mut player_vitals, saved_dimension_id) =
        match PlayerPosition::load_state_with_dimension(&player_file) {
            Ok(state) => state,
            Err(err) => {
                eprintln!("player state unavailable for {name}: {err}");
                login_disconnect(
                    &mut s,
                    "Player save is unreadable. Administrator must repair it.",
                )?;
                return Ok(());
            }
        };
    // Saved NBT selects the live world on reconnect, but single-world mode
    // continues to use its explicitly configured dimension.
    let initial_dimension = world
        .lock()
        .map_err(|_| bad("world mutex poisoned"))?
        .dimension();
    let admission_dimension = if dimension_worlds.is_some() {
        dimensions::Dimension::from_protocol(saved_dimension_id as i8)
            .ok_or_else(|| bad("invalid saved player dimension"))?
    } else {
        initial_dimension
    };
    // A10: consume the durable travel intent a mid-transition crash may have
    // left behind, before this session can start a new transfer. player.dat
    // is the sole authority; the checkpoint is deleted, never replayed, so an
    // expired file can neither teleport nor double-forward (docs/33 case 8).
    if let Some(worlds) = dimension_worlds.as_deref() {
        match worlds.recover_travel_checkpoint(&player_file, admission_dimension) {
            Ok(dimensions::TravelRecovery::Committed) => {
                println!("travel checkpoint finalized for {name}: transition committed")
            }
            Ok(dimensions::TravelRecovery::Discarded) => {
                println!("travel checkpoint discarded for {name}: resuming from player.dat")
            }
            Ok(dimensions::TravelRecovery::Corrupt) => {
                eprintln!("travel checkpoint for {name} was invalid and has been removed")
            }
            Ok(dimensions::TravelRecovery::Absent) => {}
            Err(error) => eprintln!("travel checkpoint recovery failed for {name}: {error}"),
        }
    }
    let world = session_world(&world, dimension_worlds.as_deref(), admission_dimension);
    if hardcore && player_vitals.health <= 0.0 {
        login_disconnect(
            &mut s,
            "Hardcore death: rejoining this world is not permitted.",
        )?;
        return Ok(());
    }
    if !player_file.exists() && !player_file.with_extension("json").exists() {
        player_state = safe_spawn(&world, path.as_path())?;
    }
    // Separate survival resources from old Creative inventories to prevent
    // player-selected Creative stacks becoming free Survival items.
    let mut inventory_file = if survival {
        player_file.with_extension("survival.inventory.json")
    } else {
        Inventory::location(&player_file)
    };
    let mut inventory_state = match Inventory::load(&inventory_file) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("inventory unavailable for {name}: {err}");
            login_disconnect(
                &mut s,
                "Inventory save is unreadable. Administrator must repair it.",
            )?;
            return Ok(());
        }
    };
    // A disconnect can happen without Close Window. Recover unspent anvil
    // inputs on the next login, but only if both stacks fit; otherwise retain
    // their persisted slots until a future recovery can complete.
    let mut recovered = inventory_state.clone();
    if recovered.reclaim_anvil_inputs() && recovered != inventory_state {
        recovered.save(&inventory_file)?;
        inventory_state = recovered;
    }
    let experience_file = player_file.with_extension("experience.json");
    let mut experience_state = Experience::load(&experience_file)?;
    let achievements_file = player_file.with_extension("achievements.json");
    let mut achievements_state = Achievements::load(&achievements_file)?;
    let (entity_id, events, previous) = match hub.add_in_dimension(
        name.clone(),
        uuid.clone(),
        player_state,
        admission_dimension,
    ) {
        Ok(result) => result,
        Err(JoinError::Full) => {
            login_disconnect(&mut s, "Server is full.")?;
            return Ok(());
        }
        Err(JoinError::Duplicate) => {
            login_disconnect(&mut s, "That username is already connected.")?;
            return Ok(());
        }
    };
    let _admission = PlayerAdmission {
        hub: Arc::clone(&hub),
        entity_id,
    };
    // Once Hub admits a named player, the connection is no longer an
    // unauthenticated pending-login slot. The global MAX_CONNECTIONS and
    // Hub MAX_PLAYERS limits still apply throughout the Play session.
    drop(login_permit);
    let mut success = Vec::new();
    write_string(&uuid, &mut success)?;
    write_string(&name, &mut success)?;
    send(&mut s, 0x02, &success)?;
    println!(
        "joined: {name} ({})",
        if online_mode {
            "MOJANG VERIFIED"
        } else {
            "UNAUTHENTICATED OFFLINE MODE"
        }
    );
    // After Login Success the player is admitted: every later failure, including
    // a socket reset in the middle of the initial chunk transfer, must still
    // reach the persistence and entity-release tail at the end of handle().
    // Returning early there discards a first join entirely (the account never
    // gets playerdata) and skips the Mob/boat/minecart/fishing release.
    let join_transfer = (|| -> io::Result<()> {
        join(
            &mut s,
            &world,
            path.as_path(),
            &clock,
            entity_id,
            InitialPlayer {
                position: &player_state,
                inventory: &inventory_state,
                vitals: player_vitals,
                survival,
                hardcore,
                difficulty: difficulty.load(Ordering::Acquire),
            },
        )?;
        if survival {
            send(&mut s, 0x1f, &experience_state.packet())?;
        }
        for packet in scoreboard
            .lock()
            .map_err(|_| bad("scoreboard lock poisoned"))?
            .snapshot()?
        {
            send(&mut s, packet.id, &packet.body)?;
        }
        let achievements_packet = achievements_state.snapshot()?;
        send(&mut s, achievements_packet.id, &achievements_packet.body)?;
        // Chunks do not embed tile entities: replay persisted sign text after joining.
        send_visible_signs(
            &mut s,
            &world,
            &decorations,
            &view_chunks(chunk_center(&player_state)),
        )?;
        send_hanging_delta(
            &mut s,
            &hangings,
            &BTreeSet::new(),
            &view_chunks(chunk_center(&player_state)),
        )?;
        // 1.7.10 tab list entries precede other player entity spawns.
        let self_list = multiplayer::list_entry(&name, true)?;
        send(&mut s, self_list.id, &self_list.body)?;
        for other in &previous {
            let list = multiplayer::list_entry(&other.name, true)?;
            send(&mut s, list.id, &list.body)?;
            if other.dimension == admission_dimension
                && multiplayer::visible(&player_state, &other.position)
            {
                let spawn = multiplayer::spawn(other)?;
                send(&mut s, spawn.id, &spawn.body)?;
                // Equipment changed before this session existed: replay the
                // Hub-tracked snapshot immediately after the Spawn.
                for (slot, item) in other.equipment.iter().enumerate() {
                    if let Some(stack) = item {
                        let event = multiplayer::equipment(other.id, slot as i16, Some(*stack));
                        send(&mut s, event.id, &event.body)?;
                    }
                }
            }
        }
        // Send world-owned entities to players in either game mode.
        {
            let ground = ground_items
                .lock()
                .map_err(|_| io::Error::other("ground items lock poisoned"))?;
            for item in ground.items() {
                for packet in item.spawn() {
                    send(&mut s, packet.id, &packet.body)?;
                }
            }
            drop(ground);
            let creatures = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
            for mob in creatures.spawn_events() {
                send(&mut s, mob.id, &mob.body)?;
            }
            for object in throwables
                .lock()
                .map_err(|_| bad("throwables mutex poisoned"))?
                .snapshot(player_state)
            {
                send(&mut s, object.id, &object.body)?;
            }
            for object in fishing
                .lock()
                .map_err(|_| bad("fishing mutex poisoned"))?
                .snapshot(player_state)
            {
                send(&mut s, object.id, &object.body)?;
            }
        }
        // Vehicles exist independently of the joining player's game mode.
        // Snapshot under the lock, then release it before writing to the socket.
        let visible_boats = boats
            .lock()
            .map_err(|_| bad("boats mutex poisoned"))?
            .snapshot(player_state);
        let visible_carts = minecarts
            .lock()
            .map_err(|_| bad("minecarts mutex poisoned"))?
            .snapshot(player_state);
        for object in visible_boats.into_iter().chain(visible_carts) {
            send(&mut s, object.id, &object.body)?;
        }
        Ok(())
    })();
    // A dead socket cannot receive the Play Disconnect: reject_failed_join
    // keeps the root error and only writes when the peer can still be told.
    let join_transfer = join_transfer.map_err(|error| reject_failed_join(&mut s, error));
    let mut session_dimension = admission_dimension;
    let admission_world_path = session_world_path(
        path.as_path(),
        dimension_worlds.as_deref(),
        admission_dimension,
    );
    let result = match join_transfer {
        Ok(()) => play(
            &mut s,
            &world,
            admission_world_path,
            &name,
            &whitelist_path,
            &clock,
            PlayerSession {
                position: &mut player_state,
                vitals: &mut player_vitals,
                experience: &mut experience_state,
                experience_path: &experience_file,
                achievements: &mut achievements_state,
                achievements_path: &achievements_file,
                save_path: &player_file,
                inventory: &mut inventory_state,
                inventory_path: &mut inventory_file,
                ground_items: &ground_items,
                ground_path: &ground_path,
                mobs: &mobs,
                throwables: &throwables,
                boats: &boats,
                minecarts: &minecarts,
                fishing: &fishing,
                chests: &chests,
                chest_path: &chest_path,
                furnaces: &furnaces,
                furnace_path: &furnace_path,
                hoppers: &hoppers,
                hopper_path: &hopper_path,
                devices: &devices,
                device_path: &device_path,
                command_blocks: &command_blocks,
                command_block_path: &command_block_path,
                brewers: &brewers,
                brewer_path: &brewer_path,
                beacons: &beacons,
                beacon_path: &beacon_path,
                decorations: &decorations,
                decoration_path: &decoration_path,
                maps: &maps,
                map_path: &map_path,
                hangings: &hangings,
                hanging_path: &hanging_path,
                dimension_worlds: dimension_worlds.as_deref(),
                session_dimension: &mut session_dimension,
                survival,
                hardcore,
                spawn_protection,
                difficulty: &difficulty,
                game_rules: &game_rules,
                scoreboard: &scoreboard,
                scoreboard_path: &scoreboard_path,
                root_world_path: path.as_path(),
                hub: &hub,
                entity_id,
                events: &events,
                administration: &administration,
                peer_ip,
                verified_uuid: if online_mode { Some(&uuid) } else { None },
            },
        ),
        // The join transfer failed: skip gameplay but still run the tail, so
        // the admitted session persists its state and releases shared entities.
        Err(error) => Err(error),
    };
    // Save even on a clean disconnect, timeout, or access revocation.
    // Snapshot living entities on disconnect, not only on periodic 20TPS ticks.
    // Always lock world before mobs to match the gameplay tick lock order.
    // A portal may have changed the active dimension since login. Never save
    // the shared Mob state against a stale admission world at disconnect.
    let disconnect_world = session_world(&world, dimension_worlds.as_deref(), session_dimension);
    // Treat Mob snapshot failure as a saved error, not an early return.
    // Otherwise a poisoned world/Mob lock skips all independent player files
    // and the boats, carts and fishing cleanup, even after join-transfer fails.
    let mob_saved: io::Result<()> = (|| {
        let guard = disconnect_world
            .lock()
            .map_err(|_| bad("world mutex poisoned"))?;
        mobs.lock()
            .map_err(|_| bad("mob mutex poisoned"))?
            .save(&guard)
    })();
    let player_saved = player_state.save_state_in_dimension(
        &player_file,
        player_vitals,
        session_dimension.protocol_id() as i32,
    );
    let inventory_saved = inventory_state.save(&inventory_file);
    let experience_saved = experience_state.save(&experience_file);
    let achievements_saved = achievements_state.save(&achievements_file);
    if let Ok(mut state) = boats.lock() {
        if let Some(event) = state.dismount(entity_id) {
            hub.broadcast(event);
        }
    }
    if let Ok(mut state) = minecarts.lock() {
        if let Some(event) = state.dismount(entity_id) {
            hub.broadcast(event);
        }
    }
    if let Ok(mut state) = mobs.lock() {
        for event in state.release_player(entity_id) {
            hub.broadcast(event);
        }
    }
    if let Ok(mut state) = fishing.lock() {
        if let Some(event) = state.remove_owner(entity_id) {
            hub.broadcast(event);
        }
    }
    println!("left: {name}");
    mob_saved?;
    player_saved?;
    inventory_saved?;
    experience_saved?;
    achievements_saved?;
    result.map_err(|error| io::Error::new(error.kind(), format!("active play session: {error}")))
}
/// One implementation for console and verified-OP gamerule changes. Query
/// never writes; mutations become live only after the sidecar has been saved.
fn command_gamerule(
    rules: &Mutex<GameRules>,
    rules_path: &Path,
    clock: &Clock,
    key: &str,
    value: Option<&str>,
) -> io::Result<String> {
    let mut current = rules.lock().map_err(|_| bad("game rules mutex poisoned"))?;
    if let Some(value) = value {
        let enabled = match value {
            "true" => true,
            "false" => false,
            _ => return Err(bad("gamerule value must be true or false")),
        };
        let mut candidate = *current;
        candidate.set(key, enabled)?;
        candidate.save(rules_path)?;
        *current = candidate;
        if key == "doDaylightCycle" {
            clock.set_daylight_cycle(enabled);
        }
        Ok(format!("{key} = {enabled}"))
    } else {
        let value = current
            .get(key)
            .ok_or_else(|| bad("unsupported game rule"))?;
        Ok(format!("{key} = {value}"))
    }
}

/// Difficulty takes the Mob lock before writing the durable override. A
/// command cannot publish a new gameplay difficulty if the disk write fails.
fn command_difficulty(
    mobs: &Mutex<Mobs>,
    state: &AtomicU8,
    difficulty_path: &Path,
    hardcore: bool,
    requested: &str,
) -> io::Result<u8> {
    let next = admin_state::parse_difficulty(requested)?;
    if hardcore && next != 3 {
        return Err(bad("hardcore difficulty must remain hard (3)"));
    }
    let mut mobs = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
    admin_state::write(difficulty_path, next, 3)?;
    mobs.set_difficulty(next);
    state.store(next, Ordering::Release);
    Ok(next)
}

/// Server-wide spawn position uses the same authoritative 1.7.10 S05 packet
/// for joining clients and currently connected clients (compass update).
fn command_setworldspawn(
    world: &Mutex<World>,
    root_world_path: &Path,
    hub: &Hub,
    point: world_spawn::WorldSpawn,
) -> io::Result<String> {
    let guard = world.lock().map_err(|_| bad("world mutex poisoned"))?;
    if guard.dimension() != dimensions::Dimension::Overworld {
        return Err(bad("world spawn must be set in Overworld"));
    }
    world_spawn::save(root_world_path, point)?;
    drop(guard);
    hub.broadcast(Event {
        id: 0x05,
        body: point.packet(),
    });
    let (x, y, z) = point.coordinates();
    Ok(format!("World spawn set to {x} {y} {z}"))
}

/// Services required to execute a level-gated in-game administrative command.
struct PlayerAdminServices<'a> {
    hub: &'a Hub,
    world: &'a Mutex<World>,
    world_path: &'a Path,
    clock: &'a Clock,
    administration: &'a Administration,
    hardcore: bool,
    dimension: dimensions::Dimension,
    mobs: &'a Mutex<Mobs>,
    /// `/setblock ... destroy` shares the mining path's durable ground-item
    /// staging so a command never edits the world without its drops.
    ground_items: &'a Mutex<GroundItems>,
    ground_path: &'a Path,
    root_world_path: &'a Path,
    game_rules: &'a Mutex<GameRules>,
    difficulty_state: &'a AtomicU8,
}
/// Authorization is based exclusively on the Mojang-verified session UUID.
fn run_player_admin_command(
    message: &str,
    level: u8,
    services: &PlayerAdminServices<'_>,
    actor: &str,
) -> io::Result<String> {
    let PlayerAdminServices {
        hub,
        world,
        world_path,
        clock,
        administration,
        hardcore,
        dimension,
        mobs,
        ground_items,
        ground_path,
        root_world_path,
        game_rules,
        difficulty_state,
    } = services;
    let parts: Vec<&str> = message.split_whitespace().collect();
    let minimum_level = match parts.first().copied() {
        Some("/time")
        | Some("/weather")
        | Some("/toggledownfall")
        | Some("/tp")
        | Some("/teleport")
        | Some("/gamemode")
        | Some("/give")
        | Some("/clear")
        | Some("/setblock")
        | Some("/effect")
        | Some("/summon")
        | Some("/enchant")
        | Some("/testforblock")
        | Some("/seed")
        | Some("/spawnpoint")
        | Some("/setworldspawn")
        | Some("/gamerule")
        | Some("/difficulty") => 2,
        Some("/kick") | Some("/ban") | Some("/pardon") | Some("/pardon-uuid") | Some("/ban-ip")
        | Some("/pardon-ip") => 3,
        Some("/save") | Some("/op") | Some("/deop") | Some("/permission") => 4,
        _ => return Err(bad("unknown operator command")),
    };
    if level < minimum_level {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "insufficient OP level",
        ));
    }
    match parts.as_slice() {
        ["/seed"] => {
            let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            commands::seed_text(&state)
        }
        ["/spawnpoint"] | ["/spawnpoint", _] | ["/spawnpoint", _, _, _, _] => {
            let target = if parts.len() == 1 { actor } else { parts[1] };
            let point = if parts.len() == 5 {
                if *dimension != dimensions::Dimension::Overworld {
                    return Err(bad("relative spawnpoint requires Overworld sender"));
                }
                let origin = hub
                    .player_position(actor)?
                    .ok_or_else(|| bad("actor not online"))?;
                commands::spawnpoint_args(&parts[2..], Some(origin))?
            } else {
                let current = hub
                    .player_position(target)?
                    .ok_or_else(|| bad("target not online"))?;
                spawnpoint::Spawnpoint::from_position(current)?
            };
            if !hub.request_admin_spawnpoint(target, point)? {
                return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
            }
            Ok(format!("Spawnpoint update queued for {target}"))
        }
        ["/setworldspawn"] | ["/setworldspawn", _, _, _] => {
            if *dimension != dimensions::Dimension::Overworld {
                return Err(bad("world spawn must be set from Overworld"));
            }
            let origin = hub
                .player_position(actor)?
                .ok_or_else(|| bad("actor not online"))?;
            let point = if parts.len() == 1 {
                world_spawn::WorldSpawn::from_position(origin)?
            } else {
                commands::setworldspawn_args(&parts[1..], Some(origin))?
            };
            command_setworldspawn(world, root_world_path, hub, point)
        }
        ["/gamerule", key] => command_gamerule(
            game_rules,
            &GameRules::location(root_world_path),
            clock,
            key,
            None,
        ),
        ["/gamerule", key, value] => command_gamerule(
            game_rules,
            &GameRules::location(root_world_path),
            clock,
            key,
            Some(value),
        ),
        ["/difficulty", requested] => {
            let next = command_difficulty(
                mobs,
                difficulty_state,
                &root_world_path.with_extension("difficulty"),
                *hardcore,
                requested,
            )?;
            Ok(format!("Difficulty set to {next}"))
        }
        ["/enchant", target, enchant, rest @ ..] if rest.len() <= 1 => {
            let (id, level) = commands::enchant_args(enchant, rest.first().copied())?;
            if !hub.request_admin_enchant(target, id, level)? {
                return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
            }
            Ok(format!("Enchant queued for {target}: {id} level {level}"))
        }
        ["/testforblock", x, y, z, block, rest @ ..] if rest.len() <= 1 => {
            let origin = hub
                .player_position(actor)?
                .ok_or_else(|| bad("actor not online"))?;
            let (bx, by, bz, id, data) =
                commands::testforblock_args([x, y, z], block, rest.first().copied(), Some(origin))?;
            let actual = world
                .lock()
                .map_err(|_| bad("world mutex poisoned"))?
                .get(bx, by, bz);
            if actual >> 4 != u16::from(id)
                || data.is_some_and(|wanted| actual & 15 != u16::from(wanted))
            {
                return Err(bad("testforblock: block or metadata does not match"));
            }
            Ok(format!("testforblock: matched {block} at {bx} {by} {bz}"))
        }
        ["/effect", target, effect @ ..] => {
            let request = commands::effect_args(effect)?;
            if !hub.request_admin_effect(target, request)? {
                return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
            }
            Ok(format!("Effect queued for {target}"))
        }
        ["/summon", entity, coords @ ..] => {
            if *dimension != dimensions::Dimension::Overworld {
                return Err(bad("summon currently supports Overworld only"));
            }
            let origin = hub
                .player_position(actor)?
                .ok_or_else(|| bad("actor not online"))?;
            let (pos, nbt) = commands::summon_coordinates(coords, Some(origin))?;
            let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let mut entities = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
            let spawn = entities.summon_command(&state, entity, pos, &nbt)?;
            drop(entities);
            drop(state);
            hub.broadcast_in_dimension_view(*dimension, pos, spawn);
            Ok(format!("Summoned {entity}"))
        }
        ["/clear", args @ ..] if args.len() <= 4 => {
            let target = args.first().copied().unwrap_or(actor);
            let (item, data, max) = commands::clear_args(
                args.get(1).copied(),
                args.get(2).copied(),
                args.get(3).copied(),
            )?;
            if !hub.request_admin_clear(target, item, data, max)? {
                return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
            }
            Ok(format!("Clear queued for {target}"))
        }
        ["/setblock", x, y, z, block, rest @ ..] => {
            let origin = hub
                .player_position(actor)?
                .ok_or_else(|| bad("actor not online"))?;
            let (bx, by, bz, next, mode) = commands::setblock_args([x, y, z], block, rest, origin)?;
            let mut state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
            let current = state.get(bx, by, bz);
            if mode == commands::SetBlockMode::Keep && current != 0 {
                return Err(bad("setblock keep requires air"));
            }
            if commands::is_tile_entity_block(current >> 4) {
                return Err(bad(
                    "setblock replacement of TileEntity needs migration support",
                ));
            }
            // Destroy mode mirrors mining: stage every drop BEFORE the
            // world write (world -> ground lock order) and publish only
            // after the save succeeded, so a failed command never mints
            // items and a successful one never loses them.
            let staged = if mode == commands::SetBlockMode::Destroy && current != 0 {
                let mut drops = Vec::new();
                if let Some(drop) = survival::destroy_drops(current) {
                    drops.push(Stack {
                        id: drop.id,
                        count: 1,
                        damage: drop.damage,
                        nbt: None,
                    });
                }
                if let Some(bonus) = survival::additional_drop(current, (bx, by, bz), clock.ticks())
                {
                    drops.push(bonus);
                }
                if drops.is_empty() {
                    None
                } else {
                    let ground = ground_items
                        .lock()
                        .map_err(|_| bad("ground items lock poisoned"))?;
                    if !ground.has_capacity_for(drops.len()) {
                        return Err(bad("setblock destroy needs free ground item slots"));
                    }
                    let staged_put =
                        ground.stage_put_many(&drops, (bx, by, bz), DropSource::BlockBreak)?;
                    Some((ground, staged_put))
                }
            } else {
                None
            };
            if !state.update_and_save(world_path, bx, by, bz, next)? {
                return Err(bad("setblock made no change or coordinates outside world"));
            }
            let event = block_change_event(&state, bx, by, bz);
            drop(state);
            if let Some((mut ground, staged_put)) = staged {
                let items = ground.commit_staged_put(ground_path, staged_put)?;
                drop(ground);
                for item in items {
                    for packet in item.spawn() {
                        hub.broadcast(packet);
                    }
                }
            }
            hub.broadcast_in_dimension_view(
                *dimension,
                PlayerPosition {
                    x: bx as f64,
                    y: by as f64,
                    z: bz as f64,
                },
                event,
            );
            Ok(format!("Block set at {bx} {by} {bz}"))
        }
        ["/time", "query", "daytime"] => Ok(format!("Daytime: {}", clock.day_time())),
        ["/time", "add", ticks] => {
            let ticks = ticks
                .parse::<u64>()
                .map_err(|_| bad("invalid time addition"))?;
            clock.set_day_time((clock.day_time() as u64 + ticks % 24_000) % 24_000)?;
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&(clock.ticks() as i64).to_be_bytes());
            body.extend_from_slice(&clock.day_time().to_be_bytes());
            hub.broadcast(Event { id: 0x03, body });
            Ok(format!("Daytime: {}", clock.day_time()))
        }
        ["/tp" | "/teleport", x, y, z] => {
            let origin = hub
                .player_position(actor)?
                .ok_or_else(|| bad("actor not online"))?;
            let dest = commands::teleport_coordinates(x, y, z, origin)?;
            if !hub.request_admin_teleport(actor, dest)? {
                return Err(bad("actor not online"));
            }
            Ok(format!("Teleport queued for {actor}"))
        }
        ["/tp" | "/teleport", target, x, y, z] => {
            let origin = hub
                .player_position(target)?
                .ok_or_else(|| bad("target not online"))?;
            let dest = commands::teleport_coordinates(x, y, z, origin)?;
            if !hub.request_admin_teleport(target, dest)? {
                return Err(bad("target not online"));
            }
            Ok(format!("Teleport queued for {target}"))
        }
        ["/gamemode", mode, rest @ ..] if rest.len() <= 1 => {
            if *hardcore {
                return Err(bad("gamemode changes are forbidden in hardcore"));
            }
            let mode = admin_state::parse_gamemode(mode)?;
            let target = rest.first().copied().unwrap_or(actor);
            if !hub.request_admin_gamemode(target, mode)? {
                return Err(bad("target not online"));
            }
            Ok(format!("Gamemode change queued for {target}"))
        }
        ["/give", target, item, rest @ ..] => {
            let (id, amount, data) = commands::give_args(item, rest)?;
            if !hub.request_admin_give(target, id, amount, data)? {
                return Err(bad("target not online"));
            }
            Ok(format!("Give queued: {amount} x {id} for {target}"))
        }
        ["/save"] => {
            world
                .lock()
                .map_err(|_| bad("world mutex poisoned"))?
                .save(world_path)?;
            Ok("World saved".into())
        }
        ["/kick", target, reason @ ..] => {
            let reason = if reason.is_empty() {
                "Kicked by operator".to_string()
            } else {
                reason.join(" ")
            };
            if !hub.request_admin_kick(target, &reason)? {
                return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
            }
            Ok(format!("Kicked {target}"))
        }
        ["/ban", target, reason @ ..] => {
            let reason = if reason.is_empty() {
                "Banned by operator".to_string()
            } else {
                reason.join(" ")
            };
            let uuid = hub.uuid_for_online_name(target)?;
            administration.set_player_ban_verified(target, uuid.as_deref(), Some(&reason), true)?;
            let _ = hub.request_admin_kick(target, &reason);
            Ok(format!("Banned {target}"))
        }
        ["/pardon", target] => {
            administration.set_player_ban(target, None, false)?;
            Ok(format!("Unbanned {target}"))
        }
        ["/pardon-uuid", uuid] => {
            administration.pardon_uuid(uuid)?;
            Ok(format!("Unbanned verified UUID {uuid}"))
        }
        ["/ban-ip", address, reason @ ..] => {
            let reason = if reason.is_empty() {
                "IP banned by operator".to_string()
            } else {
                reason.join(" ")
            };
            administration.set_ip_ban(address, Some(&reason), true)?;
            Ok(format!("IP banned {address}"))
        }
        ["/pardon-ip", address] => {
            administration.set_ip_ban(address, None, false)?;
            Ok(format!("IP unbanned {address}"))
        }
        ["/time", "set", ticks] => {
            let ticks = commands::time_value(ticks)?;
            clock.set_day_time(ticks)?;
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&(clock.ticks() as i64).to_be_bytes());
            body.extend_from_slice(&clock.day_time().to_be_bytes());
            hub.broadcast(Event { id: 0x03, body });
            Ok(format!("Time set by {actor}"))
        }
        ["/weather", "set", state] | ["/weather", state] => {
            clock.set_weather(state)?;
            for body in clock.weather_packets() {
                hub.broadcast(Event { id: 0x2b, body });
            }
            Ok(format!("Weather set by {actor}"))
        }
        ["/toggledownfall"] => {
            // Vanilla's classic name: flip the current precipitation. The
            // shared weather state machine keeps ownership of the schedule;
            // this only moves the override, exactly like /weather here.
            let target = clock.toggle_downfall();
            for body in clock.weather_packets() {
                hub.broadcast(Event { id: 0x2b, body });
            }
            Ok(format!("Downfall toggled to {target} by {actor}"))
        }
        ["/op", target] => {
            let uuid = hub.uuid_for_online_name(target)?.ok_or_else(|| {
                io::Error::new(
                    ErrorKind::NotFound,
                    "target must be authenticated and online",
                )
            })?;
            administration.set_op_verified(target, &uuid)?;
            Ok(format!("OP granted to {target}"))
        }
        ["/deop", target] => {
            if let Some(uuid) = hub.uuid_for_online_name(target)? {
                administration.revoke_op_verified(target, &uuid)?;
            } else {
                // Offline target: the persisted name is the only lookup key.
                administration.set_op(target, false)?;
            }
            Ok(format!("OP revoked from {target}"))
        }
        ["/permission", target, kind, state] => {
            let enabled = match *state {
                "allow" => true,
                "deny" => false,
                _ => return Err(bad("permission state must be allow or deny")),
            };
            administration.set_permission(target, kind, enabled)?;
            Ok(format!("Permission updated for {target}"))
        }
        _ => Err(bad("invalid operator command")),
    }
}

struct ConsoleAccess {
    administration: Arc<Administration>,
    whitelist_path: Arc<PathBuf>,
    online_mode: bool,
}
/// Host console can administer even when online identity services are down.
/// Admin operations always record both intent and final outcome durably.
struct ConsoleGameData {
    rules: Arc<Mutex<GameRules>>,
    rules_path: Arc<PathBuf>,
    scoreboard: Arc<Mutex<Scoreboard>>,
    scoreboard_path: Arc<PathBuf>,
    difficulty_state: Arc<AtomicU8>,
    difficulty_path: Arc<PathBuf>,
    mobs: Arc<Mutex<Mobs>>,
    /// `/setblock ... destroy` must be able to mint ground items from the
    /// host console exactly like an operator in the session loop.
    ground_items: Arc<Mutex<GroundItems>>,
    ground_path: Arc<PathBuf>,
    hardcore: bool,
}
#[allow(clippy::too_many_arguments)] // Console worker coordinates the explicit shutdown flag.
fn start_clock_console(
    hub: Arc<Hub>,
    clock: Arc<Clock>,
    clock_path: Arc<PathBuf>,
    game_data: ConsoleGameData,
    world: Arc<Mutex<World>>,
    world_path: Arc<PathBuf>,
    access: ConsoleAccess,
    shutdown: Arc<AtomicBool>,
    command_gate: Arc<Mutex<()>>,
) -> thread::JoinHandle<()> {
    let ConsoleGameData {
        rules,
        rules_path,
        scoreboard,
        scoreboard_path,
        difficulty_state,
        difficulty_path,
        mobs,
        ground_items,
        ground_path,
        hardcore,
    } = game_data;
    let ConsoleAccess {
        administration,
        whitelist_path,
        online_mode,
    } = access;
    thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            // stdin is blocking and may not produce another line during an
            // emergency shutdown. Refuse new admin mutations if it wakes later.
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Ok(line) = line else {
                break;
            };
            // A SIGTERM may arrive while a console command is modifying
            // world state. Serialize the whole command with the final save.
            let _command_guard = match command_gate.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    eprintln!("CONSOLE COMMAND GATE POISONED; refusing further writes");
                    break;
                }
            };
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            if let Err(error) = administration.audit("CONSOLE", &line, "attempt") {
                eprintln!("ADMIN AUDIT UNAVAILABLE, operation refused: {error}");
                continue;
            }
            let args: Vec<_> = line.split_whitespace().collect();
            if args.as_slice() == ["/stop"] {
                // A failed final audit must not silently shut down the server.
                if let Err(error) = administration.audit("CONSOLE", "/stop", "accepted") {
                    eprintln!("STOP AUDIT FAILED, shutdown refused: {error}");
                    continue;
                }
                shutdown.store(true, Ordering::Release);
                hub.broadcast(Event {
                    id: ADMIN_KICK_EVENT,
                    body: b"Server shutting down".to_vec(),
                });
                println!("Server stopping; waiting for players and world workers");
                break;
            }
            let result: io::Result<()> = match args.as_slice() {
                ["/help"] | ["/?"] => {
                    for line in commands::help_lines(commands::HelpAudience::Console) {
                        println!("{line}");
                    }
                    Ok(())
                }
                ["/say", words @ ..] if !words.is_empty() => (|| -> io::Result<()> {
                    let text = words.join(" ");
                    hub.broadcast(chat_event(&format!("[Server] {text}"))?);
                    println!("[Server] {text}");
                    Ok(())
                })(),
                ["/me", words @ ..] if !words.is_empty() => (|| -> io::Result<()> {
                    let text = format!("* Server {}", words.join(" "));
                    hub.broadcast(chat_event(&text)?);
                    println!("{text}");
                    Ok(())
                })(),
                ["/tell" | "/msg" | "/w", target, words @ ..] if !words.is_empty() => {
                    (|| -> io::Result<()> {
                        let msg = words.join(" ");
                        if !hub
                            .send_to_name(target, chat_event(&format!("[Server -> you] {msg}"))?)?
                        {
                            return Err(io::Error::new(ErrorKind::NotFound, "player not online"));
                        }
                        println!("[Server -> {target}] {msg}");
                        Ok(())
                    })()
                }
                ["/seed"] => (|| -> io::Result<()> {
                    let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    println!("{}", commands::seed_text(&state)?);
                    Ok(())
                })(),
                ["/spawnpoint", target] => (|| -> io::Result<()> {
                    let position = hub
                        .player_position(target)?
                        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "target not online"))?;
                    let point = spawnpoint::Spawnpoint::from_position(position)?;
                    if !hub.request_admin_spawnpoint(target, point)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Spawnpoint update queued for {target}");
                    Ok(())
                })(),
                ["/spawnpoint", target, x, y, z] => (|| -> io::Result<()> {
                    let point = commands::spawnpoint_args(&[x, y, z], None)?;
                    if !hub.request_admin_spawnpoint(target, point)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Spawnpoint update queued for {target}");
                    Ok(())
                })(),
                ["/setworldspawn", x, y, z] => (|| -> io::Result<()> {
                    let point = commands::setworldspawn_args(&[x, y, z], None)?;
                    println!(
                        "{}",
                        command_setworldspawn(&world, &world_path, &hub, point)?
                    );
                    Ok(())
                })(),
                ["/enchant", target, enchant, rest @ ..] if rest.len() <= 1 => {
                    (|| -> io::Result<()> {
                        let (id, level) = commands::enchant_args(enchant, rest.first().copied())?;
                        if !hub.request_admin_enchant(target, id, level)? {
                            return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                        }
                        println!("Enchant queued for {target}: {id} level {level}");
                        Ok(())
                    })()
                }
                ["/testforblock", x, y, z, block, rest @ ..] if rest.len() <= 1 => {
                    (|| -> io::Result<()> {
                        let (bx, by, bz, id, data) = commands::testforblock_args(
                            [x, y, z],
                            block,
                            rest.first().copied(),
                            None,
                        )?;
                        let actual = world
                            .lock()
                            .map_err(|_| bad("world mutex poisoned"))?
                            .get(bx, by, bz);
                        if actual >> 4 != u16::from(id)
                            || data.is_some_and(|wanted| actual & 15 != u16::from(wanted))
                        {
                            return Err(bad("testforblock: block or metadata does not match"));
                        }
                        println!("testforblock: matched {block} at {bx} {by} {bz}");
                        Ok(())
                    })()
                }
                ["/clear", target, rest @ ..] if rest.len() <= 3 => (|| -> io::Result<()> {
                    let (item, data, max) = commands::clear_args(
                        rest.first().copied(),
                        rest.get(1).copied(),
                        rest.get(2).copied(),
                    )?;
                    if !hub.request_admin_clear(target, item, data, max)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Clear queued for {target}");
                    Ok(())
                })(),
                ["/setblock", x, y, z, block, rest @ ..] => (|| -> io::Result<()> {
                    // A host console has no player-relative origin. Reject ~ coordinates
                    // rather than silently resolving them to 0,0,0.
                    if [*x, *y, *z].iter().any(|v| v.contains('~')) {
                        return Err(bad("relative setblock requires a player sender"));
                    }
                    let (bx, by, bz, next, mode) =
                        commands::setblock_args([x, y, z], block, rest, PlayerPosition::default())?;
                    let mut state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let current = state.get(bx, by, bz);
                    if mode == commands::SetBlockMode::Keep && current != 0 {
                        return Err(bad("setblock keep requires air"));
                    }
                    if commands::is_tile_entity_block(current >> 4) {
                        return Err(bad(
                            "setblock replacement of TileEntity needs migration support",
                        ));
                    }
                    // Same stage-before-write, publish-after-save contract
                    // as the player-side command and survival mining.
                    let staged = if mode == commands::SetBlockMode::Destroy && current != 0 {
                        let mut drops = Vec::new();
                        if let Some(drop) = survival::destroy_drops(current) {
                            drops.push(Stack {
                                id: drop.id,
                                count: 1,
                                damage: drop.damage,
                                nbt: None,
                            });
                        }
                        if let Some(bonus) =
                            survival::additional_drop(current, (bx, by, bz), clock.ticks())
                        {
                            drops.push(bonus);
                        }
                        if drops.is_empty() {
                            None
                        } else {
                            let ground = ground_items
                                .lock()
                                .map_err(|_| bad("ground items lock poisoned"))?;
                            if !ground.has_capacity_for(drops.len()) {
                                return Err(bad("setblock destroy needs free ground item slots"));
                            }
                            let staged_put = ground.stage_put_many(
                                &drops,
                                (bx, by, bz),
                                DropSource::BlockBreak,
                            )?;
                            Some((ground, staged_put))
                        }
                    } else {
                        None
                    };
                    if !state.update_and_save(&world_path, bx, by, bz, next)? {
                        return Err(bad("setblock made no change or coordinates outside world"));
                    }
                    let event = block_change_event(&state, bx, by, bz);
                    drop(state);
                    if let Some((mut ground, staged_put)) = staged {
                        let items = ground.commit_staged_put(&ground_path, staged_put)?;
                        drop(ground);
                        for item in items {
                            for packet in item.spawn() {
                                hub.broadcast(packet);
                            }
                        }
                    }
                    hub.broadcast_in_dimension_view(
                        dimensions::Dimension::Overworld,
                        PlayerPosition {
                            x: bx as f64,
                            y: by as f64,
                            z: bz as f64,
                        },
                        event,
                    );
                    println!("Block set at {bx} {by} {bz}");
                    Ok(())
                })(),
                ["/effect", target, effect @ ..] => (|| -> io::Result<()> {
                    let request = commands::effect_args(effect)?;
                    if !hub.request_admin_effect(target, request)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Effect queued for {target}");
                    Ok(())
                })(),
                ["/summon", entity, coords @ ..] => (|| -> io::Result<()> {
                    let (pos, nbt) = commands::summon_coordinates(coords, None)?;
                    let state = world.lock().map_err(|_| bad("world mutex poisoned"))?;
                    let mut entities = mobs.lock().map_err(|_| bad("mob mutex poisoned"))?;
                    let spawn = entities.summon_command(&state, entity, pos, &nbt)?;
                    drop(entities);
                    drop(state);
                    hub.broadcast_in_dimension_view(dimensions::Dimension::Overworld, pos, spawn);
                    println!("Summoned {entity}");
                    Ok(())
                })(),
                ["/give", target, item, rest @ ..] => (|| -> io::Result<()> {
                    let (id, count, damage) = commands::give_args(item, rest)?;
                    if !hub.request_admin_give(target, id, count, damage)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Give queued: {count} x {id} for {target}");
                    Ok(())
                })(),
                ["/gamemode", requested, target] => (|| -> io::Result<()> {
                    if hardcore {
                        return Err(bad("gamemode changes are forbidden in hardcore"));
                    }
                    let mode = admin_state::parse_gamemode(requested)?;
                    if !hub.request_admin_gamemode(target, mode)? {
                        return Err(io::Error::new(
                            ErrorKind::NotFound,
                            "target player not online",
                        ));
                    }
                    println!("Gamemode change queued for {target}: {mode}");
                    Ok(())
                })(),
                ["/difficulty", "query"] => {
                    println!("Difficulty: {}", difficulty_state.load(Ordering::Acquire));
                    Ok(())
                }
                ["/difficulty", requested] => (|| -> io::Result<()> {
                    let next = command_difficulty(
                        &mobs,
                        &difficulty_state,
                        &difficulty_path,
                        hardcore,
                        requested,
                    )?;
                    println!("Difficulty set to {next} (new joins/respawns see updated setting)");
                    Ok(())
                })(),
                ["/gamerule", key] => (|| -> io::Result<()> {
                    println!(
                        "{}",
                        command_gamerule(&rules, &rules_path, &clock, key, None)?
                    );
                    Ok(())
                })(),
                ["/gamerule", key, value] => (|| -> io::Result<()> {
                    println!(
                        "{}",
                        command_gamerule(&rules, &rules_path, &clock, key, Some(value))?
                    );
                    Ok(())
                })(),
                ["/scoreboard", operation @ ..] => (|| -> io::Result<()> {
                    let mut state = scoreboard
                        .lock()
                        .map_err(|_| bad("scoreboard lock poisoned"))?;
                    let mut candidate = state.clone();
                    let changes = match operation {
                        ["objectives", "add", name, criterion, display] => {
                            candidate.add_objective(name, display, criterion)?
                        }
                        ["objectives", "remove", name] => candidate.remove_objective(name)?,
                        ["objectives", "setdisplay", slot, name] => {
                            let slot = match *slot {
                                "list" => 0,
                                "sidebar" => 1,
                                "belowName" => 2,
                                _ => return Err(bad("invalid scoreboard display slot")),
                            };
                            candidate.set_display(
                                slot,
                                if *name == "clear" { None } else { Some(name) },
                            )?
                        }
                        ["players", "set", holder, objective, value] => {
                            let value = value
                                .parse::<i32>()
                                .map_err(|_| bad("invalid scoreboard score"))?;
                            candidate.set_score(holder, objective, value)?
                        }
                        ["players", "reset", holder] => candidate.reset_player_scores(holder)?,
                        ["teams", "remove", name] => candidate.remove_team(name)?,
                        ["teams", "leave", name, holder] => {
                            candidate.remove_player_from_team(name, holder)?
                        }
                        ["teams", "add", name, display] => candidate.add_team(name, display)?,
                        ["teams", "join", name, holder] => {
                            candidate.add_player_to_team(name, holder)?
                        }
                        _ => return Err(bad("unsupported scoreboard console command")),
                    };
                    candidate.save(&scoreboard_path)?;
                    *state = candidate;
                    drop(state);
                    for event in changes {
                        hub.broadcast(event);
                    }
                    Ok(())
                })(),
                ["/list"] => (|| -> io::Result<()> {
                    println!("Online ({}): {}", hub.count()?, hub.names()?.join(", "));
                    Ok(())
                })(),
                ["/save"] => (|| -> io::Result<()> {
                    world
                        .lock()
                        .map_err(|_| bad("world mutex poisoned"))?
                        .save(&world_path)?;
                    println!("World saved");
                    Ok(())
                })(),
                ["/time", "query", "daytime"] => {
                    println!("Daytime: {}", clock.day_time());
                    Ok(())
                }
                ["/time", "set", requested] | ["/time", "add", requested] => {
                    (|| -> io::Result<()> {
                        let requested = if args[1] == "add" {
                            let delta = requested
                                .parse::<u64>()
                                .map_err(|_| bad("invalid time addition"))?;
                            (clock.day_time() as u64 + delta % 24_000) % 24_000
                        } else {
                            commands::time_value(requested)?
                        };
                        clock.set_day_time(requested)?;
                        clock.save_ticks(&clock_path)?;
                        let mut body = Vec::with_capacity(16);
                        body.extend_from_slice(&(clock.ticks() as i64).to_be_bytes());
                        body.extend_from_slice(&clock.day_time().to_be_bytes());
                        hub.broadcast(Event { id: 0x03, body });
                        println!("Daytime set to {}", clock.day_time());
                        Ok(())
                    })()
                }
                ["/weather", "query"] => {
                    let (rain, thunder) = clock.weather();
                    println!("Weather: rain={rain} thunder={thunder}");
                    Ok(())
                }
                ["/weather", "set", kind] | ["/weather", kind]
                    if matches!(*kind, "clear" | "rain" | "thunder") =>
                {
                    (|| -> io::Result<()> {
                        clock.set_weather(kind)?;
                        clock.save_ticks(&clock_path)?;
                        for body in clock.weather_packets() {
                            hub.broadcast(Event { id: 0x2b, body });
                        }
                        println!("Weather set to {kind}");
                        Ok(())
                    })()
                }
                ["/toggledownfall"] => (|| -> io::Result<()> {
                    let target = clock.toggle_downfall();
                    clock.save_ticks(&clock_path)?;
                    for body in clock.weather_packets() {
                        hub.broadcast(Event { id: 0x2b, body });
                    }
                    println!("Downfall toggled to {target}");
                    Ok(())
                })(),
                ["/tp" | "/teleport", name, x, y, z] => (|| -> io::Result<()> {
                    let origin = hub
                        .player_position(name)?
                        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "target not online"))?;
                    let position = commands::teleport_coordinates(x, y, z, origin)?;
                    if !hub.request_admin_teleport(name, position)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Teleport queued for {name}");
                    Ok(())
                })(),
                ["/op", name] => (|| -> io::Result<()> {
                    if online_mode {
                        let uuid = hub.uuid_for_online_name(name)?.ok_or_else(|| {
                            io::Error::new(
                                ErrorKind::NotFound,
                                "player must be authenticated and online to grant OP",
                            )
                        })?;
                        administration.set_op_verified(name, &uuid)?;
                    } else {
                        administration.set_op(name, true)?;
                    }
                    println!("OP record saved for {name}");
                    Ok(())
                })(),
                ["/deop", name] => (|| -> io::Result<()> {
                    if online_mode {
                        if let Some(uuid) = hub.uuid_for_online_name(name)? {
                            administration.revoke_op_verified(name, &uuid)
                        } else {
                            administration.set_op(name, false)
                        }
                    } else {
                        administration.set_op(name, false)
                    }
                })(),
                ["/ban", name, reason @ ..] => (|| -> io::Result<()> {
                    let reason = if reason.is_empty() {
                        "Banned by administrator".to_owned()
                    } else {
                        reason.join(" ")
                    };
                    let uuid = if online_mode {
                        hub.uuid_for_online_name(name)?
                    } else {
                        None
                    };
                    administration.set_player_ban_verified(
                        name,
                        uuid.as_deref(),
                        Some(&reason),
                        true,
                    )?;
                    let _ = hub.request_admin_kick(name, &reason)?;
                    println!("Banned {name}");
                    Ok(())
                })(),
                ["/pardon", name] => administration.set_player_ban(name, None, false),
                ["/pardon-uuid", uuid] => administration.pardon_uuid(uuid),
                ["/ban-ip", address, reason @ ..] => (|| -> io::Result<()> {
                    let reason = if reason.is_empty() {
                        "IP banned by administrator".to_owned()
                    } else {
                        reason.join(" ")
                    };
                    administration.set_ip_ban(address, Some(&reason), true)?;
                    // Active sessions are rechecked within two seconds.
                    println!("Banned IP {address}");
                    Ok(())
                })(),
                ["/pardon-ip", address] => administration.set_ip_ban(address, None, false),
                ["/kick", name, reason @ ..] => (|| -> io::Result<()> {
                    let reason = if reason.is_empty() {
                        "Kicked by administrator".to_owned()
                    } else {
                        reason.join(" ")
                    };
                    if !hub.request_admin_kick(name, &reason)? {
                        return Err(io::Error::new(ErrorKind::NotFound, "target not online"));
                    }
                    println!("Kick queued for {name}");
                    Ok(())
                })(),
                ["/whitelist", "reload"] => (|| -> io::Result<()> {
                    let loaded = Whitelist::load(&whitelist_path)?;
                    println!(
                        "Whitelist validated: {} names; next login/session poll uses it",
                        loaded.len()
                    );
                    Ok(())
                })(),
                ["/whitelist", "list"] => (|| -> io::Result<()> {
                    let loaded = Whitelist::load(&whitelist_path)?;
                    println!("Whitelist: {} entries", loaded.len());
                    Ok(())
                })(),
                ["/permission", name, kind, state] => (|| -> io::Result<()> {
                    let enabled = match *state {
                        "allow" => true,
                        "deny" => false,
                        _ => return Err(bad("permission must be allow or deny")),
                    };
                    administration.set_permission(name, kind, enabled)?;
                    println!("Permission updated for {name}: {kind}={enabled}");
                    Ok(())
                })(),
                _ => Err(bad("unknown administrator console command")),
            };
            let outcome = if result.is_ok() { "success" } else { "failure" };
            if let Err(error) = administration.audit("CONSOLE", &line, outcome) {
                eprintln!("ADMIN AUDIT WRITE FAILURE: {error}");
            }
            if let Err(error) = result {
                eprintln!("ADMIN CONSOLE ERROR: {error}");
            }
        }
    })
}

/// Join every worker even when an earlier one panicked. Early-returning from
/// the shutdown drain would detach remaining workers and skip final saves.
fn join_shutdown_worker(
    worker: thread::JoinHandle<()>,
    name: &'static str,
    first_failure: &mut Option<&'static str>,
) {
    if worker.join().is_err() {
        eprintln!("SHUTDOWN WORKER PANIC: {name}");
        first_failure.get_or_insert(name);
    }
}

fn main() -> io::Result<()> {
    // Explicit, offline-only create-if-missing recovery. No network listener,
    // no server.properties parsing, and no silent replacement of a live world.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args
        .first()
        .is_some_and(|arg| arg == "--recover-level-dat")
    {
        if raw_args.len() != 2 {
            return Err(bad("usage: --recover-level-dat STOPPED_WORLD_DIR"));
        }
        let world_directory = Path::new(&raw_args[1]);
        server_config::reject_parent_traversal(world_directory)?;
        // Preflight is read-only. A corrupt backup or an existing level.dat
        // must not cause recovery to rewrite the world's session.lock.
        match std::fs::symlink_metadata(world_directory.join("level.dat")) {
            Ok(_) => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "level.dat already exists; manual recovery never overwrites it",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let _ = level_dat::read_level_file(&world_directory.join("level.dat_old"))?;
        let mut lock = session_lock::WorldSessionLock::acquire(world_directory)?;
        level_dat::restore_missing_level(world_directory, &mut lock)?;
        println!(
            "Recovered a missing level.dat from validated level.dat_old in {}",
            world_directory.display()
        );
        return Ok(());
    }

    // Read-only diagnostics never acquire session.lock, create a world or bind TCP.
    if raw_args.iter().any(|arg| arg == "--verify-world") {
        if raw_args.len() != 2 || raw_args[0] != "--verify-world" {
            return Err(bad("usage: --verify-world WORLD_DIR_OR_IRW_FILE"));
        }
        let summary = verify_world::inspect(Path::new(&raw_args[1]))?;
        println!(
            "World verified (read-only): {} ({} files)",
            summary.description, summary.files
        );
        return Ok(());
    }
    if raw_args.iter().any(|arg| arg == "--prepare-anvil-copy") {
        if raw_args.len() != 3 || raw_args[0] != "--prepare-anvil-copy" {
            return Err(bad("usage: --prepare-anvil-copy SOURCE_DIR NEW_DEST_DIR"));
        }
        server_config::reject_parent_traversal(Path::new(&raw_args[1]))?;
        server_config::reject_parent_traversal(Path::new(&raw_args[2]))?;
        let stats = migration_staging::prepare_anvil_copy(
            Path::new(&raw_args[1]),
            Path::new(&raw_args[2]),
        )?;
        println!(
            "Verified working copy: {} files ({} bytes); no conversion performed",
            stats.files, stats.bytes
        );
        return Ok(());
    }
    if raw_args.iter().any(|arg| arg == "--check-config") {
        if !((raw_args.len() == 1 || raw_args.len() == 2) && raw_args[0] == "--check-config") {
            return Err(bad("usage: --check-config [server.properties]"));
        }
        let config_file = raw_args
            .get(1)
            .map(String::as_str)
            .unwrap_or("server.properties");
        let props = server_config::ServerProperties::load_optional(Path::new(config_file))?
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "server.properties not found"))?;
        server_config::verify_legacy_storage(&props.world_path)?;
        if !props.bind.ip().is_loopback() && !props.online_mode {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "offline-mode on a LAN/public address needs manual security review",
            ));
        }
        println!(
            "Configuration accepted: bind={}, world={}, difficulty={}, spawn-protection={}, seed={:?} (read-only)",
            props.bind,
            props.world_path.display(),
            props.difficulty,
            props.spawn_protection,
            props.level_seed
        );
        return Ok(());
    }
    // Reading configuration never converts, modifies, or replaces a native
    // Minecraft world. Without server.properties old IRW CLI behavior stays.
    let properties = if std::env::args().any(|arg| {
        arg == "--help"
            || arg == "--backup-world"
            || arg == "--backup-rotate"
            || arg == "--inspect-player-data"
            || arg == "--inspect-level-dat"
            || arg == "--inspect-anvil-region"
            || arg == "--inspect-anvil-world"
            || arg == "--inspect-anvil-chunk"
    }) {
        None
    } else {
        server_config::ServerProperties::load_optional(Path::new("server.properties"))?
    };
    let mut bind = properties
        .as_ref()
        .map(|config| config.bind)
        .unwrap_or_else(|| "127.0.0.1:25565".parse::<SocketAddr>().unwrap());
    let mut world_path = properties
        .as_ref()
        .map(|config| config.world_path.clone())
        .unwrap_or_else(|| PathBuf::from("world/flat.irw"));
    let mut chunk_inspect: Option<(PathBuf, dimensions::Dimension, i32, i32)> = None;
    let mut world_inspect_path: Option<PathBuf> = None;
    let mut region_inspect_path: Option<PathBuf> = None;
    let mut level_inspect_path: Option<PathBuf> = None;
    let mut player_inspect_path: Option<PathBuf> = None;
    let mut anvil_export_path: Option<PathBuf> = None;
    let mut anvil_import_path: Option<PathBuf> = None;
    let mut backup_destination: Option<PathBuf> = None;
    let mut backup_rotation: Option<(PathBuf, usize)> = None;
    let mut explicit_world = false;
    let mut whitelist_path = PathBuf::from("whitelist.json");
    let mut insecure_offline_lan = false;
    let mut survival = properties.as_ref().is_some_and(|config| config.survival);
    let hardcore = properties.as_ref().is_some_and(|config| config.hardcore);
    let mut online_mode = properties.as_ref().is_some_and(|config| config.online_mode);
    let mut difficulty = properties.as_ref().map_or(2, |config| config.difficulty);
    // #1318: vanilla spawn-protection. server.properties wins; the CLI can
    // override it for isolated deployments and tests. The value stays in
    // 0..=65535 (0 disables); protection additionally auto-disables while
    // the operators list is empty.
    let mut spawn_protection = properties
        .as_ref()
        .map_or(server_config::DEFAULT_SPAWN_PROTECTION, |config| {
            config.spawn_protection
        });
    let mut requested_seed: Option<u64> = None;
    // IRW5-a (docs/72): which generator owns this launch. Absent means irw4,
    // the identity of every stored IRW1-4 world; the flag can only narrow.
    let mut generator: Option<generator::GeneratorId> = None;
    let mut biome_seed: Option<u64> = properties.as_ref().and_then(|config| config.level_seed);
    let mut expanded_seed: Option<u64> = None;
    let mut dimension_root: Option<PathBuf> = None;
    let mut expanded_dimension = dimensions::Dimension::Overworld;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" => {
                println!("Usage: vanilla-server [--bind IP:PORT] [--world PATH] [--whitelist FILE] [--insecure-offline-lan] [--online-mode] [--survival] [--spawn-protection R] [--recover-level-dat STOPPED_WORLD_DIR] [--creative] [--export-anvil NEW_DIR] [--import-anvil SOURCE_DIR] [--backup-world NEW_DIR] [--backup-rotate BACKUP_ROOT KEEP] [--verify-world DIR_OR_IRW] [--check-config [FILE]] [--prepare-anvil-copy SOURCE NEW_DIR] [--inspect-player-data FILE] [--inspect-level-dat FILE] [--inspect-anvil-region FILE] [--inspect-anvil-world DIR] [--inspect-anvil-chunk DIR overworld|nether|end CX CZ] [--terrain-seed U64] [--biome-seed U64] [--expanded-seed U64] [--generator irw4|vanilla] [--dimension overworld|nether|end] [--dimension-root DIR]");
                println!(
                    "Offline usernames can be impersonated; --online-mode validates Mojang accounts and requires encrypted Protocol 5 login."
                );
                return Ok(());
            }
            "--bind" => {
                bind = args
                    .next()
                    .ok_or_else(|| bad("missing --bind value"))?
                    .parse()
                    .map_err(|_| bad("invalid listen address"))?;
            }
            "--world" => {
                world_path = args
                    .next()
                    .ok_or_else(|| bad("missing --world value"))?
                    .into();
                server_config::reject_parent_traversal(&world_path)?;
                explicit_world = true;
            }
            "--whitelist" => {
                whitelist_path = args
                    .next()
                    .ok_or_else(|| bad("missing --whitelist value"))?
                    .into()
            }
            "--insecure-offline-lan" => insecure_offline_lan = true,
            "--online-mode" => online_mode = true,
            "--survival" => survival = true,
            "--creative" => survival = false,
            "--difficulty" => {
                difficulty = args
                    .next()
                    .ok_or_else(|| bad("missing --difficulty value"))?
                    .parse::<u8>()
                    .map_err(|_| bad("invalid difficulty"))?;
                if difficulty > 3 {
                    return Err(bad("difficulty must be 0..=3"));
                }
            }
            "--spawn-protection" => {
                spawn_protection = args
                    .next()
                    .ok_or_else(|| bad("missing --spawn-protection value"))?
                    .parse::<i32>()
                    .map_err(|_| {
                        bad("invalid --spawn-protection (integer in 0..=65535; 0 disables)")
                    })?
                    .clamp(0, 65_535);
            }
            "--terrain-seed" => {
                requested_seed = Some(
                    args.next()
                        .ok_or_else(|| bad("missing --terrain-seed value"))?
                        .parse()
                        .map_err(|_| bad("invalid terrain seed (expected unsigned integer)"))?,
                );
            }
            "--biome-seed" => {
                biome_seed = Some(
                    args.next()
                        .ok_or_else(|| bad("missing --biome-seed value"))?
                        .parse()
                        .map_err(|_| bad("invalid biome seed"))?,
                );
            }
            "--expanded-seed" => {
                expanded_seed = Some(
                    args.next()
                        .ok_or_else(|| bad("missing --expanded-seed value"))?
                        .parse()
                        .map_err(|_| bad("invalid expanded seed"))?,
                );
            }
            "--generator" => {
                let value = args
                    .next()
                    .ok_or_else(|| bad("missing --generator value"))?;
                generator = Some(
                    generator::GeneratorId::parse(&value)
                        .ok_or_else(|| bad("invalid --generator (irw4 or vanilla)"))?,
                );
            }
            "--dimension-root" => {
                dimension_root = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --dimension-root directory"))?,
                ));
            }
            "--dimension" => {
                expanded_dimension = match args
                    .next()
                    .ok_or_else(|| bad("missing --dimension value"))?
                    .as_str()
                {
                    "overworld" => dimensions::Dimension::Overworld,
                    "nether" => dimensions::Dimension::Nether,
                    "end" => dimensions::Dimension::End,
                    _ => return Err(bad("invalid --dimension (overworld/nether/end)")),
                };
            }
            "--export-anvil" => {
                anvil_export_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --export-anvil directory"))?,
                ));
            }
            "--import-anvil" => {
                anvil_import_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --import-anvil directory"))?,
                ));
            }
            "--inspect-anvil-chunk" => {
                let root = PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --inspect-anvil-chunk DIR"))?,
                );
                let dimension = match args.next().as_deref() {
                    Some("overworld") => dimensions::Dimension::Overworld,
                    Some("nether") => dimensions::Dimension::Nether,
                    Some("end") => dimensions::Dimension::End,
                    _ => return Err(bad("invalid Anvil inspection dimension")),
                };
                let cx = args
                    .next()
                    .ok_or_else(|| bad("missing Anvil chunk X"))?
                    .parse::<i32>()
                    .map_err(|_| bad("invalid Anvil chunk X"))?;
                let cz = args
                    .next()
                    .ok_or_else(|| bad("missing Anvil chunk Z"))?
                    .parse::<i32>()
                    .map_err(|_| bad("invalid Anvil chunk Z"))?;
                chunk_inspect = Some((root, dimension, cx, cz));
            }
            "--inspect-anvil-world" => {
                world_inspect_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --inspect-anvil-world DIR"))?,
                ));
            }
            "--inspect-anvil-region" => {
                region_inspect_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --inspect-anvil-region FILE"))?,
                ));
            }
            "--inspect-level-dat" => {
                level_inspect_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --inspect-level-dat FILE"))?,
                ));
            }
            "--inspect-player-data" => {
                player_inspect_path = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --inspect-player-data FILE"))?,
                ));
            }
            "--backup-rotate" => {
                let root = PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --backup-rotate directory"))?,
                );
                let keep = args
                    .next()
                    .ok_or_else(|| bad("missing --backup-rotate retention"))?
                    .parse::<usize>()
                    .map_err(|_| bad("invalid backup retention"))?;
                backup_rotation = Some((root, keep));
            }
            "--backup-world" => {
                backup_destination = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| bad("missing --backup-world directory"))?,
                ));
            }
            _ => return Err(bad("unknown command-line argument")),
        }
    }
    // Validate all user-controlled storage paths before any offline backup,
    // import/export, lock acquisition or world creation can write to disk.
    server_config::reject_parent_traversal(&world_path)?;
    for candidate in [
        dimension_root.as_ref(),
        anvil_import_path.as_ref(),
        anvil_export_path.as_ref(),
        backup_destination.as_ref(),
        backup_rotation.as_ref().map(|(root, _)| root),
    ]
    .into_iter()
    .flatten()
    {
        server_config::reject_parent_traversal(candidate)?;
    }
    // Rotation must be a standalone offline command with an explicit world path.
    if backup_rotation.is_some()
        && !(raw_args.len() == 5
            && raw_args.iter().any(|arg| arg == "--world")
            && raw_args.iter().any(|arg| arg == "--backup-rotate"))
    {
        return Err(bad(
            "--backup-rotate requires only --world FILE --backup-rotate ROOT KEEP",
        ));
    }
    if hardcore && (!survival || difficulty != 3) {
        return Err(bad("hardcore requires survival mode and difficulty 3"));
    }
    if (requested_seed.is_some() || biome_seed.is_some() || expanded_seed.is_some())
        && (!survival
            || anvil_export_path.is_some()
            || anvil_import_path.is_some()
            || [
                requested_seed.is_some(),
                biome_seed.is_some(),
                expanded_seed.is_some(),
            ]
            .into_iter()
            .filter(|present| *present)
            .count()
                != 1)
    {
        return Err(bad(
            "specify exactly one seed type with --survival, without import/export",
        ));
    }
    if expanded_dimension != dimensions::Dimension::Overworld && expanded_seed.is_none() {
        return Err(bad("--dimension requires --expanded-seed"));
    }
    // IRW5-a (docs/72): fail closed on a generator identity this build
    // cannot actually produce, before any offline mode, session lock, world
    // creation or socket. `vanilla` names the unwired IRW5 terrain chain;
    // accepting it would relabel IRW4 terrain.
    generator
        .unwrap_or(generator::GeneratorId::Irw4)
        .boot_allowed()?;
    if let Some(root) = dimension_root.as_ref() {
        if root.as_os_str().is_empty()
            || expanded_seed.is_none()
            || explicit_world
            || chunk_inspect.is_some()
            || world_inspect_path.is_some()
            || region_inspect_path.is_some()
            || level_inspect_path.is_some()
            || player_inspect_path.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
            || backup_destination.is_some()
            || backup_rotation.is_some()
        {
            return Err(bad(
                "--dimension-root requires --expanded-seed and cannot combine with --world or offline operations",
            ));
        }
        world_path = dimensions::DimensionManager::new(
            root,
            expanded_seed.ok_or_else(|| bad("missing --expanded-seed"))?,
        )
        .path(expanded_dimension);
    }
    if anvil_export_path.is_some() && anvil_import_path.is_some() {
        return Err(bad(
            "--export-anvil and --import-anvil are mutually exclusive",
        ));
    }
    if let Some((root, dimension, cx, cz)) = chunk_inspect {
        if world_inspect_path.is_some()
            || region_inspect_path.is_some()
            || level_inspect_path.is_some()
            || player_inspect_path.is_some()
            || backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
        {
            return Err(bad(
                "Anvil chunk inspection cannot be combined with file operations",
            ));
        }
        let mut cache = legacy_chunk_store::ReadOnlyChunkCache::open(root, 16)?;
        match cache.get(dimension, cx, cz)? {
            Some(chunk) => println!(
                "Anvil 1.7.10 read-only chunk ({cx},{cz}) dimension={} sections={} entities={} tiles={}",
                dimension.name(),
                chunk.level.sections.len(),
                chunk.level.entities.len(),
                chunk.level.tile_entities.len()
            ),
            None => println!(
                "Anvil 1.7.10 chunk ({cx},{cz}) dimension={} not generated",
                dimension.name()
            ),
        }
        return Ok(());
    }
    if let Some(path) = world_inspect_path {
        if region_inspect_path.is_some()
            || level_inspect_path.is_some()
            || player_inspect_path.is_some()
            || backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
        {
            return Err(bad(
                "--inspect-anvil-world cannot be combined with another file operation",
            ));
        }
        let summary = legacy_world_inspect::inspect_world(&path)?;
        println!(
            "Anvil 1.7.10 world validated (read-only): {} dimension(s), {} region(s), {} chunk(s), {} player file(s), {} region byte(s)",
            summary.dimensions,
            summary.regions,
            summary.chunks,
            summary.player_files,
            summary.region_bytes
        );
        return Ok(());
    }
    if let Some(path) = region_inspect_path {
        if level_inspect_path.is_some()
            || player_inspect_path.is_some()
            || backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
        {
            return Err(bad(
                "Anvil region inspection cannot be combined with other file operations",
            ));
        }
        let count = legacy_region::inspect_region(&path)?;
        println!("1.7.10 Anvil region validated (read-only): {count} chunks");
        return Ok(());
    }
    if let Some(path) = level_inspect_path {
        if player_inspect_path.is_some()
            || backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
        {
            return Err(bad(
                "--inspect-level-dat cannot be combined with other file operations",
            ));
        }
        let level = level_dat::read_level_file(&path)?;
        println!(
            "Anvil 19133 level.dat verified (read-only): name={}, seed={}, time={}",
            level.data.name, level.data.seed, level.data.time
        );
        return Ok(());
    }
    if let Some(path) = player_inspect_path {
        if backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
        {
            return Err(bad(
                "--inspect-player-data cannot be combined with backup/import/export",
            ));
        }
        let (inventory, ender) = legacy_inventory_nbt::inspect_player(&path)?;
        println!("Legacy 1.7.10 playerdata verified (read-only): {inventory} inventory stacks, {ender} ender stacks");
        return Ok(());
    }
    if let Some((root, keep)) = backup_rotation {
        if !explicit_world
            || backup_destination.is_some()
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
            || requested_seed.is_some()
            || biome_seed.is_some()
            || expanded_seed.is_some()
        {
            return Err(bad(
                "--backup-rotate requires only --world with no other file operations",
            ));
        }
        let parent = world_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| bad("world file needs a parent directory"))?;
        if !world_path.is_file() && !parent.join("level.dat").is_file() {
            return Err(bad("offline backup source missing"));
        }
        let mut lock = session_lock::WorldSessionLock::acquire(parent)?;
        let (destination, stats) = backup_rotation::rotate(&world_path, &root, keep, &mut lock)?;
        println!(
            "Rotated backup: {} files ({} bytes) at {}",
            stats.files,
            stats.bytes,
            destination.display()
        );
        return Ok(());
    }
    if let Some(destination) = backup_destination {
        if !explicit_world
            || anvil_import_path.is_some()
            || anvil_export_path.is_some()
            || requested_seed.is_some()
            || biome_seed.is_some()
            || expanded_seed.is_some()
        {
            return Err(bad(
                "--backup-world requires --world FILE and no import/export/seed",
            ));
        }
        let dir = world_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| bad("--backup-world requires a world subdirectory"))?;
        if !world_path.is_file() && !dir.join("level.dat").is_file() {
            return Err(bad("backup source has no IRW file or vanilla level.dat"));
        }
        let mut lock = session_lock::WorldSessionLock::acquire(dir)?;
        let stats = backup_world::create(dir, &destination, &mut lock)?;
        println!(
            "World backup complete: {} files ({} bytes) at {}",
            stats.files,
            stats.bytes,
            destination.display()
        );
        return Ok(());
    }
    if let Some(source) = anvil_import_path {
        // Only import our own exported flat-world snapshots; never overwrite
        // an existing IRW1 world. This mode does not open a listening socket.
        // IRW5-b (docs/73): validate any leftover identity sidecar before
        // the destination is written at all, then bind the freshly created
        // world: an imported world is IRW4 terrain, so that is the truth.
        generator::bound_identity(&world_path, Some(generator::GeneratorId::Irw4))?;
        let (columns, changed_columns, sidecars) = anvil_import::import(&source, &world_path)?;
        generator::bind_new_world(&world_path)?;
        println!(
            "Imported {columns} Anvil columns ({changed_columns} edited columns, \
             {sidecars} container sidecars) into {}",
            world_path.display()
        );
        println!("This is a strict IRW1 conversion, not arbitrary Minecraft world compatibility.");
        return Ok(());
    }
    if let Some(destination) = anvil_export_path {
        // Export mode never binds a TCP socket and never modifies the IRW1 source.
        if !world_path.is_file() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "source IRW1 world does not exist",
            ));
        }
        // IRW5-b (docs/73): an offline read-only path must not run under a
        // false identity either; refuse before the session lock is touched.
        generator::bound_identity(&world_path, generator)?;
        // An offline export cannot mix an IRW snapshot with live inventory
        // updates. Hold the same world lock as the native game server.
        let world_directory = world_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut export_lock = session_lock::WorldSessionLock::acquire(world_directory)?;
        export_lock.verify()?;
        for journal in [
            world_path.with_extension("pending-txn.json"),
            Chests::location(&world_path).with_extension("pending-txn.json"),
            Furnaces::location(&world_path).with_extension("pending-txn.json"),
        ] {
            if journal.exists() {
                return Err(bad(
                    "pending save journal: start server recovery before Anvil export",
                ));
            }
        }
        let world = World::load(&world_path)?;
        let count = anvil_export::export_with_storage(&world, &destination, &world_path)?;
        println!(
            "Anvil 1.7.10 snapshot exported: {count} chunks to {}",
            destination.display()
        );
        println!("This is a partial flat-world snapshot, not a completed survival world.");
        return Ok(());
    }
    // Even explicit --world must not place an IRW file inside a vanilla save.
    server_config::verify_legacy_storage(&world_path)?;
    // IRW5-b (docs/73): verify every on-disk generator identity binding
    // before this launch writes anything at all (admin JSON files, the
    // session lock, journal recovery, world creation) or opens a socket.
    // An absent sidecar is a pre-binding world and stays IRW4 forever; a
    // forged, corrupt, `--generator`-disagreeing or `vanilla` binding all
    // refuse here. In --dimension-root mode every dimension is bound.
    let identity_targets: Vec<PathBuf> = if let Some(root) = dimension_root.as_ref() {
        let identity_manager = dimensions::DimensionManager::new(
            root,
            expanded_seed.ok_or_else(|| bad("missing --expanded-seed"))?,
        );
        [
            dimensions::Dimension::Overworld,
            dimensions::Dimension::Nether,
            dimensions::Dimension::End,
        ]
        .into_iter()
        .map(|dimension| identity_manager.path(dimension))
        .collect()
    } else {
        vec![world_path.clone()]
    };
    for identity_world in identity_targets {
        generator::bound_identity(&identity_world, generator)?;
    }
    if let Some(config) = properties.as_ref() {
        eprintln!(
            "server.properties: level-name={} (legacy IRW storage; Anvil is NOT enabled)",
            config.level_name
        );
        eprintln!(
            "server.properties: spawn-protection={} (0 disables; automatically off while no operators are configured)",
            config.spawn_protection
        );
    }
    if !bind.ip().is_loopback() && !insecure_offline_lan && !online_mode {
        return Err(io::Error::new(ErrorKind::PermissionDenied,
            "offline-mode whitelist cannot authenticate usernames: non-loopback bind requires explicit --insecure-offline-lan"));
    }
    let list = Whitelist::load(&whitelist_path)?;
    // Absolute --world paths are isolated deployments (also used by parallel
    // integration tests). Keep their admin files next to that world instead
    // of sharing mutable JSON files in the build/test working directory.
    let administration_root = if let Some(root) = dimension_root.as_ref() {
        root.clone()
    } else if world_path.is_absolute() {
        world_path
            .parent()
            .ok_or_else(|| bad("world path has no parent"))?
            .to_path_buf()
    } else {
        PathBuf::from(".")
    };
    let administration = Arc::new(Administration::new(administration_root)?);
    println!(
        "Whitelist: {} permitted name(s) (NOT cryptographic identity authentication)",
        list.len()
    );
    // Acquire a 1.7.10-compatible session.lock before reading or creating
    // world state. The guard remains held until the server process exits.
    let world_directory = dimension_root
        .as_deref()
        .or_else(|| {
            world_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
        })
        .unwrap_or_else(|| Path::new("."));
    let session_guard = Arc::new(Mutex::new(session_lock::WorldSessionLock::acquire(
        world_directory,
    )?));
    session_guard
        .lock()
        .map_err(|_| bad("session lock mutex poisoned"))?
        .verify()?;

    // Replay interrupted multi-file credits before loading any container or
    // accepting connections. Corrupt/unrecoverable logs prevent startup.
    journal::recover(&world_path.with_extension("pending-txn.json"))?;
    // Accept older independent log locations for one-time migration.
    journal::recover(&Chests::location(&world_path).with_extension("pending-txn.json"))?;
    journal::recover(&Furnaces::location(&world_path).with_extension("pending-txn.json"))?;
    let dimension_worlds = if let Some(root) = dimension_root.as_ref() {
        let load_manager = dimensions::DimensionManager::new(
            root,
            expanded_seed.ok_or_else(|| bad("missing --expanded-seed"))?,
        );
        // IRW5-b (docs/73): load_all() creates any missing dimension world.
        // Remember exactly which world files did not exist yet and bind only
        // those to irw4 after a successful load; worlds that already existed
        // keep whatever (absent) binding they have, per docs/73.
        let created_now: Vec<PathBuf> = [
            dimensions::Dimension::Overworld,
            dimensions::Dimension::Nether,
            dimensions::Dimension::End,
        ]
        .into_iter()
        .map(|dimension| load_manager.path(dimension))
        .filter(|path| !path.exists())
        .collect();
        let worlds = Arc::new(dimensions::DimensionWorlds::load_all(load_manager)?);
        for created in created_now {
            generator::bind_new_world(&created)?;
        }
        Some(worlds)
    } else {
        None
    };
    books::initialize(&world_path)?;
    let mut loaded_world = if world_path.exists() {
        let existing = World::load(&world_path)?;
        if let Some(seed) = requested_seed {
            if existing.natural_seed() != Some(seed)
                || existing.is_biome_world()
                || existing.extended_identity().is_some()
            {
                return Err(bad("existing world has different generation type or seed"));
            }
        }
        if let Some(seed) = biome_seed {
            if existing.natural_seed() != Some(seed)
                || !existing.is_biome_world()
                || existing.extended_identity().is_some()
            {
                return Err(bad("existing world is not a matching IRW3 biome world"));
            }
        }
        if let Some(seed) = expanded_seed {
            if existing.extended_identity() != Some((seed, expanded_dimension)) {
                return Err(bad(
                    "existing world is not a matching IRW4 seed and dimension",
                ));
            }
        }
        existing
    } else if let Some(seed) = expanded_seed {
        let initial = World::expanded(seed, expanded_dimension);
        initial.save_new(&world_path)?;
        // IRW5-b (docs/73): this launch created the world, so binding it to
        // irw4 is truthful; create-only, and an existing file is never rewritten.
        generator::bind_new_world(&world_path)?;
        initial
    } else if let Some(seed) = biome_seed {
        let initial = World::with_biomes(seed);
        initial.save_new(&world_path)?;
        generator::bind_new_world(&world_path)?;
        initial
    } else if let Some(seed) = requested_seed {
        let initial = World::natural(seed);
        // Create-only: never replace an existing IRW1 world or another seed.
        initial.save_new(&world_path)?;
        generator::bind_new_world(&world_path)?;
        initial
    } else {
        // Even a new flat world needs a durable identity so that its clock
        // snapshot belongs to a real, versioned IRW1 world after restart.
        let initial = World::new();
        initial.save_new(&world_path)?;
        generator::bind_new_world(&world_path)?;
        initial
    };
    // X-3: merge the exact remaining redstone countdown from the timer
    // sidecar; an absent file keeps the metadata re-arm on load untouched.
    loaded_world.load_timers(&World::timers_location(&world_path))?;
    let hanging_path = Arc::new(Hangings::location(&world_path));
    let hangings = Arc::new(Mutex::new(Hangings::load(&hanging_path)?));
    let map_path = Arc::new(Maps::location(&world_path));
    let maps = Arc::new(Mutex::new(Maps::load(&map_path)?));
    let decoration_path = Arc::new(Decorations::location(&world_path));
    let decorations = Arc::new(Mutex::new(Decorations::load(&decoration_path)?));
    let clock_path = Arc::new(world_path.with_extension("clock"));
    let restored_clock = Clock::load_state(&clock_path)?;
    let (clock, clock_thread) = Clock::start_from(restored_clock);
    let difficulty_path = Arc::new(world_path.with_extension("difficulty"));
    let difficulty = admin_state::read(&difficulty_path, 3)?.unwrap_or(difficulty);
    if hardcore && difficulty != 3 {
        return Err(bad("hardcore difficulty override must remain 3"));
    }
    let shared_difficulty = Arc::new(AtomicU8::new(difficulty));
    let rules_path = Arc::new(GameRules::location(&world_path));
    let world_rules = Arc::new(Mutex::new(GameRules::load(&rules_path)?));
    let scoreboard_path = Arc::new(Scoreboard::location(&world_path));
    let shared_scoreboard = Arc::new(Mutex::new(Scoreboard::load(&scoreboard_path)?));
    clock.set_daylight_cycle(
        world_rules
            .lock()
            .map_err(|_| bad("game rules mutex poisoned"))?
            .daylight_cycle(),
    );
    let world = if let Some(worlds) = dimension_worlds.as_ref() {
        worlds.bind_save_sessions(Arc::clone(&session_guard))?;
        worlds.world(expanded_dimension)
    } else {
        loaded_world.bind_save_session(&world_path, Arc::clone(&session_guard))?;
        Arc::new(Mutex::new(loaded_world))
    };
    let mobs = Arc::new(Mutex::new({
        let guard = world.lock().map_err(|_| bad("world mutex poisoned"))?;
        // Game mode controls player damage and item costs, not world Mob AI.
        Mobs::load_or_new(
            &guard,
            true,
            difficulty,
            &world_path.with_extension("mobs.json"),
        )?
    }));
    let throwables = Arc::new(Mutex::new(Throwables::default()));
    let boat_path = Arc::new(Boats::location(&world_path));
    let boats = Arc::new(Mutex::new(Boats::load(&boat_path, clock.ticks())?));
    let minecart_path = Arc::new(Minecarts::location(&world_path));
    let minecarts = Arc::new(Mutex::new(Minecarts::load(&minecart_path, clock.ticks())?));
    let fishing = Arc::new(Mutex::new(Fishing::default()));
    let ground_path = Arc::new(GroundItems::location(&world_path));
    let ground_items = Arc::new(Mutex::new(GroundItems::load(&ground_path)?));
    let chest_path = Arc::new(Chests::location(&world_path));
    let chests = Arc::new(Mutex::new(Chests::load(&chest_path)?));
    let furnace_path = Arc::new(Furnaces::location(&world_path));
    let furnaces = Arc::new(Mutex::new(Furnaces::load(&furnace_path)?));
    let hopper_path = Arc::new(Hoppers::location(&world_path));
    let hoppers = Arc::new(Mutex::new(Hoppers::load(&hopper_path)?));
    let device_path = Arc::new(Devices::location(&world_path));
    let devices = Arc::new(Mutex::new(Devices::load(&device_path)?));
    let command_block_path = Arc::new(command_blocks::CommandBlocks::location(&world_path));
    let command_blocks = Arc::new(Mutex::new(command_blocks::CommandBlocks::load(
        &command_block_path,
    )?));
    let brewer_path = Arc::new(Brewers::location(&world_path));
    let brewers = Arc::new(Mutex::new(Brewers::load(&brewer_path)?));
    let beacon_path = Arc::new(Beacons::location(&world_path));
    let beacons = Arc::new(Mutex::new(Beacons::load(&beacon_path)?));
    let listener = TcpListener::bind(bind)?;
    let actual_bind = listener.local_addr()?;
    println!(
        "IndustrialRust1710: listening on {} (1.7.10 vanilla, up to 8 players)",
        actual_bind
    );
    // When stdout is redirected to a file by the TCP acceptance harness,
    // output may be block-buffered. Publish the bound port before clients
    // probe readiness. A closed stdout must not prevent the game server from
    // starting; diagnostics are best effort, not part of world state.
    if let Err(error) = io::stdout().flush() {
        eprintln!("warning: could not flush listener startup message: {error}");
    }
    if let Some(message) = server_config::offline_exposure_warning(actual_bind, online_mode) {
        eprintln!("{message}");
    }
    let hub = Arc::new(Hub::default());
    let login_names = Arc::new(LoginIdentityRegistry::default());
    let connections = Arc::new(AtomicUsize::new(0));
    let limiter = Arc::new(ConnectionLimiter::default());
    let path = Arc::new(world_path);
    let allow_path = Arc::new(whitelist_path);
    let shutdown = Arc::new(AtomicBool::new(false));
    // POSIX signals only set the shared flag; no locks, I/O or allocations
    // are performed in the signal handler. The main thread performs the same
    // drain and final persistence used by /stop.
    #[cfg(unix)]
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, Arc::clone(&shutdown))?;
    }
    // Console Ctrl+C / Ctrl+Break must not forcibly terminate before the
    // ordinary worker drain and journal checkpoint. The ctrlc crate invokes
    // this closure on a separate handler thread on Windows.
    #[cfg(windows)]
    {
        let signal_shutdown = Arc::clone(&shutdown);
        ctrlc::set_handler(move || signal_shutdown.store(true, Ordering::Release))
            .map_err(|error| io::Error::other(format!("register console handler: {error}")))?;
    }
    let console_command_gate = Arc::new(Mutex::new(()));
    let console_thread = start_clock_console(
        Arc::clone(&hub),
        Arc::clone(&clock),
        Arc::clone(&clock_path),
        ConsoleGameData {
            rules: Arc::clone(&world_rules),
            rules_path: Arc::clone(&rules_path),
            scoreboard: Arc::clone(&shared_scoreboard),
            scoreboard_path: Arc::clone(&scoreboard_path),
            difficulty_state: Arc::clone(&shared_difficulty),
            difficulty_path: Arc::clone(&difficulty_path),
            mobs: Arc::clone(&mobs),
            ground_items: Arc::clone(&ground_items),
            ground_path: Arc::clone(&ground_path),
            hardcore,
        },
        Arc::clone(&world),
        Arc::clone(&path),
        ConsoleAccess {
            administration: Arc::clone(&administration),
            whitelist_path: Arc::clone(&allow_path),
            online_mode,
        },
        Arc::clone(&shutdown),
        Arc::clone(&console_command_gate),
    );
    // Furnace simulation is driven by the same monotonic 20Hz clock as the
    // server world. It runs without connected players; it never replays
    // wall-clock downtime after the process was stopped.
    // NEXT-020: the anonymous per-packet-type traffic profile is flushed at
    // shutdown beside the tick-metrics sidecar (counters only, no personal
    // information ever enters it).
    packet_stats::set_report_path(path.with_extension("packets.jsonl"));
    let furnace_worker = Arc::clone(&furnaces);
    let furnace_file = Arc::clone(&furnace_path);
    let furnace_clock = Arc::clone(&clock);
    let clock_snapshot_path = Arc::clone(&clock_path);
    let furnace_world = Arc::clone(&world);
    let furnace_world_path = Arc::clone(&path);
    let furnace_hub = Arc::clone(&hub);
    let leaf_drops = Arc::clone(&ground_items);
    let leaf_drops_file = Arc::clone(&ground_path);
    let tick_decorations = Arc::clone(&decorations);
    let tick_decoration_file = Arc::clone(&decoration_path);
    // Keep the world -> mob lock ordering used by player sessions.
    // TNT blast damage is applied by the *existing* 20TPS world worker.
    let tnt_mobs = Arc::clone(&mobs);
    let wire_mobs = Arc::clone(&mobs);
    let ejection_devices = Arc::clone(&devices);
    let ejection_file = Arc::clone(&device_path);
    let ejection_throwables = Arc::clone(&throwables);
    let ejection_chests = Arc::clone(&chests);
    let ejection_hoppers = Arc::clone(&hoppers);
    let ejection_chest_file = Arc::clone(&chest_path);
    let ejection_hopper_file = Arc::clone(&hopper_path);
    let ejection_furnaces = Arc::clone(&furnaces);
    let ejection_furnace_file = Arc::clone(&furnace_path);
    let ejection_brewers = Arc::clone(&brewers);
    let ejection_brewer_file = Arc::clone(&brewer_path);
    let tick_command_blocks = Arc::clone(&command_blocks);
    let tick_command_blocks_file = Arc::clone(&command_block_path);
    let tick_game_rules = Arc::clone(&world_rules);
    let tick_administration = Arc::clone(&administration);
    let tick_difficulty_state = Arc::clone(&shared_difficulty);
    let tick_dimension = world
        .lock()
        .map_err(|_| bad("world mutex poisoned"))?
        .dimension();
    let tick_shutdown = Arc::clone(&shutdown);
    let tick_thread = thread::spawn(move || {
        let mut telemetry =
            telemetry::TickTelemetry::new(furnace_world_path.with_extension("metrics.jsonl"));
        let mut last = furnace_clock.ticks();
        let mut last_clock_missed = furnace_clock.missed_tick_deadlines();
        let mut last_clock_snapshot = last;
        let mut last_weather = furnace_clock.weather();
        let mut storm = lightning::LightningState::default();
        let mut piston_client_updates = PistonClientUpdates::default();
        while !tick_shutdown.load(Ordering::Acquire) {
            let now = furnace_clock.ticks();
            if now > last {
                let worker_started = Instant::now();
                let steps = (now - last).min(20) as u32;
                let clock_missed = furnace_clock.missed_tick_deadlines();
                let skipped_deadlines = clock_missed.saturating_sub(last_clock_missed);
                last_clock_missed = clock_missed;
                let missed = (now - last)
                    .saturating_sub(u64::from(steps))
                    .saturating_add(skipped_deadlines);
                last = now;
                // One small durable write per second, with no replay of
                // elapsed wall-clock downtime after an unexpected stop.
                if now.saturating_sub(last_clock_snapshot) >= 20 {
                    match furnace_clock.save_ticks(&clock_snapshot_path) {
                        Ok(()) => last_clock_snapshot = now,
                        Err(error) => eprintln!("CLOCK SNAPSHOT ERROR: {error}"),
                    }
                }
                let weather = furnace_clock.weather();
                // Thunder's first tick always opens with a bolt (docs/65);
                // captured before last_weather advances so the strike site
                // below can see the transition.
                let thunder_began = weather.1 && !last_weather.1;
                if weather != last_weather {
                    for body in furnace_clock.weather_packets() {
                        furnace_hub.broadcast(Event { id: 0x2b, body });
                    }
                    last_weather = weather;
                }
                let lighting = {
                    let mut storage = match furnace_worker.lock() {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    if let Err(error) = storage.advance(&furnace_file, steps, now) {
                        eprintln!("FURNACE TICK STORAGE ERROR: {error}");
                        // Do not simulate more operations without safe persistence.
                        break;
                    }
                    storage.lighting()
                };
                // Only rewrite a block when its lit state changes. Keeping the
                // furnace mutex released avoids a lock cycle with player actions.
                if now % 20 < u64::from(steps) || now < 3 {
                    let mut world = match furnace_world.lock() {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    for (pos, lit) in lighting {
                        let current = world.get(pos.0, pos.1, pos.2);
                        if let Some(target) = furnace_lit_state(current, lit) {
                            if current != target {
                                match world.update_and_save(
                                    &furnace_world_path,
                                    pos.0,
                                    pos.1,
                                    pos.2,
                                    target,
                                ) {
                                    Ok(true) => furnace_hub
                                        .broadcast(block_change_event(&world, pos.0, pos.1, pos.2)),
                                    Ok(false) => {}
                                    Err(error) => eprintln!("FURNACE LIGHT BLOCK ERROR: {error}"),
                                }
                            }
                        }
                    }
                }
                // Gravity uses the same monotonic 20Hz tick clock.
                // Advance at most 20 accumulated ticks after a stalled worker,
                // avoiding unbounded catch-up or a world-wide block scan.
                // Take a committed inventory snapshot before locking World.
                // Never hold the device mutex while taking the world mutex:
                // rising-edge ejection uses the opposite lock order.
                let device_comparator_inputs = match ejection_devices.lock() {
                    Ok(storage) => storage.comparator_inputs(),
                    Err(_) => return,
                };
                let (chest_comparator_inputs, chest_snapshot) = match ejection_chests.lock() {
                    Ok(storage) => (storage.comparator_inputs(), storage.comparator_snapshot()),
                    Err(_) => return,
                };
                let furnace_comparator_inputs = match furnace_worker.lock() {
                    Ok(storage) => storage.comparator_inputs(),
                    Err(_) => return,
                };
                let hopper_comparator_inputs = match ejection_hoppers.lock() {
                    Ok(storage) => storage.comparator_inputs(),
                    Err(_) => return,
                };
                let mut gravity_world = match furnace_world.lock() {
                    Ok(v) => v,
                    Err(_) => break,
                };
                // Pair only real adjacent chest blocks, after releasing the chest
                // mutex and acquiring World. Both halves share one 54-slot signal.
                let chest_comparator_inputs = chests::combine_chest_comparator_inputs(
                    &gravity_world,
                    &chest_snapshot,
                    chest_comparator_inputs,
                );
                gravity_world.set_inventory_comparator_inputs(
                    device_comparator_inputs,
                    chest_comparator_inputs,
                    furnace_comparator_inputs,
                    hopper_comparator_inputs,
                );
                // Fire uses the same clock/weather source as client rain packets.
                gravity_world.set_raining(weather.0);
                gravity_world.set_thundering(weather.1);
                gravity_world.set_day_time(furnace_clock.day_time());
                // Weather strike (docs/65): thunder drops one deterministic
                // bolt every 600 world ticks onto a loaded spawn-region
                // column, announced as the exact 1.7.10 0x2C Spawn Global
                // Entity. Fire only lands on flammable surfaces with air
                // above; the bolt id comes from the negative range no
                // entity store allocates. Overworld only, matching the
                // snow/ice observation gate above.
                let storm_seed = if weather.1 && tick_dimension == dimensions::Dimension::Overworld
                {
                    gravity_world.natural_seed()
                } else {
                    None
                };
                if let Some(storm_seed) = storm_seed {
                    let storm_phase = gravity_world.clock_phase();
                    match lightning::strike(
                        &mut gravity_world,
                        &furnace_world_path,
                        storm_seed,
                        storm_phase,
                        thunder_began,
                        &mut storm,
                    ) {
                        Ok(Some(hit)) => {
                            furnace_hub.broadcast(hit.bolt);
                            for (x, y, z) in hit.ignited {
                                furnace_hub.broadcast(block_change_event(&gravity_world, x, y, z));
                            }
                            // Entity damage (docs/65 follow-up): the bolt
                            // scorches Mobs and queues player hits inside
                            // its box through the shared blast pipeline.
                            // Entity state persists before Mob health and
                            // death packets publish, exactly like TNT.
                            let bolt_at = PlayerPosition {
                                x: f64::from(hit.position.0) + 0.5,
                                y: f64::from(hit.position.1 + 1),
                                z: f64::from(hit.position.2) + 0.5,
                            };
                            if let Ok(participants) = furnace_hub.participants() {
                                let mut creatures = match tnt_mobs.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                let packets =
                                    creatures.queue_lightning_hits(bolt_at, &participants);
                                if !packets.is_empty() {
                                    if let Err(error) = creatures.save(&gravity_world) {
                                        eprintln!("LIGHTNING MOB STORAGE ERROR: {error}");
                                        return;
                                    }
                                }
                                drop(creatures);
                                for packet in packets {
                                    furnace_hub.broadcast(packet);
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(error) => eprintln!("LIGHTNING STRIKE STORAGE ERROR: {error}"),
                    }
                }
                // A1/A3: command block executions are collected across the
                // catch-up steps and run once the world lock is released.
                let mut command_block_firings: Vec<(i32, i32, i32)> = Vec::new();
                for _ in 0..steps {
                    // A /stop request must not replay up to twenty expensive
                    // catch-up ticks (including queued TNT detonations) while
                    // the shutdown thread waits for this worker to join.
                    // Already committed TNT state is saved and resumed later.
                    if tick_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    // X-3: publish the redstone countdown sidecar at most
                    // every five game ticks. Entries store remaining ticks,
                    // so a restart resumes the exact countdown instead of
                    // the metadata re-arm heuristic. Once every timer has
                    // expired the idle write removes the file again.
                    if gravity_world.clock_phase() % 5 == 0 {
                        if let Err(error) =
                            gravity_world.save_timers(&World::timers_location(&furnace_world_path))
                        {
                            eprintln!("TIMER SIDECAR STORAGE ERROR: {error}");
                        }
                    }
                    match gravity_world.gravity_tick(&furnace_world_path, 64) {
                        Ok(changes) => {
                            for movement in changes {
                                for (x, y, z) in [movement.from, movement.to] {
                                    furnace_hub.broadcast(block_change_event(
                                        &gravity_world,
                                        x,
                                        y,
                                        z,
                                    ));
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!("GRAVITY TICK STORAGE ERROR: {error}");
                            return;
                        }
                    }
                    // Snapshot only when TNT's fuse expires. Exposure must be
                    // sampled before the explosion clears intervening walls.
                    let tnt_exposure = gravity_world
                        .tnt_detonates_next_tick()
                        .then(|| gravity_world.blast_exposure_snapshot());
                    // Queued fluid and redstone updates use the same tick and
                    // save all staged block changes with one world-file commit.
                    // Keep the ground pool locked while the world tick
                    // reserves every generated attachment drop. World blocks
                    // and item entities are journaled together before any
                    // corresponding packets can be sent to clients.
                    let block_result = {
                        let mut ground = match leaf_drops.lock() {
                            Ok(value) => value,
                            Err(_) => return,
                        };
                        let mut stored = match tick_decorations.lock() {
                            Ok(value) => value,
                            Err(_) => return,
                        };
                        gravity_world.block_tick_with_ground_and_decorations(
                            &furnace_world_path,
                            64,
                            &mut ground,
                            &leaf_drops_file,
                            &mut stored,
                            &tick_decoration_file,
                        )
                    };
                    match block_result {
                        Ok((changed, spawned_drops)) => {
                            for item in spawned_drops {
                                for packet in item.spawn() {
                                    furnace_hub.broadcast(packet);
                                }
                            }
                            // Ground item gravity (REG-151 / #856): drops
                            // that lost their support in this committed
                            // world tick fall under the same 20TPS clock.
                            // Landings are persisted to the sidecar before
                            // their teleport packets are announced; a save
                            // failure leaves both memory and the file on
                            // the previous tick's state for a retry.
                            let ground_moves = {
                                let mut ground = match leaf_drops.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                ground.advance(&gravity_world, &leaf_drops_file)
                            };
                            match ground_moves {
                                Ok(packets) => {
                                    for packet in packets {
                                        furnace_hub.broadcast(packet);
                                    }
                                }
                                Err(error) => {
                                    eprintln!("GROUND ITEM TICK STORAGE ERROR: {error}");
                                }
                            }
                            let piston_actions = gravity_world.drain_piston_actions();
                            for &action in &piston_actions {
                                furnace_hub.broadcast(piston_action_event(action));
                                if action.extending {
                                    // The client animates the block, but only
                                    // the owning player session may persist a
                                    // collision-induced position correction.
                                    let mut body = Vec::with_capacity(13);
                                    for coord in [action.pos.0, action.pos.1, action.pos.2] {
                                        body.extend_from_slice(&coord.to_be_bytes());
                                    }
                                    body.push(action.facing);
                                    furnace_hub.broadcast(Event {
                                        id: PISTON_PUSH_EVENT,
                                        body,
                                    });
                                }
                            }
                            if piston_actions.iter().any(|action| action.extending) {
                                let mut creatures = match tnt_mobs.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                let mut pushed = Vec::new();
                                for action in &piston_actions {
                                    pushed.extend(creatures.push_by_piston(&gravity_world, action));
                                }
                                if !pushed.is_empty() {
                                    // World blocks were committed before this
                                    // point. Persist mob relocation before
                                    // publishing teleport packets to clients.
                                    if let Err(error) = creatures.save(&gravity_world) {
                                        eprintln!("PISTON MOB STORAGE ERROR: {error}");
                                        return;
                                    }
                                }
                                drop(creatures);
                                for packet in pushed {
                                    furnace_hub.broadcast(packet);
                                }
                            }
                            // Vanilla S24 starts the client's local moving-piston
                            // tile entity. Do not overwrite it with final S23
                            // snapshots until the three-tick motion finishes.
                            for event in piston_client_updates.advance(
                                &gravity_world,
                                &changed,
                                &piston_actions,
                            ) {
                                furnace_hub.broadcast(event);
                            }
                            // Execute each persisted rising-edge exactly once.
                            // Both inventory debit and spawned ground entity are
                            // redo-journaled before either state is published.
                            for pos in gravity_world.drain_device_activations() {
                                let state = gravity_world.get(pos.0, pos.1, pos.2);
                                if state >> 4 == command_blocks::COMMAND_BLOCK_ID {
                                    // A1/A3: execute after the world lock is
                                    // released so admin commands may re-lock it.
                                    if state & 1 != 0 {
                                        command_block_firings.push(pos);
                                    }
                                    continue;
                                }
                                if !matches!(state >> 4, 23 | 158) || state & 8 == 0 {
                                    continue;
                                }
                                let Some(offset) = dispensers::facing_offset(state) else {
                                    // Malformed 6/7 facing must not eject or debit inventory.
                                    continue;
                                };
                                let dest = (pos.0 + offset.0, pos.1 + offset.1, pos.2 + offset.2);
                                if !world::in_bounds(dest.0, dest.1, dest.2) {
                                    continue;
                                }
                                let mut storage = match ejection_devices.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                let seed = now
                                    ^ (pos.0 as u64).wrapping_mul(31)
                                    ^ (pos.2 as u64).wrapping_mul(131);
                                // Droppers insert into another dispenser or dropper
                                // without creating a ground entity. Both inventories
                                // share one persisted device file and one journal commit.
                                if state >> 4 == 158
                                    && matches!(
                                        gravity_world.get(dest.0, dest.1, dest.2) >> 4,
                                        23 | 158
                                    )
                                {
                                    let staged = match storage.stage_transfer_one(pos, dest, seed) {
                                        Ok(value) => value,
                                        Err(error) => {
                                            eprintln!("DROPPER DEVICE TRANSFER ERROR: {error}");
                                            continue;
                                        }
                                    };
                                    if let Some(updated) = staged {
                                        let bytes = match updated.encoded() {
                                            Ok(value) => value,
                                            Err(error) => {
                                                eprintln!("DROPPER DEVICE ENCODING ERROR: {error}");
                                                continue;
                                            }
                                        };
                                        if let Err(error) = journal::commit(
                                            &furnace_world_path.with_extension("pending-txn.json"),
                                            &[(&*ejection_file, bytes)],
                                        ) {
                                            eprintln!("DROPPER DEVICE JOURNAL ERROR: {error}");
                                            continue;
                                        }
                                        *storage = updated;
                                    }
                                    continue;
                                }
                                let Some((updated, stack)) = (match storage.stage_eject(pos, seed) {
                                    Ok(result) => result,
                                    Err(error) => {
                                        eprintln!("DEVICE EJECTION ERROR: {error}");
                                        continue;
                                    }
                                }) else {
                                    continue;
                                };
                                // Dispensers fire arrows, eggs and snowballs as server-owned
                                // projectiles. Stage the projectile in a detached
                                // bounded registry so capacity failure cannot debit
                                // the item; publish only after the inventory journal
                                // commits. Droppers always eject ordinary items.
                                if state >> 4 == 23 && throwables::is_dispenser_projectile(stack.id)
                                {
                                    let mut live_projectiles = match ejection_throwables.lock() {
                                        Ok(value) => value,
                                        Err(_) => return,
                                    };
                                    let mut staged_projectiles = live_projectiles.clone();
                                    let Some((at, event)) =
                                        staged_projectiles.launch_dispenser(stack.id, pos, offset)
                                    else {
                                        continue;
                                    };
                                    let device_bytes = match updated.encoded() {
                                        Ok(bytes) => bytes,
                                        Err(error) => {
                                            eprintln!(
                                                "DISPENSER PROJECTILE ENCODING ERROR: {error}"
                                            );
                                            continue;
                                        }
                                    };
                                    if let Err(error) = journal::commit(
                                        &furnace_world_path.with_extension("pending-txn.json"),
                                        &[(&*ejection_file, device_bytes)],
                                    ) {
                                        eprintln!("DISPENSER PROJECTILE JOURNAL ERROR: {error}");
                                        continue;
                                    }
                                    *storage = updated;
                                    *live_projectiles = staged_projectiles;
                                    drop(live_projectiles);
                                    drop(storage);
                                    furnace_hub.broadcast_in_view(at, event);
                                    continue;
                                }
                                // A 1.7.10 dropper sends one item directly into
                                // a normal or trapped chest it faces. If the chest is full, do
                                // not consume or create a ground item.
                                if state >> 4 == 158
                                    && dispensers::dropper_chest_target(
                                        gravity_world.get(dest.0, dest.1, dest.2) >> 4,
                                    )
                                {
                                    let mut chests = match ejection_chests.lock() {
                                        Ok(value) => value,
                                        Err(_) => return,
                                    };
                                    // Treat either same-type double chest as a 54-slot
                                    // inventory, even if the targeted half is full.
                                    // Keep the canonical order shared with chest windows.
                                    let partner = chest_neighbor(&gravity_world, dest);
                                    let mut slots = chest_window_state(&chests, dest, partner);
                                    if dispensers::insert_one_into_window(&mut slots, stack) {
                                        let staged_chest =
                                            stage_chest_window(&chests, dest, partner, &slots);
                                        let next_chest = match staged_chest {
                                            Ok(value) => value,
                                            Err(error) => {
                                                eprintln!("DROPPER CHEST TRANSFER ERROR: {error}");
                                                continue;
                                            }
                                        };
                                        let result = (|| -> io::Result<()> {
                                            journal::commit(
                                                &furnace_world_path
                                                    .with_extension("pending-txn.json"),
                                                &[
                                                    (&*ejection_file, updated.encoded()?),
                                                    (&*ejection_chest_file, next_chest.encoded()?),
                                                ],
                                            )?;
                                            Ok(())
                                        })();
                                        if let Err(error) = result {
                                            eprintln!("DROPPER TRANSFER JOURNAL ERROR: {error}");
                                            continue;
                                        }
                                        *storage = updated;
                                        *chests = next_chest;
                                    }
                                    continue;
                                }
                                // Droppers also insert into hoppers (including disabled
                                // hoppers). If all five slots are full, leave the source
                                // untouched and do not spawn a ground item.
                                if state >> 4 == 158
                                    && dispensers::dropper_hopper_target(
                                        gravity_world.get(dest.0, dest.1, dest.2) >> 4,
                                    )
                                {
                                    let mut hoppers = match ejection_hoppers.lock() {
                                        Ok(value) => value,
                                        Err(_) => return,
                                    };
                                    let mut slots = hoppers.slots(dest);
                                    if dispensers::insert_one(&mut slots, stack) {
                                        let next_hopper = match hoppers.staged_update(dest, slots) {
                                            Ok(value) => value,
                                            Err(error) => {
                                                eprintln!("DROPPER HOPPER TRANSFER ERROR: {error}");
                                                continue;
                                            }
                                        };
                                        let result = (|| -> io::Result<()> {
                                            journal::commit(
                                                &furnace_world_path
                                                    .with_extension("pending-txn.json"),
                                                &[
                                                    (&*ejection_file, updated.encoded()?),
                                                    (
                                                        &*ejection_hopper_file,
                                                        next_hopper.encoded()?,
                                                    ),
                                                ],
                                            )?;
                                            Ok(())
                                        })();
                                        if let Err(error) = result {
                                            eprintln!("DROPPER HOPPER JOURNAL ERROR: {error}");
                                            continue;
                                        }
                                        *storage = updated;
                                        *hoppers = next_hopper;
                                    }
                                    continue;
                                }
                                // Furnace insertion is sided in vanilla 1.7.10:
                                // from above -> input, from the side/below -> fuel.
                                // A rejected item or full slot stays in the dropper.
                                if state >> 4 == 158
                                    && matches!(
                                        gravity_world.get(dest.0, dest.1, dest.2) >> 4,
                                        61 | 62
                                    )
                                {
                                    let block_id = gravity_world.get(dest.0, dest.1, dest.2) >> 4;
                                    let Some(slot_index) =
                                        dispensers::dropper_furnace_slot(block_id, offset, stack)
                                    else {
                                        continue;
                                    };
                                    let mut furnaces = match ejection_furnaces.lock() {
                                        Ok(value) => value,
                                        Err(_) => return,
                                    };
                                    let mut furnace = furnaces.get(dest);
                                    let mut target = [furnace.slots[slot_index]];
                                    if dispensers::insert_one(&mut target, stack) {
                                        furnace.slots[slot_index] = target[0];
                                        let next_furnaces =
                                            match furnaces.staged_update(dest, furnace) {
                                                Ok(value) => value,
                                                Err(error) => {
                                                    eprintln!(
                                                        "DROPPER FURNACE TRANSFER ERROR: {error}"
                                                    );
                                                    continue;
                                                }
                                            };
                                        let result = (|| -> io::Result<()> {
                                            journal::commit(
                                                &furnace_world_path
                                                    .with_extension("pending-txn.json"),
                                                &[
                                                    (&*ejection_file, updated.encoded()?),
                                                    (
                                                        &*ejection_furnace_file,
                                                        next_furnaces.encoded()?,
                                                    ),
                                                ],
                                            )?;
                                            Ok(())
                                        })();
                                        if let Err(error) = result {
                                            eprintln!("DROPPER FURNACE JOURNAL ERROR: {error}");
                                            continue;
                                        }
                                        *storage = updated;
                                        *furnaces = next_furnaces;
                                    }
                                    continue;
                                }
                                // Brewing stands have four legacy slots: top supplies
                                // ingredients and all other faces supply bottles.
                                // Reject full/invalid slots without ejecting an item.
                                if state >> 4 == 158
                                    && gravity_world.get(dest.0, dest.1, dest.2) >> 4 == 117
                                {
                                    let mut brewers = match ejection_brewers.lock() {
                                        Ok(value) => value,
                                        Err(_) => return,
                                    };
                                    let mut stand = brewers.get(dest);
                                    if dispensers::dropper_brewer_insert(&mut stand, offset, stack)
                                    {
                                        let next_brewers = match brewers.staged_update(dest, stand)
                                        {
                                            Ok(value) => value,
                                            Err(error) => {
                                                eprintln!(
                                                    "DROPPER BREWING TRANSFER ERROR: {error}"
                                                );
                                                continue;
                                            }
                                        };
                                        let result = (|| -> io::Result<()> {
                                            journal::commit(
                                                &furnace_world_path
                                                    .with_extension("pending-txn.json"),
                                                &[
                                                    (&*ejection_file, updated.encoded()?),
                                                    (
                                                        &*ejection_brewer_file,
                                                        next_brewers.encoded()?,
                                                    ),
                                                ],
                                            )?;
                                            Ok(())
                                        })();
                                        if let Err(error) = result {
                                            eprintln!("DROPPER BREWING JOURNAL ERROR: {error}");
                                            continue;
                                        }
                                        *storage = updated;
                                        *brewers = next_brewers;
                                    }
                                    continue;
                                }
                                let mut ground = match leaf_drops.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                if ground.is_full() {
                                    continue;
                                }
                                let (next_ground, spawned) = match ground.stage_put_many(
                                    &[stack],
                                    dest,
                                    DropSource::BlockBreak,
                                ) {
                                    Ok(result) => result,
                                    Err(error) => {
                                        eprintln!("DEVICE GROUND ITEM ERROR: {error}");
                                        continue;
                                    }
                                };
                                let device_bytes = match updated.encoded() {
                                    Ok(bytes) => bytes,
                                    Err(error) => {
                                        eprintln!("DEVICE INVENTORY ENCODING ERROR: {error}");
                                        continue;
                                    }
                                };
                                let ground_bytes = match next_ground.encoded() {
                                    Ok(bytes) => bytes,
                                    Err(error) => {
                                        eprintln!("DEVICE ITEM ENCODING ERROR: {error}");
                                        continue;
                                    }
                                };
                                if let Err(error) = journal::commit(
                                    &furnace_world_path.with_extension("pending-txn.json"),
                                    &[
                                        (&*ejection_file, device_bytes),
                                        (&*leaf_drops_file, ground_bytes),
                                    ],
                                ) {
                                    eprintln!("DEVICE EJECTION JOURNAL ERROR: {error}");
                                    continue;
                                }
                                *storage = updated;
                                *ground = next_ground;
                                drop(ground);
                                drop(storage);
                                for item in spawned {
                                    for packet in item.spawn() {
                                        furnace_hub.broadcast(packet);
                                    }
                                }
                            }
                            // Spawn and remove primed TNT entities only after
                            // their block changes were durably committed.
                            let mut tnt_explosions = Vec::new();
                            for tnt in gravity_world.drain_tnt_events() {
                                match tnt {
                                    world::TntEvent::Spawn {
                                        entity_id,
                                        pos: (x, y, z),
                                    } => {
                                        let body = primed_tnt_spawn_body(entity_id, (x, y, z));
                                        furnace_hub.broadcast(Event { id: 0x0e, body });
                                    }
                                    world::TntEvent::Move {
                                        entity_id,
                                        position_fp,
                                    } => {
                                        let position = PlayerPosition {
                                            x: f64::from(position_fp[0]) / 4096.0,
                                            y: f64::from(position_fp[1]) / 4096.0,
                                            z: f64::from(position_fp[2]) / 4096.0,
                                        };
                                        furnace_hub.broadcast_in_view(
                                            position,
                                            Event {
                                                id: 0x18,
                                                body: primed_tnt_teleport_body(
                                                    entity_id,
                                                    position_fp,
                                                ),
                                            },
                                        );
                                    }
                                    world::TntEvent::Explode {
                                        entity_id,
                                        pos: (x, y, z),
                                    } => {
                                        tnt_explosions.push(mobs::Explosion {
                                            position: PlayerPosition {
                                                x: f64::from(x) + 0.5,
                                                y: f64::from(y) + 0.5,
                                                z: f64::from(z) + 0.5,
                                            },
                                            radius: 4.0,
                                            origin: DamageOrigin::Explosion {
                                                kind: "TNT",
                                                source_id: Some(entity_id),
                                            },
                                        });
                                        furnace_hub.broadcast(multiplayer::destroy(entity_id));
                                        let mut body = Vec::new();
                                        for coordinate in [x, y, z] {
                                            body.extend_from_slice(
                                                &(coordinate as f32 + 0.5).to_be_bytes(),
                                            );
                                        }
                                        body.extend_from_slice(&4f32.to_be_bytes());
                                        body.extend_from_slice(&0i32.to_be_bytes());
                                        for _ in 0..3 {
                                            body.extend_from_slice(&0f32.to_be_bytes());
                                        }
                                        furnace_hub.broadcast(Event { id: 0x27, body });
                                    }
                                }
                            }
                            // Reuse the same explosion exposure, Mob HP and
                            // per-player pending-damage path as creeper blasts.
                            // This prevents a TNT graphic from being harmless
                            // to all living entities. Entity state is persisted
                            // before broadcasting Mob health/death packets.
                            if !tnt_explosions.is_empty() {
                                let participants = match furnace_hub.participants() {
                                    Ok(value) => value,
                                    Err(error) => {
                                        eprintln!("TNT PLAYER SNAPSHOT ERROR: {error}");
                                        return;
                                    }
                                };
                                let mut creatures = match tnt_mobs.lock() {
                                    Ok(value) => value,
                                    Err(_) => return,
                                };
                                let exposure = tnt_exposure.as_ref().unwrap_or(&gravity_world);
                                let packets = creatures.queue_explosion_hits(
                                    exposure,
                                    &tnt_explosions,
                                    &participants,
                                );
                                if let Err(error) = creatures.save(&gravity_world) {
                                    eprintln!("TNT MOB SAVE ERROR: {error}");
                                    return;
                                }
                                drop(creatures);
                                for packet in packets {
                                    furnace_hub.broadcast(packet);
                                }
                            }
                            // block_tick_with_ground already persisted and
                            // broadcast its complete drop batch. Keep legacy
                            // pending drops visible only to standalone callers;
                            // the server must never attempt a second save.
                            debug_assert!(gravity_world.drain_drops().is_empty());
                        }
                        Err(error) => {
                            eprintln!("BLOCK TICK STORAGE ERROR: {error}");
                            return;
                        }
                    }
                }
                // Every fifth existing 20TPS tick, check bounded Mob and
                // ground-item contacts. A stationary entity renews hook timers;
                // when it leaves, the normal block_tick releases the signal.
                // World -> Mob -> Ground lock order matches session updates.
                if survival && now % 5 < u64::from(steps) {
                    let positions = match wire_mobs.lock() {
                        Ok(creatures) => creatures.contact_positions(),
                        Err(_) => return,
                    };
                    let drops = match leaf_drops.lock() {
                        Ok(ground) => ground.items().map(|item| item.position).collect::<Vec<_>>(),
                        Err(_) => return,
                    };
                    match refresh_entity_tripwires(
                        &mut gravity_world,
                        &furnace_world_path,
                        &positions,
                        &drops,
                    ) {
                        Ok(updated) => {
                            for (x, y, z) in updated {
                                furnace_hub.broadcast(block_change_event(&gravity_world, x, y, z));
                            }
                        }
                        Err(error) => {
                            eprintln!("ENTITY TRIPWIRE STORAGE ERROR: {error}");
                            return;
                        }
                    }
                }
                for (cx, cz) in gravity_world.drain_light_chunks(32) {
                    furnace_hub.broadcast(chunk_relight_event(cx, cz));
                }
                // A1/A3: forget stored command data whose block was mined,
                // setblock-replaced or explosion-removed. Holds the world
                // lock first, matching the session lock order.
                {
                    let mut stored = match tick_command_blocks.lock() {
                        Ok(value) => value,
                        Err(_) => return,
                    };
                    if !stored.is_empty() && !stored.prune_missing(&gravity_world).is_empty() {
                        if let Err(error) = stored.save(&tick_command_blocks_file) {
                            eprintln!("COMMAND BLOCK PRUNE STORAGE ERROR: {error}");
                        }
                    }
                }
                drop(gravity_world);
                // A1/A3: execute command blocks that received power this
                // tick. Vanilla 1.7.10 runs each block once per rising edge
                // (chain and repeating blocks are 1.8+). Project-policy
                // deviation: commands run at operator level 2, so a stored
                // block can never escalate to /op, /ban or /save paths.
                for (x, y, z) in command_block_firings {
                    let entry = match tick_command_blocks.lock() {
                        Ok(value) => value.command_block((x, y, z)),
                        Err(_) => return,
                    };
                    let Some(block) = entry else { continue };
                    let mut command = block.command.trim().to_string();
                    if command.is_empty() {
                        continue;
                    }
                    if !command.starts_with('/') {
                        command.insert(0, '/');
                    }
                    let services = PlayerAdminServices {
                        hub: &furnace_hub,
                        world: &furnace_world,
                        world_path: &furnace_world_path,
                        clock: &furnace_clock,
                        administration: &tick_administration,
                        hardcore,
                        dimension: tick_dimension,
                        mobs: &tnt_mobs,
                        ground_items: &leaf_drops,
                        ground_path: &leaf_drops_file,
                        root_world_path: &furnace_world_path,
                        game_rules: &tick_game_rules,
                        difficulty_state: &tick_difficulty_state,
                    };
                    let result = run_player_admin_command(&command, 2, &services, &block.name);
                    let (success, output) = match &result {
                        Ok(message) => (true, message.clone()),
                        Err(error) => (false, error.to_string()),
                    };
                    if let Ok(mut stored) = tick_command_blocks.lock() {
                        stored.record_execution((x, y, z), success, Some(&output));
                        if let Err(error) = stored.save(&tick_command_blocks_file) {
                            eprintln!("COMMAND BLOCK STORAGE ERROR: {error}");
                        }
                    }
                    let announce = tick_game_rules
                        .lock()
                        .map(|rules| rules.command_block_output())
                        .unwrap_or(true);
                    if announce {
                        if let Ok(event) = chat_event(&format!("[{}] {output}", block.name)) {
                            furnace_hub.broadcast(event);
                        }
                    }
                }
                telemetry.record(
                    worker_started.elapsed(),
                    steps,
                    missed,
                    furnace_hub.count().unwrap_or(0),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        let trailing_clock_missed = furnace_clock
            .missed_tick_deadlines()
            .saturating_sub(last_clock_missed);
        if trailing_clock_missed > 0 {
            telemetry.record(
                Duration::ZERO,
                0,
                trailing_clock_missed,
                furnace_hub.count().unwrap_or(0),
            );
        }
        // The timer usually stops between ten-second telemetry reports.
        // Persist that final partial window before the worker is joined.
        if let Err(error) = telemetry.finish(furnace_hub.count().unwrap_or(0)) {
            eprintln!("METRICS FINAL WRITE ERROR: {error}");
        }
    });
    // Hopper movement is an independent bounded job on the same 20Hz clock.
    // Only a single 8-tick transfer cycle is processed after any scheduler stall.
    let hopper_worker = Arc::clone(&hoppers);
    let hopper_file = Arc::clone(&hopper_path);
    let hopper_clock = Arc::clone(&clock);
    let hopper_world = Arc::clone(&world);
    let hopper_chests = Arc::clone(&chests);
    let hopper_chest_file = Arc::clone(&chest_path);
    let hopper_furnaces = Arc::clone(&furnaces);
    let hopper_furnace_file = Arc::clone(&furnace_path);
    let hopper_world_path = Arc::clone(&path);
    let hopper_shutdown = Arc::clone(&shutdown);
    let hopper_thread = thread::spawn(move || {
        let mut last_cycle = hopper_clock.ticks() / 8;
        while !hopper_shutdown.load(Ordering::Acquire) {
            let cycle = hopper_clock.ticks() / 8;
            if cycle > last_cycle {
                last_cycle = cycle;
                let tick_result = (|| -> io::Result<()> {
                    let world = hopper_world
                        .lock()
                        .map_err(|_| bad("world lock poisoned"))?;
                    let mut chests = hopper_chests
                        .lock()
                        .map_err(|_| bad("chest lock poisoned"))?;
                    let mut furnaces = hopper_furnaces
                        .lock()
                        .map_err(|_| bad("furnace lock poisoned"))?;
                    let mut hoppers = hopper_worker
                        .lock()
                        .map_err(|_| bad("hopper lock poisoned"))?;
                    hoppers.advance(
                        &world,
                        &mut chests,
                        &hopper_chest_file,
                        &mut furnaces,
                        &hopper_furnace_file,
                        &hopper_file,
                        &hopper_world_path.with_extension("pending-txn.json"),
                    )?;
                    Ok(())
                })();
                if let Err(error) = tick_result {
                    eprintln!("HOPPER TRANSFER ERROR: {error}; stopping transfers");
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    // Fuel-free 1.7.10 brewing progresses at the shared monotonic 20Hz rate.
    let brewer_worker = Arc::clone(&brewers);
    let brewer_file = Arc::clone(&brewer_path);
    let brewer_clock = Arc::clone(&clock);
    let brewing_shutdown = Arc::clone(&shutdown);
    let brewing_thread = thread::spawn(move || {
        let mut last = brewer_clock.ticks();
        while !brewing_shutdown.load(Ordering::Acquire) {
            let now = brewer_clock.ticks();
            if now > last {
                let steps = (now - last).min(20) as u32;
                last = now;
                let result = brewer_worker
                    .lock()
                    .map_err(|_| bad("brewer lock poisoned"))
                    .and_then(|mut stands| stands.advance(&brewer_file, steps));
                if let Err(error) = result {
                    eprintln!("BREWING TICK STORAGE ERROR: {error}");
                    break;
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    // Ephemeral thrown entities have a separate bounded, shared 20TPS
    // physics loop and do not block Mob AI session locks during fan-out.
    let projectile_state = Arc::clone(&throwables);
    let projectile_world = Arc::clone(&world);
    let projectile_clock = Arc::clone(&clock);
    let projectile_hub = Arc::clone(&hub);
    let projectile_mobs = Arc::clone(&mobs);
    let projectile_boats = Arc::clone(&boats);
    let projectile_boat_file = Arc::clone(&boat_path);
    let projectile_carts = Arc::clone(&minecarts);
    let projectile_cart_file = Arc::clone(&minecart_path);
    let projectile_world_file = Arc::clone(&path);
    let projectile_fishing = Arc::clone(&fishing);
    let projectile_shutdown = Arc::clone(&shutdown);
    let projectile_thread = thread::spawn(move || {
        let mut last = projectile_clock.ticks();
        let mut last_boat_checkpoint = last;
        let mut last_boat_bytes: Option<Vec<u8>> = None;
        let mut last_cart_checkpoint = last;
        let mut last_cart_bytes: Option<Vec<u8>> = None;
        while !projectile_shutdown.load(Ordering::Acquire) {
            let now = projectile_clock.ticks();
            if now > last {
                let begin = last.saturating_add(1);
                last = now;
                let mob_targets = match projectile_mobs.lock() {
                    Ok(mobs) => mobs.projectile_targets(),
                    Err(_) => return,
                };
                let player_targets = match projectile_hub
                    .participants_in_dimension(dimensions::Dimension::Overworld)
                {
                    Ok(players) => players,
                    Err(_) => return,
                };
                let world = match projectile_world.lock() {
                    Ok(world) => world,
                    Err(_) => return,
                };
                let mut objects = match projectile_state.lock() {
                    Ok(objects) => objects,
                    Err(_) => return,
                };
                let mut actions = throwables::TickResult::default();
                for tick in begin.max(now.saturating_sub(19))..=now {
                    let step =
                        objects.tick_with_targets(&world, tick, &mob_targets, &player_targets);
                    actions.events.extend(step.events);
                    actions.pearl_teleports.extend(step.pearl_teleports);
                    actions.egg_hatches.extend(step.egg_hatches);
                    actions.mob_hits.extend(step.mob_hits);
                    actions.player_hits.extend(step.player_hits);
                }
                drop(objects);
                let boat_events = match projectile_boats.lock() {
                    Ok(mut state) => {
                        let events = state.tick(&world, now);
                        if now.saturating_sub(last_boat_checkpoint) >= 20 {
                            let bytes = match state.encoded() {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    eprintln!("BOAT ENCODING ERROR: {error}");
                                    return;
                                }
                            };
                            if last_boat_bytes.as_ref() != Some(&bytes) {
                                if let Err(error) = journal::commit(
                                    &projectile_world_file.with_extension("pending-txn.json"),
                                    &[(&*projectile_boat_file, bytes.clone())],
                                ) {
                                    eprintln!("BOAT CHECKPOINT ERROR: {error}");
                                    return;
                                }
                                last_boat_bytes = Some(bytes);
                            }
                            last_boat_checkpoint = now;
                        }
                        events
                    }
                    Err(_) => return,
                };
                let minecart_events = match projectile_carts.lock() {
                    Ok(mut state) => {
                        let events = state.tick(&world, now);
                        if now.saturating_sub(last_cart_checkpoint) >= 20 {
                            // Persist at most once a second. A stationary
                            // registry does not incur a redundant disk write.
                            let bytes = match state.encoded() {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    eprintln!("MINECART ENCODING ERROR: {error}");
                                    return;
                                }
                            };
                            if last_cart_bytes.as_ref() != Some(&bytes) {
                                if let Err(error) = journal::commit(
                                    &projectile_world_file.with_extension("pending-txn.json"),
                                    &[(&*projectile_cart_file, bytes.clone())],
                                ) {
                                    eprintln!("MINECART CHECKPOINT ERROR: {error}");
                                    return;
                                }
                                last_cart_bytes = Some(bytes);
                            }
                            last_cart_checkpoint = now;
                        }
                        events
                    }
                    Err(_) => return,
                };
                let fishing_events = match projectile_fishing.lock() {
                    Ok(mut state) => state.tick(&world, now),
                    Err(_) => return,
                };
                for at in actions.egg_hatches {
                    if let Ok(mut mobs) = projectile_mobs.lock() {
                        if let Some(entity) = mobs.hatch_egg(&world, at) {
                            projectile_hub.broadcast_in_view(at, entity);
                        }
                    }
                }
                drop(world);
                for (mob_id, impact_tick) in actions.mob_hits {
                    let hit = match projectile_mobs.lock() {
                        Ok(mut mobs) => mobs.damage_from_dispenser_arrow(mob_id, impact_tick),
                        Err(_) => return,
                    };
                    if let Some((at, events)) = hit {
                        for event in events {
                            projectile_hub.broadcast_in_view(at, event);
                        }
                    }
                }
                for player_id in actions.player_hits {
                    if let Err(error) = projectile_hub.request_dispenser_arrow_damage(player_id) {
                        eprintln!("ARROW PLAYER DAMAGE MAILBOX ERROR: {error}");
                    }
                }
                for (at, packet) in actions
                    .events
                    .into_iter()
                    .chain(boat_events)
                    .chain(minecart_events)
                    .chain(fishing_events)
                {
                    projectile_hub.broadcast_in_view(at, packet);
                }
                for (owner, destination) in actions.pearl_teleports {
                    if let Err(error) = projectile_hub.request_pearl_teleport(&owner, destination) {
                        eprintln!("ENDER PEARL TELEPORT ERROR: {error}");
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        // A normal /stop also checkpoints the final sub-second position.
        if let Ok(_world) = projectile_world.lock() {
            if let Ok(state) = projectile_boats.lock() {
                match state.encoded() {
                    Ok(bytes) if last_boat_bytes.as_ref() != Some(&bytes) => {
                        if let Err(error) = journal::commit(
                            &projectile_world_file.with_extension("pending-txn.json"),
                            &[(&*projectile_boat_file, bytes)],
                        ) {
                            eprintln!("BOAT FINAL CHECKPOINT ERROR: {error}");
                        }
                    }
                    Err(error) => eprintln!("BOAT FINAL ENCODING ERROR: {error}"),
                    _ => {}
                }
            }
            if let Ok(state) = projectile_carts.lock() {
                match state.encoded() {
                    Ok(bytes) if last_cart_bytes.as_ref() != Some(&bytes) => {
                        if let Err(error) = journal::commit(
                            &projectile_world_file.with_extension("pending-txn.json"),
                            &[(&*projectile_cart_file, bytes)],
                        ) {
                            eprintln!("MINECART FINAL CHECKPOINT ERROR: {error}");
                        }
                    }
                    Err(error) => eprintln!("MINECART FINAL ENCODING ERROR: {error}"),
                    _ => {}
                }
            }
        }
    });
    // Initialize once at startup. A failure here prevents any online-mode bind.
    let server_auth = if online_mode {
        Some(Arc::new(ServerIdentity::generate()?))
    } else {
        None
    };
    listener.set_nonblocking(true)?;
    let mut client_threads: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut shutdown_worker_failure: Option<&'static str> = None;
    while !shutdown.load(Ordering::Acquire) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(error) => return Err(error),
        };
        // Do not let the listener's nonblocking accept mode leak into client
        // sockets. Status clients send the latency Ping only after reading the
        // Status Response, so an immediate WouldBlock here must not close the
        // connection before that second packet arrives.
        stream.set_nonblocking(false)?;
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        // Reap finished connections and retain handles until they have joined.
        let mut active = Vec::new();
        for worker in client_threads.drain(..) {
            if worker.is_finished() {
                join_shutdown_worker(worker, "client", &mut shutdown_worker_failure);
            } else {
                active.push(worker);
            }
        }
        client_threads = active;
        if shutdown_worker_failure.is_some() {
            // A failed session worker is fatal, but do not abandon live
            // sessions or world workers before they have saved their state.
            shutdown.store(true, Ordering::Release);
            hub.broadcast(Event {
                id: ADMIN_KICK_EVENT,
                body: b"Server shutting down".to_vec(),
            });
            break;
        }
        let peer_ip = stream.peer_addr()?.ip();
        // Rate limit before accessing disk so repeated banned connections cannot
        // turn into an unlimited JSON parsing workload.
        let Some(ip_permit) = limiter.acquire(peer_ip) else {
            packet_stats::GLOBAL.rejected(packet_stats::Reject::Admission);
            continue;
        };
        // Corrupt or missing BAN databases fail closed before thread creation.
        if administration.ip_banned(peer_ip).unwrap_or(true) {
            packet_stats::GLOBAL.rejected(packet_stats::Reject::Admission);
            continue;
        }
        if connections.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
            connections.fetch_sub(1, Ordering::AcqRel);
            packet_stats::GLOBAL.rejected(packet_stats::Reject::Admission);
            continue;
        }
        let admission = ConnectionGuard(Arc::clone(&connections));
        let clients = Arc::clone(&hub);
        let pending_names = Arc::clone(&login_names);
        let w = Arc::clone(&world);
        let active_dimensions = dimension_worlds.clone();
        let p = Arc::clone(&path);
        let wl = Arc::clone(&allow_path);
        let admin = Arc::clone(&administration);
        let auth_key = server_auth.clone();
        let game_clock = Arc::clone(&clock);
        let drops = Arc::clone(&ground_items);
        let drops_path = Arc::clone(&ground_path);
        let mob_state = Arc::clone(&mobs);
        let thrown_state = Arc::clone(&throwables);
        let boat_state = Arc::clone(&boats);
        let minecart_state = Arc::clone(&minecarts);
        let fishing_state = Arc::clone(&fishing);
        let storage = Arc::clone(&chests);
        let storage_path = Arc::clone(&chest_path);
        let machine_storage = Arc::clone(&furnaces);
        let machine_file = Arc::clone(&furnace_path);
        let hopper_storage = Arc::clone(&hoppers);
        let hopper_file = Arc::clone(&hopper_path);
        let device_storage = Arc::clone(&devices);
        let device_file = Arc::clone(&device_path);
        let command_storage = Arc::clone(&command_blocks);
        let command_file = Arc::clone(&command_block_path);
        let brewer_storage = Arc::clone(&brewers);
        let brewer_file = Arc::clone(&brewer_path);
        let beacon_storage = Arc::clone(&beacons);
        let beacon_file = Arc::clone(&beacon_path);
        let rules = Arc::clone(&world_rules);
        let board = Arc::clone(&shared_scoreboard);
        let board_path = Arc::clone(&scoreboard_path);
        let decoration_state = Arc::clone(&decorations);
        let decoration_file = Arc::clone(&decoration_path);
        let map_state = Arc::clone(&maps);
        let map_file = Arc::clone(&map_path);
        let hanging_state = Arc::clone(&hangings);
        let hanging_file = Arc::clone(&hanging_path);
        let peer_difficulty = Arc::clone(&shared_difficulty);
        client_threads.push(thread::spawn(move || {
            let _connection = admission;
            if let Err(e) = handle(
                stream,
                ServerContext {
                    hub: clients,
                    login_names: pending_names,
                    world: w,
                    dimension_worlds: active_dimensions,
                    path: p,
                    whitelist_path: wl,
                    administration: admin,
                    clock: game_clock,
                    ground_items: drops,
                    ground_path: drops_path,
                    mobs: mob_state,
                    throwables: thrown_state,
                    boats: boat_state,
                    minecarts: minecart_state,
                    fishing: fishing_state,
                    chests: storage,
                    chest_path: storage_path,
                    furnaces: machine_storage,
                    furnace_path: machine_file,
                    hoppers: hopper_storage,
                    hopper_path: hopper_file,
                    devices: device_storage,
                    device_path: device_file,
                    command_blocks: command_storage,
                    command_block_path: command_file,
                    brewers: brewer_storage,
                    brewer_path: brewer_file,
                    beacons: beacon_storage,
                    beacon_path: beacon_file,
                    decorations: decoration_state,
                    decoration_path: decoration_file,
                    maps: map_state,
                    map_path: map_file,
                    hangings: hanging_state,
                    hanging_path: hanging_file,
                    survival,
                    hardcore,
                    spawn_protection,
                    difficulty: peer_difficulty,
                    game_rules: rules,
                    scoreboard: board,
                    scoreboard_path: board_path,
                    online_mode,
                    auth_key,
                },
                ip_permit,
            ) {
                let category = disconnect_category(&e);
                if disconnect_log::should_log(category) {
                    eprintln!(
                        "client disconnected: category={category} io_kind={:?} reason={e}",
                        e.kind()
                    );
                }
            }
        }));
    }
    // No new sessions are admitted after /stop or a POSIX termination signal.
    // Wake live session workers, then drain their durable disconnect paths.
    drop(listener);
    hub.broadcast(Event {
        id: ADMIN_KICK_EVENT,
        body: b"Server shutting down".to_vec(),
    });
    for worker in client_threads {
        join_shutdown_worker(worker, "client", &mut shutdown_worker_failure);
    }
    join_shutdown_worker(tick_thread, "tick", &mut shutdown_worker_failure);
    join_shutdown_worker(hopper_thread, "hopper", &mut shutdown_worker_failure);
    join_shutdown_worker(brewing_thread, "brewing", &mut shutdown_worker_failure);
    join_shutdown_worker(
        projectile_thread,
        "projectile",
        &mut shutdown_worker_failure,
    );
    clock.stop();
    join_shutdown_worker(clock_thread, "clock", &mut shutdown_worker_failure);
    // A signal cannot interrupt a blocking stdin read. Do not wait for an
    // idle console, but finish any command already in progress before saving.
    // The gate is retained until the process exits, so no new command can
    // mutate the world after the final checkpoint begins.
    if console_thread.is_finished() {
        join_shutdown_worker(console_thread, "console", &mut shutdown_worker_failure);
    } else {
        drop(console_thread);
    }
    let _console_command_guard = console_command_gate
        .lock()
        .map_err(|_| bad("console command gate poisoned during shutdown"))?;
    session_guard
        .lock()
        .map_err(|_| bad("session lock mutex poisoned"))?
        .verify()?;
    {
        let world_guard = world.lock().map_err(|_| bad("world lock poisoned"))?;
        world_guard.save(&path)?;
        mobs.lock()
            .map_err(|_| bad("mob lock poisoned"))?
            .save(&world_guard)?;
    }
    // Serialize disjoint files only after gameplay workers and sessions stopped.
    // Existing journal protocol ensures each small group is crash-recoverable.
    let journal_path = path.with_extension("pending-txn.json");
    journal::commit(
        &journal_path,
        &[
            (
                chest_path.as_ref().as_path(),
                chests
                    .lock()
                    .map_err(|_| bad("chests lock poisoned"))?
                    .encoded()?,
            ),
            (
                furnace_path.as_ref().as_path(),
                furnaces
                    .lock()
                    .map_err(|_| bad("furnaces lock poisoned"))?
                    .encoded()?,
            ),
            (
                hopper_path.as_ref().as_path(),
                hoppers
                    .lock()
                    .map_err(|_| bad("hoppers lock poisoned"))?
                    .encoded()?,
            ),
        ],
    )?;
    journal::commit(
        &journal_path,
        &[
            (
                brewer_path.as_ref().as_path(),
                brewers
                    .lock()
                    .map_err(|_| bad("brewers lock poisoned"))?
                    .encoded()?,
            ),
            (
                ground_path.as_ref().as_path(),
                ground_items
                    .lock()
                    .map_err(|_| bad("ground lock poisoned"))?
                    .encoded()?,
            ),
            (
                device_path.as_ref().as_path(),
                devices
                    .lock()
                    .map_err(|_| bad("devices lock poisoned"))?
                    .encoded()?,
            ),
        ],
    )?;
    journal::commit(
        &journal_path,
        &[
            (
                decoration_path.as_ref().as_path(),
                decorations
                    .lock()
                    .map_err(|_| bad("decorations lock poisoned"))?
                    .encoded()?,
            ),
            (
                map_path.as_ref().as_path(),
                maps.lock()
                    .map_err(|_| bad("maps lock poisoned"))?
                    .encoded()?,
            ),
            (
                hanging_path.as_ref().as_path(),
                hangings
                    .lock()
                    .map_err(|_| bad("hangings lock poisoned"))?
                    .encoded()?,
            ),
        ],
    )?;
    world_rules
        .lock()
        .map_err(|_| bad("rules lock poisoned"))?
        .save(&rules_path)?;
    shared_scoreboard
        .lock()
        .map_err(|_| bad("scoreboard lock poisoned"))?
        .save(&scoreboard_path)?;
    clock.save_ticks(&clock_path)?;
    if let Some(worlds) = dimension_worlds.as_ref() {
        // All live world handles are now quiescent. Persist all dimensions
        // together under the root's session.lock after per-world sidecars.
        worlds.save_all()?;
    }
    session_guard
        .lock()
        .map_err(|_| bad("session lock mutex poisoned"))?
        .verify()?;
    if let Some(worker) = shutdown_worker_failure {
        return Err(io::Error::other(format!(
            "shutdown saved state, but worker panicked: {worker}"
        )));
    }
    // Sessions and workers are quiescent: persist the final anonymous
    // per-packet-type traffic profile (NEXT-020) before announcing success.
    if let Err(error) = packet_stats::write_report() {
        eprintln!("PACKET STATS WRITE ERROR: {error}");
    }
    println!("Server safely stopped; player sessions, workers and persistent state flushed.");
    Ok(())
}
#[cfg(test)]
mod f54_shutdown_worker_tests {
    use super::*;

    #[test]
    fn panic_does_not_skip_joining_remaining_workers() {
        let joined = Arc::new(AtomicUsize::new(0));
        let completed = Arc::clone(&joined);
        let panicking = thread::spawn(|| panic!("F54 synthetic worker crash"));
        let successful = thread::spawn(move || {
            completed.fetch_add(1, Ordering::Release);
        });
        let mut failure = None;
        join_shutdown_worker(panicking, "synthetic", &mut failure);
        join_shutdown_worker(successful, "other", &mut failure);
        assert_eq!(failure, Some("synthetic"));
        assert_eq!(joined.load(Ordering::Acquire), 1);
    }
}

#[cfg(test)]
mod h_special_item_transaction_tests {
    use super::*;

    #[test]
    fn cauldron_and_inventory_commit_as_one_recoverable_action() {
        let root =
            std::env::temp_dir().join(format!("ir1710-h-transaction-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let world_path = root.join("world.irw");
        let inventory_path = root.join("player.inventory.json");
        let mut world = World::new();
        let mut inventory = Inventory::default();
        world
            .update_and_save(&world_path, 1, 65, 1, 118 << 4)
            .unwrap();
        inventory
            .creative_set(
                36,
                Some(Stack {
                    id: 326,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }),
            )
            .unwrap();
        inventory.save(&inventory_path).unwrap();
        let changed = use_special_item(
            &mut world,
            &world_path,
            &mut inventory,
            &inventory_path,
            true,
            (1, 65, 1),
        )
        .unwrap()
        .unwrap();
        assert_eq!(changed, vec![(1, 65, 1)]);
        let reloaded_world = World::load(&world_path).unwrap();
        let reloaded_inventory = Inventory::load(&inventory_path).unwrap();
        assert_eq!(reloaded_world.get(1, 65, 1) & 15, 3);
        assert_eq!(reloaded_inventory.held().unwrap().id, 325);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bonemeal_noop_does_not_debit_items_or_write_a_world() {
        let root =
            std::env::temp_dir().join(format!("ir1710-h-bonemeal-noop-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let world_path = root.join("world.irw");
        let inventory_path = root.join("player.inventory.json");
        let mut world = World::new();
        let mut inventory = Inventory::default();
        world
            .update_and_save(&world_path, 1, 65, 1, 1 << 4)
            .unwrap();
        inventory
            .creative_set(
                36,
                Some(Stack {
                    id: 351,
                    count: 2,
                    damage: 15,
                    nbt: None,
                }),
            )
            .unwrap();
        inventory.save(&inventory_path).unwrap();
        let changed = use_special_item(
            &mut world,
            &world_path,
            &mut inventory,
            &inventory_path,
            true,
            (1, 65, 1),
        )
        .unwrap()
        .unwrap();
        assert!(changed.is_empty());
        assert_eq!(inventory.held().unwrap().count, 2);
        assert_eq!(
            Inventory::load(&inventory_path)
                .unwrap()
                .held()
                .unwrap()
                .count,
            2
        );
        assert_eq!(World::load(&world_path).unwrap().get(1, 65, 1), 1 << 4);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod piston_client_animation_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn add026_buffered_chunk_and_delayed_piston_updates_agree_with_fresh_snapshot() {
        struct BeforeFirstWrite<F> {
            action: Option<F>,
            bytes: Vec<u8>,
        }
        impl<F: FnOnce()> Write for BeforeFirstWrite<F> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Some(action) = self.action.take() {
                    action();
                }
                self.bytes.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        fn read_destination(bytes: &[u8]) -> [u8; 2] {
            let mut framed = bytes;
            let frame = legacy_protocol::read_frame(&mut framed).unwrap();
            assert!(framed.is_empty(), "single S21");
            let mut body = frame.as_slice();
            assert_eq!(legacy_protocol::read_varint(&mut body).unwrap(), 0x21);
            assert_eq!(&body[..8], &[0, 0, 0, 1, 0, 0, 0, 0]);
            assert_eq!(body[8], 1, "full column");
            let mask = u16::from_be_bytes(body[9..11].try_into().unwrap());
            assert_ne!(mask & (1 << 4), 0, "Y section 4");
            let section = ((mask & 15).count_ones() as usize) * 4096;
            assert_eq!(
                body.len() - 17,
                u32::from_be_bytes(body[13..17].try_into().unwrap()) as usize
            );
            let mut raw = Vec::new();
            flate2::read::ZlibDecoder::new(&body[17..])
                .read_to_end(&mut raw)
                .unwrap();
            [raw[section], raw[section + 1]]
        }

        let path = std::env::temp_dir().join(format!(
            "ir1710-add026-buffered-piston-{}.irw",
            std::process::id()
        ));
        let mut initial = World::new();
        initial
            .update_and_save(&path, 15, 64, 0, (33 << 4) | 5)
            .unwrap();
        initial.update_and_save(&path, 16, 64, 0, 1 << 4).unwrap();
        let world = Mutex::new(initial);

        let mut queued = PistonClientUpdates::default();
        let mut writer = BeforeFirstWrite {
            action: Some(|| {
                // This callback runs after the single chunk record is
                // encoded, before its bytes reach the result buffer.
                let mut guard = world.try_lock().expect("snapshot releases its world lock");
                guard.update_and_save(&path, 14, 64, 0, 152 << 4).unwrap();
                let changed = guard.block_tick(&path, 64).unwrap();
                let actions = guard.drain_piston_actions();
                assert_eq!(actions.len(), 1);
                assert_eq!(actions[0].pos, (15, 64, 0));
                assert!(actions[0].extending);
                assert!(queued.advance(&guard, &changed, &actions).iter().all(|e| {
                    e.id != 0x23
                        || !matches!(i32::from_be_bytes(e.body[..4].try_into().unwrap()), 16 | 17)
                }));
            }),
            bytes: Vec::new(),
        };
        send_chunk_batch(&mut writer, &world, (1, 0), [(1, 0)]).unwrap();
        assert!(writer.action.is_none());
        let mut old_view = read_destination(&writer.bytes);
        assert_eq!(old_view, [1, 0]);

        let mut fresh = Vec::new();
        send_chunk_batch(&mut fresh, &world, (1, 0), [(1, 0)]).unwrap();
        let new_view = read_destination(&fresh);
        assert_eq!(new_view, [34, 1]);
        let guard = world.into_inner().unwrap();
        for _ in 0..2 {
            assert!(queued.advance(&guard, &[], &[]).is_empty());
        }
        let mut changed = [false; 2];
        for event in queued.advance(&guard, &[], &[]) {
            assert_eq!(event.id, 0x23);
            let x = i32::from_be_bytes(event.body[..4].try_into().unwrap());
            if let 16..=17 = x {
                assert_eq!(&event.body[4..9], &[64, 0, 0, 0, 0]);
                let index = (x - 16) as usize;
                assert!(!changed[index]);
                changed[index] = true;
                old_view[index] =
                    legacy_protocol::read_varint(&mut &event.body[9..]).unwrap() as u8;
            }
        }
        assert_eq!(changed, [true; 2]);
        assert_eq!(old_view, new_view);
        let restored = World::load(&path).unwrap();
        assert_eq!(restored.get(15, 64, 0), (33 << 4) | 13);
        assert_eq!(restored.get(16, 64, 0) >> 4, 34);
        assert_eq!(restored.get(17, 64, 0), 1 << 4);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn final_block_snapshots_are_delayed_until_client_motion_finishes() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-client-piston-animation-{}.irw",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut world = World::new();
        world.update_and_save(&path, -1, 64, 0, 152 << 4).unwrap();
        world
            .update_and_save(&path, 0, 64, 0, (33 << 4) | 5)
            .unwrap();
        world.update_and_save(&path, 1, 64, 0, 1 << 4).unwrap();
        let changed = world.block_tick(&path, 64).unwrap();
        let actions = world.drain_piston_actions();
        assert_eq!(actions.len(), 1);
        let mut updates = PistonClientUpdates::default();
        let immediate = updates.advance(&world, &changed, &actions);
        // Ordinary non-piston updates are still immediate, but moved cells
        // are not sent ahead of the client-generated animation.
        assert!(!immediate.iter().any(|event| {
            event.id == 0x23 && event.body.get(..4) == Some(&0i32.to_be_bytes()[..])
        }));
        for _ in 0..2 {
            assert!(updates.advance(&world, &[], &[]).is_empty());
        }
        let ready = updates.advance(&world, &[], &[]);
        assert!(ready.iter().any(|event| {
            event.id == 0x23 && event.body.get(..4) == Some(&0i32.to_be_bytes()[..])
        }));
        assert!(updates.pending.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn newer_motion_refreshes_deadline_and_coalesces_final_state() {
        let world = World::new();
        let mut updates = PistonClientUpdates::default();
        let action = world::PistonAction {
            pos: (0, 64, 0),
            block_id: 33,
            facing: 5,
            extending: true,
        };
        assert!(updates.advance(&world, &[(0, 64, 0)], &[action]).is_empty());
        assert!(updates.advance(&world, &[], &[]).is_empty());
        assert!(updates.advance(&world, &[(0, 64, 0)], &[action]).is_empty());
        for _ in 0..2 {
            assert!(updates.advance(&world, &[], &[]).is_empty());
        }
        assert_eq!(updates.advance(&world, &[], &[]).len(), 1);
        assert!(updates.pending.is_empty());
    }
}

#[cfg(test)]
mod piston_action_wire_tests {
    use super::*;

    #[test]
    fn protocol5_piston_action_uses_legacy_coordinates() {
        let packet = piston_action_event(world::PistonAction {
            pos: (123, 65, -40),
            block_id: 33,
            facing: 5,
            extending: true,
        });
        assert_eq!(packet.id, 0x24);
        assert_eq!(&packet.body[0..4], &123i32.to_be_bytes());
        assert_eq!(&packet.body[4..6], &65i16.to_be_bytes());
        assert_eq!(&packet.body[6..10], &(-40i32).to_be_bytes());
        assert_eq!(&packet.body[10..], &[0, 5, 33]);
    }
}

#[cfg(test)]
mod reg147_keep_inventory_xp_tests {
    use super::{
        commit_death_experience, death_xp_drop_amount, Experience, GameRules, Hub, Mobs,
        PlayerPosition,
    };

    #[test]
    fn keep_inventory_retains_all_xp_and_emits_no_death_orb() {
        let mut rules = GameRules::default();
        let earned = Experience { total: 1_000 };
        assert_eq!(
            death_xp_drop_amount(&earned, rules.keep_inventory()),
            Some(100)
        );
        rules.set("keepInventory", true).unwrap();
        assert_eq!(death_xp_drop_amount(&earned, rules.keep_inventory()), None);
        let bytes = serde_json::to_vec(&earned).unwrap();
        let restored: Experience = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored, earned);
        assert_eq!(restored.total, 1_000);
        rules.set("keepInventory", false).unwrap();
        assert_eq!(
            death_xp_drop_amount(&restored, rules.keep_inventory()),
            Some(100)
        );
        assert_eq!(death_xp_drop_amount(&Experience::default(), false), Some(0));
    }

    /// Scratch directory only: this never opens an existing world. The death
    /// commit runs through the real XP save file and the real orb store, so a
    /// reload after the death (reconnect or restart) is covered, not just the
    /// in-memory decision.
    fn scratch(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ir1710-reg147-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn death_commit_keeps_saved_xp_and_creates_no_orb_when_keep_inventory_is_on() {
        let root = scratch("keep");
        let xp_path = root.join("xp.json");
        let death = PlayerPosition {
            x: 10.5,
            y: 40.0,
            z: -3.5,
        };
        let hub = Hub::default();
        let mobs = std::sync::Mutex::new(Mobs::default());
        Experience { total: 250 }.save(&xp_path).unwrap();
        let saved_before = std::fs::read(&xp_path).unwrap();

        let mut kept = Experience { total: 250 };
        let orb = commit_death_experience(&mut kept, &xp_path, &mobs, &hub, death, true).unwrap();

        assert_eq!(orb, None, "keepInventory must not create a death orb");
        assert_eq!(kept.total, 250, "live XP account must survive the death");
        assert_eq!(
            std::fs::read(&xp_path).unwrap(),
            saved_before,
            "keepInventory must not rewrite the saved XP account"
        );
        assert_eq!(Experience::load(&xp_path).unwrap().total, 250);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn death_commit_zeroes_saved_xp_and_only_spawns_real_orbs() {
        let root = scratch("drop");
        let xp_path = root.join("xp.json");
        let death = PlayerPosition {
            x: 10.5,
            y: 40.0,
            z: -3.5,
        };
        let hub = Hub::default();
        let mobs = std::sync::Mutex::new(Mobs::default());

        // A 0 XP death still clears and re-saves the account, but the orb store
        // refuses a zero-amount orb, so no empty orb can be broadcast.
        Experience { total: 250 }.save(&xp_path).unwrap();
        let mut broke = Experience::default();
        let orb = commit_death_experience(&mut broke, &xp_path, &mobs, &hub, death, false).unwrap();
        assert_eq!(orb, None, "a 0 XP death must not create an orb");
        assert_eq!(broke.total, 0);
        assert_eq!(Experience::load(&xp_path).unwrap().total, 0);

        // Earned XP: level 14 drops 98 XP (14 * 7, capped at 100). The saved
        // account is zeroed before the orb spawns, so a reload cannot restore it.
        Experience { total: 250 }.save(&xp_path).unwrap();
        let mut earned = Experience { total: 250 };
        let orb =
            commit_death_experience(&mut earned, &xp_path, &mobs, &hub, death, false).unwrap();
        assert_eq!(orb, Some(98));
        assert_eq!(earned.total, 0);
        assert_eq!(Experience::load(&xp_path).unwrap().total, 0);

        // The orb payload carries the death site, not the respawn point, and a
        // second XP orb is collectable from there.
        let events = mobs.lock().unwrap().collect_xp(death, 1);
        assert!(
            events.is_some(),
            "the death orb must be reachable at the death site"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn death_commit_fails_closed_when_the_xp_save_cannot_be_written() {
        let root = scratch("fail");
        let blocker = root.join("blocked");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let xp_path = blocker.join("xp.json");
        let death = PlayerPosition {
            x: 0.0,
            y: 64.0,
            z: 0.0,
        };
        let hub = Hub::default();
        let mobs = std::sync::Mutex::new(Mobs::default());

        let mut earned = Experience { total: 250 };
        let outcome = commit_death_experience(&mut earned, &xp_path, &mobs, &hub, death, false);

        assert!(outcome.is_err(), "the session must abort on XP save loss");
        assert!(
            !xp_path.exists(),
            "a failed XP save must not leave a partial XP file"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod sprint_action_tests {
    use super::{sprint_action, Stack, Vitals};

    #[test]
    fn protocol5_sprint_starts_only_with_food_above_six() {
        assert!(!sprint_action(false, 3, 6));
        assert!(sprint_action(false, 3, 7));
        assert!(sprint_action(true, 0, 20));
        assert!(!sprint_action(true, 4, 20));
        // Low food invalidates an already-active sprint, regardless of the
        // last Entity Action sent by the client.
        assert!(!sprint_action(true, 0, 6));
        assert!(!sprint_action(true, 3, 6));
    }

    /// NEXT-025 / #1008: a horse jump-charge is carried by Entity Action
    /// payloads the sprint parser must never read as sprint commands. Stop
    /// sneak (1) and leave-bed (2) — the actions a 1.7.10 client emits when
    /// the rider quits mid-charge — preserve the sprint flag exactly, so
    /// stale riding input cannot start or stop an on-foot sprint.
    #[test]
    fn next025_jump_charge_actions_never_toggle_sprint() {
        assert!(sprint_action(true, 1, 20));
        assert!(sprint_action(true, 2, 20));
        assert!(!sprint_action(false, 1, 20));
        assert!(!sprint_action(false, 2, 20));
        // Mid-charge dismount sequence: nothing ever starts a sprint.
        let mut sprinting = false;
        for charge in [1, 1, 2] {
            sprinting = sprint_action(sprinting, charge, 20);
        }
        assert!(!sprinting);
        // A sprint that predates the ride survives every charge action and
        // is ended only by the explicit stop (or hunger).
        let mut sprinting = sprint_action(false, 3, 20);
        for charge in [1, 2, 1, 1] {
            sprinting = sprint_action(sprinting, charge, 20);
        }
        assert!(sprinting);
        assert!(!sprint_action(sprinting, 4, 20));
    }

    #[test]
    fn reg144_hunger_crossing_clears_sprint_and_eating_requires_new_start() {
        let mut vitals = Vitals {
            food: 7,
            saturation: 0.0,
            exhaustion: 3.95,
            ..Vitals::default()
        };
        let mut sprinting = sprint_action(false, 3, vitals.food);
        assert!(sprinting);
        assert!(vitals.travel_with_sprint(1.0, sprinting));
        assert_eq!(vitals.food, 6);
        sprinting = sprint_action(sprinting, 0, vitals.food);
        assert!(!sprinting);
        assert!(!sprint_action(sprinting, 3, vitals.food));
        assert!(!vitals.travel_with_sprint(1.0, sprinting));

        // Eating restores sufficient food but must not resurrect the
        // previous sprint action without a new Start Sprinting packet.
        let apple = Stack {
            id: 260,
            count: 1,
            damage: 0,
            nbt: None,
        };
        assert!(vitals.eat(apple));
        assert!(vitals.food > 6);
        assert!(!sprint_action(sprinting, 0, vitals.food));
        assert!(sprint_action(sprinting, 3, vitals.food));
        assert!(!sprint_action(true, 4, vitals.food));
    }
}

#[cfg(test)]
mod effect_interval_tests {
    use super::periodic_effect_interval;

    #[test]
    fn amplification_speeds_up_legacy_regeneration_and_poison() {
        assert_eq!(periodic_effect_interval(10, 0), 50);
        assert_eq!(periodic_effect_interval(10, 1), 25);
        assert_eq!(periodic_effect_interval(10, 2), 12);
        assert_eq!(periodic_effect_interval(19, 0), 25);
        assert_eq!(periodic_effect_interval(19, 1), 12);
        assert_eq!(periodic_effect_interval(19, 2), 6);
        assert_eq!(periodic_effect_interval(19, u8::MAX), 1);
        assert_eq!(periodic_effect_interval(1, 0), u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn golden_protocol5_empty_window_cursor_and_chunk_layout() {
        // S30 Window Items: unsigned window ID, signed short slot count,
        // followed by 45 slots with i16(-1) absent-item sentinels.
        let inventory = Inventory::default();
        let mut expected = vec![0, 0, 45];
        expected.extend(std::iter::repeat_n(0xff, 90));
        assert_eq!(inventory.window_items(), expected);
        // S2F Set Slot for the cursor is window=-1, slot=-1, empty item.
        assert_eq!(inventory.cursor_packet(), [0xff; 5]);

        // S21 flat-world chunk: sections 3+4 with block IDs, nibble
        // metadata, both light channels, then 256 biome bytes.
        let (mask, payload) = World::new().chunk_data(0, 0);
        assert_eq!(mask, 0x0018);
        assert_eq!(payload.len(), 8192 + 4096 + 8192 + 256);
        assert_eq!(&payload[payload.len() - 256..], &[1u8; 256]);
    }
    #[test]
    fn protocol5_anvil_rename_payload_is_bounded_utf16_and_varshort_encoded() {
        let mut valid = Vec::new();
        write_string("Named Sword", &mut valid).unwrap();
        assert_eq!(parse_anvil_name(&valid), Some("Named Sword".into()));
        let mut japanese = Vec::new();
        write_string("名前変更", &mut japanese).unwrap();
        assert_eq!(parse_anvil_name(&japanese), Some("名前変更".into()));
        assert_eq!(parse_anvil_name(&[0, 0]), Some(String::new()));
        assert!(parse_anvil_name(&[0, 10, b't', b'o']).is_none());
        assert!(parse_anvil_name(&[0, 2, 0xd8, 0x00]).is_none());
        assert!(parse_anvil_name(&[0, 2, 0, b'A', 0]).is_none());
        assert!(parse_anvil_name(&[0, 2, 0, 65, 7]).is_none());
        let mut too_long = Vec::new();
        write_string(&"a".repeat(31), &mut too_long).unwrap();
        assert!(parse_anvil_name(&too_long).is_none());
        let mut utf16_oversized = Vec::new();
        write_string(&"😀".repeat(16), &mut utf16_oversized).unwrap();
        assert!(parse_anvil_name(&utf16_oversized).is_none());
    }

    #[test]
    fn protocol5_slot_wire_is_vanilla_self_delimiting_nbt() {
        let empty = [-1i16; 1]
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect::<Vec<_>>();
        assert!(Input(&empty).slot().unwrap().is_none());
        // Issue #1317 golden: stone with no NBT is exactly
        // 00 01 40 00 00 00 — no short length, TAG_End terminates the slot.
        let mut out = Vec::new();
        Inventory::encode_slot(
            &mut out,
            Some(Stack {
                id: 1,
                count: 64,
                damage: 0,
                nbt: None,
            }),
        );
        assert_eq!(out, vec![0x00, 0x01, 0x40, 0x00, 0x00, 0x00]);
        assert_eq!(
            Input(&out).slot().unwrap(),
            Some(Stack {
                id: 1,
                count: 64,
                damage: 0,
                nbt: None,
            })
        );
        // A display-Name item embeds raw, uncompressed, self-delimiting
        // NBT: TAG_Compound with an empty root name, then entries, ends 00.
        use fastnbt::Value;
        use std::collections::HashMap;
        let tag = Value::Compound(HashMap::from([(
            "display".to_owned(),
            Value::Compound(HashMap::from([(
                "Name".to_owned(),
                Value::String("{\"text\":\"x\"}".to_owned()),
            )])),
        )]));
        let handle = item_nbt::from_value(&tag).unwrap();
        let mut out = Vec::new();
        Inventory::encode_slot(
            &mut out,
            Some(Stack {
                id: 276,
                count: 1,
                damage: 17,
                nbt: Some(handle),
            }),
        );
        assert_eq!(&out[..5], &[0x01, 0x14, 0x01, 0x00, 0x11]); // id 276, count 1, damage 17
        assert_eq!(&out[5..8], &[0x0A, 0x00, 0x00]); // root TAG_Compound, empty name
        assert_eq!(out[8], 0x0A); // TAG_Compound "display"
        assert_eq!(&out[9..11], &[0x00, 0x07]);
        assert!(out.windows(7).any(|w| w == b"display"));
        assert!(out.windows(4).any(|w| w == b"Name"));
        assert_eq!(&out[out.len() - 2..], &[0x00, 0x00]); // inner + root TAG_End
                                                          // Reader roundtrip: the same tree, interned through the gzip arena.
        let parsed = Input(&out).slot().unwrap().unwrap();
        assert_eq!(parsed.id, 276);
        assert_eq!(parsed.damage, 17);
        assert_eq!(
            item_nbt::value(parsed.nbt.unwrap()).unwrap(),
            item_nbt::value(handle).unwrap()
        );
        // Truncation at every depth is rejected: header, root body, nested
        // compound entry. The old dialect markers are also invalid now.
        assert!(Input(&[0, 1, 1, 0, 0, 0x0A]).slot().is_err());
        assert!(Input(&[0, 1, 1, 0, 0, 0x0A, 0x00]).slot().is_err());
        assert!(Input(&[0, 1, 1, 0, 0, 0x0A, 0x00, 0x00]).slot().is_err());
        assert!(Input(&[0, 1, 1, 0, 0, 0x0A, 0x00, 0x00, 0x0A, 0x00, 0x00])
            .slot()
            .is_err());
        // Nested empty compounds terminate correctly when complete.
        assert!(
            Input(&[0, 1, 1, 0, 0, 0x0A, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00])
                .slot()
                .is_ok()
        );
        // Gzip-magic client bytes are rejected: vanilla sends the raw stream.
        assert!(Input(&[0, 1, 1, 0, 0, 0x1F, 0x8B, 8, 0, 0, 0])
            .slot()
            .is_err());
        // The removed short-length dialect (absent marker and length form)
        // must no longer parse. A legacy length-prefixed blob no longer reads
        // as a tag: the first length byte is TAG_End and the remaining bytes
        // desynchronize the payload, which finish() reports.
        assert!(Input(&[0, 1, 1, 0, 0, 0xFF, 0xFE]).slot().is_err());
        let mut legacy = Input(&[0, 1, 1, 0, 0, 0x00, 0x05, 0x0A, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(legacy.slot().unwrap().unwrap().nbt, None);
        assert!(legacy.finish().is_err());
    }
    #[test]
    fn creative_c10_parses_vanilla_hotbar_without_losing_inventory() {
        // Slot 36, stone x64, metadata 0, no NBT (single TAG_End byte).
        let payload = [0, 36, 0, 1, 64, 0, 0, 0];
        let mut input = Input(&payload);
        let slot = input.i16().unwrap();
        let requested = input.creative_slot().unwrap().unwrap();
        input.finish().unwrap();
        let mut inv = Inventory::default();
        assert!(inv.creative_set(slot, requested).unwrap());
        assert_eq!(inv.held().unwrap().id, 1);
        assert_eq!(inv.held().unwrap().count, 64);
        assert_eq!(inv.set_slot(36).unwrap(), vec![0, 0, 36, 0, 1, 64, 0, 0, 0]);
        assert!(inv.encoded().is_ok());

        // Vanilla C10 can clear the same slot with -1 as the slot item ID.
        let mut clear = Input(&[0, 36, 255, 255]);
        let slot = clear.i16().unwrap();
        let requested = clear.creative_slot().unwrap().unwrap();
        clear.finish().unwrap();
        assert!(inv.creative_set(slot, requested).unwrap());
        assert!(inv.held().is_none());
    }

    #[test]
    fn creative_c10_preserves_enchanted_and_unknown_nbt_through_save_and_wire() {
        use fastnbt::Value;
        use std::collections::HashMap;

        let original = Value::Compound(HashMap::from([
            (
                "display".to_owned(),
                Value::Compound(HashMap::from([(
                    "Name".to_owned(),
                    Value::String("Named sword".to_owned()),
                )])),
            ),
            (
                "ench".to_owned(),
                Value::List(vec![Value::Compound(HashMap::from([
                    ("id".to_owned(), Value::Short(16)),
                    ("lvl".to_owned(), Value::Short(4)),
                ]))]),
            ),
            ("UnknownModField".to_owned(), Value::Int(193)),
        ]));
        let source_handle = item_nbt::from_value(&original).unwrap();
        let compressed = item_nbt::wire(source_handle).unwrap();

        // The clientbound S2F slot also provides the exact C10 item layout.
        let mut inv = Inventory::default();
        let item = Stack {
            id: 276,
            count: 1,
            damage: 17,
            nbt: Some(source_handle),
        };
        assert!(inv.creative_set(36, Some(item)).unwrap());
        let slot_packet = inv.set_slot(36).unwrap();
        let mut c10 = Vec::from(36i16.to_be_bytes());
        c10.extend_from_slice(&slot_packet[3..]);
        let mut incoming = Input(&c10);
        assert_eq!(incoming.i16().unwrap(), 36);
        let received = incoming.creative_slot().unwrap().unwrap().unwrap();
        incoming.finish().unwrap();
        assert_eq!(received.id, item.id);
        assert_eq!(received.damage, item.damage);
        assert_eq!(received.count, item.count);
        assert_eq!(item_nbt::wire(received.nbt.unwrap()).unwrap(), compressed);
        assert_eq!(item_nbt::value(received.nbt.unwrap()).unwrap(), original);

        let mut restored = Inventory::default();
        assert!(restored.creative_set(36, Some(received)).unwrap());
        let saved = restored.encoded().unwrap();
        let loaded: Inventory = serde_json::from_slice(&saved).unwrap();
        assert_eq!(loaded.held(), Some(received));
        assert_eq!(loaded.set_slot(36).unwrap(), slot_packet);
    }

    #[test]
    fn creative_c10_rejects_invalid_nbt_and_unregistered_ids_without_mutation() {
        let inventory = Inventory::default();
        let original = inventory.clone();

        // Valid item, but the tail is gzip-magic bytes, not the vanilla
        // self-delimiting envelope: reject the claim and drop the frame.
        let mut invalid_tag = Input(&[0, 1, 1, 0, 0, 0x1F, 0x8B, 8, 0, 0, 0]);
        assert_eq!(invalid_tag.creative_slot().unwrap(), None);
        invalid_tag.finish().unwrap();
        assert_eq!(inventory, original);

        // Invalid item identity with an otherwise valid raw envelope: never mint.
        let nbt = item_nbt::from_value(&fastnbt::Value::Compound(std::collections::HashMap::new()))
            .unwrap();
        let bytes = item_nbt::uncompressed(&item_nbt::wire(nbt).unwrap()).unwrap();
        let mut claim = Vec::from(167i16.to_be_bytes());
        claim.extend_from_slice(&[1, 0, 0]);
        claim.extend_from_slice(&bytes);
        let mut invalid_id = Input(&claim);
        assert_eq!(invalid_id.creative_slot().unwrap(), None);
        invalid_id.finish().unwrap();
        assert_eq!(inventory, original);
    }

    #[test]
    fn creative_c10_tagged_or_invalid_items_do_not_disconnect_or_mint() {
        // A tagged stack with a truncated envelope has no findable end:
        // the claim is rejected, the frame tail dropped, and the caller
        // resynchronizes instead of disconnecting. Names/enchantments are
        // never half-parsed or silently stripped.
        let truncated = [0, 36, 0, 147, 1, 0, 0, 0x0A, 0x00];
        let mut input = Input(&truncated);
        assert_eq!(input.i16().unwrap(), 36);
        assert_eq!(input.creative_slot().unwrap(), None);
        input.finish().unwrap();

        // A complete vanilla envelope with a valid id is preserved intact.
        let tagged = [0, 36, 0, 147, 1, 0, 0, 0x0A, 0x00, 0x00, 0x00];
        let mut input = Input(&tagged);
        assert_eq!(input.i16().unwrap(), 36);
        let granted = input.creative_slot().unwrap().unwrap().unwrap();
        input.finish().unwrap();
        assert_eq!(granted.id, 147);
        assert!(granted.nbt.is_some());

        // A modern ID or excess count is a rejected creative selection, not
        // an excuse to close a valid player's Protocol 5 connection.
        for item in [[0, 36, 1, 167, 1, 0, 0, 0], [0, 36, 0, 1, 65, 0, 0, 0]] {
            let mut input = Input(&item);
            assert_eq!(input.i16().unwrap(), 36);
            assert_eq!(input.creative_slot().unwrap(), None);
            input.finish().unwrap();
        }
        let mut inv = Inventory::default();
        let initial = inv.clone();
        assert!(!inv.creative_set(0, None).unwrap());
        assert_eq!(inv, initial);
        // A malformed NBT envelope rejects the claim, keeping the session.
        let mut malformed = Input(&[0, 1, 1, 0, 0, 255, 254]);
        assert_eq!(malformed.creative_slot().unwrap(), None);
        malformed.finish().unwrap();
        // A fixed header truncated mid-field stays a fatal framing error.
        assert!(Input(&[0, 1, 1, 0]).creative_slot().is_err());
    }

    #[test]
    fn click_window_ignores_untrusted_nbt_snapshot_without_disconnect() {
        // 1.7.10 packet: item id, count, damage, vanilla self-delimiting
        // NBT. It must be fully consumed but never become server state.
        let mut snapshot = Input(&[0, 1, 1, 0, 0, 0x0A, 0x00, 0x00, 0x00]);
        assert!(snapshot.skip_untrusted_slot().unwrap());
        snapshot.finish().unwrap();

        // A tag-less snapshot terminates with a single TAG_End byte.
        let mut absent = Input(&[0, 1, 1, 0, 0, 0x00]);
        assert!(absent.skip_untrusted_slot().unwrap());
        absent.finish().unwrap();

        // A zero/invalid item ID claim is not inventory authority.
        let mut fake = Input(&[0x7f, 0x7f, 0xff, 0, 0, 0x00]);
        assert!(fake.skip_untrusted_slot().unwrap());
        fake.finish().unwrap();

        // Malformed, truncated or gzip-compressed snapshots have no
        // consumable structure: skip reports the rejection, consumes the
        // frame tail and the caller resynchronizes without disconnecting.
        for tail in [
            [0x0A, 0x00].as_slice(),
            &[0x0A, 0x00, 0x00],
            &[0x0A, 0x00, 0x00, 0x0A, 0x00],
            &[0x1F, 0x8B, 8, 0],
            &[0xFF, 0xFE],
        ] {
            let mut bytes = vec![0, 1, 1, 0, 0];
            bytes.extend_from_slice(tail);
            let mut input = Input(&bytes);
            assert!(!input.skip_untrusted_slot().unwrap(), "tail {tail:02X?}");
            input.finish().unwrap();
        }

        // The strict snapshot reader used by Use Item rejects a truncated
        // envelope; the use-item handler drops only that frame.
        assert!(Input(&[0, 1, 1, 0, 0, 0x0A, 0x00]).slot().is_err());
    }
    #[test]
    fn offline_uuid_is_deterministic() {
        assert_eq!(offline_uuid("Notch"), offline_uuid("Notch"));
        assert_ne!(offline_uuid("Notch"), offline_uuid("Herobrine"));
        assert_eq!(&offline_uuid("Notch")[14..15], "3");
    }
    #[test]
    fn negative_coordinate_and_view_window() {
        let zero = view_chunks((0, 0));
        let shifted = view_chunks((3, 0));
        assert_eq!(zero.len(), 25);
        assert_eq!(shifted.len(), 25);
        assert_eq!(zero.difference(&shifted).count(), 15);
        assert_eq!(shifted.difference(&zero).count(), 15);
        let player = PlayerPosition {
            x: -0.5,
            y: 65.0,
            z: -16.1,
        };
        assert_eq!(chunk_center(&player), (-1, -2));
        assert_eq!(view_chunks((MIN_CHUNK, MIN_CHUNK)).len(), 9);
    }
    #[test]
    fn parses_bounds_and_slot() {
        assert!(Input(&[2, b'a', b'b']).string(1).is_err());
        let mut input = Input(&[0xff, 0xff]);
        assert!(input.slot().unwrap().is_none());
        input.finish().unwrap();
    }
}

#[cfg(test)]
mod h74_entity_contact_tests {
    use super::*;

    #[test]
    fn stationary_mob_and_item_trigger_wire_then_release_after_departure() {
        let path = std::env::temp_dir().join(format!(
            "ir1710-h74-entity-contacts-{}.irw",
            std::process::id()
        ));
        let mut w = World::new();
        for x in [-3, 3] {
            w.import_block(x, 64, 0, 1 << 4).unwrap();
        }
        w.import_block(-2, 64, 0, (131 << 4) | 3).unwrap();
        w.import_block(2, 64, 0, (131 << 4) | 1).unwrap();
        for x in -1..=1 {
            w.import_block(x, 64, 0, 132 << 4).unwrap();
        }
        w.save(&path).unwrap();
        let mob = [PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        }];
        let drops = [[16, 64 * 32 + 16, 16]];
        let changed = refresh_entity_tripwires(&mut w, &path, &mob, &drops).unwrap();
        assert_eq!(changed.len(), 5, "contacts must be deduplicated");
        assert_eq!(w.get(-2, 64, 0) & 8, 8);
        for _ in 0..6 {
            w.block_tick(&path, 64).unwrap();
        }
        assert!(refresh_entity_tripwires(&mut w, &path, &mob, &drops)
            .unwrap()
            .is_empty());
        for _ in 0..9 {
            w.block_tick(&path, 64).unwrap();
        }
        assert_ne!(w.get(-2, 64, 0) & 8, 0);
        w.block_tick(&path, 64).unwrap();
        assert_eq!(w.get(-2, 64, 0) & 8, 0);
        assert_eq!(World::load(&path).unwrap().get(0, 64, 0) & 1, 0);
        std::fs::remove_file(path).ok();
    }
}

#[cfg(test)]
mod b13_trapped_double_chest_tests {
    use super::*;

    #[test]
    fn normal_and_trapped_chests_pair_only_with_their_own_type() {
        let left = (10, 64, 10);
        let right = (11, 64, 10);
        let mut world = World::new();
        for chest_id in [54_u16, 146] {
            world
                .import_block(left.0, left.1, left.2, chest_id << 4)
                .unwrap();
            world
                .import_block(right.0, right.1, right.2, chest_id << 4)
                .unwrap();
            assert_eq!(chest_neighbor(&world, left), Some(right));
            assert_eq!(chest_neighbor(&world, right), Some(left));
        }

        world.import_block(left.0, left.1, left.2, 54 << 4).unwrap();
        world
            .import_block(right.0, right.1, right.2, 146 << 4)
            .unwrap();
        assert_eq!(chest_neighbor(&world, left), None);
        assert_eq!(chest_neighbor(&world, right), None);

        world.import_block(left.0, left.1, left.2, 0).unwrap();
        assert_eq!(chest_neighbor(&world, left), None);
        assert_eq!(chest_neighbor(&world, right), None);
    }

    #[test]
    fn trapped_double_chest_dropper_stages_other_half_without_mutating_source() {
        let left = (20, 64, 20);
        let right = (21, 64, 20);
        let mut world = World::new();
        for (x, y, z) in [left, right] {
            world.import_block(x, y, z, 146 << 4).unwrap();
        }
        let full = Stack {
            id: 4,
            count: 64,
            damage: 0,
            nbt: None,
        };
        let single = Stack { count: 1, ..full };
        let mut right_slots = [Some(full); 27];
        right_slots[0] = None;
        let original = Chests::default()
            .staged_update(left, [Some(full); 27])
            .unwrap()
            .staged_update(right, right_slots)
            .unwrap();
        let partner = chest_neighbor(&world, left);
        assert_eq!(partner, Some(right));
        let mut slots = chest_window_state(&original, left, partner);
        assert_eq!(slots.len(), 54);
        assert!(dispensers::insert_one_into_window(&mut slots, single));
        assert_eq!(slots[27], Some(single));

        let staged = stage_chest_window(&original, left, partner, &slots).unwrap();
        assert_eq!(staged.slots(right)[0], Some(single));
        assert_eq!(original.slots(right)[0], None);
        assert!(staged.encoded().is_ok());

        let mut full_slots = vec![Some(full); 54];
        assert!(!dispensers::insert_one_into_window(&mut full_slots, single));
        assert_eq!(full_slots, vec![Some(full); 54]);
    }
}

#[cfg(test)]
mod legacy_placement_orientation_tests {
    use super::*;

    #[test]
    fn torch_attachment_matches_every_clicked_face() {
        for (face, metadata) in [(1, 5), (2, 4), (3, 3), (4, 2), (5, 1)] {
            assert_eq!(torch_attachment_metadata(face), Some(metadata));
        }
        assert_eq!(torch_attachment_metadata(0), None);
        assert_eq!(torch_attachment_metadata(-1), None);
    }

    #[test]
    fn bed_facing_matches_vanilla_item_bed_orientation() {
        // Vanilla ItemBed#onItemUse: horizontal facing =
        // floor(yaw * 4 / 360 + 0.5) & 3, so yaw=0 faces +Z (facing 0),
        // yaw=90 faces -X (1), yaw=180 faces -Z (2), yaw=270 faces +X (3).
        // The shared placement path rounds the yaw; the result must never be
        // the 180-degree-flipped mapping an earlier branch produced.
        for (yaw, expected) in [
            (0.0f32, 0u16),
            (90.0, 1),
            (180.0, 2),
            (270.0, 3),
            (-90.0, 3),
            (360.0, 0),
            (45.0, 1),
            (135.0, 2),
        ] {
            let facing = ((yaw.rem_euclid(360.0) / 90.0).round() as u16) & 3;
            let vanilla = ((yaw * 4.0 / 360.0 + 0.5).floor() as i32).rem_euclid(4) as u16;
            assert_eq!(
                facing, expected,
                "yaw {yaw} must map to horizontal facing {expected}"
            );
            assert_eq!(
                facing, vanilla,
                "placement path must agree with ItemBed#onItemUse at yaw {yaw}"
            );
        }
    }

    #[test]
    fn placement_table_matches_the_1710_item_registry() {
        // Every item -> block pair whose numeric ids differ in 1.7.10.
        for (item, damage, block) in [
            (331i16, 0i16, 55u16),
            (326, 0, 8),
            (327, 0, 10),
            (295, 0, 59),
            (391, 0, 141),
            (392, 0, 142),
            (356, 0, 93),
            (404, 0, 149),
            (338, 0, 83),
            (361, 0, 104),
            (362, 0, 105),
            (372, 0, 115),
            (379, 0, 117),
            (397, 2, 144),
            (354, 0, 92),
            (390, 0, 140),
            (324, 0, 64),
            (330, 0, 71),
            (355, 0, 26),
            (351, 3, 127),
        ] {
            assert_eq!(
                placement_block_for(item, damage, 1),
                block,
                "item {item} damage {damage} must place block {block}"
            );
        }
        // Sign orientation (BlockSign: top face standing, side faces wall).
        assert_eq!(placement_block_for(323, 0, 1), 63);
        for face in 2..=5i8 {
            assert_eq!(placement_block_for(323, 0, face), 68);
        }
        assert_eq!(placement_block_for(323, 0, 0), 0);
        // Only cocoa beans (dye damage 3) place; the other dyes must not.
        assert_eq!(placement_block_for(351, 0, 1), 351);
        assert!(!world::is_placeable(placement_block_for(351, 0, 1)));
        // The tripwire hook IS the automatic ItemBlock 131: it places
        // itself through the identity branch (the wall-face rule lives in
        // the live gate, not here). 407 is the TNT minecart and 401 the
        // firework rocket - neither may convert to the hook; both stay
        // unplaceable raw ids (docs/58).
        assert_eq!(placement_block_for(131, 0, 3), 131);
        assert_eq!(placement_block_for(407, 0, 3), 407);
        assert!(!world::is_placeable(placement_block_for(407, 0, 3)));
        assert_eq!(placement_block_for(401, 0, 1), 401);
        assert!(!world::is_placeable(placement_block_for(401, 0, 1)));
    }

    #[test]
    fn non_block_items_never_place_by_raw_id() {
        // Tools, food, materials, unknown and 1.8+ ids all fail the
        // placement gate instead of minting stack.id as a block. The old
        // string 287 -> tripwire 132 mapping was exactly this bug.
        // The gate's explicit exceptions mirror the live condition:
        // furnace 61 and the operator-gated command block (137).
        let gate_allows = |block: u16| {
            world::is_placeable(block) || block == 61 || block == command_blocks::COMMAND_BLOCK_ID
        };
        for item in [
            256i16, 257, 261, 264, 276, 280, 287, 288, 297, 319, 322, 334, 336, 344, 348, 352, 363,
            366, 368, 377, 378, 381, 388, 400, 401, 406, 407, 408, 417, 427, 2256,
        ] {
            let block = placement_block_for(item, 0, 1);
            assert!(
                !gate_allows(block),
                "item {item} must not map to a placeable block, saw {block}"
            );
        }
        // Raw block items keep placing themselves (vanilla ItemBlock parity).
        for item in [
            1i16, 4, 12, 20, 49, 54, 58, 61, 84, 98, 116, 129, 130, 145, 146, 154, 160, 162,
        ] {
            assert_eq!(placement_block_for(item, 0, 1), item as u16);
            assert!(
                gate_allows(item as u16),
                "raw block item {item} must stay placeable"
            );
        }
    }

    #[test]
    fn lever_metadata_matches_1710_ceiling_walls_and_floor() {
        for (face, expected) in [(2, 4), (3, 3), (4, 2), (5, 1)] {
            for yaw in [0.0, 90.0, 180.0, 270.0] {
                assert_eq!(lever_attachment_metadata(face, yaw), Some(expected));
            }
        }
        for (yaw, ceiling, floor) in [
            (0.0, 7, 5),
            (90.0, 0, 6),
            (180.0, 7, 5),
            (270.0, 0, 6),
            (-90.0, 0, 6),
            (360.0, 7, 5),
        ] {
            assert_eq!(lever_attachment_metadata(0, yaw), Some(ceiling));
            assert_eq!(lever_attachment_metadata(1, yaw), Some(floor));
        }
        assert_eq!(lever_attachment_metadata(-1, 0.0), None);
        assert_eq!(lever_attachment_metadata(6, 0.0), None);
    }

    #[test]
    fn furnace_chest_and_piston_front_tracks_placer_yaw() {
        for (yaw, expected) in [
            (0.0, 2),
            (90.0, 5),
            (180.0, 3),
            (270.0, 4),
            (-90.0, 4),
            (360.0, 2),
        ] {
            assert_eq!(horizontal_placement_facing(yaw), expected);
            assert_eq!(
                piston_placement_facing(yaw, (0.5, 64.0, 0.5), (1, 65, 1)),
                expected
            );
        }
    }

    #[test]
    fn furnace_lighting_preserves_all_four_front_faces() {
        for facing in 2..=5 {
            let off = (61 << 4) | facing;
            let on = (62 << 4) | facing;
            assert_eq!(furnace_lit_state(off, true), Some(on));
            assert_eq!(furnace_lit_state(on, false), Some(off));
            assert_eq!(furnace_lit_state(on, true), Some(on));
            assert_eq!(furnace_lit_state(off, false), Some(off));
        }
        assert_eq!(furnace_lit_state(54 << 4, true), None);
    }

    #[test]
    fn normal_and_trapped_chests_cannot_form_triples_or_mixed_pairs() {
        for chest_id in [54u16, 146] {
            let mut world = World::new();
            world.import_block(0, 64, 0, (chest_id << 4) | 2).unwrap();
            assert!(can_place_chest(&world, (1, 64, 0), chest_id));
            world.import_block(1, 64, 0, (chest_id << 4) | 2).unwrap();
            assert!(!can_place_chest(&world, (2, 64, 0), chest_id));
            assert!(!can_place_chest(&world, (0, 64, 1), chest_id));
            assert_eq!(chest_neighbor(&world, (0, 64, 0)), Some((1, 64, 0)));
            // Different chest types may stand next to one another but do
            // not merge inventories or prevent legal same-type placement.
            let other = if chest_id == 54 { 146 } else { 54 };
            world.import_block(3, 64, 0, other << 4).unwrap();
            assert_eq!(chest_neighbor(&world, (3, 64, 0)), None);
            assert!(can_place_chest(&world, (4, 64, 0), other));
        }
    }

    #[test]
    fn piston_nearby_height_controls_vertical_orientation() {
        assert_eq!(
            piston_placement_facing(90.0, (0.5, 67.0, 0.5), (0, 64, 0)),
            1
        );
        assert_eq!(
            piston_placement_facing(90.0, (0.5, 60.0, 0.5), (0, 64, 0)),
            0
        );
        // A distant placing player uses horizontal facing even at a large height gap.
        assert_eq!(
            piston_placement_facing(90.0, (8.0, 67.0, 0.5), (0, 64, 0)),
            5
        );
    }
}

#[cfg(test)]
mod session_dimension_routing_tests {
    use super::*;

    #[test]
    fn reconnect_and_disconnect_select_active_dimension_not_admission_world() {
        let root =
            std::env::temp_dir().join(format!("ir1710-session-routing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let worlds =
            dimensions::DimensionWorlds::load_all(dimensions::DimensionManager::new(&root, 42))
                .unwrap();
        let admission = worlds.world(dimensions::Dimension::Overworld);
        for current in [
            dimensions::Dimension::Overworld,
            dimensions::Dimension::Nether,
            dimensions::Dimension::End,
        ] {
            let active = session_world(&admission, Some(&worlds), current);
            assert!(Arc::ptr_eq(&active, &worlds.world(current)));
            assert_eq!(
                session_world_path(Path::new("wrong.irw"), Some(&worlds), current),
                worlds.path_ref(current)
            );
        }
        let standalone = Arc::new(Mutex::new(World::new()));
        assert!(Arc::ptr_eq(
            &session_world(&standalone, None, dimensions::Dimension::Nether),
            &standalone
        ));
        assert_eq!(
            session_world_path(Path::new("single.irw"), None, dimensions::Dimension::Nether),
            Path::new("single.irw")
        );
        drop(admission);
        drop(worlds);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod initial_join_disconnect_tests {
    use super::*;

    struct PartialTimeoutWriter {
        bytes: Vec<u8>,
        calls: usize,
        partial_call: usize,
        error_kind: ErrorKind,
        raw_os_error: Option<i32>,
    }

    impl Write for PartialTimeoutWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls == self.partial_call && !buf.is_empty() {
                self.bytes.push(buf[0]);
                Ok(1)
            } else if self.calls == self.partial_call + 1 {
                Err(match self.raw_os_error {
                    Some(code) => io::Error::from_raw_os_error(code),
                    None => io::Error::new(self.error_kind, "injected write failure"),
                })
            } else {
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_frame_write_timeout_does_not_append_disconnect() {
        for partial_call in [1, 2] {
            for kind in [
                ErrorKind::TimedOut,
                ErrorKind::WouldBlock,
                ErrorKind::Other,
                ErrorKind::InvalidData,
            ] {
                let mut writer = PartialTimeoutWriter {
                    bytes: Vec::new(),
                    calls: 0,
                    partial_call,
                    error_kind: kind,
                    raw_os_error: None,
                };
                let error = send(&mut writer, 0x21, &[0; 128]).unwrap_err();
                assert_eq!(error.kind(), kind);
                assert_eq!(writer.calls, partial_call + 1);
                let partial = writer.bytes.clone();
                assert_eq!(partial.len(), if partial_call == 1 { 1 } else { 3 });

                let error = reject_failed_join(&mut writer, error);
                assert_eq!(error.kind(), kind);
                assert!(error
                    .to_string()
                    .contains("join initialization: injected write failure"));
                let join_error = error
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<JoinInitializationFailure>()
                    .unwrap();
                let frame_error = join_error
                    .0
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<FrameWriteFailure>()
                    .unwrap();
                assert_eq!(frame_error.0.kind(), kind);
                assert_eq!(frame_error.0.to_string(), "injected write failure");
                assert_eq!(
                    writer.bytes, partial,
                    "disconnect appended to an unfinished frame"
                );
                assert_eq!(
                    writer.calls,
                    partial_call + 1,
                    "no further writes may follow a frame failure"
                );
            }
        }
    }

    #[test]
    fn write_os_error_remains_available_in_the_source_chain() {
        let code = 10060;
        let original_kind = io::Error::from_raw_os_error(code).kind();
        let mut writer = PartialTimeoutWriter {
            bytes: Vec::new(),
            calls: 0,
            partial_call: 2,
            error_kind: original_kind,
            raw_os_error: Some(code),
        };
        let error = send(&mut writer, 0x21, &[0; 128]).unwrap_err();
        let partial = writer.bytes.clone();
        let error = reject_failed_join(&mut writer, error);
        assert_eq!(error.kind(), original_kind);
        let join_error = error
            .get_ref()
            .unwrap()
            .downcast_ref::<JoinInitializationFailure>()
            .unwrap();
        let frame_error = join_error
            .0
            .get_ref()
            .unwrap()
            .downcast_ref::<FrameWriteFailure>()
            .unwrap();
        assert_eq!(frame_error.0.raw_os_error(), Some(code));
        assert_eq!(writer.bytes, partial);
        assert_eq!(writer.calls, 3);
    }

    #[test]
    fn chunk_batch_keeps_frame_failure_marker_until_join_rejection() {
        let mut writer = PartialTimeoutWriter {
            bytes: Vec::new(),
            calls: 0,
            partial_call: 2,
            error_kind: ErrorKind::TimedOut,
            raw_os_error: None,
        };
        let world = Mutex::new(World::new());
        let error = send_chunk_batch(&mut writer, &world, (0, 0), [(0, 0)]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(error.get_ref().unwrap().is::<FrameWriteFailure>());
        assert_eq!(writer.calls, 3);
        let partial = writer.bytes.clone();
        let error = reject_failed_join(&mut writer, error);
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(writer.bytes, partial);
        assert_eq!(writer.calls, 3);
    }

    #[test]
    fn write_zero_does_not_append_disconnect() {
        struct ZeroWriter(usize);

        impl Write for ZeroWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                Ok(0)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = ZeroWriter(0);
        let error = send(&mut writer, 0x21, &[0]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WriteZero);
        assert_eq!(writer.0, 1);
        let error = reject_failed_join(&mut writer, error);
        assert_eq!(error.kind(), ErrorKind::WriteZero);
        assert_eq!(writer.0, 1, "no write may follow a failed frame write");
    }

    #[test]
    fn oversize_frame_rejection_still_sends_disconnect_without_prior_write() {
        struct CountingWriter {
            bytes: Vec<u8>,
            calls: usize,
        }

        impl Write for CountingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = CountingWriter {
            bytes: Vec::new(),
            calls: 0,
        };
        // One-byte packet ID makes the frame one byte larger than the limit.
        let body = vec![0; legacy_protocol::MAX_FRAME_BYTES];
        let error = send(&mut writer, 0x21, &body).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(writer.calls, 0, "validation must occur before any write");
        assert!(writer.bytes.is_empty());

        let error = reject_failed_join(&mut writer, error);
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(writer.calls > 0, "expected a Play Disconnect write");
        let mut wire = writer.bytes.as_slice();
        let packet = read_frame(&mut wire).unwrap();
        assert!(wire.is_empty(), "unexpected bytes after Play Disconnect");
        let (packet_id, mut body) = legacy_protocol::packet_id_and_body(&packet).unwrap();
        assert_eq!(packet_id, 0x40);
        let reason = body.read_string(512).unwrap();
        assert!(reason.contains("World loading failed"));
        body.finish().unwrap();
    }

    #[test]
    fn prewrite_worker_timeout_still_sends_disconnect() {
        for (kind, expected) in [
            (ErrorKind::TimedOut, "World loading timed out"),
            (ErrorKind::WouldBlock, "World loading is busy"),
        ] {
            let mut bytes = Vec::new();
            let error = reject_failed_join(&mut bytes, io::Error::new(kind, "worker error"));
            assert_eq!(error.kind(), kind);
            let packet = read_frame(&mut bytes.as_slice()).unwrap();
            let (packet_id, mut body) = legacy_protocol::packet_id_and_body(&packet).unwrap();
            assert_eq!(packet_id, 0x40);
            let reason = body.read_string(512).unwrap();
            assert!(reason.contains(expected));
            body.finish().unwrap();
        }
    }

    #[test]
    fn failed_chunk_join_sends_play_disconnect_and_releases_player_admission() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server_socket, _) = listener.accept().unwrap();
        let mut server = Connection::new(server_socket);

        let hub = Arc::new(Hub::default());
        let (id, _events, _) = hub
            .add(
                "RustTester".into(),
                "uuid-1".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        {
            let _admission = PlayerAdmission {
                hub: Arc::clone(&hub),
                entity_id: id,
            };
            let error = reject_failed_join(
                &mut server,
                io::Error::new(ErrorKind::TimedOut, "chunk compression deadline exceeded"),
            );
            assert_eq!(error.kind(), ErrorKind::TimedOut);
            let packet = read_frame(&mut client).unwrap();
            let (packet_id, mut body) = legacy_protocol::packet_id_and_body(&packet).unwrap();
            assert_eq!(packet_id, 0x40);
            let reason = body.read_string(512).unwrap();
            assert!(reason.contains("World loading timed out"));
            assert!(!reason.contains("compression"));
            body.finish().unwrap();
            assert_eq!(hub.count().unwrap(), 1);
        }
        assert_eq!(hub.count().unwrap(), 0, "failed Join leaked admission");
        let (new_id, _events, _) = hub
            .add(
                "RustTester".into(),
                "uuid-2".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        assert!(new_id > id);
    }

    #[test]
    fn join_failure_classifies_bounded_queue_and_backend_errors() {
        assert!(join_failure_reason(&io::Error::from(ErrorKind::WouldBlock)).contains("busy"));
        assert!(join_failure_reason(&io::Error::from(ErrorKind::TimedOut)).contains("timed out"));
        assert!(
            join_failure_reason(&io::Error::other("internal secret")).contains("loading failed")
        );
    }
}

#[cfg(test)]
mod nonpositional_packet_gravity_tests {
    use super::*;

    #[test]
    fn ground_and_look_only_packets_do_not_keep_airborne_player_suspended() {
        let world = World::new();
        let airborne = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        let mut gravity = IdleGravity::new(0);
        let mut descended = false;
        for tick in 1..=20 {
            // Both packets may be repeated while the client sends no C04/C06.
            observe_position_packet_for_gravity(3, &mut gravity, tick);
            observe_position_packet_for_gravity(5, &mut gravity, tick);
            descended |= gravity.advance(&world, &airborne, tick).is_some();
        }
        let explanation = "non-position packets must not defer gravity forever";
        assert!(descended, "{explanation}");
    }

    #[test]
    fn nonposition_packets_do_not_cause_grounded_player_corrections() {
        let world = World::new();
        let grounded = PlayerPosition {
            x: 0.5,
            y: 64.0,
            z: 0.5,
        };
        assert!(physics::supported(&world, &grounded));
        let mut gravity = IdleGravity::new(0);
        for tick in 1..=40 {
            observe_position_packet_for_gravity(3, &mut gravity, tick);
            observe_position_packet_for_gravity(5, &mut gravity, tick);
            assert_eq!(gravity.advance(&world, &grounded, tick), None);
        }
    }

    #[test]
    fn accepted_c04_and_c06_position_packets_keep_gravity_client_driven() {
        let world = World::new();
        let airborne = PlayerPosition {
            x: 0.5,
            y: 70.0,
            z: 0.5,
        };
        for packet_id in [4, 6] {
            let mut gravity = IdleGravity::new(0);
            for tick in 1..=20 {
                observe_position_packet_for_gravity(packet_id, &mut gravity, tick);
                assert_eq!(gravity.advance(&world, &airborne, tick), None);
            }
        }
    }
}

#[cfg(test)]
mod disconnect_diagnostics_tests {
    use super::*;

    #[test]
    fn expected_disconnect_and_protocol_errors_get_distinct_categories() {
        assert_eq!(
            disconnect_category(&io::Error::from(ErrorKind::UnexpectedEof)),
            "peer_closed"
        );
        assert_eq!(
            disconnect_category(&io::Error::from(ErrorKind::ConnectionReset)),
            "peer_closed"
        );
        assert_eq!(
            disconnect_category(&io::Error::from(ErrorKind::TimedOut)),
            "io_timeout"
        );
        assert_eq!(
            disconnect_category(&bad("unexpected or replayed keepalive ID")),
            "invalid_packet_or_state"
        );
        assert_eq!(
            disconnect_category(&bad("keepalive timeout")),
            "keepalive_timeout"
        );
        assert_eq!(
            disconnect_category(&io::Error::new(
                ErrorKind::WouldBlock,
                "chunk compression queue busy",
            )),
            "chunk_timeout"
        );
        assert_eq!(
            disconnect_category(&io::Error::new(
                ErrorKind::TimedOut,
                "chunk compression deadline exceeded",
            )),
            "chunk_timeout"
        );
    }

    #[test]
    fn next_keepalive_waits_ten_seconds_after_a_delayed_pong() {
        let delayed_ping = Instant::now() - Duration::from_secs(20);
        let mut pending_ping = Some(101);
        let mut ping_time = delayed_ping;
        let mut pong_time = delayed_ping;
        let received_at = Instant::now();

        assert!(accept_keepalive_reply(
            &mut pending_ping,
            &mut ping_time,
            &mut pong_time,
            101,
            received_at,
        ));
        assert_eq!(pending_ping, None);
        assert_eq!(ping_time, received_at);
        assert_eq!(pong_time, received_at);
        assert!(!keepalive_challenge_due(
            pending_ping,
            ping_time,
            received_at + Duration::from_secs(9),
        ));
        assert!(keepalive_challenge_due(
            pending_ping,
            ping_time,
            received_at + KEEPALIVE_INTERVAL,
        ));
    }

    #[test]
    fn keepalive_timeout_counts_from_the_outstanding_challenge() {
        let sent_at = Instant::now();
        assert!(!keepalive_challenge_expired(
            Some(101),
            sent_at,
            sent_at + Duration::from_secs(32),
        ));
        assert!(keepalive_challenge_expired(
            Some(101),
            sent_at,
            sent_at + Duration::from_secs(41),
        ));
        assert!(!keepalive_challenge_expired(
            None,
            sent_at,
            sent_at + Duration::from_secs(41),
        ));
    }

    #[test]
    fn stale_and_replayed_keepalive_replies_do_not_acknowledge_a_new_challenge() {
        let sent_at = Instant::now();
        let mut pending_ping = Some(202);
        let mut ping_time = sent_at;
        let mut pong_time = sent_at;
        let received_at = sent_at + Duration::from_millis(5);

        // 101 was accepted on an earlier challenge, but is not the current
        // outstanding ID. It must not reset either heartbeat timestamp.
        assert!(!accept_keepalive_reply(
            &mut pending_ping,
            &mut ping_time,
            &mut pong_time,
            101,
            received_at,
        ));
        assert_eq!(pending_ping, Some(202));
        assert_eq!(ping_time, sent_at);
        assert_eq!(pong_time, sent_at);
        assert!(keepalive_challenge_expired(
            pending_ping,
            sent_at,
            sent_at + KEEPALIVE_TIMEOUT + Duration::from_millis(1),
        ));

        // Exactly one matching response may clear the outstanding challenge.
        assert!(accept_keepalive_reply(
            &mut pending_ping,
            &mut ping_time,
            &mut pong_time,
            202,
            received_at,
        ));
        assert_eq!(pending_ping, None);
        assert_eq!(ping_time, received_at);
        assert_eq!(pong_time, received_at);
        assert!(!accept_keepalive_reply(
            &mut pending_ping,
            &mut ping_time,
            &mut pong_time,
            202,
            received_at,
        ));
    }
}

#[cfg(test)]
mod chunk_priority_tests {
    use super::*;

    #[test]
    fn initial_chunk_view_starts_with_player_column_in_any_iteration_order() {
        let center = (-2, 3);
        let chunks = view_chunks(center);
        let ordered = prioritize_chunk_view(chunks.iter().copied().rev(), center);
        assert_eq!(ordered.len(), chunks.len());
        assert_eq!(ordered[0], center);
        let distances: Vec<i64> = ordered
            .iter()
            .map(|&(x, z)| {
                (i64::from(x) - i64::from(center.0)).abs()
                    + (i64::from(z) - i64::from(center.1)).abs()
            })
            .collect();
        assert!(distances.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(
            ordered,
            prioritize_chunk_view(chunks.iter().copied(), center)
        );
    }

    #[test]
    fn chunk_prioritization_handles_negative_and_extreme_coordinates() {
        let center = (i32::MIN, i32::MAX);
        let coords = [(i32::MAX, i32::MIN), center, (i32::MIN + 1, i32::MAX)];
        let actual = prioritize_chunk_view(coords, center);
        assert_eq!(actual[0], center);
        assert_eq!(actual[1], (i32::MIN + 1, i32::MAX));
        assert_eq!(actual[2], (i32::MAX, i32::MIN));
        assert!(prioritize_chunk_view([], center).is_empty());
    }
}

#[cfg(test)]
mod live_survival_difficulty_tests {
    use super::*;

    #[test]
    fn starvation_follows_live_difficulty_without_rejoining() {
        let current = AtomicU8::new(1);
        let mut player = Vitals {
            food: 0,
            saturation: 0.0,
            ..Vitals::default()
        };
        for _ in 0..160 {
            tick_survival_vitals(&mut player, 20, &current);
        }
        assert_eq!(player.health, 10.0, "Easy starvation must stop at ten HP");
        current.store(3, Ordering::Release);
        for _ in 0..80 {
            tick_survival_vitals(&mut player, 20, &current);
        }
        assert_eq!(player.health, 0.0, "Hard must allow death from starvation");
        assert!(player.valid());
    }

    #[test]
    fn switching_to_normal_mid_session_enforces_one_hp_floor() {
        let current = AtomicU8::new(2);
        let mut player = Vitals {
            food: 0,
            saturation: 0.0,
            health: 2.0,
            ..Vitals::default()
        };
        for _ in 0..8 {
            tick_survival_vitals(&mut player, 20, &current);
        }
        assert_eq!(player.health, 1.0);
        current.store(3, Ordering::Release);
        for _ in 0..4 {
            tick_survival_vitals(&mut player, 20, &current);
        }
        assert_eq!(player.health, 0.0);
    }
}

#[cfg(test)]
mod survival_food_journal_tests {
    use super::*;

    #[test]
    fn reg145_meal_finishes_exactly_once_after_32_ticks() {
        let apple = Stack {
            id: 260,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let mut eating: Option<(u64, Stack)> = Some((100, apple));
        // Mid-meal nothing finishes, so nothing can be debited: a mob hit at
        // any of these ticks leaves the held stack and hunger untouched.
        for now in 100..132 {
            assert_eq!(finish_pending_meal(&mut eating, now), None);
            assert_eq!(eating, Some((100, apple)), "the meal stays pending");
        }
        // 1.7.10 ItemFood use duration: the meal finishes on the 32nd tick
        // and only ever once, whatever the tick loop or packets do next.
        assert_eq!(finish_pending_meal(&mut eating, 132), Some(apple));
        assert_eq!(eating, None, "the slot is consumed");
        for now in 132..200 {
            assert_eq!(finish_pending_meal(&mut eating, now), None);
        }
    }

    #[test]
    fn reg145_cancelled_meals_never_finish_and_dead_players_never_eat() {
        let steak = Stack {
            id: 364,
            count: 1,
            damage: 0,
            nbt: None,
        };
        // Release Use Item, death, respawn, dimension and game-mode changes
        // all clear the slot; a cancelled meal can never complete later.
        for cancel_at in [401, 415, 431] {
            let mut eating: Option<(u64, Stack)> = Some((400, steak));
            finish_pending_meal(&mut eating, cancel_at); // still pending
            eating = None; // the session cancel path
            assert_eq!(finish_pending_meal(&mut eating, cancel_at + 64), None);
        }
        // A fatal hit blocks the whole 32-tick gate (health > 0.0), and the
        // Vitals layer independently refuses food for a dead player, so the
        // same meal can never be applied across death and respawn.
        let mut dead = Vitals {
            health: 0.0,
            food: 5,
            ..Vitals::default()
        };
        assert!(!dead.eat(steak), "a dead player never gains nutrition");
        assert_eq!(dead.food, 5);
        // Surviving a mid-meal hit keeps the vanilla meal: damage does not
        // cancel it, and it still completes exactly once at tick 32.
        let mut eating: Option<(u64, Stack)> = Some((1_000, steak));
        assert_eq!(finish_pending_meal(&mut eating, 1_010), None);
        assert_eq!(finish_pending_meal(&mut eating, 1_031), None);
        assert_eq!(finish_pending_meal(&mut eating, 1_032), Some(steak));
        assert_eq!(finish_pending_meal(&mut eating, 1_064), None);
    }

    #[test]
    fn eating_commits_inventory_and_vitals_together_with_dimension() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-food-atomic-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let world = root.join("flat.irw");
        let player_path = PlayerPosition::location(&world, "RustTester");
        let inventory_path = Inventory::location(&player_path);
        let player = PlayerPosition::default();
        let mut vitals = Vitals {
            food: 10,
            saturation: 1.0,
            ..Vitals::default()
        };
        player
            .save_state_in_dimension(&player_path, vitals, -1)
            .unwrap();
        let mut inventory = Inventory::default();
        assert!(inventory
            .receive_stack(Stack {
                id: 260,
                count: 2,
                damage: 0,
                nbt: None,
            })
            .is_some());
        inventory.save(&inventory_path).unwrap();
        let mut after_inv = inventory.clone();
        assert!(after_inv.consume_held());
        let mut after_vitals = vitals;
        assert!(after_vitals.eat(Stack {
            id: 260,
            count: 1,
            damage: 0,
            nbt: None,
        }));
        commit_food_consumption(
            FoodSave {
                world_path: &world,
                player_path: &player_path,
                inventory_path: &inventory_path,
                player: &player,
                dimension: -1,
            },
            &mut inventory,
            &mut vitals,
            after_inv.clone(),
            after_vitals,
        )
        .unwrap();
        assert_eq!(inventory, after_inv);
        assert_eq!(vitals, after_vitals);
        assert_eq!(Inventory::load(&inventory_path).unwrap(), after_inv);
        assert_eq!(
            PlayerPosition::load_state_with_dimension(&player_path).unwrap(),
            (player, after_vitals, -1)
        );
        assert!(!world.with_extension("pending-txn.json").exists());

        // Reject an unsafe participant without spending the apple or
        // changing the server-owned health snapshot.
        let before_inv = inventory.clone();
        let before_vitals = vitals;
        let bad_player = root.join("level.dat");
        let fail = commit_food_consumption(
            FoodSave {
                world_path: &world,
                player_path: &bad_player,
                inventory_path: &inventory_path,
                player: &player,
                dimension: -1,
            },
            &mut inventory,
            &mut vitals,
            after_inv,
            after_vitals,
        );
        assert!(fail.is_err());
        assert_eq!(inventory, before_inv);
        assert_eq!(vitals, before_vitals);
        assert!(!world.with_extension("pending-txn.json").exists());
        let nether_path = root.join("DIM-1/nether.irw");
        let end_path = root.join("DIM1/end.irw");
        let expected_log = root.join("overworld.pending-txn.json");
        for dimension_world in [&nether_path, &end_path] {
            assert_eq!(
                food_journal_path(dimension_world, &player_path).unwrap(),
                expected_log
            );
            let verified = PlayerPosition::authenticated_location(
                &world,
                "d3a0a8b1-4753-4a66-b9c8-f4ac1234c9ca",
            )
            .unwrap();
            assert_eq!(
                food_journal_path(dimension_world, &verified).unwrap(),
                expected_log
            );
            assert!(food_journal_path(&root.join("other/nether.irw"), &player_path).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod primed_tnt_protocol5_tests {
    use super::*;

    #[test]
    fn entity_teleport_uses_1_7_10_s18_int_id_and_fixed_coordinates() {
        let encoded = primed_tnt_teleport_body(10_000_001, [2048, 64 * 4096, -2048]);
        assert_eq!(encoded.len(), 18);
        assert_eq!(&encoded[0..4], &10_000_001i32.to_be_bytes());
        assert_eq!(&encoded[4..8], &16i32.to_be_bytes());
        assert_eq!(&encoded[8..12], &(64 * 32i32).to_be_bytes());
        assert_eq!(&encoded[12..16], &(-16i32).to_be_bytes());
        assert_eq!(&encoded[16..18], &[0, 0]);
    }

    #[test]
    fn late_join_spawn_retains_subblock_precision() {
        let encoded = primed_tnt_spawn_precise_body(10_000_001, [2048, 66 * 4096, 2048]);
        assert_eq!(encoded[0], 0x81); // entity ID starts as Protocol 5 VarInt
        assert_eq!(encoded[4], 50); // TNT object type
        assert_eq!(&encoded[5..9], &16i32.to_be_bytes());
    }
}

#[cfg(test)]
mod reg113_tile_reentry_tests {
    use super::*;

    #[test]
    fn chunk_reentry_replays_only_live_sign_and_flower_pot_tiles() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ir1710-reg113-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("isolated.irw");
        let mut world = World::new();
        let sign = (-16, 64, -1);
        let pot = (16, 64, 0);
        world
            .update_and_save(&path, sign.0, sign.1, sign.2, 63 << 4)
            .unwrap();
        world
            .update_and_save(&path, pot.0, pot.1, pot.2, 140 << 4)
            .unwrap();
        let mut tile = Decorations::default();
        tile.set_sign(
            &root.join("decoration.json"),
            sign,
            ["Reentry".into(), "".into(), "".into(), "".into()],
        )
        .unwrap();
        tile = tile
            .stage_pot(
                pot,
                Some(Stack {
                    id: 6,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }),
            )
            .unwrap();
        let world = Mutex::new(world);
        let tile = Mutex::new(tile);
        let sign_view = BTreeSet::from([(-1, -1)]);
        let pot_view = BTreeSet::from([(1, 0)]);
        let first = visible_decoration_events(&world, &tile, &sign_view).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, 0x33);
        assert_eq!(tile_packet_position(&first[0].body), Some(sign));
        let potted = visible_decoration_events(&world, &tile, &pot_view).unwrap();
        assert_eq!(potted.len(), 1);
        assert_eq!(potted[0].id, 0x35);
        assert_eq!(tile_packet_position(&potted[0].body), Some(pot));
        assert!(visible_decoration_events(&world, &tile, &BTreeSet::new())
            .unwrap()
            .is_empty());
        let again = visible_decoration_events(&world, &tile, &sign_view).unwrap();
        assert_eq!(again[0].body, first[0].body);

        // Sidecar still contains a sign, but world no longer has that tile.
        world
            .lock()
            .unwrap()
            .update_and_save(&path, sign.0, sign.1, sign.2, 0)
            .unwrap();
        assert!(visible_decoration_events(&world, &tile, &sign_view)
            .unwrap()
            .is_empty());
        assert_eq!(
            visible_decoration_events(&world, &tile, &pot_view)
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod reg114_concurrent_chunk_mining_tests {
    use super::*;
    use std::sync::Barrier;

    /// REG-114 / #750: two sessions concurrently mine on opposite sides of
    /// a chunk boundary. Both durable blocks and both clients' block-change
    /// mailboxes must converge without losing either notification.
    #[test]
    fn simultaneous_neighbor_chunk_mining_persists_and_broadcasts_both_changes() {
        for (case, pair) in [[15, 16], [-1, 0]].into_iter().enumerate() {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let scratch = std::env::temp_dir().join(format!(
                "ir1710-reg114-{}-{case}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir(&scratch).unwrap();
            let path = scratch.join("isolated.irw");
            let mut initial = World::new();
            for x in pair {
                initial.update_and_save(&path, x, 64, 0, 1 << 4).unwrap();
            }
            let state = Mutex::new(initial);
            let hub = Hub::default();
            let (_, receiver_a, _) = hub
                .add("MinerA".into(), "uuid-a".into(), PlayerPosition::default())
                .unwrap();
            let (_, receiver_b, _) = hub
                .add("MinerB".into(), "uuid-b".into(), PlayerPosition::default())
                .unwrap();
            let barrier = Barrier::new(3);
            std::thread::scope(|scope| {
                for x in pair {
                    let barrier = &barrier;
                    let state = &state;
                    let hub = &hub;
                    let path = &path;
                    scope.spawn(move || {
                        barrier.wait();
                        let mut world = state.lock().unwrap();
                        assert!(world.update_and_save(path, x, 64, 0, 0).unwrap());
                        hub.broadcast(block_change_event(&world, x, 64, 0));
                    });
                }
                barrier.wait();
            });

            let persisted = World::load(&path).unwrap();
            for x in pair {
                assert_eq!(state.lock().unwrap().get(x, 64, 0), 0);
                assert_eq!(persisted.get(x, 64, 0), 0);
            }
            for receiver in [&receiver_a, &receiver_b] {
                let mut seen = BTreeSet::new();
                while let Ok(event) = receiver.try_recv() {
                    if event.id == 0x23 {
                        assert_eq!(event.body[4], 64);
                        assert_eq!(&event.body[5..9], &0i32.to_be_bytes());
                        assert_eq!(&event.body[9..], &[0, 0]);
                        seen.insert(i32::from_be_bytes(event.body[0..4].try_into().unwrap()));
                    }
                }
                assert_eq!(seen, BTreeSet::from(pair));
            }
            std::fs::remove_dir_all(scratch).unwrap();
        }
    }
}

#[cfg(test)]
mod protocol5_chunk_transition_regression_tests {
    use super::*;

    #[test]
    fn negative_chunk_centers_floor_correctly_and_view_shifts_by_one_column() {
        let center = chunk_center(&PlayerPosition {
            x: -0.5,
            y: 65.0,
            z: -0.5,
        });
        assert_eq!(center, (-1, -1));
        let before = view_chunks(center);
        let after = view_chunks((center.0 + 1, center.1));
        assert_eq!(before.len(), 25);
        assert_eq!(after.len(), 25);
        assert_eq!(after.difference(&before).count(), 5);
        assert_eq!(before.difference(&after).count(), 5);
    }
}

#[cfg(test)]
mod command_world_settings_tests {
    use super::*;

    #[test]
    fn setworldspawn_commits_before_sending_protocol5_spawn_packet() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-command-worldspawn-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("world.irw");
        let world = Mutex::new(World::default());
        let hub = Hub::default();
        let (_, rx, _) = hub
            .add("Tester".into(), "uuid".into(), PlayerPosition::default())
            .unwrap();
        let point = world_spawn::WorldSpawn::new(15, 64, -20).unwrap();
        assert_eq!(
            command_setworldspawn(&world, &path, &hub, point).unwrap(),
            "World spawn set to 15 64 -20"
        );
        let event = rx.try_recv().unwrap();
        assert_eq!(event.id, 0x05);
        assert_eq!(event.body, point.packet());
        assert_eq!(world_spawn::load(&path).unwrap(), Some(point));
        assert_eq!(
            safe_spawn(&world, &path).unwrap(),
            PlayerPosition {
                x: 15.5,
                y: 64.0,
                z: -19.5,
            }
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gamerule_player_and_console_share_durable_validation() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-command-rules-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("rules.json");
        let rules = Mutex::new(GameRules::default());
        let (clock, clock_thread) = Clock::start_at(0);
        assert_eq!(
            command_gamerule(&rules, &file, &clock, "keepInventory", None).unwrap(),
            "keepInventory = false"
        );
        assert!(command_gamerule(&rules, &file, &clock, "keepInventory", Some("1")).is_err());
        assert!(command_gamerule(&rules, &file, &clock, "spawnRadius", Some("1")).is_err());
        assert_eq!(
            command_gamerule(&rules, &file, &clock, "keepInventory", Some("true")).unwrap(),
            "keepInventory = true"
        );
        assert!(GameRules::load(&file).unwrap().keep_inventory());
        assert_eq!(
            command_gamerule(&rules, &file, &clock, "doDaylightCycle", Some("false")).unwrap(),
            "doDaylightCycle = false"
        );
        assert!(!GameRules::load(&file).unwrap().daylight_cycle());
        clock.stop();
        clock_thread.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn difficulty_rejects_hardcore_downgrade_and_persists_before_publishing() {
        let root = std::env::temp_dir().join(format!(
            "ir1710-command-difficulty-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let difficulty_path = root.join("difficulty");
        let mobs_path = root.join("mobs.json");
        let mobs = Mutex::new(Mobs::load_or_new(&World::default(), true, 2, &mobs_path).unwrap());
        let state = AtomicU8::new(2);
        assert!(command_difficulty(&mobs, &state, &difficulty_path, true, "easy").is_err());
        assert_eq!(state.load(Ordering::Acquire), 2);
        assert!(!difficulty_path.exists());
        assert!(command_difficulty(&mobs, &state, &difficulty_path, false, "4").is_err());
        assert_eq!(
            command_difficulty(&mobs, &state, &difficulty_path, false, "hard").unwrap(),
            3
        );
        assert_eq!(state.load(Ordering::Acquire), 3);
        assert_eq!(admin_state::read(&difficulty_path, 3).unwrap(), Some(3));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod reg120_coalesced_teleport_tests {
    use super::*;

    fn target(x: f64) -> PlayerPosition {
        PlayerPosition { x, y: 65.0, z: 0.5 }
    }

    #[test]
    fn repeated_admin_teleports_only_consume_final_queued_destination() {
        let hub = Hub::default();
        let (_, events, _) = hub
            .add(
                "Teleporter".into(),
                "uuid".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        for x in [100.5, 200.5, 300.5] {
            assert!(hub.request_admin_teleport("Teleporter", target(x)).unwrap());
        }
        let mut deferred = None;
        let latest = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(latest.id, ADMIN_TELEPORT_EVENT);
        assert_eq!(
            f64::from_be_bytes(latest.body[0..8].try_into().unwrap()),
            300.5
        );
        assert!(next_session_event(&events, &mut deferred).is_none());
    }

    #[test]
    fn pearl_impact_and_gamemode_are_never_discarded_or_reordered() {
        let hub = Hub::default();
        let (_, events, _) = hub
            .add(
                "Teleporter".into(),
                "uuid".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        for x in [100.5, 200.5] {
            assert!(hub.request_admin_teleport("Teleporter", target(x)).unwrap());
        }
        assert!(hub
            .request_pearl_teleport("Teleporter", target(300.5))
            .unwrap());
        assert!(hub
            .request_admin_teleport("Teleporter", target(400.5))
            .unwrap());
        assert!(hub.request_admin_gamemode("Teleporter", 1).unwrap());
        assert!(hub
            .request_admin_teleport("Teleporter", target(500.5))
            .unwrap());
        let mut deferred = None;
        let first = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(first.id, ADMIN_TELEPORT_EVENT);
        assert_eq!(
            f64::from_be_bytes(first.body[0..8].try_into().unwrap()),
            200.5
        );
        let second = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(second.id, PEARL_TELEPORT_EVENT);
        assert_eq!(
            f64::from_be_bytes(second.body[0..8].try_into().unwrap()),
            300.5
        );
        let third = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(third.id, ADMIN_TELEPORT_EVENT);
        assert_eq!(
            f64::from_be_bytes(third.body[0..8].try_into().unwrap()),
            400.5
        );
        let fourth = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(fourth.id, ADMIN_GAMEMODE_EVENT);
        let fifth = next_session_event(&events, &mut deferred).unwrap();
        assert_eq!(fifth.id, ADMIN_TELEPORT_EVENT);
        assert_eq!(
            f64::from_be_bytes(fifth.body[0..8].try_into().unwrap()),
            500.5
        );
        assert!(next_session_event(&events, &mut deferred).is_none());
    }
}

#[cfg(test)]
mod next003_identity_lease_tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn duplicate_pending_name_is_case_insensitive_and_released_on_drop() {
        let registry = Arc::new(LoginIdentityRegistry::default());
        let first = registry.reserve("ExampleUser").unwrap().unwrap();
        assert!(registry.reserve("exampleuser").unwrap().is_none());
        assert!(registry.reserve("EXAMPLEUSER").unwrap().is_none());
        assert!(registry.reserve("AnotherUser").unwrap().is_some());
        drop(first);
        assert!(registry.reserve("exampleuser").unwrap().is_some());
    }

    #[test]
    fn concurrent_same_name_reservations_grant_exactly_one_lease() {
        const CLIENTS: usize = 8;
        let registry = Arc::new(LoginIdentityRegistry::default());
        let start = Arc::new(Barrier::new(CLIENTS + 1));
        let finish = Arc::new(Barrier::new(CLIENTS + 1));
        let threads: Vec<_> = (0..CLIENTS)
            .map(|index| {
                let registry = Arc::clone(&registry);
                let start = Arc::clone(&start);
                let finish = Arc::clone(&finish);
                std::thread::spawn(move || {
                    start.wait();
                    let name = if index % 2 == 0 {
                        "ExampleUser"
                    } else {
                        "exampleuser"
                    };
                    let lease = registry.reserve(name).unwrap();
                    let admitted = lease.is_some();
                    // Keep the winning lease until all attempts complete.
                    finish.wait();
                    admitted
                })
            })
            .collect();
        start.wait();
        finish.wait();
        assert_eq!(
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .filter(|admitted| *admitted)
                .count(),
            1
        );
        assert!(registry.reserve("exampleuser").unwrap().is_some());
    }
}
