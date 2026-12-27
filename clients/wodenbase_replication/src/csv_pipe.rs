//! Convert the dump writer's quoted CSV to backslash-delimited LOAD DATA
//! fields in flight. Input checksums and on-disk CSV stay unchanged.
use crate::storage::Artifact;
use std::{
    io::{self, Read},
    path::Path,
    sync::mpsc::{sync_channel, Receiver, SyncSender},
};

const BLOCK: usize = 256 * 1024;

// Only the dump dialect is accepted: quoted fields use backslash escapes,
// and embedded newlines are written as the two bytes backslash + n.
#[derive(Default)]
struct Unquote {
    inside: bool,
    escaped: bool,
    field_start: bool,
    closed: bool,
    partial: bool,
}

impl Unquote {
    fn new() -> Self {
        Self {
            field_start: true,
            ..Self::default()
        }
    }

    fn convert(&mut self, mut bytes: &[u8], dst: &mut Vec<u8>) -> io::Result<()> {
        if let Some(b) = bytes.last() {
            self.partial = *b != b'\n';
        }
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid quoted CSV field");
        while !bytes.is_empty() {
            if self.escaped {
                dst.push(bytes[0]);
                bytes = &bytes[1..];
                self.escaped = false;
                continue;
            }
            if self.closed {
                if !matches!(bytes[0], b',' | b'\n') {
                    return Err(invalid());
                }
                self.closed = false;
            }
            // Outside quotes we can copy whole runs of fields. Inside quotes
            // only a backslash, a quote or a data comma needs intervention.
            let end = if self.inside {
                memchr::memchr3(b'"', b'\\', b',', bytes)
            } else {
                memchr::memchr(b'"', bytes)
            }
            .unwrap_or(bytes.len());
            let (prefix, tail) = bytes.split_at(end);
            dst.extend_from_slice(prefix);
            if !self.inside && !prefix.is_empty() {
                self.field_start = matches!(prefix.last(), Some(b',' | b'\n'));
            }
            let Some((&b, rest)) = tail.split_first() else {
                break;
            };
            match b {
                b'"' if self.inside => {
                    self.inside = false;
                    self.closed = true;
                    self.field_start = false
                }
                b'"' if self.field_start => {
                    self.inside = true;
                    self.field_start = false
                }
                b'\\' => {
                    self.escaped = true;
                    dst.push(b'\\')
                }
                b',' => dst.extend_from_slice(br"\,"),
                _ => return Err(invalid()),
            }
            bytes = rest;
        }
        Ok(())
    }
    fn finish(&self) -> io::Result<()> {
        if self.partial || self.inside || self.escaped || self.closed || !self.field_start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete CSV part",
            ));
        }
        Ok(())
    }
}

fn read_part(
    root: &Path,
    file: &Artifact,
    quoted: bool,
    buf: &mut [u8],
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut input = file.open(root).map_err(io::Error::other)?;
    let mut state = Unquote::new();
    let mut block = Vec::new();
    loop {
        let n = input.read(buf)?;
        if n == 0 {
            break;
        }
        if quoted {
            block.clear();
            state.convert(&buf[..n], &mut block)?;
            if !block.is_empty() {
                emit(&block)?
            }
        } else {
            emit(&buf[..n])?
        }
    }
    if quoted {
        state.finish()?
    }
    Ok(())
}

// Each lane owns one in-flight block. Retire blocks in submission order,
// so a slow parser applies backpressure without reordering clustered keys.
type Lane = (SyncSender<Vec<u8>>, Receiver<io::Result<Vec<u8>>>);

fn retire(lane: &Lane, emit: &mut impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let block = lane
        .1
        .recv()
        .map_err(|_| io::Error::other("CSV worker stopped"))??;
    emit(&block)
}

