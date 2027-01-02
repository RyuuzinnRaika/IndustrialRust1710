//! Java Edition 1.7.10 noise generator foundation, ported bit-exactly from
//! the official dedicated-server jar and verified against jar-produced
//! golden vectors (`noise_goldens_1710.txt`, raw IEEE-754 bits).
//!
//! Jar class traceability (obfuscated -> this module):
//!   awk `NoiseGeneratorOctaves`  -> [`NotchOctaves`]  (3D octaves of Notch noise)
//!   awj `NoiseGenerator`         -> [`PerlinNoise`]   (512-entry perm, 16 grad tables)
//!   awl `NoiseGeneratorOctaves2` -> [`SimplexOctaves`] (populate API, 0.55 falloff)
//!   awo `NoiseGeneratorSimplex`  -> [`SimplexNoise`]  (2D simplex with perm)
//!
//! Like [`super::genlayer`], this is intentionally NOT wired into the IRW4
//! generator: existing IRW1-IRW4 worlds must keep generating identically.
//! A future versioned generator opts into these primitives.
//!
//! All float arithmetic mirrors the JVM op order (IEEE-754 double ops, no
//! fused multiply-add), including the jar's quirks:
//!  * `NoiseGeneratorSimplex` floor is `d > 0 ? (int)d : (int)d - 1`
//!    (so exactly 0.0 floors to -1);
//!  * the flat `ySize == 1` Notch path uses the 2D gradient at one corner and
//!    the 3D gradient with y = 0.0 at the others;
//!  * octaves wrap X/Z origins through a long modulo 16_777_216;
//!  * the legacy 8-argument 2D entry hard-codes y origin 10, ySize 1 and
//!    ignores its third scale argument.

const MASK_48: u64 = (1 << 48) - 1;
const LCG_MULTIPLIER: u64 = 0x0005_DEEC_E66D;
const LCG_ADDEND: u64 = 0xB;

/// Exact `java.util.Random` LCG (`nextDouble`, power-of-two and rejection
/// `nextInt(bound)` paths included). Independent from [`super::genlayer`]'s
/// GenLayer-local nonlinear RNG.
#[derive(Clone, Copy, Debug)]
pub struct JavaRandom {
    state: u64,
}

impl JavaRandom {
    /// `new java.util.Random(seed)`.
    pub fn new(seed: i64) -> Self {
        Self {
            state: ((seed as u64) ^ LCG_MULTIPLIER) & MASK_48,
        }
    }

    /// `Random.next(int bits)`.
    fn next(&mut self, bits: u32) -> i32 {
        self.state = self
            .state
            .wrapping_mul(LCG_MULTIPLIER)
            .wrapping_add(LCG_ADDEND)
            & MASK_48;
        (self.state >> (48 - bits)) as i32
    }

    /// `Random.nextInt()` (full 32 bits, signed).
    pub fn next_int(&mut self) -> i32 {
        self.next(32)
    }

    /// `Random.nextInt(bound)` exactly as JDK 21 implements it: power-of-two
    /// shortcut, otherwise the rejection loop
    /// `for (int u = r; u - (r = u % bound) + m < 0; u = next(31));`.
    pub fn next_int_bounded(&mut self, bound: i32) -> i32 {
        assert!(bound > 0, "Java bound must be positive");
        let m = bound - 1;
        let mut r = self.next(31);
        if bound & m == 0 {
            return ((bound as i64 * i64::from(r)) >> 31) as i32;
        }
        let mut u = r;
        loop {
            r = u % bound;
            if u.wrapping_sub(r).wrapping_add(m) >= 0 {
                return r;
            }
            u = self.next(31);
        }
    }

    /// `Random.nextDouble()`: `((next(26) << 27) + next(27)) * 2^-53`.
    pub fn next_double(&mut self) -> f64 {
        (f64::from(self.next(26)) * 134_217_728.0 + f64::from(self.next(27)))
            / ((1u64 << 53) as f64)
    }

    /// `Random.nextBoolean()`: a single `next(1)` bit.
    pub fn next_boolean(&mut self) -> bool {
        self.next(1) != 0
    }

    /// `Random.nextFloat()`: `next(24) * 2^-24`. The division by `1<<24` and
    /// this reciprocal multiply are both exact, so the two spellings of the
    /// JDK implementation agree bit for bit.
    pub fn next_float(&mut self) -> f32 {
        (self.next(24) as f32) * (1.0f32 / (1 << 24) as f32)
    }

    /// `Random.nextLong()`: `((long) next(32) << 32) + next(32)`, the low
    /// half sign-extended.
    pub fn next_long(&mut self) -> i64 {
        let hi = i64::from(self.next(32)) << 32;
        let lo = i64::from(self.next(32));
        hi.wrapping_add(lo)
    }
}

