//! Small bounded multiplayer state for Minecraft Java 1.7.10 / Protocol 5.
//! Wire packet structure is independently encoded from the public 1.7 protocol.
//! No Pumpkin code is copied or linked.
use crate::dimensions::Dimension;
use crate::inventory::{Inventory, Stack};
use crate::items_1710;
use crate::player::PlayerPosition;
use crate::world::VIEW_DISTANCE;
use legacy_protocol::{write_string, write_varint};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};

pub const MAX_PLAYERS: usize = 8;
/// Internal mailbox operation, never serialized as a network packet.
pub const ADMIN_TELEPORT_EVENT: u32 = u32::MAX - 1;
/// Internal mailbox event that applies the 1.7.10 ender-pearl health penalty.
pub const PEARL_TELEPORT_EVENT: u32 = u32::MAX - 2;
/// A session-owned safe Kick: the session sends Disconnect, then persists state.
pub const ADMIN_KICK_EVENT: u32 = u32::MAX - 3;
/// Console-only mode change, distinct from the internal Kick mailbox event.
pub const ADMIN_GAMEMODE_EVENT: u32 = u32::MAX - 4;
/// Internal worker-to-player correction after a server-owned piston move.
/// Session thread rechecks the live collision and persists the new position.
pub const PISTON_PUSH_EVENT: u32 = u32::MAX - 5;
/// Server-owned dispenser arrow hit; the session persists HP before notifying.
pub const DISPENSER_ARROW_DAMAGE_EVENT: u32 = u32::MAX - 6;
/// Validated console/verified-OP item grant; applied by the inventory owner.
pub const ADMIN_GIVE_EVENT: u32 = u32::MAX - 7;
pub const ADMIN_CLEAR_EVENT: u32 = u32::MAX - 8;
/// Target session receives effect changes; console/network never mutates it.
pub const ADMIN_EFFECT_EVENT: u32 = u32::MAX - 9;
pub const ADMIN_ENCHANT_EVENT: u32 = u32::MAX - 10;
/// Session-owned persisted /spawnpoint change (not a wire packet).
pub const ADMIN_SPAWNPOINT_EVENT: u32 = u32::MAX - 11;
const QUEUE_CAPACITY: usize = 512;
#[derive(Clone, Debug)]
pub struct Event {
    pub id: u32,
    pub body: Vec<u8>,
}

/// An outbound event is valid only for the dimension epoch in which it was
/// enqueued. Global chat, tab-list updates and administrator commands are
/// independent of world changes, so they do not carry an epoch.
struct QueuedEvent {
    packet: Event,
    epoch: Option<u64>,
}

/// The owning session consumes this mailbox. A portal/respawn transition
/// invalidates world packets that were queued before the new dimension loaded.
pub struct SessionEvents {
    rx: Receiver<QueuedEvent>,
    epoch: Arc<AtomicU64>,
}

impl SessionEvents {
    pub fn try_recv(&self) -> Result<Event, TryRecvError> {
        loop {
            let queued = self.rx.try_recv()?;
            if queued
                .epoch
                .is_none_or(|epoch| epoch == self.epoch.load(Ordering::Acquire))
            {
                return Ok(queued.packet);
            }
            // Discard a stale world packet rather than delivering it into the
            // next dimension. Continue draining without blocking the session.
        }
    }
}

#[derive(Clone)]
pub struct Peer {
    pub id: i32,
    pub name: String,
    pub uuid: String,
    pub position: PlayerPosition,
    /// Entity visibility is isolated by dimension, not by coordinates alone.
    pub dimension: Dimension,
    /// Last server-owned equipment snapshot in Protocol 5 Entity Equipment
    /// order (0 held, 1 boots, 2 leggings, 3 chestplate, 4 helmet). A new
    /// observer must replay this right after the Spawn packet, otherwise an
    /// item change that happened before its arrival is invisible forever.
    pub equipment: [Option<Stack>; 5],
    /// Entity being ridden (Mob/boat/minecart), or None when not mounted.
    /// Riding is a parent-child Spawn relation: an observer that acquires
    /// the rider later must receive the Attach notification (0x1B) right
    /// after the rider's Spawn, or the ride is invisible to it forever.
    pub mount: Option<i32>,
    tx: SyncSender<QueuedEvent>,
    epoch: Arc<AtomicU64>,
    overloaded: Arc<AtomicBool>,
}
#[derive(Default)]
struct Inner {
    next_id: i32,
    players: BTreeMap<i32, Peer>,
    // Server-owned overnight state. A client cannot alter this except by
    // successfully interacting with an authoritative bed.
    sleeping: BTreeSet<i32>,
}
#[derive(Default)]
pub struct Hub(Mutex<Inner>);

fn poisoned() -> io::Error {
    io::Error::other("multiplayer lock poisoned")
}

fn stamp_event(peer: &Peer, packet: Event) -> QueuedEvent {
    // 0x02 chat and 0x38 tab-list are global in Protocol 5. A privileged
    // action still applies after a portal transfer; ordinary gameplay events,
    // including piston pushes, relights and projectile damage, do not.
    let global = matches!(
        packet.id,
        0x02 | 0x38
            | ADMIN_TELEPORT_EVENT
            | ADMIN_KICK_EVENT
            | ADMIN_GAMEMODE_EVENT
            | ADMIN_GIVE_EVENT
            | ADMIN_CLEAR_EVENT
            | ADMIN_EFFECT_EVENT
            | ADMIN_ENCHANT_EVENT
            | ADMIN_SPAWNPOINT_EVENT
    );
    QueuedEvent {
        epoch: (!global).then(|| peer.epoch.load(Ordering::Relaxed)),
        packet,
    }
}

