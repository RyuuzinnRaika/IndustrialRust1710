/* TerrainSurfaceOracle: generates goldens for the 1.7.10 default overworld
 * surface pass (aqz.RandomLevelSource.a(int,int,aji[],byte[],ahu[]), which
 * drives ahu.BiomeGenBase.func_150572_a and the biome-specific overrides)
 * straight from the official obfuscated client jar. No Minecraft runtime is
 * started; the World and WorldInfo instances are allocated with Unsafe and
 * carry only the fields the generator reads (settings chunk manager + world
 * info seed and world type), exactly as in TerrainShapeOracle.
 *
 * Each case runs the real sequence: terrain fill
 * (aqz.a(int,int,aji[])) followed by the surface pass
 * (aqz.a(int,int,aji[],byte[],ahu[])) with the biome grid taken from the
 * chunk provider (ahu.a(int,int,ahu[]) via world.v().b). Before every case
 * the lazy Mesa state (ail.aC band table, ail.aE/aF plateau perlins and the
 * ail.aD seed stamp) is reset on all six Mesa biome instances so each case
 * behaves like a fresh JVM for that state, matching the pure-Rust port.
 *
 * Setup: unpack the official 1.7.10 client jar into target/irw5c/x and delete
 * target/irw5c/x/META-INF (the signed jar cannot be used directly, because
 * this default-package class would share a package with signed classes). Put
 * the version's libraries in target/irw5c/lib.
 *
 * Run (from repo root, JDK 21):
 *   javac -cp "target/irw5c/x;target/irw5c/lib/*" -d target/irw5c/out tools/TerrainSurfaceOracle.java
 *   java  -cp "target/irw5c/out;target/irw5c/x;target/irw5c/lib/*" TerrainSurfaceOracle apps/vanilla-server/src/worldgen/surface_goldens_1710.txt
 *
 * Output lines:
 *   BIOME <id> <cls> <surfaceDecl> <aiId> <aj> <akId> <aoRawBits>
 *       (one per non-null table entry; <cls> is the instance class simple
 *       name and <surfaceDecl> is the class declaring the 7-arg surface
 *       method, so the Rust side can check its behavior mapping)
 *   BIOME-PARENT <id> <parentId>
 *       (for ain mutants: the wrapped base biome whose a() runs instead)
 *   BIOME-FLAGS <id> aid <variant>
 *   BIOME-FLAGS <id> aiw <variant>
 *   BIOME-FLAGS <id> ail <pillar> <grassCap>
 *       (per-instance variant switches read by the override methods)
 *   SURFACE <seed> <chunkX> <chunkZ> <hex>
 *       (MD5 of 131072 bytes: for each of the 65536 cells, the block id byte
 *       (null = 0, else aji.b lookup) followed by the metadata byte)
 *   SURFACE-IDS <seed> <chunkX> <chunkZ> <pairs>
 *       (sorted distinct "id.meta" pairs present in the chunk)
 *   SURFACE-BIOMES <seed> <chunkX> <chunkZ> <ids>
 *       (sorted distinct biome ids in the 256 biome grid of the chunk)
 *   SURFACE-RLE <seed> <chunkX> <chunkZ> <runs>
 *       (run-length encoding of the interleaved stream as "id.meta*count",
 *       only for the first three cases)
 *   COVERED-BIOMES <ids> / UNCOVERED-BIOMES <ids>
 *       (biome table entries seen in at least one case grid vs. the rest)
 */
import java.io.BufferedWriter;
import java.io.OutputStreamWriter;
import java.io.FileOutputStream;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.Set;
import java.util.TreeSet;
import sun.misc.Unsafe;

public final class TerrainSurfaceOracle {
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