/// `qh.d(double)`: floor toward negative infinity as a `long` (saturating
/// cast, matching Java `(long)d2l` at the extremes).
fn floor_long(value: f64) -> i64 {
    let mut result = value as i64;
    if (result as f64) > value {
        result = result.wrapping_sub(1);
    }
    result
}

/// Notch `NoiseGenerator` fill floor: `(int)d2i` then one decrement when the
/// cast rounded upward.
fn floor_int(value: f64) -> i32 {
    let mut result = value as i32;
    if (result as f64) > value {
        result = result.wrapping_sub(1);
    }
    result
}

/// `NoiseGeneratorSimplex` floor: `d > 0 ? (int)d : (int)d - 1`. Note this
/// floors exact zero to -1, exactly as the jar does.
fn floor_simplex_int(value: f64) -> i32 {
    if value > 0.0 {
        value as i32
    } else {
        (value as i32).wrapping_sub(1)
    }
}

fn sqrt3() -> f64 {
    3.0f64.sqrt()
}

/// Simplex skew factor `0.5 * (sqrt(3) - 1)` (jar constant `a`, field `g`).
fn simplex_skew() -> f64 {
    0.5 * (sqrt3() - 1.0)
}

/// Simplex unskew factor `(3 - sqrt(3)) / 6` (jar field `h`).
fn simplex_unskew() -> f64 {
    (3.0 - sqrt3()) / 6.0
}

// Jar `awj` static tables e/f/g (3D gradients) and h/i (2D gradients).
const GRAD_X: [f64; 16] = [
    1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -1.0, 0.0,
];
const GRAD_Y: [f64; 16] = [
    1.0, 1.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0,
];
const GRAD_Z: [f64; 16] = [
    0.0, 0.0, 0.0, 0.0, 1.0, 1.0, -1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 0.0, 1.0, 0.0, -1.0,
];

/// `awo.e`: the twelve simplex gradient vectors.
const SIMPLEX_GRAD: [[i32; 3]; 12] = [
    [1, 1, 0],
    [-1, 1, 0],
    [1, -1, 0],
    [-1, -1, 0],
    [1, 0, 1],
    [-1, 0, 1],
    [1, 0, -1],
    [-1, 0, -1],
    [0, 1, 1],
    [0, -1, 1],
    [0, 1, -1],
    [0, -1, -1],
];

/// Per-octave Notch 3D noise (jar `awj`): permutation table plus the three
/// constructor-consumed offsets, and the fill routines used by
/// [`NotchOctaves`].
#[derive(Clone, Debug)]
pub struct PerlinNoise {
    perm: Vec<i32>,
    offset_x: f64,
    offset_y: f64,
    offset_z: f64,
}

impl PerlinNoise {
    /// Consumes three `nextDouble()` calls (offsets * 256.0) and 256
    /// `nextInt(256 - i)` draws from the shared RNG, exactly as the jar.
    pub fn new(rand: &mut JavaRandom) -> Self {
        let offset_x = rand.next_double() * 256.0;
        let offset_y = rand.next_double() * 256.0;
        let offset_z = rand.next_double() * 256.0;
        let mut perm = vec![0i32; 512];
        for (index, slot) in perm.iter_mut().enumerate().take(256) {
            *slot = index as i32;
        }
        for i in 0..256 {
            let j = (rand.next_int_bounded(256 - i as i32) + i as i32) as usize;
            perm.swap(i, j);
            perm[i + 256] = perm[i];
        }
        Self {
            perm,
            offset_x,
            offset_y,
            offset_z,
        }
    }

    /// `awj.b(DDD)`: `a + t * (b - a)` in jar operand order.
    fn lerp(t: f64, a: f64, b: f64) -> f64 {
        a + t * (b - a)
    }

    /// `awj.a(IDD)`: 2D gradient from the `h`/`i` tables.
    fn grad2(hash: i32, x: f64, y: f64) -> f64 {
        let h = (hash & 15) as usize;
        GRAD_X[h] * x + GRAD_Z[h] * y
    }

    /// `awj.a(IDDD)`: 3D gradient from the `e`/`f`/`g` tables.
    fn grad3(hash: i32, x: f64, y: f64, z: f64) -> f64 {
        let h = (hash & 15) as usize;
        GRAD_X[h] * x + GRAD_Y[h] * y + GRAD_Z[h] * z
    }

    /// `6t^5 - 15t^4 + 10t^3` evaluated exactly as the jar does.
    fn fade(t: f64) -> f64 {
        t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
    }