fn enqueue(peer: &Peer, packet: &Event) {
    match peer.tx.try_send(stamp_event(peer, packet.clone())) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => {
            // Drop the whole session rather than silently losing a state update.
            // The session thread checks this flag every poll and disconnects.
            crate::packet_stats::GLOBAL.rejected(crate::packet_stats::Reject::QueueOverflow);
            if !peer.overloaded.swap(true, Ordering::Release) {
                eprintln!("outgoing packet queue full; disconnecting {}", peer.name);
            }
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// The server sends player entities only inside the client's loaded view.
pub fn visible(observer: &PlayerPosition, target: &PlayerPosition) -> bool {
    // A non-finite coordinate must never resolve to the spawn chunk. Float
    // casts otherwise silently map NaN to zero, leaking remote entity events.
    let coords = [observer.x, observer.z, target.x, target.z];
    if coords.iter().any(|v| !v.is_finite()) {
        return false;
    }
    // Use 64-bit chunks and an unsigned difference: extreme, untrusted
    // positions cannot overflow a signed subtraction or its absolute value.
    let chunk = |n: f64| (n / 16.0).floor() as i64;
    chunk(observer.x).abs_diff(chunk(target.x)) <= VIEW_DISTANCE as u64
        && chunk(observer.z).abs_diff(chunk(target.z)) <= VIEW_DISTANCE as u64
}

pub fn list_entry(name: &str, online: bool) -> io::Result<Event> {
    // 1.7.10 player info (0x38) is name + bool + signed short latency.
    // Do not use the 1.8+ UUID/action-based packet format.
    let mut body = Vec::new();
    write_string(name, &mut body)?;
    body.push(u8::from(online));
    body.extend_from_slice(&0i16.to_be_bytes());
    Ok(Event { id: 0x38, body })
}

fn angle(a: f32) -> u8 {
    (a.rem_euclid(360.0) * 256.0 / 360.0) as i32 as u8
}
fn fixed(a: f64) -> i32 {
    (a * 32.0).floor() as i32
}
pub fn spawn(peer: &Peer) -> io::Result<Event> {
    // Protocol 5 named entity spawn (0x0C).
    let mut body = Vec::with_capacity(90);
    write_varint(peer.id as u32, &mut body);
    write_string(&peer.uuid, &mut body)?;
    write_string(&peer.name, &mut body)?;
    write_varint(0, &mut body); // Empty skin/profile properties.
    for coord in [peer.position.x, peer.position.y, peer.position.z] {
        body.extend_from_slice(&fixed(coord).to_be_bytes());
    }
    body.extend_from_slice(&[0, 0]); // yaw, pitch
    body.extend_from_slice(&0i16.to_be_bytes()); // no held item
    body.push(0x7f); // end of entity metadata
    Ok(Event { id: 0x0c, body })
}
pub fn teleport(id: i32, pos: &PlayerPosition, yaw: f32, pitch: f32) -> Event {
    let mut body = Vec::with_capacity(18);
    body.extend_from_slice(&id.to_be_bytes());
    for coord in [pos.x, pos.y, pos.z] {
        body.extend_from_slice(&fixed(coord).to_be_bytes());
    }
    body.push(angle(yaw));
    body.push(angle(pitch));
    Event { id: 0x18, body }
}
pub fn equipment(entity: i32, slot: i16, item: Option<Stack>) -> Event {
    // Protocol 5 Entity Equipment (0x04): i32 entity, i16 equipment slot
    // (0 held, 1 boots, 2 leggings, 3 chestplate, 4 helmet) and one Slot.
    let mut body = Vec::with_capacity(14);
    body.extend_from_slice(&entity.to_be_bytes());
    body.extend_from_slice(&slot.to_be_bytes());
    Inventory::encode_slot(&mut body, item);
    Event { id: 0x04, body }
}

/// Equipment replays that must follow a Spawn on the same stream, in wire
/// slot order. Empty stacks are the client default and send nothing.
fn equipment_replay(entity: i32, stacks: &[Option<Stack>; 5]) -> Vec<Event> {
    stacks
        .iter()
        .enumerate()
        .filter_map(|(slot, item)| item.map(|stack| equipment(entity, slot as i16, Some(stack))))
        .collect()
}

pub fn destroy(id: i32) -> Event {
    let mut body = Vec::with_capacity(5);
    body.push(1); // Signed byte count, always 1.
    body.extend_from_slice(&id.to_be_bytes());
    Event { id: 0x13, body }
}

#[derive(Debug)]
pub enum JoinError {
    Full,
    Duplicate,
}
impl Hub {
    /// Healthy sessions have not lost any authoritative outbound packets.
    pub fn is_healthy(&self, id: i32) -> bool {
        self.0
            .lock()
            .ok()
            .and_then(|inner| {
                inner
                    .players
                    .get(&id)
                    .map(|peer| !peer.overloaded.load(Ordering::Acquire))
            })
            .unwrap_or(false)
    }
    pub fn count(&self) -> io::Result<usize> {
        Ok(self.0.lock().map_err(|_| poisoned())?.players.len())
    }

    /// A validated bed use marks the owning Overworld session as asleep.
    pub fn enter_bed(&self, id: i32) -> io::Result<()> {
        let mut inner = self.0.lock().map_err(|_| poisoned())?;
        if inner
            .players
            .get(&id)
            .is_some_and(|peer| peer.dimension == Dimension::Overworld)
        {
            inner.sleeping.insert(id);
        }
        Ok(())
    }

    /// Invalidate a sleeping vote on Leave Bed, death, portal or disconnect.
    pub fn leave_bed(&self, id: i32) {
        if let Ok(mut inner) = self.0.lock() {
            inner.sleeping.remove(&id);
        }
    }

    /// Atomically consume the sleep votes only when every current Overworld
    /// participant is in bed. Another session cannot skip the night twice;
    /// Nether and End clients are excluded from the Overworld quorum.
    pub fn complete_night_sleep(&self) -> io::Result<Option<Vec<i32>>> {
        let mut inner = self.0.lock().map_err(|_| poisoned())?;
        let overworld: Vec<i32> = inner
            .players
            .values()
            .filter(|peer| peer.dimension == Dimension::Overworld)
            .map(|peer| peer.id)
            .collect();
        if overworld.is_empty() || overworld.iter().any(|id| !inner.sleeping.contains(id)) {
            return Ok(None);
        }
        for id in &overworld {
            inner.sleeping.remove(id);
        }
        Ok(Some(overworld))
    }
    pub fn names(&self) -> io::Result<Vec<String>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner.players.values().map(|p| p.name.clone()).collect())
    }
    /// Resolve a live player's authoritative last-reported position.
    pub fn player_position(&self, name: &str) -> io::Result<Option<PlayerPosition>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .map(|p| p.position))
    }

    /// Deliver one packet to a connected player without broadcasting a whisper.
    pub fn send_to_name(&self, name: &str, packet: Event) -> io::Result<bool> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        if let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            enqueue(peer, &packet);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Command grants must not mutate another thread's inventory directly.
    pub fn request_admin_give(
        &self,
        name: &str,
        id: i16,
        count: u8,
        damage: i16,
    ) -> io::Result<bool> {
        if !(1..=64).contains(&count) || !items_1710::valid_damage(id, damage) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid give item",
            ));
        }
        let mut body = Vec::with_capacity(5);
        body.extend_from_slice(&id.to_be_bytes());
        body.push(count);
        body.extend_from_slice(&damage.to_be_bytes());
        let inner = self.0.lock().map_err(|_| poisoned())?;
        if let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            enqueue(
                peer,
                &Event {
                    id: ADMIN_GIVE_EVENT,
                    body,
                },
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }
    /// Bounded inventory mutation request. Player session alone owns the save.
    pub fn request_admin_clear(
        &self,
        name: &str,
        item: i16,
        data: i16,
        max: i32,
    ) -> io::Result<bool> {
        if (item != -1 && !items_1710::exists(item)) || data < -1 || !(-1..=4096).contains(&max) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid clear request",
            ));
        }
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&item.to_be_bytes());
        body.extend_from_slice(&data.to_be_bytes());
        body.extend_from_slice(&max.to_be_bytes());
        let inner = self.0.lock().map_err(|_| poisoned())?;
        if let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            enqueue(
                peer,
                &Event {
                    id: ADMIN_CLEAR_EVENT,
                    body,
                },
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn request_admin_effect(
        &self,
        name: &str,
        operation: crate::commands::EffectRequest,
    ) -> io::Result<bool> {
        use crate::commands::EffectRequest;
        let (action, kind, amplifier, seconds) = match operation {
            EffectRequest::Clear => (0, 0, 0, 0),
            EffectRequest::Remove(kind) => (1, kind, 0, 0),
            EffectRequest::Add {
                kind,
                amplifier,
                seconds,
            } => (2, kind, amplifier, seconds),
        };
        if (action != 0 && !crate::commands::valid_effect_kind(kind))
            || amplifier > 3
            || seconds > 1200
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid effect request",
            ));
        }
        let mut body = vec![action, kind, amplifier];
        body.extend_from_slice(&seconds.to_be_bytes());
        let inner = self.0.lock().map_err(|_| poisoned())?;
        if let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        {
            enqueue(
                peer,
                &Event {
                    id: ADMIN_EFFECT_EVENT,
                    body,
                },
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn request_admin_enchant(&self, target: &str, id: i16, level: i16) -> io::Result<bool> {
        if !(1..=5).contains(&level) || !matches!(id, 0..=7 | 16..=21 | 32..=35 | 48..=51 | 61..=62)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid enchantment",
            ));
        }
        let mut body = id.to_be_bytes().to_vec();
        body.extend_from_slice(&level.to_be_bytes());
        let inner = self.0.lock().map_err(|_| poisoned())?;
        if let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(target))
        {
            enqueue(
                peer,
                &Event {
                    id: ADMIN_ENCHANT_EVENT,
                    body,
                },
            );
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Queue an Overworld-only per-player respawn point to the target's owning
    /// session. The mailbox contains just block coordinates, never file paths.
    pub fn request_admin_spawnpoint(
        &self,
        target: &str,
        point: crate::spawnpoint::Spawnpoint,
    ) -> io::Result<bool> {
        let (x, y, z) = point.coords();
        let mut body = Vec::with_capacity(12);
        body.extend_from_slice(&x.to_be_bytes());
        body.extend_from_slice(&y.to_be_bytes());
        body.extend_from_slice(&z.to_be_bytes());
        let inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(target))
        else {
            return Ok(false);
        };
        if peer.dimension != Dimension::Overworld {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "spawnpoint target must be in the Overworld",
            ));
        }
        enqueue(
            peer,
            &Event {
                id: ADMIN_SPAWNPOINT_EVENT,
                body,
            },
        );
        Ok(true)
    }

    /// UUID attached to the currently admitted peer. Caller must ensure the
    /// server is configured online-mode before treating it as authenticated.
    pub fn uuid_for_online_name(&self, name: &str) -> io::Result<Option<String>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
            .map(|p| p.uuid.clone()))
    }
    /// Queue a privileged teleport to be applied by the owning session thread.
    /// Updating Hub coordinates alone would not update the player's saved state.
    pub fn request_admin_teleport(&self, name: &str, position: PlayerPosition) -> io::Result<bool> {
        self.queue_teleport(name, position, ADMIN_TELEPORT_EVENT)
    }
    /// Queue a gamemode change. The player thread owns its inventory, and is
    /// responsible for writing its override before notifying the client.
    pub fn request_admin_gamemode(&self, name: &str, mode: u8) -> io::Result<bool> {
        if mode > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only survival and creative are implemented",
            ));
        }
        let inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        else {
            return Ok(false);
        };
        peer.tx
            .try_send(stamp_event(
                peer,
                Event {
                    id: ADMIN_GAMEMODE_EVENT,
                    body: vec![mode],
                },
            ))
            .map_err(|_| {
                peer.overloaded.store(true, Ordering::Release);
                io::Error::other("target session mailbox unavailable")
            })?;
        Ok(true)
    }
    pub fn request_pearl_teleport(&self, name: &str, position: PlayerPosition) -> io::Result<bool> {
        self.queue_teleport(name, position, PEARL_TELEPORT_EVENT)
    }
    /// Only the target's owning session may mutate its persisted health.
    /// Never send a network packet with this private event ID.
    pub fn request_dispenser_arrow_damage(&self, entity_id: i32) -> io::Result<bool> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(peer) = inner.players.get(&entity_id) else {
            return Ok(false);
        };
        if peer.dimension != Dimension::Overworld {
            return Ok(false);
        }
        peer.tx
            .try_send(stamp_event(
                peer,
                Event {
                    id: DISPENSER_ARROW_DAMAGE_EVENT,
                    body: Vec::new(),
                },
            ))
            .map_err(|_| {
                peer.overloaded.store(true, Ordering::Release);
                io::Error::other("target session damage mailbox unavailable")
            })?;
        Ok(true)
    }
    fn queue_teleport(
        &self,
        name: &str,
        position: PlayerPosition,
        event_id: u32,
    ) -> io::Result<bool> {
        if !position.is_valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid teleport coordinates",
            ));
        }
        let inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        else {
            return Ok(false);
        };
        let mut body = Vec::with_capacity(24);
        for coord in [position.x, position.y, position.z] {
            body.extend_from_slice(&coord.to_be_bytes());
        }
        peer.tx
            .try_send(stamp_event(peer, Event { id: event_id, body }))
            .map_err(|_| {
                peer.overloaded.store(true, Ordering::Release);
                io::Error::other("target session mailbox unavailable")
            })?;
        Ok(true)
    }
    /// Queue an administrative Kick without removing the player from Hub early.
    pub fn request_admin_kick(&self, name: &str, reason: &str) -> io::Result<bool> {
        if reason.is_empty() || reason.len() > 256 || reason.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid kick reason",
            ));
        }
        let inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(peer) = inner
            .players
            .values()
            .find(|p| p.name.eq_ignore_ascii_case(name))
        else {
            return Ok(false);
        };
        peer.tx
            .try_send(stamp_event(
                peer,
                Event {
                    id: ADMIN_KICK_EVENT,
                    body: reason.as_bytes().to_vec(),
                },
            ))
            .map_err(|_| {
                peer.overloaded.store(true, Ordering::Release);
                io::Error::other("target session mailbox unavailable")
            })?;
        Ok(true)
    }

    pub fn positions(&self) -> io::Result<Vec<PlayerPosition>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner.players.values().map(|peer| peer.position).collect())
    }
    /// Stable entity IDs are required for one-shot area damage distribution.
    pub fn participants(&self) -> io::Result<Vec<(i32, PlayerPosition)>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner
            .players
            .values()
            .map(|peer| (peer.id, peer.position))
            .collect())
    }
    /// Legacy single-world admission. Explicit multiworld routing must call
    /// `add_in_dimension` so identical coordinates in other dimensions do
    /// not create ghost player entities.
    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn add(
        &self,
        name: String,
        uuid: String,
        position: PlayerPosition,
    ) -> Result<(i32, SessionEvents, Vec<Peer>), JoinError> {
        self.add_in_dimension(name, uuid, position, Dimension::Overworld)
    }

    pub fn add_in_dimension(
        &self,
        name: String,
        uuid: String,
        position: PlayerPosition,
        dimension: Dimension,
    ) -> Result<(i32, SessionEvents, Vec<Peer>), JoinError> {
        let mut inner = self.0.lock().map_err(|_| JoinError::Full)?;
        if inner.players.len() >= MAX_PLAYERS {
            return Err(JoinError::Full);
        }
        if inner
            .players
            .values()
            .any(|p| p.name.eq_ignore_ascii_case(&name))
        {
            return Err(JoinError::Duplicate);
        }
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        let epoch = Arc::new(AtomicU64::new(0));
        let existing = inner.players.values().cloned().collect::<Vec<_>>();
        // A monotonically increasing entity ID prevents reuse on reconnect.
        if inner.next_id == i32::MAX {
            return Err(JoinError::Full);
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let peer = Peer {
            id,
            name,
            uuid,
            position,
            dimension,
            equipment: [None; 5],
            mount: None,
            tx,
            epoch: Arc::clone(&epoch),
            overloaded: Arc::new(AtomicBool::new(false)),
        };
        // Existing players learn of the new user in queue order.
        let presence = list_entry(&peer.name, true).map_err(|_| JoinError::Full)?;
        let entity = spawn(&peer).map_err(|_| JoinError::Full)?;
        for other in &existing {
            enqueue(other, &presence);
            if other.dimension == peer.dimension && visible(&other.position, &peer.position) {
                enqueue(other, &entity);
            }
        }
        inner.players.insert(id, peer);
        Ok((id, SessionEvents { rx, epoch }, existing))
    }
    pub fn remove(&self, id: i32) {
        if let Ok(mut inner) = self.0.lock() {
            if let Some(gone) = inner.players.remove(&id) {
                inner.sleeping.remove(&id);
                let removed = list_entry(&gone.name, false).ok();
                let entity = destroy(id);
                for peer in inner.players.values() {
                    if peer.dimension == gone.dimension && visible(&peer.position, &gone.position) {
                        enqueue(peer, &entity);
                    }
                    if let Some(item) = &removed {
                        enqueue(peer, item);
                    }
                }
            }
        }
    }
    /// Record every accepted authoritative movement sample, even if the
    /// outbound entity teleport is rate-limited. Explosion exposure, Mob
    /// targeting and other player sessions read this position immediately.
    ///
    /// The caller must use move_player on chunk-interest transitions so
    /// spawn/despawn membership changes are never silently swallowed.
    pub fn record_player_position(&self, id: i32, position: PlayerPosition) {
        if let Ok(mut inner) = self.0.lock() {
            if let Some(peer) = inner.players.get_mut(&id) {
                let changed = peer.position != position;
                peer.position = position;
                if changed {
                    inner.sleeping.remove(&id);
                }
            }
        }
    }

    pub fn move_player(&self, id: i32, position: PlayerPosition, yaw: f32, pitch: f32) {
        if let Ok(mut inner) = self.0.lock() {
            if let Some(peer) = inner.players.get_mut(&id) {
                let old_position = peer.position;
                peer.position = position;
                let moved = peer.clone();
                if old_position != position {
                    inner.sleeping.remove(&id);
                }
                let packet = teleport(id, &position, yaw, pitch);
                let appeared = spawn(&moved).ok();
                let vanished = destroy(id);
                for other in inner.players.values() {
                    if other.id == id || other.dimension != moved.dimension {
                        continue;
                    }
                    // Notify *both* directions of the visibility transition.
                    match (
                        visible(&other.position, &old_position),
                        visible(&other.position, &position),
                    ) {
                        (true, true) => enqueue(other, &packet),
                        (true, false) => enqueue(other, &vanished),
                        (false, true) => {
                            if let Some(event) = &appeared {
                                enqueue(other, event);
                            }
                            // A first-time observer never saw the earlier
                            // 0x04 stream: replay the tracked equipment right
                            // after the Spawn on this same mailbox.
                            for replay in equipment_replay(id, &moved.equipment) {
                                enqueue(other, &replay);
                            }
                            // Riding is part of the same Spawn delivery:
                            // attach after the rider's Spawn.
                            if let Some(vehicle) = moved.mount {
                                enqueue(other, &crate::vehicles::attachment(id, vehicle));
                            }
                        }
                        (false, false) => {}
                    }
                    match (
                        visible(&old_position, &other.position),
                        visible(&position, &other.position),
                    ) {
                        (true, false) => enqueue(&moved, &destroy(other.id)),
                        (false, true) => {
                            if let Ok(event) = spawn(other) {
                                enqueue(&moved, &event);
                                for replay in equipment_replay(other.id, &other.equipment) {
                                    enqueue(&moved, &replay);
                                }
                                if let Some(vehicle) = other.mount {
                                    enqueue(
                                        &moved,
                                        &crate::vehicles::attachment(other.id, vehicle),
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    /// Atomically move the server's player-interest membership across
    /// dimensions. The session layer MUST prepare the destination world,
    /// persist player state and send Protocol 5 Respawn/chunks independently;
    /// this only manages peer visibility. Global tab-list entries remain.
    /// Invalid coordinates or same-dimension transitions are rejected without
    /// mutating any player state.
    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn change_dimension(
        &self,
        id: i32,
        dimension: Dimension,
        position: PlayerPosition,
    ) -> io::Result<bool> {
        if !position.is_valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid arrival position",
            ));
        }
        let mut inner = self.0.lock().map_err(|_| poisoned())?;
        let Some(current) = inner.players.get_mut(&id) else {
            return Ok(false);
        };
        if current.dimension == dimension {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source and destination dimensions match",
            ));
        }
        let departing = current.clone();
        inner.sleeping.remove(&id);
        let current = inner
            .players
            .get_mut(&id)
            .expect("session still registered");
        current.dimension = dimension;
        current.position = position;
        let arriving = current.clone();
        let arrival_spawn = spawn(&arriving)?;
        // The Hub mutex serializes this epoch change with every enqueue.
        // Events from the former world remain in the bounded queue but are
        // ignored when the owning session next drains its mailbox.
        current.epoch.fetch_add(1, Ordering::AcqRel);
        let departure_destroy = destroy(id);
        for other in inner.players.values() {
            if other.id == id {
                continue;
            }
            if other.dimension == departing.dimension
                && visible(&other.position, &departing.position)
            {
                enqueue(other, &departure_destroy);
                enqueue(&arriving, &destroy(other.id));
            }
            if other.dimension == dimension && visible(&other.position, &position) {
                enqueue(other, &arrival_spawn);
                for replay in equipment_replay(id, &arriving.equipment) {
                    enqueue(other, &replay);
                }
                if let Some(vehicle) = arriving.mount {
                    enqueue(other, &crate::vehicles::attachment(id, vehicle));
                }
                enqueue(&arriving, &spawn(other)?);
                for replay in equipment_replay(other.id, &other.equipment) {
                    enqueue(&arriving, &replay);
                }
                if let Some(vehicle) = other.mount {
                    enqueue(&arriving, &crate::vehicles::attachment(other.id, vehicle));
                }
            }
        }
        Ok(true)
    }

    /// Publish the session's server-owned equipment snapshot (Protocol 5
    /// order: held, boots, leggings, chestplate, helmet). Only changed
    /// slots send 0x04, and only to same-dimension observers currently in
    /// view distance of the owner. The tracked copy is what every later
    /// Spawn delivery (join snapshot or view entry) replays.
    pub fn set_equipment(&self, id: i32, stacks: [Option<Stack>; 5]) {
        let Ok(mut inner) = self.0.lock() else {
            return;
        };
        let Some(peer) = inner.players.get_mut(&id) else {
            return;
        };
        let position = peer.position;
        let dimension = peer.dimension;
        let mut changed = Vec::new();
        for (slot, tracked) in peer.equipment.iter_mut().enumerate() {
            if *tracked != stacks[slot] {
                *tracked = stacks[slot];
                changed.push(equipment(id, slot as i16, stacks[slot]));
            }
        }
        if changed.is_empty() {
            return;
        }
        for other in inner.players.values() {
            if other.id == id || other.dimension != dimension {
                continue;
            }
            if visible(&other.position, &position) {
                for event in &changed {
                    enqueue(other, event);
                }
            }
        }
    }

    /// Publish the session's server-owned riding relation (mount EntityID,
    /// None when dismounted). Only a transition sends a packet: Attach to
    /// the new mount, or the -1 detach, to same-dimension observers in view
    /// distance — never to the owner. Live mount/dismount paths already
    /// broadcast the transition globally; this cache is what every later
    /// Spawn delivery (join snapshot or view entry) replays, and the diff
    /// self-heals an observer that entered view inside a remote-change
    /// window (broken boat, killed mount) within one refresh.
    pub fn set_mount(&self, id: i32, mount: Option<i32>) {
        let Ok(mut inner) = self.0.lock() else {
            return;
        };
        let Some(peer) = inner.players.get_mut(&id) else {
            return;
        };
        if peer.mount == mount {
            return;
        }
        peer.mount = mount;
        let position = peer.position;
        let dimension = peer.dimension;
        let event = crate::vehicles::attachment(id, mount.unwrap_or(-1));
        for other in inner.players.values() {
            if other.id == id || other.dimension != dimension {
                continue;
            }
            if visible(&other.position, &position) {
                enqueue(other, &event);
            }
        }
    }

    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn positions_in_dimension(&self, dimension: Dimension) -> io::Result<Vec<PlayerPosition>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner
            .players
            .values()
            .filter(|peer| peer.dimension == dimension)
            .map(|peer| peer.position)
            .collect())
    }

    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn participants_in_dimension(
        &self,
        dimension: Dimension,
    ) -> io::Result<Vec<(i32, PlayerPosition)>> {
        let inner = self.0.lock().map_err(|_| poisoned())?;
        Ok(inner
            .players
            .values()
            .filter(|peer| peer.dimension == dimension)
            .map(|peer| (peer.id, peer.position))
            .collect())
    }

    /// Dimension-aware packet fanout for world-owned game events.
    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn broadcast_in_dimension_view(
        &self,
        dimension: Dimension,
        origin: PlayerPosition,
        packet: Event,
    ) {
        if let Ok(inner) = self.0.lock() {
            for peer in inner.players.values() {
                if peer.dimension == dimension && visible(&peer.position, &origin) {
                    enqueue(peer, &packet);
                }
            }
        }
    }

    #[allow(dead_code)] // Staged A10 multi-dimension API; enabled when session routing is integrated.
    #[allow(dead_code)] // Staged API until live multiworld session routing is connected.
    pub fn broadcast_in_dimension(&self, dimension: Dimension, packet: Event) {
        if let Ok(inner) = self.0.lock() {
            for peer in inner.players.values() {
                if peer.dimension == dimension {
                    enqueue(peer, &packet);
                }
            }
        }
    }

    /// Single-world compatibility fanout. A multiworld loop must use the
    /// explicit dimension-aware variant to avoid leaking entity packets.
    /// Persistent entities still require a separate spawn/despawn index.
    pub fn broadcast_in_view(&self, origin: PlayerPosition, packet: Event) {
        if let Ok(inner) = self.0.lock() {
            for peer in inner.players.values() {
                if visible(&peer.position, &origin) {
                    enqueue(peer, &packet);
                }
            }
        }
    }

    pub fn broadcast(&self, packet: Event) {
        if let Ok(inner) = self.0.lock() {
            for peer in inner.players.values() {
                enqueue(peer, &packet);
            }
        }
    }

    /// Fan out a packet to every peer except the session that sent it.
    pub fn broadcast_except(&self, excluded_id: i32, packet: Event) {
        if let Ok(inner) = self.0.lock() {
            for peer in inner.players.values() {
                if peer.id != excluded_id {
                    enqueue(peer, &packet);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reg149_night_requires_every_overworld_player_and_resets_once() {
        let hub = Hub::default();
        let (alice, _a_rx, _) = hub
            .add(
                "SleepAlice".into(),
                "uuid-a".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let (bob, _b_rx, _) = hub
            .add(
                "SleepBob".into(),
                "uuid-b".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        assert_eq!(hub.complete_night_sleep().unwrap(), None);
        hub.enter_bed(alice).unwrap();
        assert_eq!(hub.complete_night_sleep().unwrap(), None);
        hub.enter_bed(bob).unwrap();
        assert_eq!(hub.complete_night_sleep().unwrap(), Some(vec![alice, bob]));
        assert_eq!(hub.complete_night_sleep().unwrap(), None); // no double skip

        // A Leave Bed packet revokes only that player's vote.
        hub.enter_bed(alice).unwrap();
        hub.enter_bed(bob).unwrap();
        hub.leave_bed(bob);
        assert_eq!(hub.complete_night_sleep().unwrap(), None);
        hub.enter_bed(bob).unwrap();
        assert_eq!(hub.complete_night_sleep().unwrap(), Some(vec![alice, bob]));

        // A disconnected non-sleeper no longer blocks the surviving sleeper.
        hub.enter_bed(alice).unwrap();
        hub.remove(bob);
        assert_eq!(hub.complete_night_sleep().unwrap(), Some(vec![alice]));
        assert_eq!(hub.complete_night_sleep().unwrap(), None);
    }

    #[test]
    fn reg149_netheriters_do_not_vote_in_overworld_sleep_quorum() {
        let hub = Hub::default();
        let (alice, _a_rx, _) = hub
            .add(
                "Overworld".into(),
                "uuid-over".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let (_nether, _n_rx, _) = hub
            .add_in_dimension(
                "NetherUser".into(),
                "uuid-nether".into(),
                PlayerPosition::default(),
                Dimension::Nether,
            )
            .unwrap();
        hub.enter_bed(alice).unwrap();
        assert_eq!(hub.complete_night_sleep().unwrap(), Some(vec![alice]));
    }
    #[test]
    fn nonfinite_and_extreme_positions_never_enter_interest_range() {
        let origin = PlayerPosition::default();
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let invalid_x = PlayerPosition { x: value, ..origin };
            let invalid_z = PlayerPosition { z: value, ..origin };
            assert!(!visible(&origin, &invalid_x));
            assert!(!visible(&invalid_x, &origin));
            assert!(!visible(&origin, &invalid_z));
            assert!(!visible(&invalid_z, &origin));
        }

        let positive = PlayerPosition {
            x: f64::MAX,
            y: 65.0,
            z: f64::MAX,
        };
        let negative = PlayerPosition {
            x: -f64::MAX,
            y: 65.0,
            z: -f64::MAX,
        };
        assert!(!visible(&positive, &negative));
        assert!(!visible(&negative, &positive));
        assert!(!visible(&origin, &positive));
        assert!(!visible(&origin, &negative));

        // Chunk boundaries are inclusive for a configured view radius.
        let edge = PlayerPosition {
            x: (VIEW_DISTANCE as f64) * 16.0 + 0.5,
            ..origin
        };
        let outside = PlayerPosition {
            x: (VIEW_DISTANCE as f64 + 1.0) * 16.0 + 0.5,
            ..origin
        };
        assert!(visible(&origin, &edge));
        assert!(!visible(&origin, &outside));
    }

    #[test]
    fn accepted_fast_player_samples_update_shared_position_without_outgoing_packets() {
        let hub = Hub::default();
        let (alice, alice_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_bob, bob_rx, _) = hub
            .add("Bob".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        while alice_rx.try_recv().is_ok() {}
        while bob_rx.try_recv().is_ok() {}
        let actual = PlayerPosition {
            x: 2.5,
            y: 65.0,
            z: -3.5,
        };
        hub.record_player_position(alice, actual);
        assert_eq!(
            hub.participants()
                .unwrap()
                .into_iter()
                .find(|p| p.0 == alice)
                .unwrap()
                .1,
            actual
        );
        assert!(bob_rx.try_recv().is_err());
        // A later full broadcast still uses the current authoritative point.
        hub.move_player(alice, actual, 0.0, 0.0);
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x18);
    }

    #[test]
    fn out_of_view_players_spawn_on_entry_and_destroy_on_exit() {
        let hub = Hub::default();
        let (a, a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let far = PlayerPosition {
            x: 160.5,
            y: 65.0,
            z: 0.5,
        };
        let (_b, b_rx, previous) = hub.add("Bob".into(), "uuid-b".into(), far).unwrap();
        assert_eq!(previous.len(), 1); // globally listed, not spawned
        assert!(b_rx.try_recv().is_err());
        assert_eq!(a_rx.try_recv().unwrap().id, 0x38); // global player list
        assert!(a_rx.try_recv().is_err());
        hub.move_player(
            a,
            PlayerPosition {
                x: 161.5,
                y: 65.0,
                z: 0.5,
            },
            0.0,
            0.0,
        );
        assert_eq!(b_rx.try_recv().unwrap().id, 0x0c);
        assert_eq!(a_rx.try_recv().unwrap().id, 0x0c);
        hub.move_player(
            a,
            PlayerPosition {
                x: 162.5,
                y: 65.0,
                z: 0.5,
            },
            0.0,
            0.0,
        );
        assert_eq!(b_rx.try_recv().unwrap().id, 0x18);
        hub.move_player(a, PlayerPosition::default(), 0.0, 0.0);
        assert_eq!(b_rx.try_recv().unwrap().id, 0x13);
        assert_eq!(a_rx.try_recv().unwrap().id, 0x13);
        assert!(b_rx.try_recv().is_err());
    }

    #[test]
    fn next032_equipment_diffs_reach_only_visible_observers() {
        let hub = Hub::default();
        let (a, a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_b, b_rx, _) = hub
            .add("Bob".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        let (_c, c_rx, _) = hub
            .add(
                "Cass".into(),
                "uuid-c".into(),
                PlayerPosition {
                    x: 400.5,
                    y: 65.0,
                    z: 0.5,
                },
            )
            .unwrap();
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}
        while c_rx.try_recv().is_ok() {}
        let sword = Stack {
            id: 267,
            count: 1,
            damage: 3,
            nbt: None,
        };
        let helmet = Stack {
            id: 298,
            count: 1,
            damage: 0,
            nbt: None,
        };
        hub.set_equipment(a, [Some(sword), None, None, None, Some(helmet)]);
        // The owner's own stream receives nothing.
        assert!(a_rx.try_recv().is_err());
        // A visible observer gets 0x04 for exactly the two changed slots.
        let held = b_rx.try_recv().unwrap();
        assert_eq!(
            (held.id, &held.body[..4], &held.body[4..6], &held.body[6..8]),
            (
                0x04,
                a.to_be_bytes().as_slice(),
                0i16.to_be_bytes().as_slice(),
                267i16.to_be_bytes().as_slice()
            )
        );
        let head = b_rx.try_recv().unwrap();
        assert_eq!(
            (head.id, &head.body[4..6], &head.body[6..8]),
            (
                0x04,
                4i16.to_be_bytes().as_slice(),
                298i16.to_be_bytes().as_slice()
            )
        );
        assert!(b_rx.try_recv().is_err());
        // Out of view distance: no leak.
        assert!(c_rx.try_recv().is_err());
        // Re-publishing the identical snapshot is silent.
        hub.set_equipment(a, [Some(sword), None, None, None, Some(helmet)]);
        assert!(b_rx.try_recv().is_err());
        // Unequipping sends the empty Slot (-1).
        hub.set_equipment(a, [None; 5]);
        let cleared = b_rx.try_recv().unwrap();
        assert_eq!(
            (
                cleared.id,
                &cleared.body[4..6],
                &cleared.body[6..8],
                cleared.body.len()
            ),
            (
                0x04,
                0i16.to_be_bytes().as_slice(),
                (-1i16).to_be_bytes().as_slice(),
                8
            )
        );
    }

    #[test]
    fn next032_view_entry_replays_equipment_after_spawn() {
        let hub = Hub::default();
        let sword = Stack {
            id: 267,
            count: 1,
            damage: 0,
            nbt: None,
        };
        let (a, a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        hub.set_equipment(a, [Some(sword), None, None, None, None]);
        let far = PlayerPosition {
            x: 200.5,
            y: 65.0,
            z: 0.5,
        };
        let (_b, b_rx, previous) = hub.add("Bob".into(), "uuid-b".into(), far).unwrap();
        // The join snapshot carries Alice's tracked equipment even though
        // Bob cannot see (spawn) her yet.
        assert_eq!(previous[0].equipment[0], Some(sword));
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}
        hub.move_player(
            a,
            PlayerPosition {
                x: 201.5,
                y: 65.0,
                z: 0.5,
            },
            0.0,
            0.0,
        );
        // Bob observes the Spawn first and the equipment immediately after.
        assert_eq!(b_rx.try_recv().unwrap().id, 0x0c);
        let gear = b_rx.try_recv().unwrap();
        assert_eq!(
            (gear.id, &gear.body[..4], &gear.body[4..6], &gear.body[6..8]),
            (
                0x04,
                a.to_be_bytes().as_slice(),
                0i16.to_be_bytes().as_slice(),
                267i16.to_be_bytes().as_slice()
            )
        );
        assert!(b_rx.try_recv().is_err());
        // Alice observes Bob, who has no equipment: Spawn only.
        assert_eq!(a_rx.try_recv().unwrap().id, 0x0c);
        assert!(a_rx.try_recv().is_err());
    }

    #[test]
    fn next034_mount_diffs_reach_only_visible_observers() {
        let hub = Hub::default();
        let (a, a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_b, b_rx, _) = hub
            .add("Bob".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        let (_c, c_rx, _) = hub
            .add(
                "Cass".into(),
                "uuid-c".into(),
                PlayerPosition {
                    x: 400.5,
                    y: 65.0,
                    z: 0.5,
                },
            )
            .unwrap();
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}
        while c_rx.try_recv().is_ok() {}
        hub.set_mount(a, Some(900_001));
        // The owner's own stream receives nothing.
        assert!(a_rx.try_recv().is_err());
        // A visible observer gets exactly one Attach.
        let attach = b_rx.try_recv().unwrap();
        assert_eq!(
            (
                attach.id,
                &attach.body[..4],
                &attach.body[4..8],
                attach.body[8],
                attach.body.len()
            ),
            (
                0x1b,
                a.to_be_bytes().as_slice(),
                900_001i32.to_be_bytes().as_slice(),
                0,
                9
            )
        );
        assert!(b_rx.try_recv().is_err());
        // Out of view distance: no leak.
        assert!(c_rx.try_recv().is_err());
        // Re-publishing the identical ride is silent.
        hub.set_mount(a, Some(900_001));
        assert!(b_rx.try_recv().is_err());
        // Dismount sends the -1 detach.
        hub.set_mount(a, None);
        let detached = b_rx.try_recv().unwrap();
        assert_eq!(
            (detached.id, &detached.body[4..8]),
            (0x1b, (-1i32).to_be_bytes().as_slice())
        );
    }

    #[test]
    fn next034_view_entry_replays_mount_after_spawn() {
        let hub = Hub::default();
        let (a, a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        hub.set_mount(a, Some(900_002));
        let far = PlayerPosition {
            x: 200.5,
            y: 65.0,
            z: 0.5,
        };
        let (_b, b_rx, previous) = hub.add("Bob".into(), "uuid-b".into(), far).unwrap();
        // The join snapshot carries Alice's tracked ride even though Bob
        // cannot see (spawn) her yet.
        assert_eq!(previous[0].mount, Some(900_002));
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}
        hub.move_player(
            a,
            PlayerPosition {
                x: 201.5,
                y: 65.0,
                z: 0.5,
            },
            0.0,
            0.0,
        );
        // Bob observes the Spawn first and the Attach immediately after.
        assert_eq!(b_rx.try_recv().unwrap().id, 0x0c);
        let attach = b_rx.try_recv().unwrap();
        assert_eq!(
            (attach.id, &attach.body[..4], &attach.body[4..8]),
            (
                0x1b,
                a.to_be_bytes().as_slice(),
                900_002i32.to_be_bytes().as_slice()
            )
        );
        assert!(b_rx.try_recv().is_err());
        // Alice observes Bob, who is not mounted: Spawn only.
        assert_eq!(a_rx.try_recv().unwrap().id, 0x0c);
        assert!(a_rx.try_recv().is_err());
    }

    #[test]
    fn broadcast_except_leaves_sender_stream_for_ordered_direct_packets() {
        let hub = Hub::default();
        let (alice, alice_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_bob, bob_rx, _) = hub
            .add("Bob".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        while alice_rx.try_recv().is_ok() {}
        while bob_rx.try_recv().is_ok() {}

        hub.broadcast_except(
            alice,
            Event {
                id: 0x1b,
                body: vec![1],
            },
        );

        assert!(alice_rx.try_recv().is_err());
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x1b);
    }

    #[test]
    fn dimension_membership_isolates_entities_but_not_global_tab_list() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, alice_rx, _) = hub
            .add_in_dimension("Alice".into(), "uuid-a".into(), pos, Dimension::Overworld)
            .unwrap();
        let (bob, bob_rx, seen) = hub
            .add_in_dimension("Bob".into(), "uuid-b".into(), pos, Dimension::Nether)
            .unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].dimension, Dimension::Overworld);
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x38);
        assert!(alice_rx.try_recv().is_err());
        assert!(bob_rx.try_recv().is_err());
        assert_eq!(
            hub.positions_in_dimension(Dimension::Overworld)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            hub.participants_in_dimension(Dimension::Nether).unwrap()[0].0,
            bob
        );

        hub.broadcast_in_dimension_view(
            Dimension::Nether,
            pos,
            Event {
                id: 0x22,
                body: vec![1],
            },
        );
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x22);
        assert!(alice_rx.try_recv().is_err());

        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x0c);
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x0c);
        assert_eq!(
            hub.positions_in_dimension(Dimension::Overworld)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            hub.positions_in_dimension(Dimension::Nether).unwrap().len(),
            2
        );
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).is_err());
        assert!(hub
            .change_dimension(bob, Dimension::End, PlayerPosition { x: f64::NAN, ..pos })
            .is_err());
        assert_eq!(
            hub.positions_in_dimension(Dimension::Nether).unwrap().len(),
            2
        );
        hub.remove(alice);
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x13);
    }

    #[test]
    fn dimension_change_destroys_old_visible_peers_and_spawns_new_peers() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, alice_rx, _) = hub
            .add_in_dimension("Alice".into(), "a".into(), pos, Dimension::Overworld)
            .unwrap();
        let (_cara, cara_rx, _) = hub
            .add_in_dimension("Cara".into(), "c".into(), pos, Dimension::Overworld)
            .unwrap();
        // Clear Cara's initial spawn packet for Alice, and Alice's initial
        // tab-list + Cara entity packets.
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x38);
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x0c);
        let (_bob, bob_rx, _) = hub
            .add_in_dimension("Bob".into(), "b".into(), pos, Dimension::Nether)
            .unwrap();
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x38);
        assert_eq!(cara_rx.try_recv().unwrap().id, 0x38);
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        assert_eq!(cara_rx.try_recv().unwrap().id, 0x13);
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x13);
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x0c);
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x0c);
        assert!(cara_rx.try_recv().is_err());
        assert!(bob_rx.try_recv().is_err());

        hub.move_player(alice, PlayerPosition { x: 1.5, ..pos }, 0.0, 0.0);
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x18);
        assert!(cara_rx.try_recv().is_err());
        hub.remove(alice);
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x13);
        // The global player tab-list must still notify other dimensions.
        assert_eq!(bob_rx.try_recv().unwrap().id, 0x38);
        assert_eq!(cara_rx.try_recv().unwrap().id, 0x38);
        assert!(cara_rx.try_recv().is_err());
    }
    #[test]
    fn spawnpoint_mailbox_is_owned_by_overworld_target() {
        let hub = Hub::default();
        let (_, rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        hub.add_in_dimension(
            "NetherUser".into(),
            "uuid-n".into(),
            PlayerPosition::default(),
            Dimension::Nether,
        )
        .unwrap();
        let point = crate::spawnpoint::Spawnpoint::new(-15, 65, 20).unwrap();
        assert!(!hub.request_admin_spawnpoint("NotOnline", point).unwrap());
        assert!(hub.request_admin_spawnpoint("NetherUser", point).is_err());
        assert!(hub.request_admin_spawnpoint("aLiCe", point).unwrap());
        // The Nether player still appears in the global tab list.
        assert_eq!(rx.try_recv().unwrap().id, 0x38);
        let event = rx.try_recv().unwrap();
        assert_eq!(event.id, ADMIN_SPAWNPOINT_EVENT);
        assert_eq!(event.body.len(), 12);
        assert_eq!(&event.body[0..4], &(-15i32).to_be_bytes());
        assert_eq!(&event.body[4..8], &(65i32).to_be_bytes());
        assert_eq!(&event.body[8..12], &(20i32).to_be_bytes());
    }

    #[test]
    fn queue_overflow_marks_session_unhealthy_instead_of_silent_desync() {
        let hub = Hub::default();
        let (id, _rx, _) = hub
            .add("FullQueue".into(), "uuid".into(), PlayerPosition::default())
            .unwrap();
        for _ in 0..=QUEUE_CAPACITY {
            hub.broadcast(Event {
                id: 0x03,
                body: vec![],
            });
        }
        assert!(!hub.is_healthy(id));
    }

    /// NEXT-018 / #1001: one session stuck in chunk congestion must never
    /// delay notifications for the others. Fanout uses a non-blocking
    /// try_send per recipient and every session owns its FIFO mailbox, so
    /// a full queue only marks that recipient unhealthy — later
    /// notifications must still reach healthy observers immediately, in
    /// issue order, with the hub itself unaffected.
    #[test]
    fn next018_congested_session_never_delays_fanout_for_others() {
        let hub = Hub::default();
        let (slow_id, slow_rx, _) = hub
            .add(
                "SlowConsumer".into(),
                "uuid-slow".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let (healthy_id, healthy_rx, _) = hub
            .add(
                "Healthy".into(),
                "uuid-healthy".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        while slow_rx.try_recv().is_ok() {}
        while healthy_rx.try_recv().is_ok() {}

        // Fill both bounded queues to capacity, then let only the healthy
        // session drain — the slow one now sits exactly at its limit.
        for _ in 0..QUEUE_CAPACITY {
            hub.broadcast(Event {
                id: 0x21,
                body: vec![1],
            });
        }
        while healthy_rx.try_recv().is_ok() {}
        assert!(hub.is_healthy(slow_id));
        assert!(hub.is_healthy(healthy_id));
        // One more event: the slow queue overflows and only that recipient
        // is flagged; delivery to the healthy observer still succeeds.
        hub.broadcast(Event {
            id: 0x02,
            body: vec![0],
        });
        assert!(!hub.is_healthy(slow_id));
        assert!(hub.is_healthy(healthy_id));
        let overflow_event = healthy_rx
            .try_recv()
            .expect("the overflowing recipient must not block delivery");
        assert_eq!(overflow_event.id, 0x02);
        assert_eq!(overflow_event.body, vec![0]);

        // Notifications issued while the slow queue stays jammed must
        // arrive for the healthy observer immediately and in issue order.
        for seq in 0..3u8 {
            hub.broadcast(Event {
                id: 0x02,
                body: vec![seq],
            });
        }
        for seq in 0..3u8 {
            let event = healthy_rx
                .try_recv()
                .expect("notification must arrive while another session is congested");
            assert_eq!(event.id, 0x02);
            assert_eq!(event.body, vec![seq]);
        }
        // The congested session is flagged for an explicit disconnect —
        // never silently desynced, and never a blocker for anyone else.
        assert!(!hub.is_healthy(slow_id));
        assert!(hub.is_healthy(healthy_id));
    }
    /// NEXT-019 / #1002: when a session ends with events still queued in
    /// its mailbox, and the same name reconnects, none of the pre-existing
    /// (or offline-period) events may surface in the fresh session. The
    /// mailbox is session-owned, the EntityID is never reused, and fanout
    /// only targets ids present in the hub at issue time.
    #[test]
    fn next019_reconnected_session_never_receives_events_queued_for_the_old_one() {
        let hub = Hub::default();
        let (old_id, old_rx, _) = hub
            .add("Ghost".into(), "uuid-old".into(), PlayerPosition::default())
            .unwrap();
        while old_rx.try_recv().is_ok() {}
        // A notification is queued for the old session, then that session
        // ends with the event still unread inside its owned mailbox.
        hub.broadcast(Event {
            id: 0x02,
            body: vec![b'O'],
        });
        drop(old_rx);
        hub.remove(old_id);
        // Another broadcast issued while the name is offline.
        hub.broadcast(Event {
            id: 0x02,
            body: vec![b'X'],
        });

        let (new_id, new_rx, previous) = hub
            .add("Ghost".into(), "uuid-new".into(), PlayerPosition::default())
            .unwrap();
        assert_ne!(new_id, old_id, "the reconnect gets a fresh EntityID");
        assert!(previous.is_empty(), "no other peers exist");
        // Whatever the fresh mailbox holds (presence bookkeeping), the two
        // stale payloads can never be inside it.
        for _ in 0..32 {
            let Ok(event) = new_rx.try_recv() else { break };
            assert_ne!(event.body, vec![b'O'], "old session's queued event leaked");
            assert_ne!(event.body, vec![b'X'], "offline-period event leaked");
        }
    }

    #[test]
    fn next033_burn_metadata_for_a_departed_observer_is_never_replayed() {
        // A burning undead emits a periodic status(2)+health 0x1C stream. When
        // an observer's session ends mid-stream, the still-queued updates die
        // with that mailbox: the replacement session for the same name must
        // never replay them, and hub operations naming the departed entity ID
        // must stay inert (no resurrection, no delivery, no poison).
        let hub = Hub::default();
        let (observer, observer_rx, _) = hub
            .add(
                "Watcher".into(),
                "uuid-w1".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let (_owner, owner_rx, _) = hub
            .add(
                "Trampler".into(),
                "uuid-t".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        while observer_rx.try_recv().is_ok() {}
        while owner_rx.try_recv().is_ok() {}
        let burn = |health: f32| {
            let mut body = 900_001i32.to_be_bytes().to_vec();
            body.push((3 << 5) | 6);
            body.extend_from_slice(&health.to_be_bytes());
            body.push(0x7f);
            Event { id: 0x1c, body }
        };
        // One update is already queued when the observer's socket dies, and a
        // second lands in the detection window before Hub::remove runs. The
        // still-online owner consumes its legitimate live copies here.
        hub.broadcast(burn(17.0));
        hub.broadcast(burn(16.0));
        assert_eq!(owner_rx.try_recv().unwrap().id, 0x1c);
        assert_eq!(owner_rx.try_recv().unwrap().id, 0x1c);
        drop(observer_rx);
        hub.remove(observer);
        // Hub::remove's own presence cleanup (Destroy 0x13 + tab removal) is
        // legitimate; what must never reach anyone is burn metadata or gear
        // traffic attributed to the departed ID's queued stream.
        let mut presence_only = Vec::new();
        for _ in 0..8 {
            let Ok(event) = owner_rx.try_recv() else {
                break;
            };
            presence_only.push(event.id);
        }
        assert!(
            presence_only.iter().all(|id| *id != 0x1c && *id != 0x04),
            "departed observer's queued metadata leaked on removal: {presence_only:?}"
        );

        // Naming the departed ID afterwards is inert: no movement fanout and
        // no equipment tracking can revive it.
        hub.move_player(observer, PlayerPosition::default(), 0.0, 0.0);
        hub.set_equipment(
            observer,
            [
                Some(Stack {
                    id: 267,
                    count: 1,
                    damage: 0,
                    nbt: None,
                }),
                None,
                None,
                None,
                None,
            ],
        );
        assert!(owner_rx.try_recv().is_err(), "departed ID revived traffic");
        assert_eq!(
            hub.participants()
                .unwrap()
                .iter()
                .filter(|(id, _)| *id == observer)
                .count(),
            0,
            "departed session is still registered"
        );

        // The replacement session for the same name gets a fresh mailbox; the
        // two burn updates queued for the departed observer never appear.
        let (_new_id, new_rx, _) = hub
            .add(
                "Watcher".into(),
                "uuid-w2".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        for _ in 0..32 {
            let Ok(event) = new_rx.try_recv() else { break };
            assert_ne!(event.id, 0x1c, "stale burn metadata replayed");
        }
    }

    #[test]
    fn golden_protocol5_player_entity_bytes() {
        // Independently fixed Protocol 5 S0C, S13, S18 and S38 fixtures.
        let hub = Hub::default();
        let (id, _rx, _) = hub
            .add("A".into(), "u".into(), PlayerPosition::default())
            .unwrap();
        let peer = hub.0.lock().unwrap().players[&id].clone();
        assert_eq!(
            spawn(&peer).unwrap().body,
            [
                1, // entity id
                0, 2, 0, b'u', // UUID: varshort byte length + UTF-16BE
                0, 2, 0, b'A', // name
                0,    // properties
                0, 0, 0, 16, 0, 0, 8, 32, 0, 0, 0, 16, // fixed-point XYZ
                0, 0, 0, 0, 0x7f, // yaw, pitch, held item, metadata terminator
            ]
        );
        assert_eq!(destroy(id).body, [1, 0, 0, 0, 1]);
        assert_eq!(
            list_entry("A", true).unwrap().body,
            [0, 2, 0, b'A', 1, 0, 0]
        );
        assert_eq!(
            teleport(id, &PlayerPosition::default(), 90.0, 0.0).body,
            [0, 0, 0, 1, 0, 0, 0, 16, 0, 0, 8, 32, 0, 0, 0, 16, 64, 0]
        );
    }

    #[test]
    fn next040_entity_teleport_reports_actual_negative_z() {
        // NEXT-040: an S18 at a new position must carry the entity's actual
        // z coordinate, not a defaulted or dropped one. Vanilla 1.7.10
        // EntityTrackerEntry encodes each axis with floor(pos * 32.0); the
        // z axis is stored last (bytes 12..16) and is the axis this pin
        // focuses on. A negative fractional z also distinguishes floor from
        // the truncation-toward-zero cast, which is off by one whole
        // thirty-second unit for every negative coordinate.
        let position = PlayerPosition {
            x: 0.0,
            y: 64.0,
            z: -12.75,
        };
        let event = teleport(42, &position, 0.0, 0.0);
        assert_eq!(event.id, 0x18);
        let mut expected = Vec::with_capacity(18);
        expected.extend_from_slice(&42i32.to_be_bytes());
        expected.extend_from_slice(&0i32.to_be_bytes()); // x = 0.0 * 32
        expected.extend_from_slice(&(64 * 32i32).to_be_bytes()); // y = 64.0 * 32
        expected.extend_from_slice(&(-408i32).to_be_bytes()); // z = floor(-12.75 * 32)
        expected.extend_from_slice(&[0, 0]); // yaw, pitch
        assert_eq!(event.body, expected);
        assert_eq!(
            i32::from_be_bytes(event.body[12..16].try_into().unwrap()),
            -408,
            "z must be the actual floor(z * 32), never zero"
        );
    }

    #[test]
    fn next040_move_player_broadcast_carries_actual_z_to_observers() {
        // The hub broadcast is the only entity position channel in this
        // server (every move is an absolute S18): the observer must receive
        // the mover's real z, so a client that reconstructs position from
        // the packet alone lands at the true depth, not at the spawn z.
        let hub = Hub::default();
        let (mover_id, _mover_rx, _) = hub
            .add(
                "Mover".into(),
                "uuid-mover".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let (observer_id, observer_rx, _) = hub
            .add(
                "Observer".into(),
                "uuid-observer".into(),
                PlayerPosition {
                    x: 0.0,
                    y: 64.0,
                    z: -8.0,
                },
            )
            .unwrap();
        let destination = PlayerPosition {
            x: 3.5,
            y: 71.0,
            z: -12.75,
        };
        hub.move_player(mover_id, destination, 0.0, 0.0);
        let mut saw_teleport = false;
        while let Ok(event) = observer_rx.try_recv() {
            if event.id == 0x18 && event.body[..4] == mover_id.to_be_bytes() {
                saw_teleport = true;
                let z = i32::from_be_bytes(event.body[12..16].try_into().unwrap());
                assert_eq!(z, -408, "actual z in broadcast");
                assert_ne!(z, 0, "z must not default to zero");
            }
        }
        assert!(
            saw_teleport,
            "observer must receive the mover's S18 (observer id {observer_id})"
        );
    }

    #[test]
    fn protocol5_player_list_and_spawn() {
        let list = list_entry("RustTester", true).unwrap();
        assert_eq!(list.id, 0x38);
        // varshort byte length (20) + UTF-16BE "RustTester" + online + ping.
        assert_eq!(&list.body[0..2], &[0, 20]);
        assert_eq!(
            &list.body[2..22],
            b"\x00R\x00u\x00s\x00t\x00T\x00e\x00s\x00t\x00e\x00r"
        );
        assert_eq!(list.body[22..], [1, 0, 0]);
        let hub = Hub::default();
        let (id, _rx, _) = hub
            .add(
                "RustTester".to_string(),
                "00000000-0000-3000-8000-000000000000".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        assert_eq!(id, 1);
        assert_eq!(hub.count().unwrap(), 1);
        assert_eq!(spawn(&hub.0.lock().unwrap().players[&id]).unwrap().id, 0x0c);
        hub.remove(id);
        assert_eq!(hub.count().unwrap(), 0);
    }
    #[test]
    fn privileged_teleport_is_session_owned_and_rejects_invalid_inputs() {
        let hub = Hub::default();
        let (_id, rx, _) = hub
            .add("Alex".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let target = PlayerPosition {
            x: -15.5,
            y: 70.0,
            z: 19.25,
        };
        assert!(hub.request_admin_teleport("aLeX", target).unwrap());
        let event = rx.try_recv().unwrap();
        assert_eq!(event.id, ADMIN_TELEPORT_EVENT);
        assert_eq!(event.body.len(), 24);
        assert_eq!(
            f64::from_be_bytes(event.body[0..8].try_into().unwrap()),
            -15.5
        );
        assert!(hub.request_pearl_teleport("Alex", target).unwrap());
        let pearl = rx.try_recv().unwrap();
        assert_eq!(pearl.id, PEARL_TELEPORT_EVENT);
        assert_eq!(pearl.body, event.body);
        assert!(!hub.request_admin_teleport("not-online", target).unwrap());
        assert!(hub
            .request_admin_teleport(
                "Alex",
                PlayerPosition {
                    x: f64::NAN,
                    ..target
                }
            )
            .is_err());
    }
    #[test]
    fn duplicate_denied_case_insensitively() {
        let hub = Hub::default();
        let _ = hub
            .add(
                "RustTester".to_string(),
                "uid".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        assert!(matches!(
            hub.add("rusttester".into(), "uid".into(), PlayerPosition::default()),
            Err(JoinError::Duplicate)
        ));
    }
    #[test]
    fn add011_simultaneous_case_insensitive_logins_have_one_owner_and_one_presence() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        const CONTENDERS: usize = 12;
        let hub = Arc::new(Hub::default());
        let (observer_id, observer_rx, _) = hub
            .add(
                "Observer".into(),
                "observer-uuid".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let barrier = Arc::new(Barrier::new(CONTENDERS));
        let results = thread::scope(|scope| {
            let mut workers = Vec::new();
            for i in 0..CONTENDERS {
                let hub = Arc::clone(&hub);
                let barrier = Arc::clone(&barrier);
                workers.push(scope.spawn(move || {
                    barrier.wait();
                    let name = if i % 2 == 0 {
                        "RustTester"
                    } else {
                        "rusttester"
                    };
                    hub.add(
                        name.to_string(),
                        format!("session-uuid-{i}"),
                        PlayerPosition::default(),
                    )
                    .map(|(id, _rx, previous)| (id, previous.len()))
                }));
            }
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });

        let winners: Vec<_> = results
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .collect();
        assert_eq!(winners.len(), 1, "only one session can own the identity");
        assert_eq!(
            winners[0].1, 1,
            "only the observer existed before admission"
        );
        assert_eq!(hub.count().unwrap(), 2);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(JoinError::Duplicate)))
                .count(),
            CONTENDERS - 1
        );
        let owner = winners[0].0;
        assert_ne!(owner, observer_id);

        // The observer sees exactly one player-list addition and one entity
        // spawn, not a phantom admission by any losing connection.
        assert_eq!(observer_rx.try_recv().unwrap().id, 0x38);
        assert_eq!(observer_rx.try_recv().unwrap().id, 0x0c);
        assert!(observer_rx.try_recv().is_err());
        hub.remove(owner);
        assert_eq!(observer_rx.try_recv().unwrap().id, 0x13);
        assert_eq!(observer_rx.try_recv().unwrap().id, 0x38);
        assert!(observer_rx.try_recv().is_err());
        assert_eq!(hub.count().unwrap(), 1);
    }
    #[test]
    fn add012_stale_session_id_cannot_mutate_or_evict_a_rejoined_player() {
        let hub = Hub::default();
        let old_position = PlayerPosition {
            x: 1.5,
            y: 65.0,
            z: 2.5,
        };
        let (old_id, _old_rx, _) = hub
            .add("RustTester".into(), "uuid-old".into(), old_position)
            .unwrap();
        hub.remove(old_id);

        let current_position = PlayerPosition {
            x: 12.5,
            y: 67.0,
            z: -2.5,
        };
        let (current_id, _current_rx, _) = hub
            .add("rusttester".into(), "uuid-current".into(), current_position)
            .unwrap();
        assert!(current_id > old_id, "session IDs must never be reused");

        // Delayed old-session movement, removal and dimension updates may
        // arrive after a new connection takes over the username.
        hub.move_player(
            old_id,
            PlayerPosition {
                x: 999.5,
                y: 65.0,
                z: 999.5,
            },
            0.0,
            0.0,
        );
        assert!(!hub
            .change_dimension(old_id, Dimension::Nether, PlayerPosition::default(),)
            .unwrap());
        hub.remove(old_id);

        assert_eq!(hub.count().unwrap(), 1);
        assert_eq!(
            hub.player_position("RUSTTESTER").unwrap(),
            Some(current_position)
        );
        assert_eq!(
            hub.uuid_for_online_name("RUSTTESTER").unwrap(),
            Some("uuid-current".to_string())
        );
        assert!(hub.is_healthy(current_id));
    }
    #[test]
    fn reg128_five_rapid_rejoins_emit_exactly_one_spawn_and_destroy_each() {
        let hub = Hub::default();
        let (observer_id, observer_rx, _) = hub
            .add(
                "Observer".into(),
                "uuid-observer".into(),
                PlayerPosition::default(),
            )
            .unwrap();
        let mut stale_id = None;

        for attempt in 0..5 {
            let name = if attempt % 2 == 0 {
                "RustTester"
            } else {
                "rusttester"
            };
            let uuid = format!("session-{attempt}");
            let (id, _session_rx, previous) = hub
                .add(name.into(), uuid.clone(), PlayerPosition::default())
                .unwrap();
            assert_eq!(previous.len(), 1, "only the observer may remain");
            assert_eq!(previous[0].id, observer_id);
            if let Some(stale) = stale_id {
                assert!(
                    id > stale,
                    "a rejoined player must receive a fresh entity ID"
                );
                hub.remove(stale); // A delayed old-session teardown is a no-op.
            }
            assert_eq!(hub.uuid_for_online_name("RUSTTESTER").unwrap(), Some(uuid));
            assert!(matches!(
                hub.add(
                    "RUSTTESTER".into(),
                    "duplicate".into(),
                    PlayerPosition::default()
                ),
                Err(JoinError::Duplicate)
            ));

            let online = observer_rx.try_recv().unwrap();
            let spawned = observer_rx.try_recv().unwrap();
            assert_eq!(online.id, 0x38, "exactly one tab-list admission");
            assert_eq!(online.body, list_entry(name, true).unwrap().body);
            assert_eq!(spawned.id, 0x0c, "exactly one player entity spawn");
            let mut encoded = spawned.body.as_slice();
            assert_eq!(
                legacy_protocol::read_varint(&mut encoded).unwrap(),
                id as u32
            );
            assert!(
                observer_rx.try_recv().is_err(),
                "no phantom duplicate spawn"
            );
            assert_eq!(hub.count().unwrap(), 2);

            hub.remove(id);
            let destroyed = observer_rx.try_recv().unwrap();
            let offline = observer_rx.try_recv().unwrap();
            assert_eq!(destroyed.id, 0x13);
            assert_eq!(destroyed.body, destroy(id).body);
            assert_eq!(offline.id, 0x38);
            assert_eq!(offline.body, list_entry(name, false).unwrap().body);
            assert!(
                observer_rx.try_recv().is_err(),
                "no surviving ghost packets"
            );
            assert_eq!(hub.count().unwrap(), 1);
            assert_eq!(hub.player_position("RustTester").unwrap(), None);
            stale_id = Some(id);
        }
        assert_eq!(hub.names().unwrap(), vec!["Observer".to_owned()]);
    }

    /// NEXT-013 / #996: once a DestroyEntity for one id is queued, a later
    /// respawn of that same id must be queued after it in every observer's
    /// stream. Fanout happens under the hub lock and each session drains one
    /// FIFO channel, so a literal destroy-then-respawn pair must arrive in
    /// issue order for every observer (an inverted pair leaves one client
    /// holding a ghost entity or losing the respawn).
    #[test]
    fn next013_same_id_destroy_then_respawn_keeps_order_for_every_observer() {
        let hub = Hub::default();
        let (_a, a_rx, _) = hub
            .add("ObsA".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_b, b_rx, _) = hub
            .add("ObsB".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}

        hub.broadcast(destroy(77));
        hub.broadcast(Event {
            id: 0x0e,
            body: vec![77, 77, 77, 77],
        });

        for rx in [&a_rx, &b_rx] {
            let first = rx.try_recv().expect("destroy queued");
            assert_eq!(first.id, 0x13);
            assert_eq!(first.body, destroy(77).body);
            let second = rx.try_recv().expect("respawn queued");
            assert_eq!(second.id, 0x0e, "respawn must follow its DestroyEntity");
            assert_eq!(second.body, vec![77, 77, 77, 77]);
            assert!(rx.try_recv().is_err());
        }
    }

    /// NEXT-013 / #996: concurrent producers must not make two observers see
    /// two different global orders. Every fanout is atomic under the hub
    /// lock; if that ever regressed (e.g. iterating sessions outside the
    /// lock), observer A could see destroy(77) before respawn(77) while
    /// observer B saw the reverse — exactly the same-entity contradiction
    /// this pins out. Producer-local FIFO order (destroy before its own
    /// respawn, sequence numbers ascending) must also survive.
    #[test]
    fn next013_concurrent_producers_keep_one_agreed_order_in_every_stream() {
        use std::thread;
        const CYCLES: u8 = 60; // 2 producers * 2 events * 60 < QUEUE_CAPACITY
        let hub = Hub::default();
        let (_a, a_rx, _) = hub
            .add("ObsA".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (_b, b_rx, _) = hub
            .add("ObsB".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        while a_rx.try_recv().is_ok() {}
        while b_rx.try_recv().is_ok() {}

        thread::scope(|scope| {
            for producer in [1u8, 2u8] {
                let hub = &hub;
                scope.spawn(move || {
                    for seq in 0..CYCLES {
                        hub.broadcast(Event {
                            id: 0x13,
                            body: vec![producer, seq, 0, 0, 0, 77],
                        });
                        hub.broadcast(Event {
                            id: 0x0e,
                            body: vec![producer, seq, 0, 0, 0, 77],
                        });
                    }
                });
            }
        });

        let drain = |rx: &SessionEvents| -> Vec<(u32, Vec<u8>)> {
            let mut out = Vec::new();
            while let Ok(event) = rx.try_recv() {
                out.push((event.id, event.body));
            }
            out
        };
        let stream_a = drain(&a_rx);
        let stream_b = drain(&b_rx);
        assert_eq!(stream_a.len(), 4 * CYCLES as usize);
        assert_eq!(stream_b.len(), 4 * CYCLES as usize);
        assert_eq!(
            stream_a, stream_b,
            "two observers saw different global orders for the same entity notifications"
        );
        for producer in [1u8, 2u8] {
            let own: Vec<&(u32, Vec<u8>)> = stream_a
                .iter()
                .filter(|(_, body)| body[0] == producer)
                .collect();
            assert_eq!(own.len(), 2 * CYCLES as usize);
            for (index, (id, body)) in own.into_iter().enumerate() {
                assert_eq!(body[1], (index / 2) as u8, "producer sequence reordered");
                let expected_id = if index % 2 == 0 { 0x13 } else { 0x0e };
                assert_eq!(
                    *id, expected_id,
                    "destroy/respawn pair inverted for producer {producer}"
                );
            }
        }
    }

    #[test]
    fn movement_events_and_departure() {
        let hub = Hub::default();
        let (a, _a_rx, _) = hub
            .add("Alice".into(), "uuid-a".into(), PlayerPosition::default())
            .unwrap();
        let (b, b_rx, previous) = hub
            .add("Bob".into(), "uuid-b".into(), PlayerPosition::default())
            .unwrap();
        assert_eq!(previous.len(), 1);
        hub.move_player(
            a,
            PlayerPosition {
                x: 2.5,
                y: 65.0,
                z: 3.5,
            },
            90.0,
            0.0,
        );
        // A's move delivered to B.
        assert_eq!(b_rx.try_recv().unwrap().id, 0x18);
        hub.remove(a);
        assert_eq!(b_rx.try_recv().unwrap().id, 0x13);
        assert_eq!(b_rx.try_recv().unwrap().id, 0x38);
        hub.remove(b);
    }
    #[test]
    fn spatial_projectile_events_are_not_sent_to_distant_players() {
        let hub = Hub::default();
        let near = PlayerPosition::default();
        let far = PlayerPosition {
            x: 160.5,
            y: 65.0,
            z: 0.5,
        };
        let (_a, a_rx, _) = hub.add("Near".into(), "uuid-a".into(), near).unwrap();
        let (_b, b_rx, _) = hub.add("Far".into(), "uuid-b".into(), far).unwrap();
        // One global player list entry already exists for A; discard it.
        assert_eq!(a_rx.try_recv().unwrap().id, 0x38);
        assert!(a_rx.try_recv().is_err());
        assert!(b_rx.try_recv().is_err());

        hub.broadcast_in_view(
            near,
            Event {
                id: 0x0e,
                body: vec![1, 2, 3],
            },
        );
        assert_eq!(a_rx.try_recv().unwrap().body, [1, 2, 3]);
        assert!(b_rx.try_recv().is_err());

        // A distant explosion is visible only to B.
        hub.broadcast_in_view(
            far,
            Event {
                id: 0x27,
                body: vec![4, 5],
            },
        );
        assert_eq!(b_rx.try_recv().unwrap().body, [4, 5]);
        assert!(a_rx.try_recv().is_err());
        // Broadcast remains global for chat and world state.
        hub.broadcast(Event {
            id: 0x02,
            body: vec![],
        });
        assert_eq!(a_rx.try_recv().unwrap().id, 0x02);
        assert_eq!(b_rx.try_recv().unwrap().id, 0x02);
    }
    #[test]
    fn dispenser_arrow_damage_is_addressed_only_to_overworld_target() {
        let hub = Hub::default();
        let (alice, alice_rx, _) = hub
            .add_in_dimension(
                "Alice".into(),
                "uuid-a".into(),
                PlayerPosition::default(),
                Dimension::Overworld,
            )
            .unwrap();
        let (bob, bob_rx, _) = hub
            .add_in_dimension(
                "Bob".into(),
                "uuid-b".into(),
                PlayerPosition::default(),
                Dimension::Nether,
            )
            .unwrap();
        // Joining Bob generates a player-list entry for Alice.
        assert_eq!(alice_rx.try_recv().unwrap().id, 0x38);
        assert!(hub.request_dispenser_arrow_damage(alice).unwrap());
        assert_eq!(
            alice_rx.try_recv().unwrap().id,
            DISPENSER_ARROW_DAMAGE_EVENT
        );
        assert!(alice_rx.try_recv().is_err());
        assert!(!hub.request_dispenser_arrow_damage(bob).unwrap());
        assert!(!hub.request_dispenser_arrow_damage(999).unwrap());
        assert!(bob_rx.try_recv().is_err());
    }

    #[test]
    fn add015_queued_old_dimension_chunk_entity_and_block_packets_are_discarded() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, rx, _) = hub
            .add_in_dimension("Alice".into(), "uuid-a".into(), pos, Dimension::Overworld)
            .unwrap();

        // The outgoing mailbox is deliberately not consumed before the portal.
        for id in [0x21, 0x0c, 0x23, u32::MAX] {
            hub.broadcast_in_dimension(Dimension::Overworld, Event { id, body: vec![1] });
        }
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        for id in [0x21, 0x0c, 0x23] {
            hub.broadcast_in_dimension(Dimension::Nether, Event { id, body: vec![2] });
        }
        for id in [0x21, 0x0c, 0x23] {
            let packet = rx.try_recv().unwrap();
            assert_eq!(packet.id, id);
            assert_eq!(packet.body, [2]);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn add015_old_epoch_does_not_reappear_after_round_trip_to_same_dimension() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, rx, _) = hub.add("Alice".into(), "uuid-a".into(), pos).unwrap();
        hub.broadcast_in_dimension(
            Dimension::Overworld,
            Event {
                id: 0x23,
                body: vec![1],
            },
        );
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        hub.broadcast_in_dimension(
            Dimension::Nether,
            Event {
                id: 0x23,
                body: vec![2],
            },
        );
        assert!(hub
            .change_dimension(alice, Dimension::Overworld, pos)
            .unwrap());
        hub.broadcast_in_dimension(
            Dimension::Overworld,
            Event {
                id: 0x23,
                body: vec![3],
            },
        );
        assert_eq!(rx.try_recv().unwrap().body, [3]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn add015_global_chat_and_administrator_kick_survive_dimension_change() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, rx, _) = hub.add("Alice".into(), "uuid-a".into(), pos).unwrap();
        hub.broadcast(Event {
            id: 0x02,
            body: vec![42],
        });
        hub.broadcast_in_dimension(
            Dimension::Overworld,
            Event {
                id: 0x23,
                body: vec![1],
            },
        );
        assert!(hub.request_admin_kick("Alice", "Stop").unwrap());
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        assert_eq!(rx.try_recv().unwrap().body, [42]);
        assert_eq!(rx.try_recv().unwrap().id, ADMIN_KICK_EVENT);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn add015_old_projectile_damage_does_not_apply_in_new_dimension() {
        let hub = Hub::default();
        let pos = PlayerPosition::default();
        let (alice, rx, _) = hub.add("Alice".into(), "uuid-a".into(), pos).unwrap();
        assert!(hub.request_dispenser_arrow_damage(alice).unwrap());
        assert!(hub.change_dimension(alice, Dimension::Nether, pos).unwrap());
        assert!(rx.try_recv().is_err());
    }
}
