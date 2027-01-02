/* TerrainCaveOracle: generates goldens for the 1.7.10 default overworld
 * cave (aqw.MapGenCaves) and ravine (aqs.MapGenRavine) passes, run straight
 * from the official obfuscated client jar. No Minecraft runtime is started;
 * the World and WorldInfo instances are allocated with Unsafe and carry the
 * same fields as in TerrainSurfaceOracle (settings chunk manager, world info
 * seed and world type). The World chunk-provider field (ahb.v, type apu) is
 * set to a stub whose chunkExists always returns false, so getBiome takes
 * its pure GenLayer branch (aqo.e.a(II)) exactly like during real chunk
 * generation, where the target chunk is not yet loaded.
 *
 * Each case runs the real jar sequence from
 * aqz.RandomLevelSource.provideChunk: terrain fill (aqz.a(int,int,aji[])),
 * surface pass (aqz.a(int,int,aji[],byte[],ahu[]) with the provider biome
 * grid), then the provider's own cave generator field t (aqw) and ravine
 * generator field y (aqs), each invoked as aqx.a(this, world, x, z, blocks)
 * with the provider itself as the IChunkProvider argument. Structures,
 * lakes and decoration are out of scope and are not run.
 *
 * Per-case evidence counts come only from differential runs of the jar
 * methods (no reimplemented logic): carving/lava/top-restore counts are
 * diffs of the block arrays between the stages, and the water-abort evidence
 * is the diff between the real pass and a second pass of a fresh generator
 * instance over an identical array whose water cells were replaced by stone.
 *
 * Setup: unpack the official 1.7.10 client jar into target/irw5c/verify/x
 * and delete META-INF (the signed jar cannot be used directly, because this
 * default-package class would share a package with signed classes). Put the
 * version's libraries in target/irw5c/lib.
 *
 * Run (from repo root, JDK 21):
 *   javac -cp "target/irw5c/verify/x;target/irw5c/lib/*" -d target/irw5c/out tools/TerrainCaveOracle.java
 *   java  -cp "target/irw5c/out;target/irw5c/verify/x;target/irw5c/lib/*" TerrainCaveOracle apps/vanilla-server/src/worldgen/caves_goldens_1710.txt
 *
 * Output lines:
 *   SINTABLE <hex>
 *       (the qh static sine table: 65536 floats, raw bits, 8 hex chars each;
 *       qh.b indexes the same table with +16384)
 *   CAVE <seed> <chunkX> <chunkZ> <md5>
 *       (MD5 of 131072 bytes after the cave pass: for each of the 65536
 *       cells the block id byte (null = 0, else aji.b lookup) followed by
 *       the metadata byte)
 *   CAVE-IDS <seed> <chunkX> <chunkZ> <ids>
 *       (sorted distinct block ids present after the cave pass)
 *   RAVINE <seed> <chunkX> <chunkZ> <md5>   (same, after the ravine pass)
 *   RAVINE-IDS <seed> <chunkX> <chunkZ> <ids>
 *   CAVEMETA <seed> <chunkX> <chunkZ> <caveAir> <caveLava> <caveTop>
 *            <ravAir> <ravLava> <ravTop> <waterCells> <abortCave> <abortRav>
 *       caveAir/caveLava/caveTop: cells the cave pass carved to air, cells
 *       it filled with stationary lava (ajn.l, the y<10 branch), and cells
 *       the grass-restore branch wrote (dirt replaced by the biome top
 *       block). ravAir/ravLava/ravTop are the same diffs for the ravine
 *       pass (flowing lava ajn.k). waterCells is the water content
 *       (ajn.i/ajn.j) of the surface-pass input; abortCave/abortRav are
 *       cell diffs against water-free control runs, i.e. carving that the
 *       water-abort check suppressed.
 *   SUMMARY <caveAir> <caveLava> <caveTop> <ravAir> <ravLava> <ravTop>
 *           <casesRavine> <casesWaterAbort>
 */
import java.io.BufferedWriter;
import java.io.OutputStreamWriter;
import java.io.FileOutputStream;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Random;
import java.util.Set;
import java.util.TreeSet;
import sun.misc.Unsafe;