    /// `awj.a(double[], ...)`: accumulate one octave of lattice noise into
    /// `noise` (which must hold at least `x_size * y_size * z_size` values),
    /// divided by `amplitude`, in the jar's exact loop order (X, then Z, then
    /// Y with the corner cache reused while the Y hash repeats).
    #[allow(clippy::too_many_arguments)] // jar `awj.a` API mirror
    pub fn fill(
        &self,
        noise: &mut [f64],
        x: f64,
        y: f64,
        z: f64,
        x_size: usize,
        y_size: usize,
        z_size: usize,
        x_scale: f64,
        y_scale: f64,
        z_scale: f64,
        amplitude: f64,
    ) {
        assert!(noise.len() >= x_size * y_size * z_size);
        let inv = 1.0 / amplitude;
        let mut index = 0usize;
        if y_size == 1 {
            for xi in 0..x_size {
                let mut fx = x + xi as f64 * x_scale + self.offset_x;
                let x_floor = floor_int(fx);
                fx -= x_floor as f64;
                let x_hash = x_floor & 255;
                let fade_x = Self::fade(fx);
                for zi in 0..z_size {
                    let mut fz = z + zi as f64 * z_scale + self.offset_z;
                    let z_floor = floor_int(fz);
                    fz -= z_floor as f64;
                    let z_hash = z_floor & 255;
                    let fade_z = Self::fade(fz);
                    let v19 = self.perm[x_hash as usize];
                    let v20 = self.perm[v19 as usize] + z_hash;
                    let v21 = self.perm[x_hash as usize + 1];
                    let v22 = self.perm[v21 as usize] + z_hash;
                    let n0 = Self::lerp(
                        fade_x,
                        Self::grad2(self.perm[v20 as usize], fx, fz),
                        Self::grad3(self.perm[v22 as usize], fx - 1.0, 0.0, fz),
                    );
                    let n1 = Self::lerp(
                        fade_x,
                        Self::grad3(self.perm[v20 as usize + 1], fx, 0.0, fz - 1.0),
                        Self::grad3(self.perm[v22 as usize + 1], fx - 1.0, 0.0, fz - 1.0),
                    );
                    noise[index] += Self::lerp(fade_z, n0, n1) * inv;
                    index += 1;
                }
            }
            return;
        }
        let mut cached_hash = -1i32;
        let mut c000 = 0.0f64;
        let mut c100 = 0.0f64;
        let mut c001 = 0.0f64;
        let mut c101 = 0.0f64;
        for xi in 0..x_size {
            let mut fx = x + xi as f64 * x_scale + self.offset_x;
            let x_floor = floor_int(fx);
            fx -= x_floor as f64;
            let x_hash = x_floor & 255;
            let fade_x = Self::fade(fx);
            for zi in 0..z_size {
                let mut fz = z + zi as f64 * z_scale + self.offset_z;
                let z_floor = floor_int(fz);
                fz -= z_floor as f64;
                let z_hash = z_floor & 255;
                let fade_z = Self::fade(fz);
                for yi in 0..y_size {
                    let mut fy = y + yi as f64 * y_scale + self.offset_y;
                    let y_floor = floor_int(fy);
                    fy -= y_floor as f64;
                    let y_hash = y_floor & 255;
                    let fade_y = Self::fade(fy);
                    if yi != 0 && y_hash == cached_hash {
                        // Reuse the four corner pairs computed for the
                        // previous Y step within this X/Z column.
                    } else {
                        cached_hash = y_hash;
                        let v23 = self.perm[x_hash as usize] + y_hash;
                        let v24 = self.perm[v23 as usize] + z_hash;
                        let v25 = self.perm[v23 as usize + 1] + z_hash;
                        let v26 = self.perm[x_hash as usize + 1] + y_hash;
                        let v27 = self.perm[v26 as usize] + z_hash;
                        let v28 = self.perm[v26 as usize + 1] + z_hash;
                        c000 = Self::lerp(
                            fade_x,
                            Self::grad3(self.perm[v24 as usize], fx, fy, fz),
                            Self::grad3(self.perm[v27 as usize], fx - 1.0, fy, fz),
                        );
                        c100 = Self::lerp(
                            fade_x,
                            Self::grad3(self.perm[v25 as usize], fx, fy - 1.0, fz),
                            Self::grad3(self.perm[v28 as usize], fx - 1.0, fy - 1.0, fz),
                        );
                        c001 = Self::lerp(
                            fade_x,
                            Self::grad3(self.perm[v24 as usize + 1], fx, fy, fz - 1.0),
                            Self::grad3(self.perm[v27 as usize + 1], fx - 1.0, fy, fz - 1.0),
                        );
                        c101 = Self::lerp(
                            fade_x,
                            Self::grad3(self.perm[v25 as usize + 1], fx, fy - 1.0, fz - 1.0),
                            Self::grad3(self.perm[v28 as usize + 1], fx - 1.0, fy - 1.0, fz - 1.0),
                        );
                    }
                    noise[index] += Self::lerp(
                        fade_z,
                        Self::lerp(fade_y, c000, c100),
                        Self::lerp(fade_y, c001, c101),
                    ) * inv;
                    index += 1;
                }
            }
        }
    }
}

