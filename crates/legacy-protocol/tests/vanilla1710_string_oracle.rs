//! Golden strings measured by calling `et.a(String)` and `et.c(int)` in the
//! unmodified Java 1.7.10 client jar (SHA-1 e80d9b3bf5085002218d4be59e668bac718abbc6).
//! Expected bytes are literals rather than being derived from this codec.
use legacy_protocol::{write_string, Cursor};

#[test]
fn official_1710_string_vectors_encode_and_decode() {
    for (value, bytes) in [
        ("", &b"\x00"[..]),
        ("A", &b"\x01A"[..]),
        ("localhost", &b"\x09localhost"[..]),
        ("é", &b"\x02\xc3\xa9"[..]),
        ("😀", &b"\x04\xf0\x9f\x98\x80"[..]),
    ] {
        let mut encoded = Vec::new();
        write_string(value, &mut encoded).unwrap();
        assert_eq!(encoded, bytes, "Java 1.7.10 string {value:?}");
        let mut input = Cursor::new(bytes);
        assert_eq!(input.read_string(255).unwrap(), value);
        input.finish().unwrap();
    }
}

#[test]
fn official_1710_string_length_is_varint_byte_length() {
    let value = "x".repeat(128);
    let mut expected = vec![0x80, 0x01];
    expected.extend_from_slice(value.as_bytes());
    let mut encoded = Vec::new();
    write_string(&value, &mut encoded).unwrap();
    assert_eq!(encoded, expected);
    let mut input = Cursor::new(&expected);
    assert_eq!(input.read_string(128).unwrap(), value);
    input.finish().unwrap();
}

#[test]
fn writer_uses_java_encoded_byte_limit() {
    let mut output = Vec::new();
    write_string(&"x".repeat(32767), &mut output).unwrap();
    assert_eq!(&output[..3], &[0xff, 0xff, 0x01]);
    let before = output.clone();
    assert!(write_string(&"x".repeat(32768), &mut output).is_err());
    assert_eq!(output, before, "a rejected string must not append a prefix");
}
