//! Fast test for plain text-protocol rows. Quoting and escaping are always
//! handled by the existing field encoder when the test is inconclusive.

#[inline]
fn scalar(s: &[u8]) -> bool {
    s.iter()
        .any(|c| matches!(*c, 0 | b'\n' | b'\r' | b'"' | b',' | b'\\'))
}

#[inline]
pub fn special(s: &[u8]) -> bool {
    if s.len() < 16 {
        return scalar(s);
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon(s)
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
    {
        #[cfg(target_arch = "x86_64")]
        if s.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 and the 32-byte minimum are checked above.
            return unsafe { avx2::<false>(s) != 0 };
        }
        memchr::memchr3(b'\n', b'\r', 0, s).is_some()
            || memchr::memchr3(b'\\', b'"', b',', s).is_some()
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2<const COUNT: bool>(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    // Shuffle both nibbles. A bit in LO identifies a high nibble that
    // matches this low nibble. 0x2c and 0x5c share the low nibble c.
    const LO: [u8; 16] = [1, 0, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 4 | 32, 1, 0, 0];
    const HI: [u8; 16] = [1, 0, 4, 0, 0, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert!(bytes.len() >= 32);
    // SAFETY: both lookup tables are exactly 16 bytes. pos is at most
    // len-32, including the overlapping tail. No padded input is required.
    unsafe {
        let lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(LO.as_ptr().cast()));
        let hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(HI.as_ptr().cast()));
        let mask = _mm256_set1_epi8(15);
        let mut hits = _mm256_setzero_si256();
        let mut count = 0;
        let end = bytes.len() - 32;
        let mut pos = 0;
        loop {
            let data = _mm256_loadu_si256(bytes.as_ptr().add(pos).cast());
            let a = _mm256_shuffle_epi8(lo, _mm256_and_si256(data, mask));
            let b = _mm256_shuffle_epi8(hi, _mm256_and_si256(_mm256_srli_epi16::<4>(data), mask));
            let matches = _mm256_and_si256(a, b);
            if COUNT {
                // The overlapping final load contributes only new bytes.
                let skip = if pos == end {
                    (32 - bytes.len() % 32) % 32
                } else {
                    0
                };
                let bits =
                    !(_mm256_movemask_epi8(_mm256_cmpeq_epi8(matches, _mm256_setzero_si256()))
                        as u32);
                count += (bits >> skip).count_ones() as usize;
            } else {
                hits = _mm256_or_si256(hits, matches);
            }
            if pos == end {
                break;
            }
            pos = (pos + 32).min(end);
        }
        if COUNT {
            count
        } else {
            (_mm256_testz_si256(hits, hits) == 0) as usize
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline]
fn neon(s: &[u8]) -> bool {
    use std::arch::aarch64::*;
    // The low five bits of 00, 0A, 0D, 22, 2C and 5C are distinct.
    // An unused slot i holds a byte with a different low-five-bit index.
    const LUT: [u8; 32] = {
        let mut a = [0u8; 32];
        a[10] = 10;
        a[13] = 13;
        a[2] = 34;
        a[12] = 44;
        a[28] = 92;
        a
    };
    assert!(s.len() >= 16);
    // SAFETY: NEON is enabled for this target. Each load reads 16 bytes
    // wholly within s or LUT. The final load overlaps the preceding block
    // if the field length is not divisible by 16.
    unsafe {
        let table = vld1q_u8_x2(LUT.as_ptr());
        let mask = vdupq_n_u8(31);
        let mut found = vdupq_n_u8(0);
        let end = s.len() - 16;
        let mut pos = 0;
        loop {
            let data = vld1q_u8(s.as_ptr().add(pos));
            let byte = vqtbl2q_u8(table, vandq_u8(data, mask));
            found = vorrq_u8(found, vceqq_u8(byte, data));
            if pos == end {
                break;
            }
            pos = (pos + 16).min(end);
        }
        vmaxvq_u8(found) != 0
    }
}

// For short, non-null text cells the one-byte length prefixes occupy exactly
// the space needed for commas. Never leave a partial row on fallback.
// On wide rows count special bytes and subtract those at prefix offsets.
// This avoids treating a ten-byte field length as a literal newline.
#[inline]
pub fn plain_row(out: &mut Vec<u8>, packet: &[u8], columns: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    if columns >= 6
        && packet.len() >= 32
        && packet.len() <= columns.saturating_mul(251)
        && std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("popcnt")
    {
        // SAFETY: feature tests and the input length guard both loads.
        return unsafe { counted_row(out, packet, columns) };
    }
    plain_row_if(out, packet, columns, special)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,popcnt")]
unsafe fn counted_row(out: &mut Vec<u8>, packet: &[u8], columns: usize) -> bool {
    // SAFETY: the caller verified AVX2 and packet.len() >= 32.
    let hits = unsafe { avx2::<true>(packet) };
    if hits > columns {
        return false;
    }
    write_plain::<true>(out, packet, columns, hits)
}

#[inline]
fn plain_row_if(
    out: &mut Vec<u8>,
    packet: &[u8],
    columns: usize,
    check: impl FnOnce(&[u8]) -> bool,
) -> bool {
    if packet.is_empty() || packet.len() > columns.saturating_mul(251) || check(packet) {
        return false;
    }
    write_plain::<false>(out, packet, columns, 0)
}

#[inline]
fn write_plain<const COUNT: bool>(
    out: &mut Vec<u8>,
    packet: &[u8],
    columns: usize,
    hits: usize,
) -> bool {
    let mut prefixes = 0;
    let start = out.len();
    out.extend_from_slice(&packet[1..]);
    let mut pos = 0;
    for i in 0..columns {
        let Some(&len) = packet.get(pos) else {
            out.truncate(start);
            return false;
        };
        if COUNT {
            prefixes += usize::from(matches!(len, b'\n' | b'\r' | b'"' | b',' | b'\\'));
        }
        if len == 0 || len >= 251 || (len == 4 && packet.get(pos + 1..pos + 5) == Some(b"NULL")) {
            out.truncate(start);
            return false;
        }
        if i != 0 {
            out[start + pos - 1] = b','
        }
        pos += 1 + len as usize;
    }
    if pos != packet.len() || prefixes != hits {
        out.truncate(start);
        return false;
    }
    out.push(b'\n');
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_byte_and_tail() {
        for len in [
            0, 1, 8, 15, 16, 17, 31, 32, 33, 60, 63, 64, 65, 120, 191, 192, 193, 255, 513,
        ] {
            let mut row = vec![b'x'; len];
            assert!(!special(&row));
            for i in 0..len {
                for b in 0..=255 {
                    row[i] = b;
                    assert_eq!(special(&row), scalar(&[b]), "len={len} index={i} byte={b}");
                }
                row[i] = b'x';
            }
        }
    }
    #[test]
    fn length_bytes_and_real_specials() {
        for tail in 1..=96 {
            let mut bytes = vec![];
            let mut expected = vec![];
            let mut fields = vec![];
            for len in [10, 13, 34, 44, 92, tail] {
                bytes.push(len);
                let field = vec![b'x'; len as usize];
                fields.push(bytes.len()..bytes.len() + field.len());
                bytes.extend_from_slice(&field);
                expected.extend_from_slice(&field);
                expected.push(b',');
            }
            *expected.last_mut().unwrap() = b'\n';
            let mut out = vec![];
            let used = plain_row(&mut out, &bytes, 6);
            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("popcnt")
            {
                assert!(used);
            }
            if used {
                assert_eq!(out, expected);
            }
            for i in fields.into_iter().flatten() {
                for b in [0, b'\n', b'\r', b',', b'"', b'\\'] {
                    bytes[i] = b;
                    let before = out.len();
                    assert!(!plain_row(&mut out, &bytes, 6));
                    assert_eq!(out.len(), before);
                }
                bytes[i] = b'x';
            }
        }
    }

    #[test]
    fn packet_fallback_is_atomic() {
        let mut out = b"before\n".to_vec();
        for bad in [
            b"\x01a\x04NULL".as_slice(),
            b"\x01a\x01,",
            b"\x01a\x00",
            b"\x01a\xfb",
            b"\x01a\xfc",
            b"\x01a\x04abc",
            b"\x01a\x01bc",
            b"\x01a",
        ] {
            assert!(!plain_row(&mut out, bad, 2));
            assert_eq!(out, b"before\n");
        }
        assert!(plain_row(&mut out, b"\x01a\x02bc", 2));
        assert_eq!(out, b"before\na,bc\n");
    }
}

#[cfg(test)]
mod measurements {
    use super::*;
    use std::{hint::black_box, time::Instant};

    fn memchr_scan(b: &[u8]) -> bool {
        memchr::memchr3(b'\n', b'\r', 0, b).is_some()
            || memchr::memchr3(b'\\', b'"', b',', b).is_some()
    }

    #[test]
    #[ignore = "wide-row CPU microbenchmark"]
    fn wide_rows() {
        let mut packet = vec![];
        let mut expected = vec![];
        for s in [
            "10042",
            "2026-01-01",
            "2026-02-01",
            "2026-03-01",
            "0.05",
            "256.15",
            "45",
            "signed text",
            "2026-03-02",
            "unused",
        ] {
            packet.push(s.len() as u8);
            packet.extend_from_slice(s.as_bytes());
            expected.extend_from_slice(s.as_bytes());
            expected.push(b',');
        }
        *expected.last_mut().unwrap() = b'\n';
        for counted in [false, true] {
            let mut samples = vec![];
            let mut out = Vec::with_capacity(1024);
            for _ in 0..7 {
                let start = Instant::now();
                for _ in 0..500_000 {
                    out.clear();
                    let b = black_box(packet.as_slice());
                    let fast = if counted {
                        plain_row(&mut out, b, 10)
                    } else {
                        plain_row_if(&mut out, b, 10, special)
                    };
                    if !fast {
                        let mut b = b;
                        while !b.is_empty() {
                            let n = b[0] as usize;
                            let cell = &b[1..=n];
                            assert!(!special(cell));
                            out.extend_from_slice(cell);
                            b = &b[n + 1..];
                            out.push(if b.is_empty() { b'\n' } else { b',' });
                        }
                    }
                    black_box(&out);
                }
                assert_eq!(out, expected);
                samples.push(start.elapsed().as_nanos() as f64 / 500_000.);
            }
            samples.sort_by(f64::total_cmp);
            println!("counted={counted}: {:.2} ns/row", samples[3]);
        }
    }

    // This deliberately retains the previous two-pass scanner as a reference.
    fn fields(out: &mut Vec<u8>, mut packet: &[u8]) {
        for col in 0..4 {
            if col > 0 {
                out.push(b',');
            }
            let len = packet[0] as usize;
            let bytes = &packet[1..1 + len];
            assert!(!bytes.is_empty() && bytes != b"NULL" && !memchr_scan(bytes));
            out.extend_from_slice(bytes);
            packet = &packet[1 + len..];
        }
        out.push(b'\n');
    }

    fn packet(id: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        for v in [
            id.to_string(),
            (id % 1000).to_string(),
            format!("{id:c<120}"),
            format!("{id:x<60}"),
        ] {
            buf.push(v.len() as u8);
            buf.extend_from_slice(v.as_bytes());
        }
        buf
    }

    #[test]
    #[ignore = "CPU-only measurement, run with --release --ignored --nocapture"]
    fn csv_kernels() {
        let inputs: Vec<_> = (1_000_001..1_008_193).map(packet).collect();
        let mut out = Vec::with_capacity(2_000_000);
        let mut expected = vec![];
        for packet in &inputs {
            fields(&mut expected, packet);
        }
        let mut times = [vec![], vec![], vec![], vec![]];
        for pass in 0..=7 {
            for j in 0..4 {
                let i = (pass + j) % 4;
                let start = Instant::now();
                for _ in 0..128 {
                    out.clear();
                    for row in &inputs {
                        let b = black_box(row.as_slice());
                        match i {
                            0 => fields(&mut out, b),
                            1 => assert!(plain_row_if(&mut out, b, 4, scalar)),
                            2 => assert!(plain_row_if(&mut out, b, 4, memchr_scan)),
                            _ => assert!(plain_row(&mut out, b, 4)),
                        }
                    }
                    black_box(&out);
                }
                let ns = start.elapsed().as_nanos() as f64 / (inputs.len() * 128) as f64;
                assert_eq!(out, expected);
                if pass > 0 {
                    times[i].push(ns)
                }
            }
        }
        for (label, mut ns) in ["previous fields", "scalar row", "memchr row", "native row"]
            .into_iter()
            .zip(times)
        {
            ns.sort_by(f64::total_cmp);
            println!("{label} {:.2} ns/row; samples {ns:?}", ns[3]);
        }
    }
}