/// 3D octave noise (jar `awk`): one [`PerlinNoise`] per octave built from a
/// shared RNG, with per-octave amplitude halving and the X/Z origin wrap.
#[derive(Clone, Debug)]
pub struct NotchOctaves {
    octaves: Vec<PerlinNoise>,
}

impl NotchOctaves {
    /// Builds `count` per-octave noises; each consumes 3 doubles and 256
    /// bounded ints from the shared RNG.
    pub fn new(rand: &mut JavaRandom, count: usize) -> Self {
        Self {
            octaves: (0..count).map(|_| PerlinNoise::new(rand)).collect(),
        }
    }

    /// `awk.a(double[], int x, y, z, xSize, ySize, zSize, scaleX, scaleY,
    /// scaleZ)`: zeroes the whole slice, then accumulates every octave.
    #[allow(clippy::too_many_arguments)] // jar `awk.a` API mirror
    pub fn generate_into(
        &self,
        noise: &mut [f64],
        x: i32,
        y: i32,
        z: i32,
        x_size: usize,
        y_size: usize,
        z_size: usize,
        x_scale: f64,
        y_scale: f64,
        z_scale: f64,
    ) {
        assert!(noise.len() >= x_size * y_size * z_size);
        noise.fill(0.0);
        let mut amplitude = 1.0f64;
        for octave in &self.octaves {
            let mut dx = f64::from(x) * amplitude * x_scale;
            let dy = f64::from(y) * amplitude * y_scale;
            let mut dz = f64::from(z) * amplitude * z_scale;
            let mut wrap_x = floor_long(dx);
            let mut wrap_z = floor_long(dz);
            dx -= wrap_x as f64;
            dz -= wrap_z as f64;
            wrap_x %= 16_777_216;
            wrap_z %= 16_777_216;
            dx += wrap_x as f64;
            dz += wrap_z as f64;
            octave.fill(
                noise,
                dx,
                dy,
                dz,
                x_size,
                y_size,
                z_size,
                x_scale * amplitude,
                y_scale * amplitude,
                z_scale * amplitude,
                amplitude,
            );
            amplitude /= 2.0;
        }
    }

    /// Freshly allocated [`Self::generate_into`].
    #[allow(clippy::too_many_arguments)]
    pub fn generate(
        &self,
        x: i32,
        y: i32,
        z: i32,
        x_size: usize,
        y_size: usize,
        z_size: usize,
        x_scale: f64,
        y_scale: f64,
        z_scale: f64,
    ) -> Vec<f64> {
        let mut noise = vec![0.0; x_size * y_size * z_size];
        self.generate_into(
            &mut noise, x, y, z, x_size, y_size, z_size, x_scale, y_scale, z_scale,
        );
        noise
    }

    /// The legacy 8-argument jar entry: delegates with hard-coded y origin
    /// 10, `y_size == 1`, `y_scale == 1.0` and ignores the jar's third
    /// double argument entirely.
    #[allow(clippy::too_many_arguments)] // jar `awk.a` legacy overload mirror
    pub fn generate_flat_into(
        &self,
        noise: &mut [f64],
        x: i32,
        z: i32,
        x_size: usize,
        z_size: usize,
        x_scale: f64,
        z_scale: f64,
    ) {
        self.generate_into(noise, x, 10, z, x_size, 1, z_size, x_scale, 1.0, z_scale);
    }

    /// Freshly allocated [`Self::generate_flat_into`].
    pub fn generate_flat(
        &self,
        x: i32,
        z: i32,
        x_size: usize,
        z_size: usize,
        x_scale: f64,
        z_scale: f64,
    ) -> Vec<f64> {
        let mut noise = vec![0.0; x_size * z_size];
        self.generate_flat_into(&mut noise, x, z, x_size, z_size, x_scale, z_scale);
        noise
    }
}

/// Per-octave 2D simplex noise (jar `awo`). The point query ignores the
/// constructor offsets (like the jar); the fill applies them.
#[derive(Clone, Debug)]
pub struct SimplexNoise {
    perm: Vec<i32>,
    offset_x: f64,
    offset_y: f64,
    #[allow(dead_code)] // Third constructor draw, kept for RNG-consumption parity.
    offset_z: f64,
}

