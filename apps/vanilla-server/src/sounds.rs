//! Server-originated 1.7.10 named sound effects (S2C packet 0x29).
//! The 1.7.10 client sends C08 and performs no local prediction, so the
//! audible placement "thunk" can only come from the server: vanilla plays
//! `WorldServer.playSoundEffect(x + 0.5, y + 0.5, z + 0.5,
//! block.stepSound.getPlaceSound(),
//! (block.stepSound.getVolume() + 1.0F) / 2.0F,
//! block.stepSound.getPitch() * 0.8F)` and delivers it as a named sound to
//! every nearby session.
//!
//! The material set below is the authoritative 1.7.10 `SoundType` table, read
//! straight from the client classes: there are only ten break/place samples
//! (`dig.stone`, `dig.wood`, `dig.gravel`, `dig.sand`, `dig.grass`,
//! `dig.snow`, `dig.cloth`, the `glass`/`ladder`/`anvil` variants), each at
//! volume 1.0 and pitch 1.0 except slime (pitch 1.5) and anvil (volume 0.3).
//! Two names in particular do NOT exist in 1.7.10 and must never be sent:
//! `dig.wool` (cloth is `dig.cloth`) and `dig.slime`. Glass plays its soft
//! `step.stone` place sample, not the harsh `dig.glass` break sample.
use legacy_protocol::write_string;
use std::io;

/// S2C PLAY id of the 1.7.10 named sound effect packet.
pub const NAMED_SOUND: u32 = 0x29;

/// One 1.7.10 `SoundType`: the place-sample name plus the material's raw
/// volume and pitch, before the `(vol + 1) / 2` and `pitch * 0.8` scaling the
/// place call applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SoundType {
    place: &'static str,
    volume: f32,
    pitch: f32,
}

impl SoundType {
    const fn sample(place: &'static str, volume: f32, pitch: f32) -> Self {
        Self {
            place,
            volume,
            pitch,
        }
    }
}

/// `SoundType.STONE` and friends. Every material but slime and anvil is at
/// the default volume/pitch, so most placements land on pitch 0.8, volume 1.0.
const STONE: SoundType = SoundType::sample("dig.stone", 1.0, 1.0);
const WOOD: SoundType = SoundType::sample("dig.wood", 1.0, 1.0);
const GRAVEL: SoundType = SoundType::sample("dig.gravel", 1.0, 1.0);
const SAND: SoundType = SoundType::sample("dig.sand", 1.0, 1.0);
const GRASS: SoundType = SoundType::sample("dig.grass", 1.0, 1.0);
const SNOW: SoundType = SoundType::sample("dig.snow", 1.0, 1.0);
const CLOTH: SoundType = SoundType::sample("dig.cloth", 1.0, 1.0);
/// Glass place sample is `step.stone`; the `dig.glass` sample is break-only.
const GLASS: SoundType = SoundType::sample("step.stone", 1.0, 1.0);
/// Ladders break/place with `dig.wood` but step with `step.ladder`.
const LADDER: SoundType = SoundType::sample("dig.wood", 1.0, 1.0);
/// Anvils land with the dedicated `random.anvil_land` sample at low volume.
const ANVIL: SoundType = SoundType::sample("random.anvil_land", 0.3, 1.0);
/// Slime block reuses the stone sample at an elevated pitch.
const SLIME: SoundType = SoundType::sample("dig.stone", 1.0, 1.5);
/// 1.7.10 `soundTypePiston`: the stone sample at pitch 1.5. The jar's
/// redstone block (152) registration passes exactly this sound field.
const PISTON: SoundType = SoundType::sample("dig.stone", 1.0, 1.5);

