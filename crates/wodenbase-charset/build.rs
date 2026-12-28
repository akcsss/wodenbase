//! Project the checked-in MySQL BMP records into independently linkable tables.
//! Encoding-only clients need neither collation weights nor case mappings.
use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for charset in ["gbk", "gb18030"] {
        let path = format!("src/charset/{charset}_bmp.bin");
        println!("cargo:rerun-if-changed={path}");
        let records = fs::read(path).unwrap();
        assert_eq!(records.len(), 65536 * 12);
        let mut codes = Vec::with_capacity(65536 * 4);
        let mut weights = Vec::with_capacity(65536 * 4);
        let mut cases = Vec::with_capacity(65536 * 4);
        for (cp, record) in records.chunks_exact(12).enumerate() {
            codes.extend_from_slice(&record[..4]);
            // Preserve unmappable scalars without a second lookup at runtime.
            if record[..4] == u32::MAX.to_le_bytes() {
                weights.extend_from_slice(&u32::MAX.to_le_bytes());
                cases.extend_from_slice(&(cp as u32 * 0x10001).to_le_bytes());
            } else {
                assert_ne!(record[4..8], u32::MAX.to_le_bytes());
                weights.extend_from_slice(&record[4..8]);
                cases.extend_from_slice(&record[8..]);
            }
        }
        for (kind, bytes) in [("codes", codes), ("weights", weights), ("cases", cases)] {
            fs::write(out.join(format!("{charset}_{kind}.bin")), bytes).unwrap();
        }
    }
}