impl SimplexNoise {
    /// Same RNG consumption as [`PerlinNoise::new`]: 3 doubles, then the
    /// 256-step permutation shuffle.
    pub fn new(rand: &mut JavaRandom) -> Self {
        let offset_x = rand.next_double() * 256.0;
        let offset_y = rand.next_double() * 256.0;
        let offset_z = rand.next_double() * 256.0;
        let mut perm = vec![0i32; 512];
        for (index, slot) in perm.iter_mut().enumerate().take(256) {
            *slot = index as i32;
        }
        for i in 0..256 {
            let j = (rand.next_int_bounded(256 - i as i32) + i as i32) as usize;
            perm.swap(i, j);
            perm[i + 256] = perm[i];
        }
        Self {
            perm,
            offset_x,
            offset_y,
            offset_z,
        }
    }

    fn dot(gradient: i32, x: f64, y: f64) -> f64 {
        let g = SIMPLEX_GRAD[gradient as usize];
        g[0] as f64 * x + g[1] as f64 * y
    }

    /// `awo.a(DD)`: raw simplex value at (x, y) (no offsets).
    pub fn point(&self, x: f64, y: f64) -> f64 {
        let skew = simplex_skew();
        let s = (x + y) * skew;
        let i = floor_simplex_int(x + s);
        let j = floor_simplex_int(y + s);
        let unskew = simplex_unskew();
        let t = (i as f64 + j as f64) * unskew;
        let x0 = x - (i as f64 - t);
        let y0 = y - (j as f64 - t);
        let (i1, j1) = if x0 > y0 { (1, 0) } else { (0, 1) };
        let x1 = x0 - i1 as f64 + unskew;
        let y1 = y0 - j1 as f64 + unskew;
        let x2 = x0 - 1.0 + 2.0 * unskew;
        let y2 = y0 - 1.0 + 2.0 * unskew;
        let ii = i & 255;
        let jj = j & 255;
        let gi0 = self.perm[ii as usize + self.perm[jj as usize] as usize] % 12;
        let gi1 = self.perm[ii as usize + i1 + self.perm[jj as usize + j1] as usize] % 12;
        let gi2 = self.perm[ii as usize + 1 + self.perm[jj as usize + 1] as usize] % 12;
        let mut n0 = 0.0;
        let t0 = 0.5 - x0 * x0 - y0 * y0;
        if t0 >= 0.0 {
            let t0 = t0 * t0;
            n0 = t0 * t0 * Self::dot(gi0, x0, y0);
        }
        let mut n1 = 0.0;
        let t1 = 0.5 - x1 * x1 - y1 * y1;
        if t1 >= 0.0 {
            let t1 = t1 * t1;
            n1 = t1 * t1 * Self::dot(gi1, x1, y1);
        }
        let mut n2 = 0.0;
        let t2 = 0.5 - x2 * x2 - y2 * y2;
        if t2 >= 0.0 {
            let t2 = t2 * t2;
            n2 = t2 * t2 * Self::dot(gi2, x2, y2);
        }
        70.0 * (n0 + n1 + n2)
    }

    /// `awo.a(double[], x, z, xSize, zSize, xScale, zScale, amplitude)`:
    /// accumulate simplex noise over the (z-major, x-minor) grid, adding
    /// `70 * sum * amplitude` per cell. Offsets apply here, not to
    /// [`Self::point`].
    #[allow(clippy::too_many_arguments)] // jar `awo.a` API mirror
    pub fn fill(
        &self,
        noise: &mut [f64],
        x: f64,
        z: f64,
        x_size: usize,
        z_size: usize,
        x_scale: f64,
        z_scale: f64,
        amplitude: f64,
    ) {
        assert!(noise.len() >= x_size * z_size);
        let skew = simplex_skew();
        let unskew = simplex_unskew();
        let mut index = 0usize;
        for zi in 0..z_size {
            let zz = (z + zi as f64) * z_scale + self.offset_y;
            for xi in 0..x_size {
                let xx = (x + xi as f64) * x_scale + self.offset_x;
                let s = (xx + zz) * skew;
                let i = floor_simplex_int(xx + s);
                let j = floor_simplex_int(zz + s);
                let t = (i as f64 + j as f64) * unskew;
                let x0 = xx - (i as f64 - t);
                let y0 = zz - (j as f64 - t);
                let (i1, j1) = if x0 > y0 { (1, 0) } else { (0, 1) };
                let x1 = x0 - i1 as f64 + unskew;
                let y1 = y0 - j1 as f64 + unskew;
                let x2 = x0 - 1.0 + 2.0 * unskew;
                let y2 = y0 - 1.0 + 2.0 * unskew;
                let ii = i & 255;
                let jj = j & 255;
                let gi0 = self.perm[ii as usize + self.perm[jj as usize] as usize] % 12;
                let gi1 = self.perm[ii as usize + i1 + self.perm[jj as usize + j1] as usize] % 12;
                let gi2 = self.perm[ii as usize + 1 + self.perm[jj as usize + 1] as usize] % 12;
                let mut n0 = 0.0;
                let t0 = 0.5 - x0 * x0 - y0 * y0;
                if t0 >= 0.0 {
                    let t0 = t0 * t0;
                    n0 = t0 * t0 * Self::dot(gi0, x0, y0);
                }
                let mut n1 = 0.0;
                let t1 = 0.5 - x1 * x1 - y1 * y1;
                if t1 >= 0.0 {
                    let t1 = t1 * t1;
                    n1 = t1 * t1 * Self::dot(gi1, x1, y1);
                }
                let mut n2 = 0.0;
                let t2 = 0.5 - x2 * x2 - y2 * y2;
                if t2 >= 0.0 {
                    let t2 = t2 * t2;
                    n2 = t2 * t2 * Self::dot(gi2, x2, y2);
                }
                noise[index] += 70.0 * (n0 + n1 + n2) * amplitude;
                index += 1;
            }
        }
    }
}

