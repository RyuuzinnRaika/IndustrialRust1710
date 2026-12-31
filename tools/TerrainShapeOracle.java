/* TerrainShapeOracle: generates goldens for the 1.7.10 default density
 * terrain shape (aqz.RandomLevelSource.a(int,int,aji[])) straight from the
 * official obfuscated client jar. No Minecraft runtime is started; the World
 * and WorldInfo instances are allocated with Unsafe and carry only the two
 * fields the generator reads (world settings chunk manager + world info seed
 * and world type).
 *
 * Setup: unpack the official 1.7.10 client jar into target/irw5c/x and delete
 * target/irw5c/x/META-INF (the signed jar cannot be used directly, because this
 * default-package class would share a package with signed classes). Put the
 * version's libraries in target/irw5c/lib.
 *
 * Run (from repo root, JDK 21):
 *   javac -cp "target/irw5c/x;target/irw5c/lib/*" -d target/irw5c/out tools/TerrainShapeOracle.java
 *   java  -cp "target/irw5c/out;target/irw5c/x;target/irw5c/lib/*" TerrainShapeOracle apps/vanilla-server/src/worldgen/terrain_goldens_1710.txt
 *
 * Output lines:
 *   BIOME <id> <amRawBits> <anRawBits>          (float bits, non-null table entries)
 *   MD5   <seed> <chunkX> <chunkZ> <hex>        (MD5 of the 65536-char class string)
 *   RLE   <seed> <chunkX> <chunkZ> <runs>       (first three cases only)
 * Class chars: '.' air, 'S' stone (ajn.b), 'W' water (ajn.j), 'X' anything else.
 */
import java.io.BufferedWriter;
import java.io.OutputStreamWriter;
import java.io.FileOutputStream;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.security.MessageDigest;
import sun.misc.Unsafe;

public final class TerrainShapeOracle {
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

    private static void setField(Object target, String name, Object value) throws Exception {
        findField(target.getClass(), name).set(target, value);
    }

    private static void setSeed(Object worldInfo, long seed) throws Exception {
        findField(worldInfo.getClass(), "a").setLong(worldInfo, seed);
    }

    private static aqz makeGenerator(long seed) throws Exception {
        ays worldInfo = (ays) UNSAFE.allocateInstance(ays.class);
        setSeed(worldInfo, seed);
        setField(worldInfo, "b", ahm.b);
        aqo settings = new aqq();
        settings.e = new aib(seed, ahm.b);
        // ahb (World) is abstract; mt is a concrete subclass and only the
        // ahb fields set below are ever read by the terrain generator.
        ahb world = (ahb) UNSAFE.allocateInstance(mt.class);
        findField(ahb.class, "t").set(world, settings);
        findField(ahb.class, "x").set(world, worldInfo);
        return new aqz(world, seed, false);
    }

    private static String classify(aji[] blocks) {
        char[] chars = new char[blocks.length];
        for (int i = 0; i < blocks.length; i++) {
            aji block = blocks[i];
            chars[i] = (block == null) ? '.' : (block == ajn.b ? 'S' : (block == ajn.j ? 'W' : 'X'));
        }
        return new String(chars);
    }

    private static String md5Hex(String s) throws Exception {
        byte[] digest = MessageDigest.getInstance("MD5").digest(s.getBytes("UTF-8"));
        StringBuilder sb = new StringBuilder(32);
        for (byte b : digest) {
            sb.append(Character.forDigit((b >> 4) & 15, 16));
            sb.append(Character.forDigit(b & 15, 16));
        }
        return sb.toString();
    }

    private static String rle(String s) {
        StringBuilder sb = new StringBuilder();
        int i = 0;
        while (i < s.length()) {
            int j = i;
            while (j < s.length() && s.charAt(j) == s.charAt(i)) {
                j++;
            }
            if (sb.length() > 0) {
                sb.append(' ');
            }
            sb.append(s.charAt(i)).append('*').append(j - i);
            i = j;
        }
        return sb.toString();
    }

    public static void main(String[] args) throws Exception {
        aji.p(); // block bootstrap: registers stone/water into aji.c so ajn.b/j resolve
        if (ajn.b == null || ajn.j == null) {
            throw new IllegalStateException("block bootstrap failed: ajn.b or ajn.j is null");
        }
        long[] seeds = {0L, 1L, -1L, 1234567890123L, 12345L, -9876543219876L};
        int[][] chunks = {
            {0, 0}, {1, -2}, {-3, 4}, {-1, -1},
            {100, -250}, {Integer.MAX_VALUE, Integer.MIN_VALUE},
            {Integer.MIN_VALUE, Integer.MAX_VALUE}, {12345, -67890},
        };
        OutputStream outStream = new FileOutputStream(args[0]);
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(outStream, "UTF-8"));

        Field tableField = ahu.class.getDeclaredField("aD");
        tableField.setAccessible(true);
        ahu[] table = (ahu[]) tableField.get(null);
        for (int id = 0; id < table.length; id++) {
            if (table[id] != null) {
                out.write("BIOME " + id
                    + " " + Float.floatToRawIntBits(table[id].am)
                    + " " + Float.floatToRawIntBits(table[id].an));
                out.newLine();
            }
        }

        int rleCases = 0;
        for (long seed : seeds) {
            for (int[] chunk : chunks) {
                aqz generator = makeGenerator(seed);
                aji[] blocks = new aji[65536];
                generator.a(chunk[0], chunk[1], blocks);
                String classes = classify(blocks);
                if (classes.indexOf('X') >= 0) {
                    throw new IllegalStateException(
                        "unexpected block kind in seed=" + seed + " chunk=" + chunk[0] + "," + chunk[1]);
                }
                out.write("MD5 " + seed + " " + chunk[0] + " " + chunk[1]
                    + " " + md5Hex(classes));
                out.newLine();
                if (rleCases < 3) {
                    out.write("RLE " + seed + " " + chunk[0] + " " + chunk[1]
                        + " " + rle(classes));
                    out.newLine();
                    rleCases++;
                }
                System.out.println("done seed=" + seed + " chunk=" + chunk[0] + "," + chunk[1]);
            }
        }
        out.flush();
        outStream.close();
        System.out.println("oracle OK -> " + args[0]);
    }
}
