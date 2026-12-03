//! Server-originated 1.7.10 named sound effects (S2C packet 0x29).
//! The 1.7.10 client sends C08 and performs no local prediction, so the
//! audible placement "thunk" can only come from the server: vanilla plays
//! `Block.stepSound.getPlaceSound()` at the block centre through
//! `WorldServer.playSoundEffect`, delivered as a named sound to every
//! nearby session. Coordinates travel as block position * 8, volume is a
//! float (1.0 is the normal 16-block audible radius) and pitch is one
//! unsigned byte scaled by 63.
use legacy_protocol::write_string;
use std::io;

/// S2C PLAY id of the 1.7.10 named sound effect packet.
pub const NAMED_SOUND: u32 = 0x29;

/// 1.7.10 `getPlaceSound()` per material. Vanilla has no dedicated metal
/// step sound: Material.IRON reuses SoundType.STONE, so metal blocks land
/// on the stone default. Unknown blocks follow the same NORMAL default.
pub fn placement_sound(block_id: u16) -> &'static str {
    match block_id {
        // SoundType.GRASS: terrain surface and gourd/plant masses.
        2 | 3 | 60 | 86 | 103 | 175 => "dig.grass",
        // SoundType.SAND / GRAVEL.
        12 | 24 => "dig.sand",
        13 | 88 => "dig.gravel",
        // SoundType.GLASS (ice and glowstone share it with glass).
        20 | 79 | 89 => "dig.glass",
        // SoundType.CLOTH and SNOW / SLIME.
        35 | 171 | 355 => "dig.wool",
        78 => "dig.snow",
        165 => "dig.slime",
        // SoundType.WOOD: planks, logs and every wooden fixture, including
        // the zero-collision torches, signs, buttons and levers, the
        // wooden-base repeater and comparator, and the trap chest.
        5 | 17 | 25 | 47 | 50 | 54 | 58 | 63 | 65 | 68 | 69 | 75 | 76 | 84 | 85 | 93 | 107
        | 143 | 146 | 149 => "dig.wood",
        // SoundType.NORMAL: stone, ores, bricks, and all metal blocks.
        _ => "dig.stone",
    }
}

/// Deterministic placement pitch in vanilla's 0.8..=1.2 band, varied per
/// cell so repeated building does not thump identically. No RNG state is
/// introduced: the same cell always produces the same pitch.
pub fn placement_pitch(cell: (i32, i32, i32)) -> f32 {
    let (x, y, z) = cell;
    let hash = x
        .wrapping_mul(31)
        .wrapping_add(y.wrapping_mul(7))
        .wrapping_add(z.wrapping_mul(13));
    0.8 + (hash.rem_euclid(21) as f32) * 0.02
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
        let body = named_sound_body("dig.stone", 0.5, 64.5, 0.5, 1.0, 1.0).unwrap();
        // VarInt(9) + "dig.stone" + three Int32 (0, 516, 4) + f32 1.0 + byte 63.
        assert_eq!(body[0], 9);
        assert_eq!(&body[1..10], b"dig.stone");
        assert_eq!(&body[10..14], &[0, 0, 0, 4]); // 0.5*8 = 4.0
        assert_eq!(&body[14..18], &[0, 0, 2, 4]); // 64.5*8 = 516
        assert_eq!(&body[18..22], &[0, 0, 0, 4]);
        assert_eq!(&body[22..26], 1.0f32.to_be_bytes());
        assert_eq!(body[26], 63); // pitch 1.0 * 63
        assert_eq!(body.len(), 27);
    }

    #[test]
    fn rejects_non_finite_geometry() {
        assert!(named_sound_body("dig.stone", f64::NAN, 0.0, 0.0, 1.0, 1.0).is_err());
        assert!(named_sound_body("dig.stone", 0.0, 0.0, 0.0, f32::NAN, 1.0).is_err());
    }

    #[test]
    fn placement_materials_follow_1710_step_sounds() {
        assert_eq!(placement_sound(1), "dig.stone");
        assert_eq!(placement_sound(41), "dig.stone"); // gold block: metal reuses stone
        assert_eq!(placement_sound(5), "dig.wood");
        assert_eq!(placement_sound(54), "dig.wood"); // chest
        assert_eq!(placement_sound(20), "dig.glass");
        assert_eq!(placement_sound(12), "dig.sand");
        assert_eq!(placement_sound(13), "dig.gravel");
        assert_eq!(placement_sound(2), "dig.grass");
        assert_eq!(placement_sound(35), "dig.wool");
        assert_eq!(placement_sound(355), "dig.wool"); // bed
        assert_eq!(placement_sound(63), "dig.wood"); // sign post
        assert_eq!(placement_sound(50), "dig.wood"); // torch breaks wooden
        assert_eq!(placement_sound(93), "dig.wood"); // repeater wooden base
        assert_eq!(placement_sound(77), "dig.stone"); // stone button stays stone
    }

    #[test]
    fn placement_pitch_stays_in_the_vanilla_band_and_varies() {
        let mut saw_low = false;
        let mut saw_high = false;
        for z in 0..40 {
            let pitch = placement_pitch((12, 64, z));
            assert!((0.8..=1.2).contains(&pitch), "pitch {pitch} outside band");
            saw_low |= pitch < 0.85;
            saw_high |= pitch > 1.15;
        }
        assert!(saw_low && saw_high, "pitch must vary across cells");
    }
}