/// Simplex octave wrapper (jar `awl`): the populate-style API used for
/// 2D field generation, with the jar's hard-coded `0.55` falloff divisor.
#[derive(Clone, Debug)]
pub struct SimplexOctaves {
    octaves: Vec<SimplexNoise>,
}

impl SimplexOctaves {
    pub fn new(rand: &mut JavaRandom, count: usize) -> Self {
        Self {
            octaves: (0..count).map(|_| SimplexNoise::new(rand)).collect(),
        }
    }

    /// `awl.a(DD)`: sum of `octave.point(x * f, z * f) / f` with `f`
    /// halving per octave.
    pub fn point(&self, x: f64, z: f64) -> f64 {
        let mut total = 0.0;
        let mut frequency = 1.0;
        for octave in &self.octaves {
            total += octave.point(x * frequency, z * frequency) / frequency;
            frequency /= 2.0;
        }
        total
    }

    /// `awl.a(double[], x, z, xSize, zSize, xScale, zScale, scale,
    /// amplitude)`: (re)allocates when the vector is too small, otherwise
    /// zeroes it, then accumulates every octave with growing frequency and
    /// amplitude and the fixed `0.55 / amplitude` divisor.
    #[allow(clippy::too_many_arguments)]
    pub fn populate(
        &self,
        noise: &mut Vec<f64>,
        x: f64,
        z: f64,
        x_size: usize,
        z_size: usize,
        x_scale: f64,
        z_scale: f64,
        scale: f64,
        amplitude: f64,
    ) {
        if noise.len() < x_size * z_size {
            *noise = vec![0.0; x_size * z_size];
        } else {
            noise.fill(0.0);
        }
        let mut octave_amplitude = 1.0;
        let mut frequency = 1.0;
        for octave in &self.octaves {
            octave.fill(
                noise,
                x,
                z,
                x_size,
                z_size,
                x_scale * frequency * octave_amplitude,
                z_scale * frequency * octave_amplitude,
                0.55 / octave_amplitude,
            );
            frequency *= scale;
            octave_amplitude *= amplitude;
        }
    }

