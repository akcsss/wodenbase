//! Every version describes edits against a single immutable overflow chain.
//! Offsets refer to the base, so any number of edits can change width.
use super::{error, LobRef, QueryError};
use crate::error::catalog::ER_GET_ERRNO;
use std::sync::Arc;

const MIN_DOCUMENT: usize = 64 * 1024;
pub(super) const INLINE: usize = 12 * 1024;
// Bound the additional stream held during execution, independently of
// the window indexed when looking for alignment.
pub(super) const CAPACITY: usize = 1024 * 1024;
const SEARCH_LIMIT: usize = 60 * 1024;
const LARGE: usize = u16::MAX as usize;
const SPILL_LEN: usize = 4 + 4 + 1 + super::LOB_DESCRIPTOR_LEN;
const MAX_EDITS: usize = 128;
const HEADER: usize = 6; // offset u32 LE, removed u8, inserted u8
const WIDE: u8 = 255; // both counts are followed by u16 lengths
const ANCHOR: usize = 16;
const BLOCK: usize = 512;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) enum JsonDelta {
    #[default]
    Empty,
    Edits(bytes::Bytes),
    // The chain stores the edit stream only, never another descriptor.
    // Only an owned undo descriptor may borrow the base while retaining
    // ownership of the displaced edit stream.
    Spilled {
        physical: u32,
        chain: Arc<LobRef>,
        borrowed_base: bool,
    },
}