fn parallel_part(
    root: &Path,
    file: &Artifact,
    buf: &mut [u8],
    pool: &[Lane],
    emit: &mut impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut input = file.open(root).map_err(io::Error::other)?;
    let (mut next, mut sent, mut used) = (0, 0, 0);
    let mut long = None::<Unquote>;
    let mut scratch = Vec::new();
    loop {
        let n = input.read(&mut buf[used..])?;
        if n == 0 {
            if used != 0 || long.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete CSV part",
                ));
            }
            break;
        }
        used += n;
        // All embedded LF bytes are escaped by the writer. Keep a partial
        // record for the next block, never splitting it across parsers.
        let end = memchr::memrchr(b'\n', &buf[..used]).map(|i| i + 1);
        if end.is_none() && used < buf.len() {
            continue;
        }
        let size = end.unwrap_or(used);
        if long.is_some() || end.is_none() {
            // Stream oversized rows with constant memory.
            while next < sent {
                retire(&pool[next % pool.len()], emit)?;
                next += 1;
            }
            scratch.clear();
            let state = long.get_or_insert_with(Unquote::new);
            state.convert(&buf[..size], &mut scratch)?;
            if end.is_some() {
                state.finish()?;
                long = None;
            }
            if !scratch.is_empty() {
                emit(&scratch)?;
            }
        } else {
            if sent - next == pool.len() {
                retire(&pool[next % pool.len()], emit)?;
                next += 1;
            }
            pool[sent % pool.len()]
                .0
                .send(buf[..size].to_vec())
                .map_err(|_| io::Error::other("CSV worker stopped"))?;
            sent += 1;
        }
        buf.copy_within(size..used, 0);
        used -= size;
    }
    for i in next..sent {
        retire(&pool[i % pool.len()], emit)?;
    }
    Ok(())
}

pub(crate) fn upload(
    root: &Path,
    files: &[(Artifact, bool)],
    lanes: usize,
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0; BLOCK];
    std::thread::scope(|scope| {
        let mut pool = Vec::new();
        if lanes >= 2 && files.iter().any(|(_, quoted)| *quoted) {
            for _ in 0..lanes {
                let (tx, input) = sync_channel::<Vec<u8>>(1);
                let (output, rx) = sync_channel(1);
                pool.push((tx, rx));
                std::thread::Builder::new()
                    .name("csv-parse".into())
                    .spawn_scoped(scope, move || {
                        for bytes in input {
                            let mut dst = Vec::with_capacity(bytes.len());
                            let mut state = Unquote::new();
                            let result = state
                                .convert(&bytes, &mut dst)
                                .and_then(|_| state.finish())
                                .map(|()| dst);
                            if output.send(result).is_err() {
                                break;
                            }
                        }
                    })?;
            }
        }
        for (file, quoted) in files {
            if *quoted && !pool.is_empty() {
                parallel_part(root, file, &mut buf, &pool, &mut emit)?
            } else {
                read_part(root, file, *quoted, &mut buf, &mut emit)?
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_boundaries() {
        let line = b"1,\"a,b\",\"c\\\"d\",\"e\\\\,f\",\\N,\"\",\"NULL\",\"\\\\N\",\"x\\ny\"\n";
        let expected = b"1,a\\,b,c\\\"d,e\\\\\\,f,\\N,,NULL,\\\\N,x\\ny\n";
        for n in 1..=line.len() {
            let mut state = Unquote::new();
            let mut out = vec![];
            for bytes in line.chunks(n) {
                state.convert(bytes, &mut out).unwrap()
            }
            state.finish().unwrap();
            assert_eq!(out, expected);
        }
        for line in [b"abc\"x\"\n".as_slice(), b"\"a", b"\"x\"b", b"\"x\\"] {
            let mut state = Unquote::new();
            assert!(state
                .convert(line, &mut vec![])
                .and_then(|_| state.finish())
                .is_err());
        }
    }

    #[test]
    fn preserve_order_and_stop_on_error() -> io::Result<()> {
        let d = tempfile::tempdir()?;
        let mut files = vec![];
        let mut expect = vec![];
        for i in 0..7 {
            let name = format!("{i}.csv");
            let line = format!("{i},\"a,b\"\n");
            let mut text = line.repeat(75000);
            if i == 2 {
                let huge = "a".repeat(BLOCK * 3);
                text = format!("2,\"{huge},b\"\n{text}");
                expect.extend_from_slice(format!("2,{huge}\\,b\n").as_bytes());
            }
            std::fs::write(d.path().join(&name), &text)?;
            expect.extend_from_slice(format!("{i},a\\,b\n").repeat(75000).as_bytes());
            files.push((
                Artifact {
                    path: name,
                    blake3: String::new(),
                    inline: None,
                },
                true,
            ));
        }
        let mut got = vec![];
        upload(d.path(), &files, 3, |b| {
            got.extend_from_slice(b);
            Ok(())
        })?;
        assert_eq!(got, expect);
        assert!(upload(d.path(), &files, 3, |_| Err(io::Error::other("cancel"))).is_err());
        files[1].0.path = "nonexistent".into();
        assert!(upload(d.path(), &files, 3, |_| Ok(())).is_err());
        Ok(())
    }
}