    // seed:chunkX:chunkZ cases, discovered by scanning the default generator
    // so that every biome with a distinct surface override (ahu base, aio,
    // aid x3 variants, aiw x2, aiv, ait, ail x3 combos, ain) appears in at
    // least one case together with the rare branches (mesa bands, hardened
    // clay 159:1, podzol 3.2, coarse dirt 3.1, sandstone, mycelium, packed
    // ice 80). Coordinates outside the scanned area also verify the pure
    // functions at arbitrary inputs.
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
    };
    private static final int RLE_CASE_COUNT = 3;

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

    public static void main(String[] args) throws Exception {
        aji.p(); // block bootstrap
        biomeTable = (ahu[]) findField(ahu.class, "aD").get(null);
        OutputStream outStream = new FileOutputStream(args[0]);
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(outStream, "UTF-8"));

        Class<?>[] sig = {ahb.class, Random.class, aji[].class, byte[].class,
            int.class, int.class, double.class};
        for (int id = 0; id < biomeTable.length; id++) {
            ahu b = biomeTable[id];
            if (b == null) {
                continue;
            }
            Class<?> cls = b.getClass();
            Method m = null;
            for (Class<?> k = cls; k != null; k = k.getSuperclass()) {
                try {
                    m = k.getDeclaredMethod("a", sig);
                    break;
                } catch (NoSuchMethodException ignored) {
                    // continue up the hierarchy
                }
            }
            if (m == null) {
                throw new IllegalStateException("no surface method for biome " + id);
            }
            out.write("BIOME " + id
                + " " + cls.getSimpleName()
                + " " + m.getDeclaringClass().getSimpleName()
                + " " + aji.b((aji) findField(ahu.class, "ai").get(b))
                + " " + findField(ahu.class, "aj").getInt(b)
                + " " + aji.b((aji) findField(ahu.class, "ak").get(b))
                + " " + Float.floatToRawIntBits(b.ao));
            out.newLine();
            if (b instanceof ain) {
                ahu parent = (ahu) findField(ain.class, "aD").get(b);
                out.write("BIOME-PARENT " + id + " " + findField(ahu.class, "ay").getInt(parent));
                out.newLine();
            }
            if (b instanceof aid) {
                out.write("BIOME-FLAGS " + id + " aid " + findField(aid.class, "aH").getInt(b));
                out.newLine();
            } else if (b instanceof aiw) {
                out.write("BIOME-FLAGS " + id + " aiw " + findField(aiw.class, "aH").getInt(b));
                out.newLine();
            } else if (b instanceof ail) {
                out.write("BIOME-FLAGS " + id + " ail"
                    + " " + (findField(ail.class, "aH").getBoolean(b) ? 1 : 0)
                    + " " + (findField(ail.class, "aI").getBoolean(b) ? 1 : 0));
                out.newLine();
            }
        }

        Set<Integer> covered = new TreeSet<>();
        int rleCases = 0;
        for (int[] caseTriple : CASES) {
            long seed = caseTriple[0];
            int cx = caseTriple[1];
            int cz = caseTriple[2];
            resetMesa();
            aqz generator = makeGenerator(seed);
            Random rnd = (Random) findField(aqz.class, "i").get(generator);
            rnd.setSeed((long) cx * 341873128712L + (long) cz * 132897987541L);
            aji[] blocks = new aji[65536];
            byte[] meta = new byte[65536];
            generator.a(cx, cz, blocks);
            ahb world = (ahb) findField(aqz.class, "n").get(generator);
            ahu[] grid = world.v().b(null, cx * 16, cz * 16, 16, 16);
            generator.a(cx, cz, blocks, meta, grid);
            for (ahu b : grid) {
                covered.add(findField(ahu.class, "ay").getInt(b));
            }
            byte[] interleaved = new byte[131072];
            Set<String> pairs = new TreeSet<>();
            for (int i = 0; i < 65536; i++) {
                int id = blocks[i] == null ? 0 : aji.b(blocks[i]);
                interleaved[2 * i] = (byte) id;
                interleaved[2 * i + 1] = meta[i];
                pairs.add(id + "." + (meta[i] & 255));
            }
            out.write("SURFACE " + seed + " " + cx + " " + cz + " " + md5Hex(interleaved));
            out.newLine();
            out.write("SURFACE-IDS " + seed + " " + cx + " " + cz + " " + String.join(" ", pairs));
            out.newLine();
            StringBuilder biomes = new StringBuilder();
            Set<Integer> chunkBiomes = new TreeSet<>();
            for (ahu b : grid) {
                chunkBiomes.add(findField(ahu.class, "ay").getInt(b));
            }
            for (int id : chunkBiomes) {
                if (biomes.length() > 0) {
                    biomes.append(' ');
                }
                biomes.append(id);
            }
            out.write("SURFACE-BIOMES " + seed + " " + cx + " " + cz + " " + biomes);
            out.newLine();
            if (rleCases < RLE_CASE_COUNT) {
                StringBuilder runs = new StringBuilder();
                int i = 0;
                while (i < 65536) {
                    int id = interleaved[2 * i] & 255;
                    int mt = interleaved[2 * i + 1] & 255;
                    int j = i;
                    while (j < 65536 && (interleaved[2 * j] & 255) == id
                            && (interleaved[2 * j + 1] & 255) == mt) {
                        j++;
                    }
                    if (runs.length() > 0) {
                        runs.append(' ');
                    }
                    runs.append(id).append('.').append(mt).append('*').append(j - i);
                    i = j;
                }
                out.write("SURFACE-RLE " + seed + " " + cx + " " + cz + " " + runs);
                out.newLine();
                rleCases++;
            }
            System.out.println("done seed=" + seed + " chunk=" + cx + "," + cz
                + " biomes=" + chunkBiomes);
        }

        StringBuilder cov = new StringBuilder();
        StringBuilder unc = new StringBuilder();
        for (int id = 0; id < biomeTable.length; id++) {
            if (biomeTable[id] == null) {
                continue;
            }
            StringBuilder target = covered.contains(id) ? cov : unc;
            if (target.length() > 0) {
                target.append(' ');
            }
            target.append(id);
        }
        out.write("COVERED-BIOMES " + cov);
        out.newLine();
        out.write("UNCOVERED-BIOMES " + unc);
        out.newLine();
        out.flush();
        outStream.close();
        System.out.println("oracle OK -> " + args[0]);
        System.out.println("uncovered: " + unc);
    }
}