fn invalid() -> QueryError {
    error(ER_GET_ERRNO, "invalid JSON overflow delta")
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let n = a
        .chunks_exact(BLOCK)
        .zip(b.chunks_exact(BLOCK))
        .take_while(|(x, y)| x == y)
        .count()
        * BLOCK;
    n + a[n..]
        .iter()
        .zip(&b[n..])
        .take_while(|(x, y)| x == y)
        .count()
}

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a
        .rchunks_exact(BLOCK)
        .zip(b.rchunks_exact(BLOCK))
        .take_while(|(x, y)| x == y)
        .count()
        * BLOCK;
    n + a[..a.len() - n]
        .iter()
        .rev()
        .zip(b[..b.len() - n].iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

// Sample the old bytes and slide across the new ones. The first matching
// window reestablishes alignment after an insertion/deletion. Matching the
// actual byte slices also makes repeated data safe. Limit search to the
// remaining budget, never index a document-sized suffix.
fn next_edit(a: &[u8], b: &[u8], removed_left: usize, inserted_left: usize) -> (usize, usize) {
    if a.len().min(b.len()) < ANCHOR {
        return (a.len(), b.len());
    }
    // Small isolated replacements (especially JSONB length headers) need
    // neither a search table nor a scan of the whole lookahead window.
    for i in 1..=8.min(a.len().min(b.len()) - ANCHOR) {
        if a[i..i + ANCHOR] == b[i..i + ANCHOR] {
            return (i, i);
        }
    }
    // A long insertion can move an intact subtree far beyond the hash
    // lookahead. Probe directly before building a table. Check the full
    // anchor and let common_prefix verify any further bytes.
    if b.len() > 4096 && a.len() >= 2 * ANCHOR {
        let haystack = &b[..b.len().min(inserted_left + ANCHOR)];
        for i in [64, a.len() / 2] {
            if i > removed_left || i + ANCHOR > a.len() {
                continue;
            }
            if let Some(j) = memchr::memmem::find(haystack, &a[i..i + ANCHOR]) {
                let trim = common_suffix(&a[..i], &b[..j]);
                return (i - trim, j - trim);
            }
        }
    }
    // Try nearby anchors first. A large unsuccessful scan must not
    // hash a complete window at every byte of a replacement.
    let limit = a.len().min(removed_left).max(b.len().min(inserted_left));
    for distance in [256, 4096, SEARCH_LIMIT] {
        let stride = if distance > 4096 { 64 } else { ANCHOR };
        let old_end = removed_left.min(distance).min(a.len() - ANCHOR);
        let new_end = inserted_left.min(distance).min(b.len() - ANCHOR);
        let mut anchors = ahash::AHashMap::with_capacity(old_end / stride + 1);
        // A short prefix selects a bit, never a match. Collisions merely
        // trigger a full 16-byte comparison in the map.
        let mut filter = [0u64; 1024];
        let bucket = |window: &[u8]| {
            let prefix = u32::from_le_bytes(window[..4].try_into().unwrap());
            let key = prefix.wrapping_mul(0x9e37_79b9) >> 16;
            ((key >> 6) as usize, 1u64 << (key & 63))
        };
        for i in (0..=old_end).step_by(stride) {
            let window = &a[i..i + ANCHOR];
            let (word, bit) = bucket(window);
            filter[word] |= bit;
            anchors.entry(window).or_insert(i);
        }
        for (j, window) in b.windows(ANCHOR).take(new_end + 1).enumerate() {
            let (word, bit) = bucket(window);
            if filter[word] & bit == 0 {
                continue;
            }
            if let Some(&i) = anchors.get(window) {
                let trim = common_suffix(&a[..i], &b[..j]);
                return (i - trim, j - trim);
            }
        }
        if distance >= limit {
            break;
        }
    }
    (a.len(), b.len())
}

// Each nonempty edit has exactly one representation. Preserve the
// six-byte short header and ten-byte wide header. Two 0xffff counts
// escape to a pair of u32 lengths in the external stream.
fn append_edit(out: &mut Vec<u8>, offset: usize, removed: usize, insert: &[u8]) -> Option<()> {
    if removed == 0 && insert.is_empty() {
        return Some(());
    }
    let width = removed.max(insert.len());
    let extra = if width >= LARGE {
        12
    } else if width >= WIDE as usize {
        4
    } else {
        0
    };
    if width > CAPACITY || out.len() + HEADER + extra + insert.len() > CAPACITY {
        return None;
    }
    let start = u32::try_from(offset).ok()?;
    out.try_reserve(HEADER + extra + insert.len()).ok()?;
    out.extend_from_slice(&start.to_le_bytes());
    if width >= LARGE {
        out.extend_from_slice(&[WIDE; 6]);
        out.extend_from_slice(&(removed as u32).to_le_bytes());
        out.extend_from_slice(&(insert.len() as u32).to_le_bytes());
    } else if width >= WIDE as usize {
        out.extend_from_slice(&[WIDE, WIDE]);
        out.extend_from_slice(&(removed as u16).to_le_bytes());
        out.extend_from_slice(&(insert.len() as u16).to_le_bytes());
    } else {
        out.extend_from_slice(&[removed as u8, insert.len() as u8]);
    }
    out.extend_from_slice(insert);
    Some(())
}

impl JsonDelta {
    pub(super) fn eligible(base: usize, new: usize) -> bool {
        base.min(new) >= MIN_DOCUMENT
            && base.max(new) <= u32::MAX as usize
            && base.abs_diff(new) <= CAPACITY
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Edits(bytes) => bytes,
            _ => &[],
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    pub(crate) fn spill(&self) -> Option<&LobRef> {
        match self {
            Self::Spilled { chain, .. } => Some(chain),
            _ => None,
        }
    }

    pub(super) fn row_bytes(&self) -> usize {
        match self {
            Self::Spilled { .. } => SPILL_LEN,
            Self::Edits(bytes) if bytes.len() > INLINE => SPILL_LEN,
            _ => self.bytes().len(),
        }
    }

    pub(super) fn write_to(&self, out: &mut Vec<u8>) -> Result<(), QueryError> {
        match self {
            Self::Spilled {
                physical,
                chain,
                borrowed_base,
            } => {
                // No valid nonempty edit can start at u32::MAX.
                out.extend_from_slice(&u32::MAX.to_le_bytes());
                out.extend_from_slice(&physical.to_le_bytes());
                out.push(u8::from(*borrowed_base));
                chain.write_to(out)?;
            }
            Self::Edits(b) if b.len() > INLINE => return Err(invalid()),
            _ => out.extend_from_slice(self.bytes()),
        }
        Ok(())
    }

    pub(super) fn read_descriptor(
        bytes: &[u8],
        logical: usize,
        base_page: u64,
        owned_undo: bool,
    ) -> Result<Self, QueryError> {
        if !bytes.starts_with(&u32::MAX.to_le_bytes()) {
            if bytes.len() > INLINE {
                return Err(invalid());
            }
            return Self::decode(bytes, logical);
        }
        if bytes.len() != SPILL_LEN || bytes[8] > u8::from(owned_undo) {
            return Err(invalid());
        }
        let physical = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let chain = LobRef::read_from(&bytes[9..])?;
        if !Self::eligible(physical as usize, logical)
            || chain.first_page_id == 0
            || chain.first_page_id == base_page
            || chain.last_page_id == 0
            || chain.generation == 0
            || !(INLINE + 1..=CAPACITY).contains(&(chain.total_len as usize))
        {
            return Err(invalid());
        }
        Ok(Self::Spilled {
            physical,
            chain: Arc::new(chain),
            borrowed_base: bytes[8] != 0,
        })
    }

    // Outside these physical offsets the old logical prefix and suffix
    // are identical to the base, even for edits that changed width.
    pub(super) fn edit_span(&self) -> Result<(usize, usize), QueryError> {
        let mut rest = self.bytes();
        let mut first = usize::MAX;
        let mut end = 0;
        while !rest.is_empty() {
            let (start, removed, _) = take_edit(&mut rest)?;
            first = first.min(start);
            end = start + removed;
        }
        Ok((first.min(end), end))
    }

    pub(super) fn between(base: &[u8], new: &[u8]) -> Option<Self> {
        if !Self::eligible(base.len(), new.len()) {
            return None;
        }
        Self::between_window(0, base, new)
    }

    // The caller has verified all bytes outside these slices. Offsets
    // in the resulting stream must still address the entire physical base.
    pub(super) fn between_window(origin: usize, base: &[u8], new: &[u8]) -> Option<Self> {
        let suffix = common_suffix(base, new);
        let mut a = &base[..base.len() - suffix];
        let mut b = &new[..new.len() - suffix];
        let mut out = Vec::new();
        let mut removed_left = CAPACITY;
        let mut edits = 0;
        while !a.is_empty() || !b.is_empty() {
            let same = common_prefix(a, b);
            a = &a[same..];
            b = &b[same..];
            edits += 1;
            if edits > MAX_EDITS || out.len() + HEADER > CAPACITY {
                return None;
            }
            let (removed, inserted) = next_edit(a, b, removed_left, CAPACITY - out.len() - HEADER);
            if removed > removed_left {
                return None;
            }
            let start = origin.checked_add(base.len() - suffix - a.len())?;
            append_edit(&mut out, start, removed, &b[..inserted])?;
            removed_left -= removed;
            a = &a[removed..];
            b = &b[inserted..];
        }
        Some(if out.is_empty() {
            Self::Empty
        } else {
            Self::Edits(out.into())
        })
    }

    // When two changed fields flank a large unchanged region, the
    // bounding edit window spans almost the entire document. Find the
    // longest gap copied by the last version, and map it straight back
    // to its physical offset. Never chain edits or trust a sample alone.
    pub(super) fn reuse_gap(&self, physical: usize, old: &[u8], new: &[u8]) -> Option<Self> {
        if new.len() <= physical + INLINE || self.bytes().is_empty() {
            return None;
        }
        let (mut src, mut dst) = (0usize, 0usize);
        let mut gap = (0, 0, 0);
        let mut rest = self.bytes();
        while !rest.is_empty() {
            let (pos, removed, insert) = take_edit(&mut rest).ok()?;
            let len = pos.checked_sub(src)?;
            if len > gap.2 {
                gap = (src, dst, len);
            }
            src = pos + removed;
            dst += len + insert.len();
        }
        let tail = physical.checked_sub(src)?;
        if tail > gap.2 {
            gap = (src, dst, tail);
        }
        let (base_start, old_start, len) = gap;
        // Only coalesce small gaps around the edits. A sparse change to
        // a different field must not turn into a large replacement.
        if physical - len > 1024 || len < INLINE {
            return None;
        }
        let stable = old.get(old_start..old_start + len)?;
        let pos = if new.ends_with(stable) {
            new.len() - len
        } else if new.starts_with(stable) {
            0
        } else {
            // Bound the search by the possible displacement, not by the
            // size of an unchanged multi-megabyte value.
            let search = new.get(..new.len() - len + ANCHOR)?;
            let at = memchr::memmem::find(search, &stable[..ANCHOR])?;
            if new.get(at..at + len)? != stable {
                return None;
            }
            at
        };
        let mut out = Vec::new();
        out.try_reserve_exact(new.len() - len + 2 * (HEADER + 12))
            .ok()?;
        append_edit(&mut out, 0, base_start, &new[..pos])?;
        append_edit(
            &mut out,
            base_start + len,
            physical - base_start - len,
            &new[pos + len..],
        )?;
        Some(Self::Edits(out.into()))
    }

    // Validate all physical and logical boundaries before publishing a
    // descriptor, even for projections that won't open the overflow file.
    pub(super) fn decode(bytes: &[u8], logical: usize) -> Result<Self, QueryError> {
        Self::validate(bytes, logical)?;
        Ok(if bytes.is_empty() {
            Self::Empty
        } else {
            Self::Edits(bytes::Bytes::copy_from_slice(bytes))
        })
    }

    pub(super) fn decode_stream(bytes: Vec<u8>, logical: usize) -> Result<Self, QueryError> {
        Self::validate(&bytes, logical)?;
        Ok(Self::Edits(bytes.into()))
    }

    fn validate(bytes: &[u8], logical: usize) -> Result<(), QueryError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() > CAPACITY {
            return Err(invalid());
        }
        let mut rest = bytes;
        let (mut source, mut dest, mut removed_total, mut edits) = (0, 0usize, 0, 0);
        while !rest.is_empty() {
            let (pos, removed, insert) = take_edit(&mut rest)?;
            if (edits > 0 && pos <= source) || (removed == 0 && insert.is_empty()) {
                return Err(invalid());
            }
            edits += 1;
            removed_total += removed;
            if edits > MAX_EDITS || removed_total > CAPACITY {
                return Err(invalid());
            }
            dest = dest
                .checked_add(pos - source)
                .and_then(|v| v.checked_add(insert.len()))
                .filter(|&v| v <= logical)
                .ok_or_else(invalid)?;
            source = pos.checked_add(removed).ok_or_else(invalid)?;
        }
        let physical = source.checked_add(logical - dest).ok_or_else(invalid)?;
        if !Self::eligible(physical, logical) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn base_len(&self, logical: usize) -> usize {
        if let Self::Spilled { physical, .. } = self {
            return *physical as usize;
        }
        let mut len = logical;
        let mut rest = self.bytes();
        while !rest.is_empty() {
            let (_, removed, insert) = take_edit(&mut rest).expect("validated delta");
            len -= insert.len();
            len += removed;
        }
        len
    }

    // Translate the window using separate physical and logical cursors.
    pub(super) fn range(
        &self,
        mut start: usize,
        end: usize,
        mut read: impl FnMut(usize, usize) -> Result<Vec<u8>, QueryError>,
    ) -> Result<Vec<u8>, QueryError> {
        if start == end {
            return Ok(Vec::new());
        }
        let (mut source, mut dest) = (0, 0);
        let mut rest = self.bytes();
        // A slice contained entirely in the unchanged tail returns the
        // base reader's buffer directly. Admit a separate buffer only once
        // the first edit contributes to this range.
        let mut out = Vec::new();
        while !rest.is_empty() {
            let (pos, removed, insert) = take_edit(&mut rest)?;
            let before = dest + (pos - source);
            if before >= end {
                break;
            }
            if out.capacity() == 0 && start < before + insert.len() {
                crate::engine::executor::mem_budget::try_reserve_vec_exact(
                    &mut out,
                    end - start,
                    "JSON LOB range",
                )?;
            }
            if start < before {
                out.extend(read(source + (start - dest), before - start)?);
                start = before;
            }
            let after = before + insert.len();
            if start < after {
                out.extend_from_slice(&insert[start - before..end.min(after) - before]);
                start = end.min(after);
                if start == end {
                    return Ok(out);
                }
            }
            source = pos + removed;
            dest = after;
        }
        let tail = read(source + (start - dest), end - start)?;
        if out.is_empty() {
            return Ok(tail);
        }
        out.extend(tail);
        Ok(out)
    }

    // Make enough headroom once for the maximum positive displacement.
    // Each unchanged span is moved at most twice, even for many resizes.
    pub(super) fn apply(&self, bytes: &mut Vec<u8>) -> Result<(), QueryError> {
        if self.bytes().is_empty() {
            return Ok(());
        }
        let old_len = bytes.len();
        let mut rest = self.bytes();
        let (mut shift, mut growth, mut removed_total) = (0usize, 0usize, 0usize);
        while !rest.is_empty() {
            let (pos, removed, insert) = take_edit(&mut rest)?;
            if pos + removed > old_len {
                return Err(invalid());
            }
            growth += insert.len();
            removed_total += removed;
            // Appends and edits touching the tail need capacity but
            // cannot displace any unread bytes.
            if pos + removed < old_len {
                shift = shift.max(growth.saturating_sub(removed_total));
            }
        }
        let extra = shift.max(growth.saturating_sub(removed_total));
        if extra != 0 {
            bytes.try_reserve_exact(extra).map_err(|_| {
                error(
                    crate::error::catalog::ER_OUTOFMEMORY,
                    "cannot grow JSON overflow value",
                )
            })?;
            bytes.resize(old_len + extra, 0);
            if shift != 0 {
                bytes.copy_within(..old_len, shift);
            }
        }
        let (mut src, mut dst) = (0, 0);
        rest = self.bytes();
        while !rest.is_empty() {
            let (pos, removed, insert) = take_edit(&mut rest)?;
            if src + shift != dst {
                bytes.copy_within(src + shift..pos + shift, dst);
            }
            dst += pos - src;
            bytes[dst..dst + insert.len()].copy_from_slice(insert);
            dst += insert.len();
            src = pos + removed;
        }
        if src + shift != dst {
            bytes.copy_within(src + shift..old_len + shift, dst);
        }
        bytes.truncate(dst + old_len - src);
        Ok(())
    }
}

fn take_edit<'a>(rest: &mut &'a [u8]) -> Result<(usize, usize, &'a [u8]), QueryError> {
    let h = rest.get(..HEADER).ok_or_else(invalid)?;
    let start = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
    let (header, removed, inserted) = match (h[4], h[5]) {
        (WIDE, WIDE) => {
            let ext = rest.get(HEADER..HEADER + 4).ok_or_else(invalid)?;
            let a = u16::from_le_bytes(ext[..2].try_into().unwrap()) as usize;
            let b = u16::from_le_bytes(ext[2..].try_into().unwrap()) as usize;
            if a == LARGE && b == LARGE {
                let big = rest.get(HEADER + 4..HEADER + 12).ok_or_else(invalid)?;
                let a = u32::from_le_bytes(big[..4].try_into().unwrap()) as usize;
                let b = u32::from_le_bytes(big[4..].try_into().unwrap()) as usize;
                if !(LARGE..=CAPACITY).contains(&a.max(b)) {
                    return Err(invalid());
                }
                (HEADER + 12, a, b)
            } else {
                if a.max(b) < WIDE as usize || a.max(b) >= LARGE {
                    return Err(invalid());
                }
                (HEADER + 4, a, b)
            }
        }
        (WIDE, _) | (_, WIDE) => return Err(invalid()),
        (a, b) => (HEADER, a as usize, b as usize),
    };
    let end = header + inserted;
    let insert = rest.get(header..end).ok_or_else(invalid)?;
    *rest = &rest[end..];
    Ok((start, removed, insert))
}
