//! Server-owned command block (block 137) storage and Protocol 5 glue.
//!
//! A1/A3 scope: the GUI opens via S35 action 2 for a creative player with
//! verified operator level >= 2 (project policy; vanilla 1.7.10 checks only
//! the numeric permission level), the client saves through the `MC|AdvCdm`
//! plugin channel, and execution happens once per redstone rising edge in
//! the main tick loop. Chain and repeating command blocks are 1.8+ features
//! and out of scope for this 1.7.10 server; minecart command blocks (save
//! mode 1) are rejected with a visible message rather than silently dropped.
//!
//! Wire facts verified against the 2014 wiki.vg protocol-5 archive and the
//! 1.7.x `NetHandlerPlayServer` reference handler: the `MC|AdvCdm` payload
//! carries a mode byte, then mode-0 block coordinates as three big-endian
//! ints (or a mode-1 entity id), a `PacketBuffer` string written as u16
//! byte-length plus UTF-8, and one boolean. This is the `PacketBuffer`
//! string dialect, NOT the varshort/UTF-16 chat dialect, and the S35 tile
//! update carries gzip-compressed NBT behind a short length.
use crate::world::{self, World};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

pub type Position = (i32, i32, i32);

pub const COMMAND_BLOCK_ID: u16 = 137;
/// Vanilla 1.7.10 `PacketBuffer.readStringFromBuffer(32767)` gate.
pub const MAX_COMMAND_CHARS: usize = 32_767;
const MAX_BLOCKS: usize = 256;
const MAX_NAME_CHARS: usize = 64;
const MAX_OUTPUT_CHARS: usize = 4_096;
const MAX_BYTES: usize = 512 * 1024;
const VERSION: u8 = 1;

fn invalid(s: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, s)
}

fn key((x, y, z): Position) -> String {
    format!("{x},{y},{z}")
}
fn parse_key(k: &str) -> io::Result<Position> {
    let mut parts = k.split(',').map(str::parse::<i32>);
    let (Some(Ok(x)), Some(Ok(y)), Some(Ok(z)), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("invalid command block coordinates"));
    };
    let pos = (x, y, z);
    if !world::in_bounds(pos.0, pos.1, pos.2) {
        return Err(invalid("command block outside world bounds"));
    }
    Ok(pos)
}

fn default_name() -> String {
    DEFAULT_NAME.to_string()
}
const DEFAULT_NAME: &str = "@Commandblock";
fn default_track() -> bool {
    true
}

/// One stored command block using the vanilla 1.7.10 NBT key names so the
/// sidecar stays auditable against `CommandBlockLogic.writeToNBT`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandBlock {
    #[serde(rename = "Command", default)]
    pub command: String,
    #[serde(rename = "CustomName", default = "default_name")]
    pub name: String,
    #[serde(rename = "TrackOutput", default = "default_track")]
    pub track_output: bool,
    #[serde(rename = "SuccessCount", default)]
    pub success_count: i32,
    #[serde(
        rename = "LastOutput",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_output: Option<String>,
}