public final class TerrainCaveOracle {
    private static final Unsafe UNSAFE;
    static {
        try {
            Field f = Unsafe.class.getDeclaredField("theUnsafe");
            f.setAccessible(true);
            UNSAFE = (Unsafe) f.get(null);
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    private static Field findField(Class<?> c, String name) throws NoSuchFieldException {
        for (Class<?> k = c; k != null; k = k.getSuperclass()) {
            try {
                Field f = k.getDeclaredField(name);
                f.setAccessible(true);
                return f;
            } catch (NoSuchFieldException ignored) {
                // continue up the hierarchy
            }
        }
        throw new NoSuchFieldException(name);
    }

    // Chunk provider stub: chunkExists false sends World.a(II)Lahu (getBiome,
    // used by the cave/ravine grass-restore branch) down its GenLayer branch;
    // every other method is unreachable because the carving bbox is clamped
    // to the chunk being generated, whose chunk never exists yet.
    private static final class NoChunks implements apu {
        public boolean a(int x, int z) {
            return false;
        }

        public apx d(int x, int z) {
            throw new UnsupportedOperationException();
        }

        public apx c(int x, int z) {
            throw new UnsupportedOperationException();
        }

        public void a(apu provider, int x, int z) {
            throw new UnsupportedOperationException();
        }

        public boolean a(boolean keepLoad, qk progress) {
            return false;
        }

        public boolean d() {
            return false;
        }

        public boolean e() {
            return false;
        }

        public String f() {
            return "TerrainCaveOracle";
        }

        public List a(sx entity, int x, int y, int z) {
            return Collections.emptyList();
        }

        public agt a(ahb world, String name, int x, int y, int z) {
            throw new UnsupportedOperationException();
        }

        public int g() {
            return 0;
        }

        public void e(int x, int z) {
            throw new UnsupportedOperationException();
        }

        public void c() {
            throw new UnsupportedOperationException();
        }
    }

    // The surface-pass case grid is reused so the cave goldens cover the same
    // biome variety (oceans for the water abort, grass biomes for the restore
    // branch, mesas/deserts for top-block material) plus the negative and
    // extreme coordinate cases (Integer.MIN_VALUE/MAX_VALUE chunk coords
    // exercise the wrapping neighbor-loop bounds of aqx.generate).
    private static final int[][] CASES = {
        {0, -19, -19}, {0, -19, 30}, {0, -19, 37}, {0, -26, 16}, {0, -26, 9},
        {0, -33, -40}, {0, -33, 2}, {0, -33, 23}, {0, -40, -12}, {0, -40, -26},
        {0, -40, -33}, {0, -40, -40}, {0, -40, 16}, {0, -40, 30}, {0, -40, 9},
        {0, -46, -40}, {0, 2, 16},
        {1, -12, -33}, {1, -12, 16}, {1, -19, 37}, {1, -26, 37}, {1, -40, 30},
        {1, 11, 8}, {1, 16, -12}, {1, 16, -5},
        {3, 8, -64},
        {6, -28, 38}, {6, 59, -22},
        {7, -19, -12}, {7, -40, 37}, {7, -5, -33}, {7, 37, -40},
        {9, -37, -25},
        {10, -1, -37}, {10, -22, -49},
        {16, -22, -25}, {16, 56, -37},
        {17, 50, -64}, {17, 59, -61},
        {42, -33, -19}, {42, -33, -5}, {42, -40, -19}, {42, -40, 16}, {42, 2, 30},
        {48, -48, 12}, {48, -48, 2},
        {86, 12, 17},
        {123, -5000, 7000}, {-20251231, 123456, -654321}, {20251231, 9, -40},
        {-12345, -40, -33}, {161803, -26, 9}, {161803, -26, -19}, {161803, 9, -12},
        {20251231, -26, 30}, {20251231, -19, 23}, {20251231, -33, -40}, {20251231, 2, -40},
        {Integer.MAX_VALUE, 0, 0}, {Integer.MIN_VALUE, -1, 1},
        // extreme chunk coordinates: the aqx.generate neighbor loop bounds
        // (chunkX ± 8) wrap at these values, and chunkX * 16 overflows for
        // |chunkX| >= 2^27 inside the driver/recursion (wrapping i2d/bbox).
        {0, Integer.MAX_VALUE, 0}, {0, Integer.MIN_VALUE, 3},
        {1, 1 << 27, -(1 << 27) - 1}, {2, Integer.MAX_VALUE - 12, 7},
        {0, 7, Integer.MIN_VALUE}, {7, 134217731, -134217731},
        // additional seeds to trigger the ravine grass-restore branch
        {5, 0, 0}, {5, 30, 30}, {8, 40, -10}, {11, 64, 64}, {13, 100, -100},
        {15, 200, 200}, {21, -100, 100}, {31, 77, -77},
        {262, 2, -15}, {262, 3, -15},
    };

    private static ahu[] biomeTable;

    private static void resetMesa() throws Exception {
        for (ahu b : biomeTable) {
            if (b instanceof ail) {
                findField(ail.class, "aC").set(b, null);
                findField(ail.class, "aE").set(b, null);
                findField(ail.class, "aF").set(b, null);
                findField(ail.class, "aD").setLong(b, 0L);
            }
        }
    }

    private static aqz makeGenerator(long seed) throws Exception {
        ays worldInfo = (ays) UNSAFE.allocateInstance(ays.class);
        findField(worldInfo.getClass(), "a").setLong(worldInfo, seed);
        findField(worldInfo.getClass(), "b").set(worldInfo, ahm.b);
        aqo settings = new aqq();
        settings.e = new aib(seed, ahm.b);
        ahb world = (ahb) UNSAFE.allocateInstance(mt.class);
        findField(ahb.class, "t").set(world, settings);
        findField(ahb.class, "x").set(world, worldInfo);
        findField(ahb.class, "v").set(world, new NoChunks());
        return new aqz(world, seed, false);
    }

    private static String md5Hex(byte[] data) throws Exception {
        byte[] digest = MessageDigest.getInstance("MD5").digest(data);
        StringBuilder sb = new StringBuilder(32);
        for (byte b : digest) {
            sb.append(Character.forDigit((b >> 4) & 15, 16));
            sb.append(Character.forDigit(b & 15, 16));
        }
        return sb.toString();
    }

    private static String md5OfBlocks(aji[] blocks, byte[] meta) throws Exception {
        byte[] interleaved = new byte[131072];
        for (int i = 0; i < 65536; i++) {
            interleaved[2 * i] = blocks[i] == null ? 0 : (byte) aji.b(blocks[i]);
            interleaved[2 * i + 1] = meta[i];
        }
        return md5Hex(interleaved);
    }

    private static String idsOf(aji[] blocks) {
        Set<String> ids = new TreeSet<>();
        for (aji block : blocks) {
            ids.add(String.valueOf(block == null ? 0 : aji.b(block)));
        }
        return String.join(" ", ids);
    }

    /** [carvedToAir, filledLava, topRestored] from stage a to stage b. */
    private static int[] diff(aji[] a, aji[] b, aji lava) {
        int air = 0;
        int lavaCount = 0;
        int top = 0;
        for (int i = 0; i < 65536; i++) {
            if (a[i] == b[i]) {
                continue;
            }
            if (b[i] == null) {
                air++;
            } else if (b[i] == lava) {
                lavaCount++;
            } else if (a[i] == ajn.d) {
                top++;
            }
        }
        return new int[] {air, lavaCount, top};
    }

    private static int diffCells(aji[] a, aji[] b) {
        int n = 0;
        for (int i = 0; i < 65536; i++) {
            if (a[i] != b[i]) {
                n++;
            }
        }
        return n;
    }

    public static void main(String[] args) throws Exception {
        aji.p(); // block bootstrap
        biomeTable = (ahu[]) findField(ahu.class, "aD").get(null);
        OutputStream outStream = new FileOutputStream(args[0]);
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(outStream, "UTF-8"));

        // The qh sine table is part of the generator input (qh.a/qh.b index
        // it), so the raw jar table travels with the goldens.
        float[] sinTable = (float[]) findField(qh.class, "a").get(null);
        if (sinTable == null || sinTable.length != 65536) {
            throw new IllegalStateException("qh sine table missing or wrong size");
        }
        StringBuilder table = new StringBuilder(65536 * 8 + 16);
        for (float v : sinTable) {
            int bits = Float.floatToRawIntBits(v);
            for (int shift = 28; shift >= 0; shift -= 4) {
                table.append(Character.forDigit((bits >> shift) & 15, 16));
            }
        }
        out.write("SINTABLE " + table);
        out.newLine();

        long sumAir = 0;
        long sumLava = 0;
        long sumTop = 0;
        long sumRavAir = 0;
        long sumRavLava = 0;
        long sumRavTop = 0;
        int casesRavine = 0;
        int casesAbort = 0;

        for (int[] caseTriple : CASES) {
            long seed = caseTriple[0];
            int cx = caseTriple[1];
            int cz = caseTriple[2];
            resetMesa();
            aqz generator = makeGenerator(seed);
            ahb world = (ahb) findField(aqz.class, "n").get(generator);
            Random rnd = (Random) findField(aqz.class, "i").get(generator);
            rnd.setSeed((long) cx * 341873128712L + (long) cz * 132897987541L);
            aji[] blocks = new aji[65536];
            byte[] meta = new byte[65536];
            generator.a(cx, cz, blocks);
            ahu[] grid = world.v().b(null, cx * 16, cz * 16, 16, 16);
            generator.a(cx, cz, blocks, meta, grid);

            aji[] base = blocks.clone();
            aqx caveGen = (aqx) findField(aqz.class, "t").get(generator);
            aqx ravineGen = (aqx) findField(aqz.class, "y").get(generator);
            caveGen.a(generator, world, cx, cz, blocks);
            aji[] afterCaves = blocks.clone();
            ravineGen.a(generator, world, cx, cz, blocks);
            aji[] afterRavines = blocks.clone();

            int[] caveDiff = diff(base, afterCaves, ajn.l);
            int[] ravineDiff = diff(afterCaves, afterRavines, ajn.k);
            int waterCells = 0;
            aji[] noWater = base.clone();
            for (int i = 0; i < 65536; i++) {
                if (noWater[i] == ajn.i || noWater[i] == ajn.j) {
                    waterCells++;
                    noWater[i] = ajn.b;
                }
            }
            aji[] noWaterCaves = noWater.clone();
            new aqw().a(generator, world, cx, cz, noWaterCaves);
            aji[] noWaterRavines = noWaterCaves.clone();
            new aqs().a(generator, world, cx, cz, noWaterRavines);
            int abortCave = diffCells(afterCaves, noWaterCaves);
            int abortRavine = diffCells(afterRavines, noWaterRavines);

            out.write("CAVE " + seed + " " + cx + " " + cz + " "
                + md5OfBlocks(afterCaves, meta));
            out.newLine();
            out.write("CAVE-IDS " + seed + " " + cx + " " + cz + " "
                + idsOf(afterCaves));
            out.newLine();
            out.write("RAVINE " + seed + " " + cx + " " + cz + " "
                + md5OfBlocks(afterRavines, meta));
            out.newLine();
            out.write("RAVINE-IDS " + seed + " " + cx + " " + cz + " "
                + idsOf(afterRavines));
            out.newLine();
            out.write("CAVEMETA " + seed + " " + cx + " " + cz
                + " " + caveDiff[0] + " " + caveDiff[1] + " " + caveDiff[2]
                + " " + ravineDiff[0] + " " + ravineDiff[1] + " " + ravineDiff[2]
                + " " + waterCells + " " + abortCave + " " + abortRavine);
            out.newLine();

            sumAir += caveDiff[0];
            sumLava += caveDiff[1];
            sumTop += caveDiff[2];
            sumRavAir += ravineDiff[0];
            sumRavLava += ravineDiff[1];
            sumRavTop += ravineDiff[2];
            if (ravineDiff[0] + ravineDiff[1] + ravineDiff[2] > 0) {
                casesRavine++;
            }
            if (abortCave + abortRavine > 0) {
                casesAbort++;
            }
            System.out.println("done seed=" + seed + " chunk=" + cx + "," + cz
                + " cave=" + caveDiff[0] + "/" + caveDiff[1] + "/" + caveDiff[2]
                + " rav=" + ravineDiff[0] + "/" + ravineDiff[1] + "/" + ravineDiff[2]
                + " water=" + waterCells + " abort=" + abortCave + "/" + abortRavine);
        }

        out.write("SUMMARY " + sumAir + " " + sumLava + " " + sumTop
            + " " + sumRavAir + " " + sumRavLava + " " + sumRavTop
            + " " + casesRavine + " " + casesAbort);
        out.newLine();
        out.flush();
        outStream.close();
        System.out.println("oracle OK -> " + args[0]);
        System.out.println("totals: caveAir=" + sumAir + " caveLava=" + sumLava
            + " caveTop=" + sumTop + " ravAir=" + sumRavAir + " ravLava=" + sumRavLava
            + " ravTop=" + sumRavTop + " casesRavine=" + casesRavine
            + " casesAbort=" + casesAbort);
    }
}