    /// The 8-argument jar `populate` overload passes amplitude `0.5`.
    #[allow(clippy::too_many_arguments)]
    pub fn populate_default(
        &self,
        noise: &mut Vec<f64>,
        x: f64,
        z: f64,
        x_size: usize,
        z_size: usize,
        x_scale: f64,
        z_scale: f64,
        scale: f64,
    ) {
        self.populate(noise, x, z, x_size, z_size, x_scale, z_scale, scale, 0.5);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Golden vectors dumped from the official 1.7.10 server jar
    /// (harness `NoiseOracle.java`, raw IEEE-754 bits, chained generator
    /// instances per seed in file order).
    const GOLDEN: &str = include_str!("noise_goldens_1710.txt");

    fn from_bits(hex: &str) -> Vec<f64> {
        hex.as_bytes()
            .chunks(16)
            .map(|chunk| {
                let bits = u64::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
                f64::from_bits(bits)
            })
            .collect()
    }

    fn to_bits(values: &[f64]) -> String {
        values
            .iter()
            .map(|value| format!("{:016x}", value.to_bits()))
            .collect()
    }

    fn kv<'a>(line: &'a str, key: &str) -> &'a str {
        line.split_whitespace()
            .find(|token| token.starts_with(&format!("{key}=")))
            .map(|token| &token[key.len() + 1..])
            .unwrap_or_else(|| panic!("missing {key} in: {line}"))
    }

    /// Everything after `key=` to the end of the line (for space-separated
    /// value lists).
    fn kv_tail<'a>(line: &'a str, key: &str) -> &'a str {
        let prefix = format!("{key}=");
        let start = line
            .find(&prefix)
            .unwrap_or_else(|| panic!("missing {key} in: {line}"));
        &line[start + prefix.len()..]
    }

    fn nums(text: &str) -> Vec<f64> {
        text.split(',')
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<f64>().unwrap())
            .collect()
    }

    /// Simplex point coordinates pinned by the oracle harness, in order.
    const SIMPLEX_POINTS: [(f64, f64); 4] = [(0.0, 0.0), (-0.0, 5.5), (1e18, -1e18), (0.4999, 0.5)];
    /// Simplex-octaves point coordinates pinned by the oracle harness.
    const OCTAVES2_POINTS: [(f64, f64); 3] = [(1.25, -3.5), (-100.75, 250.125), (0.0, 0.0)];

    #[test]
    fn matches_jar_noise_goldens_bit_for_bit() {
        let mut octaves: Vec<(i64, NotchOctaves)> = Vec::new();
        let mut simplex_octaves: Vec<(i64, SimplexOctaves)> = Vec::new();
        let mut cases = 0usize;

        fn entry(table: &mut Vec<(i64, NotchOctaves)>, seed: i64) -> &mut NotchOctaves {
            if !table.iter().any(|(s, _)| *s == seed) {
                table.push((seed, NotchOctaves::new(&mut JavaRandom::new(seed), 8)));
            }
            &mut table.iter_mut().find(|(s, _)| *s == seed).unwrap().1
        }
        fn simplex_entry(table: &mut Vec<(i64, SimplexOctaves)>, seed: i64) -> &mut SimplexOctaves {
            if !table.iter().any(|(s, _)| *s == seed) {
                table.push((seed, SimplexOctaves::new(&mut JavaRandom::new(seed), 4)));
            }
            &mut table.iter_mut().find(|(s, _)| *s == seed).unwrap().1
        }

        for line in GOLDEN.lines() {
            if line.is_empty() || line.starts_with("SIG ") {
                continue;
            }
            let tag = line.split(' ').next().unwrap();
            let seed: i64 = kv(line, "seed").parse().unwrap();
            match tag {
                "LCG" => {
                    let mut rng = JavaRandom::new(seed);
                    let expected: Vec<i64> = kv(line, "int32")
                        .trim_end_matches(',')
                        .split(',')
                        .map(|v| v.parse().unwrap())
                        .collect();
                    let actual: Vec<i64> =
                        (0..expected.len()).map(|_| rng.next_int() as i64).collect();
                    assert_eq!(actual, expected, "LCG int32 seed {seed}");
                    let expected: Vec<i64> = kv(line, "nextInt256")
                        .trim_end_matches(',')
                        .split(',')
                        .map(|v| v.parse().unwrap())
                        .collect();
                    let actual: Vec<i64> = (0..expected.len())
                        .map(|_| rng.next_int_bounded(256) as i64)
                        .collect();
                    assert_eq!(actual, expected, "LCG nextInt256 seed {seed}");
                    let expected: Vec<i64> = kv(line, "nextInt268435455")
                        .trim_end_matches(',')
                        .split(',')
                        .map(|v| v.parse().unwrap())
                        .collect();
                    let actual: Vec<i64> = (0..expected.len())
                        .map(|_| rng.next_int_bounded(268_435_455) as i64)
                        .collect();
                    assert_eq!(actual, expected, "LCG nextInt268435455 seed {seed}");
                    let expected: i64 = kv(line, "nextInt1").parse().unwrap();
                    assert_eq!(rng.next_int_bounded(1) as i64, expected);
                    let expected = kv(line, "doubles");
                    let actual: String = (0..expected.len() / 16)
                        .map(|_| format!("{:016x}", rng.next_double().to_bits()))
                        .collect();
                    assert_eq!(actual, expected, "LCG doubles seed {seed}");
                }
                "AWJOFF" => {
                    let noise = PerlinNoise::new(&mut JavaRandom::new(seed));
                    assert_eq!(
                        format!("{:016x}", noise.offset_x.to_bits()),
                        kv(line, "a"),
                        "awj offx seed {seed}"
                    );
                    assert_eq!(
                        format!("{:016x}", noise.offset_y.to_bits()),
                        kv(line, "b"),
                        "awj offy seed {seed}"
                    );
                    assert_eq!(
                        format!("{:016x}", noise.offset_z.to_bits()),
                        kv(line, "c"),
                        "awj offz seed {seed}"
                    );
                }
                "AWOFF" => {
                    let noise = SimplexNoise::new(&mut JavaRandom::new(seed));
                    assert_eq!(
                        format!("{:016x}", noise.offset_x.to_bits()),
                        kv(line, "b"),
                        "awo offx seed {seed}"
                    );
                    assert_eq!(
                        format!("{:016x}", noise.offset_y.to_bits()),
                        kv(line, "c"),
                        "awo offy seed {seed}"
                    );
                    assert_eq!(
                        format!("{:016x}", noise.offset_z.to_bits()),
                        kv(line, "d"),
                        "awo offz seed {seed}"
                    );
                }
                "AWK" => {
                    let dims: Vec<usize> = nums(kv(line, "dims"))
                        .into_iter()
                        .map(|v| v as usize)
                        .collect();
                    let args = nums(kv(line, "args"));
                    let expected = kv(line, "bits");
                    let actual = entry(&mut octaves, seed).generate(
                        args[0] as i32,
                        args[1] as i32,
                        args[2] as i32,
                        dims[0],
                        dims[1],
                        dims[2],
                        args[3],
                        args[4],
                        args[5],
                    );
                    assert_eq!(to_bits(&actual), expected, "awk seed {seed} line {line}");
                    assert_eq!(actual.len(), from_bits(expected).len());
                }
                "AWK8" => {
                    let dims: Vec<usize> = nums(kv(line, "dims"))
                        .into_iter()
                        .map(|v| v as usize)
                        .collect();
                    let args = nums(kv(line, "args"));
                    let expected = kv(line, "bits");
                    let actual = entry(&mut octaves, seed).generate_flat(
                        args[0] as i32,
                        args[1] as i32,
                        dims[0],
                        dims[1],
                        args[2],
                        args[3],
                    );
                    assert_eq!(to_bits(&actual), expected, "awk8 seed {seed}");
                }
                "AWL" => {
                    let dims: Vec<usize> = nums(kv(line, "dims"))
                        .into_iter()
                        .map(|v| v as usize)
                        .collect();
                    let args = nums(kv(line, "args"));
                    let expected = kv(line, "bits");
                    let mut noise: Vec<f64> = Vec::new();
                    simplex_entry(&mut simplex_octaves, seed).populate(
                        &mut noise, args[0], args[1], dims[0], dims[1], args[2], args[3], args[4],
                        args[5],
                    );
                    assert_eq!(to_bits(&noise), expected, "awl seed {seed}");
                }
                "AWL8" => {
                    let dims: Vec<usize> = nums(kv(line, "dims"))
                        .into_iter()
                        .map(|v| v as usize)
                        .collect();
                    let args = nums(kv(line, "args"));
                    let expected = kv(line, "bits");
                    let mut noise: Vec<f64> = Vec::new();
                    simplex_entry(&mut simplex_octaves, seed).populate_default(
                        &mut noise, args[0], args[1], dims[0], dims[1], args[2], args[3], args[4],
                    );
                    assert_eq!(to_bits(&noise), expected, "awl8 seed {seed}");
                }
                "AWLP" => {
                    let tokens: Vec<&str> = kv_tail(line, "v").split_whitespace().collect();
                    assert_eq!(tokens.len(), OCTAVES2_POINTS.len());
                    let holder = simplex_entry(&mut simplex_octaves, seed);
                    for (token, (x, z)) in tokens.iter().zip(OCTAVES2_POINTS) {
                        assert_eq!(
                            format!("{:016x}", holder.point(x, z).to_bits()),
                            *token,
                            "awl point ({x}, {z}) seed {seed}"
                        );
                    }
                }
                "AWOF" => {
                    let dims: Vec<usize> = nums(kv(line, "dims"))
                        .into_iter()
                        .map(|v| v as usize)
                        .collect();
                    let args = nums(kv(line, "args"));
                    let expected = kv(line, "bits");
                    let simplex = SimplexNoise::new(&mut JavaRandom::new(seed));
                    let mut noise = vec![0.0; dims[0] * dims[1]];
                    simplex.fill(
                        &mut noise, args[0], args[1], dims[0], dims[1], args[2], args[3], args[4],
                    );
                    assert_eq!(to_bits(&noise), expected, "awo fill seed {seed}");
                }
                "AWOP" => {
                    let tokens: Vec<&str> = kv_tail(line, "v").split_whitespace().collect();
                    assert_eq!(tokens.len(), SIMPLEX_POINTS.len());
                    let simplex = SimplexNoise::new(&mut JavaRandom::new(seed));
                    for (token, (x, y)) in tokens.iter().zip(SIMPLEX_POINTS) {
                        assert_eq!(
                            format!("{:016x}", simplex.point(x, y).to_bits()),
                            *token,
                            "awo point ({x}, {y}) seed {seed}"
                        );
                    }
                }
                other => panic!("unknown golden tag {other}"),
            }
            cases += 1;
        }
        assert!(cases >= 80, "golden coverage regressed: {cases} lines");
    }
}