/// The 1.7.10 `SoundType` for a block id. Unknown blocks fall back to the
/// stone default, matching vanilla's `Block.soundTypeStone` base assignment.
pub fn sound_type(block_id: u16) -> SoundType {
    match block_id {
        // SoundType.GRASS: terrain surfaces, foliage and soft plants.
        2 | 3 | 18 | 31 | 32 | 37 | 38 | 39 | 40 | 46 | 60 | 86 | 103 | 111 | 170 | 175 => GRASS,
        // SoundType.SAND.
        12 | 24 => SAND,
        // SoundType.GRAVEL.
        13 | 88 => GRAVEL,
        // SoundType.GLASS: glass, panes, ice and glowstone. The 1.7.10 jar
        // registers 102 and 160 with the same material sound field.
        20 | 102 | 79 | 160 | 174 | 89 => GLASS,
        // SoundType.CLOTH: wool, carpet and beds. There is no `dig.wool`.
        35 | 171 | 355 => CLOTH,
        // SoundType.SNOW: the layer and the full snow block.
        78 | 80 => SNOW,
        // SoundType.LADDER.
        65 => LADDER,
        // SoundType.ANVIL.
        145 => ANVIL,
        // SoundType.SLIME (slime block).
        165 => SLIME,
        // SoundType.WOOD: planks, logs and every wooden fixture, including
        // the zero-collision torches, signs, levers, the wooden button 143
        // (the 1.7.10 jar registers `aon`/wooden_button with the wood sound
        // field while `anx`/stone_button 77 keeps the stone default), the
        // wooden-base repeater and comparator, and the trap chest. The
        // wooden door is 71; 64 is the iron door (stone by default).
        5 | 17 | 25 | 47 | 50 | 53 | 54 | 58 | 63 | 68 | 69 | 71 | 72 | 75 | 76 | 84 | 85 | 93
        | 96 | 107 | 125 | 126 | 143 | 146 | 149 => WOOD,
        // soundTypePiston ("stone", volume 1.0, pitch 1.5): the redstone
        // block's registration passes the jar's pitch-elevated stone field.
        152 => PISTON,
        // SoundType.STONE: stone, ores, bricks, dirt-like, and all metals
        // (Material.IRON reuses SoundType.STONE in 1.7.10).
        _ => STONE,
    }
}

/// `getPlaceSound()` sample name for a block id.
pub fn placement_sound(block_id: u16) -> &'static str {
    sound_type(block_id).place
}

/// The `(getVolume() + 1.0F) / 2.0F` volume the 1.7.10 place call sends.
pub fn placement_volume(block_id: u16) -> f32 {
    (sound_type(block_id).volume + 1.0) / 2.0
}

/// The `getPitch() * 0.8F` pitch the 1.7.10 place call sends. This is fixed
/// per material, not random: variation comes from the client picking among
/// the `dig/<material>1..4` samples, never from server-side pitch jitter.
pub fn placement_pitch(block_id: u16) -> f32 {
    sound_type(block_id).pitch * 0.8
}