impl CommandBlock {
    fn validate(&self) -> io::Result<()> {
        if self.command.chars().count() > MAX_COMMAND_CHARS || self.command.contains('\u{0}') {
            return Err(invalid("command block command out of range"));
        }
        let name_len = self.name.chars().count();
        if name_len == 0 || name_len > MAX_NAME_CHARS || self.name.contains('\u{0}') {
            return Err(invalid("command block name out of range"));
        }
        if self
            .last_output
            .as_deref()
            .is_some_and(|text| text.chars().count() > MAX_OUTPUT_CHARS || text.contains('\u{0}'))
        {
            return Err(invalid("command block output too large"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandBlocks {
    version: u8,
    #[serde(default)]
    blocks: BTreeMap<String, CommandBlock>,
}

impl Default for CommandBlocks {
    fn default() -> Self {
        Self {
            version: VERSION,
            blocks: BTreeMap::new(),
        }
    }
}

impl CommandBlocks {
    pub fn location(world_path: &Path) -> PathBuf {
        world_path.with_extension("command-blocks.json")
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.blocks.len() > MAX_BLOCKS {
            return Err(invalid("invalid command block version or count"));
        }
        for (pos, block) in &self.blocks {
            parse_key(pos)?;
            block.validate()?;
        }
        Ok(())
    }

    pub fn encoded(&self) -> io::Result<Vec<u8>> {
        self.validate()?;
        let bytes =
            serde_json::to_vec(self).map_err(|_| invalid("command block encoding failed"))?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("command block save too large"));
        }
        Ok(bytes)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let meta = match fs::symlink_metadata(path) {
            Ok(v) => v,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if !meta.file_type().is_file() || meta.len() as usize > MAX_BYTES {
            return Err(invalid("invalid command block file metadata"));
        }
        let bytes = fs::read(path)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid("command block save too large"));
        }
        let value: Self = serde_json::from_slice(&bytes)
            .map_err(|_| invalid("malformed command block inventory"))?;
        value.validate()?;
        Ok(value)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = self.encoded()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("command-blocks.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, path)
    }

    pub fn command_block(&self, pos: Position) -> Option<CommandBlock> {
        self.blocks.get(&key(pos)).cloned()
    }

    /// Apply an `MC|AdvCdm` save. Vanilla `CommandBlockLogic.setCommand`
    /// resets the success count and clears the tracked output on every save.
    pub fn set_command(
        &mut self,
        pos: Position,
        command: &str,
        track_output: bool,
    ) -> io::Result<()> {
        if !world::in_bounds(pos.0, pos.1, pos.2) {
            return Err(invalid("command block outside world bounds"));
        }
        if command.chars().count() > MAX_COMMAND_CHARS || command.contains('\u{0}') {
            return Err(invalid("command too long"));
        }
        let position = key(pos);
        if !self.blocks.contains_key(&position) && self.blocks.len() >= MAX_BLOCKS {
            return Err(invalid("command block limit reached"));
        }
        let entry = self.blocks.entry(position).or_insert_with(|| CommandBlock {
            command: String::new(),
            name: default_name(),
            track_output: true,
            success_count: 0,
            last_output: None,
        });
        entry.command = command.to_string();
        entry.track_output = track_output;
        entry.success_count = 0;
        entry.last_output = None;
        self.validate()
    }

    pub fn remove(&mut self, pos: Position) -> bool {
        self.blocks.remove(&key(pos)).is_some()
    }

    pub fn positions(&self) -> Vec<Position> {
        self.blocks
            .keys()
            .filter_map(|k| parse_key(k).ok())
            .collect()
    }

    /// Vanilla `CommandBlockLogic.onCommandTriggered` increments the success
    /// count only on success; output tracking mirrors `setLastOutput`.
    pub fn record_execution(&mut self, pos: Position, success: bool, output: Option<&str>) {
        let Some(entry) = self.blocks.get_mut(&key(pos)) else {
            return;
        };
        if success {
            entry.success_count = entry.success_count.saturating_add(1);
        }
        entry.last_output = if entry.track_output {
            output.map(|text| {
                let clipped: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
                clipped
            })
        } else {
            None
        };
    }

    /// Drop entries whose block is no longer 137 (mined, setblock-replaced or
    /// explosion-removed). Returns the removed positions for logging.
    pub fn prune_missing(&mut self, world: &World) -> Vec<Position> {
        let stale: Vec<_> = self
            .positions()
            .into_iter()
            .filter(|&(x, y, z)| world.get(x, y, z) >> 4 != COMMAND_BLOCK_ID)
            .collect();
        for pos in &stale {
            self.remove(*pos);
        }
        stale
    }
}

/// The parsed `MC|AdvCdm` plugin-channel payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdvCdm {
    Block {
        position: Position,
        command: String,
        track_output: bool,
    },
    Minecart {
        entity_id: i32,
        command: String,
        track_output: bool,
    },
}

/// Parse the payload written by `GuiCommandBlock.updateCommandBlockLogic`:
/// mode byte, mode-0 coordinates as three BE ints (mode-1 entity id as one
/// BE int), a `PacketBuffer` string (u16 BE byte length + UTF-8) and a
/// trailing boolean. Anything else fails closed.
pub fn parse_advcdm(payload: &[u8]) -> io::Result<AdvCdm> {
    let mut read = payload;
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
        if bytes.len() < n {
            return Err(invalid("truncated MC|AdvCdm payload"));
        }
        let (head, tail) = bytes.split_at(n);
        *bytes = tail;
        Ok(head)
    }
    let mode = take(&mut read, 1)?[0];
    if mode > 1 {
        return Err(invalid("unsupported MC|AdvCdm mode"));
    }
    let position = if mode == 0 {
        let mut coords = [0i32; 3];
        for coord in &mut coords {
            *coord = i32::from_be_bytes(take(&mut read, 4)?.try_into().unwrap());
        }
        Some((coords[0], coords[1], coords[2]))
    } else {
        None
    };
    let entity_id = if mode == 1 {
        Some(i32::from_be_bytes(take(&mut read, 4)?.try_into().unwrap()))
    } else {
        None
    };
    let len = u16::from_be_bytes(take(&mut read, 2)?.try_into().unwrap()) as usize;
    let raw = take(&mut read, len)?;
    let command = std::str::from_utf8(raw)
        .map_err(|_| invalid("MC|AdvCdm command is not valid UTF-8"))?
        .to_string();
    if command.chars().count() > MAX_COMMAND_CHARS {
        return Err(invalid("MC|AdvCdm command too long"));
    }
    let track_output = take(&mut read, 1)?[0] != 0;
    if !read.is_empty() {
        return Err(invalid("oversized MC|AdvCdm payload"));
    }
    Ok(match (position, entity_id) {
        (Some(position), _) => AdvCdm::Block {
            position,
            command,
            track_output,
        },
        (None, Some(entity_id)) => AdvCdm::Minecart {
            entity_id,
            command,
            track_output,
        },
        (None, None) => return Err(invalid("MC|AdvCdm target missing")),
    })
}

/// S35 Update Tile Entity action 2: opens `GuiCommandBlock` on a creative
/// 1.7.10 client, which reads Command/CustomName/TrackOutput from NBT.
/// `LastOutput` is intentionally absent: the vanilla client GUI ignores it.
pub fn gui_packet(pos: Position, block: Option<&CommandBlock>) -> io::Result<Vec<u8>> {
    use flate2::{write::GzEncoder, Compression};
    #[derive(Serialize)]
    struct CdmNbt<'a> {
        id: &'a str,
        x: i32,
        y: i32,
        z: i32,
        #[serde(rename = "Command")]
        command: &'a str,
        #[serde(rename = "SuccessCount")]
        success_count: i32,
        #[serde(rename = "CustomName")]
        custom_name: &'a str,
        #[serde(rename = "TrackOutput")]
        track_output: bool,
    }
    if !world::in_bounds(pos.0, pos.1, pos.2) {
        return Err(invalid("command block outside world bounds"));
    }
    let (command, name, success, track) = block.map_or(("", DEFAULT_NAME, 0, true), |b| {
        (
            b.command.as_str(),
            b.name.as_str(),
            b.success_count,
            b.track_output,
        )
    });
    let nbt = fastnbt::to_bytes(&CdmNbt {
        id: "CommandBlock",
        x: pos.0,
        y: pos.1,
        z: pos.2,
        command,
        success_count: success,
        custom_name: name,
        track_output: track,
    })
    .map_err(|_| invalid("invalid command block NBT"))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&nbt)?;
    let gzip = encoder.finish()?;
    if gzip.len() > i16::MAX as usize {
        return Err(invalid("oversized command block NBT"));
    }
    // Body only (the caller prepends the 0x35 packet id): BE Int x,
    // Short y, Int z, UByte action=2, Short length, gzip'd NBT.
    let mut body = Vec::new();
    body.extend_from_slice(&pos.0.to_be_bytes());
    body.extend_from_slice(&(pos.1 as i16).to_be_bytes());
    body.extend_from_slice(&pos.2.to_be_bytes());
    body.push(2);
    body.extend_from_slice(&(gzip.len() as i16).to_be_bytes());
    body.extend_from_slice(&gzip);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("ir-cmdblock-{}-{name}.irw", std::process::id()));
        path
    }

    #[test]
    fn store_round_trips_with_vanilla_key_names() {
        let path = temp_path("roundtrip");
        let _ = fs::remove_file(&path);
        let mut store = CommandBlocks::default();
        store
            .set_command((10, 64, -3), "give @p stone 1", false)
            .unwrap();
        store.save(&path).unwrap();
        let loaded = CommandBlocks::load(&path).unwrap();
        let entry = loaded.command_block((10, 64, -3)).unwrap();
        assert_eq!(entry.command, "give @p stone 1");
        assert!(!entry.track_output);
        assert_eq!(entry.name, "@Commandblock");
        let raw = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        assert!(raw.contains("\"Command\""));
        assert!(raw.contains("\"TrackOutput\""));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn set_command_resets_success_state_like_vanilla() {
        let mut store = CommandBlocks::default();
        store.set_command((0, 64, 0), "time set 0", true).unwrap();
        store.record_execution((0, 64, 0), true, Some("Done"));
        assert_eq!(store.command_block((0, 64, 0)).unwrap().success_count, 1);
        store
            .set_command((0, 64, 0), "time set 6000", true)
            .unwrap();
        let entry = store.command_block((0, 64, 0)).unwrap();
        assert_eq!(entry.success_count, 0);
        assert_eq!(entry.last_output, None);
    }

    #[test]
    fn tracking_gates_recorded_output() {
        let mut store = CommandBlocks::default();
        store.set_command((0, 64, 0), "say hi", false).unwrap();
        store.record_execution((0, 64, 0), true, Some("[@Commandblock] hi"));
        let entry = store.command_block((0, 64, 0)).unwrap();
        assert_eq!(entry.last_output, None);
        assert_eq!(entry.success_count, 1);
    }

    #[test]
    fn oversized_command_is_rejected() {
        let mut store = CommandBlocks::default();
        let long = "x".repeat(MAX_COMMAND_CHARS + 1);
        assert!(store.set_command((0, 64, 0), &long, true).is_err());
        assert!(store.is_empty());
    }

    #[test]
    fn malformed_sidecar_is_rejected() {
        let path = temp_path("malformed");
        fs::write(
            &path,
            b"{\"version\":1,\"blocks\":{\"bogus\":{\"Command\":\"\"}}}",
        )
        .unwrap();
        assert!(CommandBlocks::load(&path).is_err());
        fs::remove_file(&path).ok();
    }

    #[test]
    fn prune_drops_entries_without_the_block() {
        let mut world = World::new();
        let mut store = CommandBlocks::default();
        store.set_command((4, 70, 4), "list", true).unwrap();
        assert_eq!(store.prune_missing(&world), vec![(4, 70, 4)]);
        world
            .import_block(4, 70, 4, (COMMAND_BLOCK_ID << 4) | 1)
            .unwrap();
        store.set_command((4, 70, 4), "list", true).unwrap();
        assert!(store.prune_missing(&world).is_empty());
    }

    #[test]
    fn advcdm_block_payload_parses() {
        let mut payload = vec![0u8];
        payload.extend_from_slice(&10i32.to_be_bytes());
        payload.extend_from_slice(&(-4i32).to_be_bytes());
        payload.extend_from_slice(&7i32.to_be_bytes());
        let command = "give @p diamond 64";
        payload.extend_from_slice(&(command.len() as u16).to_be_bytes());
        payload.extend_from_slice(command.as_bytes());
        payload.push(1);
        assert_eq!(
            parse_advcdm(&payload).unwrap(),
            AdvCdm::Block {
                position: (10, -4, 7),
                command: command.to_string(),
                track_output: true,
            }
        );
    }

    #[test]
    fn advcdm_rejects_truncation_bad_utf8_and_modes() {
        // Mode 2 (chain block condition) does not exist in 1.7.10.
        assert!(parse_advcdm(&[2, 0, 0, 0, 1]).is_err());
        // String length longer than the remainder.
        let mut payload = vec![0u8];
        payload.extend_from_slice(&[0; 12]);
        payload.extend_from_slice(&200u16.to_be_bytes());
        payload.extend_from_slice(b"hi");
        assert!(parse_advcdm(&payload).is_err());
        // Invalid UTF-8 in the command bytes.
        let mut payload = vec![0u8];
        payload.extend_from_slice(&[0; 12]);
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&[0xff, 0xfe]);
        payload.push(0);
        assert!(parse_advcdm(&payload).is_err());
    }

    #[test]
    fn advcdm_minecart_mode_is_distinguished() {
        let mut payload = vec![1u8];
        payload.extend_from_slice(&99i32.to_be_bytes());
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.push(0);
        assert_eq!(
            parse_advcdm(&payload).unwrap(),
            AdvCdm::Minecart {
                entity_id: 99,
                command: String::new(),
                track_output: false,
            }
        );
    }

    #[test]
    fn gui_packet_uses_s35_action_two_layout() {
        use flate2::read::GzDecoder;
        let mut store = CommandBlocks::default();
        store.set_command((10, 64, -3), "time set 0", true).unwrap();
        let entry = store.command_block((10, 64, -3)).unwrap();
        let body = gui_packet((10, 64, -3), Some(&entry)).unwrap();
        assert_eq!(&body[0..4], &10i32.to_be_bytes());
        assert_eq!(&body[4..6], &64i16.to_be_bytes());
        assert_eq!(&body[6..10], &(-3i32).to_be_bytes());
        assert_eq!(body[10], 2);
        let len = i16::from_be_bytes(body[11..13].try_into().unwrap()) as usize;
        assert_eq!(len, body.len() - 13);
        let mut decoder = GzDecoder::new(&body[13..]);
        let mut nbt = Vec::new();
        std::io::Read::read_to_end(&mut decoder, &mut nbt).unwrap();
        let value: fastnbt::Value = fastnbt::from_bytes(&nbt).unwrap();
        let fastnbt::Value::Compound(fields) = value else {
            panic!("root must be a compound");
        };
        let get = |name: &str| fields.get(name).expect("vanilla NBT key");
        assert!(matches!(get("id"), fastnbt::Value::String(s) if s == "CommandBlock"));
        assert!(matches!(get("Command"), fastnbt::Value::String(s) if s == "time set 0"));
        assert!(matches!(get("CustomName"), fastnbt::Value::String(s) if s == "@Commandblock"));
        assert!(matches!(get("TrackOutput"), fastnbt::Value::Byte(1)));
        assert!(matches!(get("SuccessCount"), fastnbt::Value::Int(0)));
        // The vanilla client never reads LastOutput; it must stay off the wire.
        assert!(!fields.contains_key("LastOutput"));
    }
}