/// Encodes one named sound effect body: String name, Int x/y/z scaled by 8,
/// Float volume, Unsigned Byte pitch scaled by 63.
pub fn named_sound_body(
    name: &str,
    x: f64,
    y: f64,
    z: f64,
    volume: f32,
    pitch: f32,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(32);
    write_string(name, &mut body)?;
    for coordinate in [x, y, z] {
        if !coordinate.is_finite() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sound coordinate must be finite",
            ));
        }
        body.extend_from_slice(&((coordinate * 8.0).floor() as i32).to_be_bytes());
    }
    if !volume.is_finite() || !pitch.is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sound volume and pitch must be finite",
        ));
    }
    body.extend_from_slice(&volume.to_be_bytes());
    let pitch_byte = (pitch * 63.0).round().clamp(0.0, 255.0) as u8;
    body.push(pitch_byte);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_layout_matches_protocol_5_named_sound() {
        let body = named_sound_body("dig.stone", 0.5, 64.5, 0.5, 1.0, 0.8).unwrap();
        // VarShort(18) + UTF-16BE "dig.stone" + three Int32 (4, 516, 4) + f32 1.0 + byte 50.
        assert_eq!(&body[0..2], &[0, 18]);
        assert_eq!(
            &body[2..20],
            b"\x00d\x00i\x00g\x00.\x00s\x00t\x00o\x00n\x00e"
        );
        assert_eq!(&body[20..24], &[0, 0, 0, 4]); // 0.5*8 = 4.0
        assert_eq!(&body[24..28], &[0, 0, 2, 4]); // 64.5*8 = 516
        assert_eq!(&body[28..32], &[0, 0, 0, 4]);
        assert_eq!(&body[32..36], 1.0f32.to_be_bytes());
        assert_eq!(body[36], 50); // pitch 0.8 * 63
        assert_eq!(body.len(), 37);
    }

    #[test]
    fn rejects_non_finite_geometry() {
        assert!(named_sound_body("dig.stone", f64::NAN, 0.0, 0.0, 1.0, 0.8).is_err());
        assert!(named_sound_body("dig.stone", 0.0, 0.0, 0.0, f32::NAN, 0.8).is_err());
    }

    #[test]
    fn only_1710_sound_names_are_used() {
        // dig.wool and dig.slime do not exist in 1.7.10; sending them is silent.
        assert_eq!(placement_sound(35), "dig.cloth");
        assert_eq!(placement_sound(171), "dig.cloth");
        assert_eq!(placement_sound(355), "dig.cloth");
        for block in [35u16, 171, 355, 165, 20, 5, 1, 145] {
            let name = placement_sound(block);
            assert!(!name.contains("wool"), "{block} -> {name}");
            assert!(!name.contains("slime"), "{block} -> {name}");
        }
    }

    #[test]
    fn placement_materials_follow_1710_step_sounds() {
        assert_eq!(placement_sound(1), "dig.stone");
        assert_eq!(placement_sound(41), "dig.stone"); // gold block: metal reuses stone
        assert_eq!(placement_sound(5), "dig.wood");
        assert_eq!(placement_sound(54), "dig.wood"); // chest
        assert_eq!(placement_sound(85), "dig.wood"); // fence
                                                     // Glass plays its soft step.stone place sample, not the dig.glass break.
        assert_eq!(placement_sound(20), "step.stone");
        assert_eq!(placement_sound(102), "step.stone"); // glass pane
        assert_eq!(placement_sound(12), "dig.sand");
        assert_eq!(placement_sound(13), "dig.gravel");
        assert_eq!(placement_sound(2), "dig.grass");
        assert_eq!(placement_sound(63), "dig.wood"); // sign post
        assert_eq!(placement_sound(50), "dig.wood"); // torch is wooden
        assert_eq!(placement_sound(93), "dig.wood"); // repeater wooden base

        // The 1.7.10 jar registers `anx` (stone_button 77) with the stone
        // sound field and `aon` (wooden_button 143) with the wood field.
        assert_eq!(placement_sound(77), "dig.stone"); // stone button (jar anx)
        assert_eq!(placement_sound(143), "dig.wood"); // wooden button (jar aon)
        assert_eq!(placement_sound(160), "step.stone"); // stained glass pane
        assert_eq!(placement_sound(70), "dig.stone"); // stone pressure plate
        assert_eq!(placement_sound(65), "dig.wood"); // ladder
        assert_eq!(placement_sound(145), "random.anvil_land"); // anvil
    }

    #[test]
    fn placement_scaling_matches_the_vanilla_formula() {
        // Every ordinary material: volume (1.0 + 1)/2 = 1.0, pitch 1.0 * 0.8.
        for block in [1u16, 5, 20, 12, 13, 2, 35, 78, 65] {
            assert_eq!(placement_volume(block), 1.0, "block {block}");
            assert_eq!(placement_pitch(block), 0.8, "block {block}");
        }
        // Anvil: (0.3 + 1)/2 = 0.65, pitch 0.8.
        assert_eq!(placement_volume(145), 0.65);
        assert_eq!(placement_pitch(145), 0.8);
        // Slime block: default volume, elevated pitch 1.5 * 0.8 = 1.2.
        assert_eq!(placement_volume(165), 1.0);
        assert_eq!(placement_pitch(165), 1.2);
        // Redstone block uses the jar's pitch-elevated piston sound field.
        assert_eq!(placement_volume(152), 1.0);
        assert_eq!(placement_pitch(152), 1.2);
    }
}
