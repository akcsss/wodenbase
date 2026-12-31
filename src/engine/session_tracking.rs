//! Optional classic protocol tracking. Keep commit attribution on the
//! connection handle shared with workers, never infer ownership from a
//! difference between two server-wide snapshots.
use super::api::SessionContext;
use crate::mysql::protocol::{
    write_lenenc_int, SESSION_TRACK_GTIDS, SESSION_TRACK_TRANSACTION_CHARACTERISTICS,
    SESSION_TRACK_TRANSACTION_STATE,
};
use crate::storage::IsolationLevel;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub(crate) static GTIDS: AtomicU8 = AtomicU8::new(0);
pub(crate) static TRANSACTION_INFO: AtomicU8 = AtomicU8::new(0);
const OWN_GTID: u8 = 1;
const ALL_GTIDS: u8 = 2;
const CHARACTERISTICS: u8 = 2;

#[derive(Default, Debug)]
pub(crate) struct Published {
    enabled: AtomicBool,
    pending: Mutex<crate::gtid::GtidSet>,
}

impl Published {
    pub(crate) fn record(&self, gtid: &str) {
        if self.enabled.load(Ordering::Relaxed) {
            self.pending.lock().insert(gtid);
        }
    }

    fn take(&self) -> String {
        std::mem::take(&mut *self.pending.lock()).render()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Tracking {
    pub gtids: u8,
    pub transaction_info: u8,
    skip_snapshot: bool,
    pending_read: std::cell::Cell<bool>,
    pending_write: bool,
    txn: Option<Box<Transaction>>,
}

impl Default for Tracking {
    fn default() -> Self {
        Self {
            gtids: GTIDS.load(Ordering::Relaxed),
            transaction_info: TRANSACTION_INFO.load(Ordering::Relaxed),
            skip_snapshot: false,
            pending_read: Default::default(),
            pending_write: false,
            txn: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Transaction {
    previous: Option<[u8; 8]>,
    characteristics: Option<String>,
    isolation: Option<IsolationLevel>,
    access: Option<bool>,
    snapshot: bool,
    read: bool,
    written: bool,
    result: bool,
}

fn encode(buf: &mut Vec<u8>, kind: u8, data: &[u8]) {
    let mut inner = Vec::with_capacity(data.len() + 10);
    if kind == SESSION_TRACK_GTIDS {
        inner.push(0); // GTID set in text format
    }
    write_lenenc_int(&mut inner, data.len() as u64);
    inner.extend_from_slice(data);
    buf.push(kind);
    write_lenenc_int(buf, inner.len() as u64);
    buf.extend_from_slice(&inner);
}

impl Tracking {
    pub(crate) fn active(&self) -> bool {
        self.gtids != 0 || self.transaction_info != 0
    }

    pub(crate) fn set_transaction_info(&mut self, mode: u8) {
        if mode != self.transaction_info {
            self.transaction_info = mode;
            if mode == 0 {
                self.txn = None;
            } else if let Some(t) = self.txn.as_mut() {
                t.characteristics = None;
            }
        }
    }

    pub(crate) fn skip_gtid_snapshot(&mut self) {
        self.skip_snapshot = true;
    }

    fn discard_statement(&mut self) {
        self.pending_read.set(false);
        self.pending_write = false;
    }

    pub(crate) fn end(&mut self) {
        self.discard_statement();
        if let Some(t) = self.txn.as_mut() {
            t.isolation = None;
            t.access = None;
            t.snapshot = false;
            t.written = false;
            t.read = false;
            t.result = false;
        }
    }
}

impl SessionContext {
    pub(crate) fn set_track_gtids(&mut self, mode: u8) {
        self.tracking.gtids = mode;
        self.tracking.skip_snapshot = true;
        self.sync_gtid_capture();
    }

    pub(crate) fn sync_gtid_capture(&self) {
        if let Some(handle) = &self.cancel_handle {
            let published = &handle.session_handle_ref().published;
            let enabled = self.collect_session_track && self.tracking.gtids == OWN_GTID;
            if published.enabled.swap(enabled, Ordering::Relaxed) {
                *published.pending.lock() = Default::default();
            }
        }
    }

    pub(crate) fn discard_notifications(&mut self) {
        self.pending_session_track_sysvars.clear();
        self.pending_session_track_schema = None;
        self.session_state_changed = false;
        self.tracking.skip_snapshot = false;
        self.tracking.discard_statement();
        if self.collect_session_track && self.tracking.gtids == OWN_GTID {
            if let Some(handle) = &self.cancel_handle {
                *handle.session_handle_ref().published.pending.lock() = Default::default();
            }
        }
    }

    fn transaction_tracker(&mut self) -> Option<&mut Transaction> {
        if self.collect_session_track && self.tracking.transaction_info != 0 {
            return Some(self.tracking.txn.get_or_insert_with(Default::default));
        }
        None
    }

    pub(crate) fn track_transaction_start(&mut self) {
        let (isolation, access) = (self.next_txn_isolation, self.next_txn_read_only);
        if let Some(t) = self.transaction_tracker() {
            t.isolation = isolation;
            t.access = access;
        }
    }

    pub(crate) fn track_snapshot(&mut self) {
        if let Some(t) = self.transaction_tracker() {
            t.snapshot = true;
        }
    }

    pub(crate) fn note_table_read(&self) {
        if self.collect_session_track && self.tracking.transaction_info != 0 {
            self.tracking.pending_read.set(true);
        }
    }

    pub(crate) fn track_statement_write(&mut self) {
        if self.collect_session_track && self.tracking.transaction_info != 0 {
            self.tracking.pending_write = true;
        }
    }

    // Stage statement activity until success. An ERR has no tracking fields
    // and its pending activity is discarded before the next command.
    pub(crate) fn finish_tracked_statement(&mut self, result: bool) {
        if !self.in_transaction() {
            self.tracking.end();
            return;
        }
        let read = self.tracking.pending_read.replace(false);
        let write = std::mem::take(&mut self.tracking.pending_write);
        if let Some(t) = self.transaction_tracker() {
            t.read |= read;
            t.written |= write;
            t.result |= result;
        }
    }

    pub(super) fn encode_transaction_changes(&mut self, buf: &mut Vec<u8>, result: bool) {
        let active = self.in_transaction();
        let skip = std::mem::take(&mut self.tracking.skip_snapshot);
        let set = match self.tracking.gtids {
            OWN_GTID => self
                .cancel_handle
                .as_ref()
                .map(|h| h.session_handle_ref().published.take()),
            ALL_GTIDS if !active && !skip => Some(crate::binlog::protocol_gtid_snapshot().0),
            _ => None,
        };
        if let Some(gtids) = set.filter(|s| !s.is_empty()) {
            encode(buf, SESSION_TRACK_GTIDS, gtids.as_bytes());
        }

        let explicit = self.explicit_txn;
        let locks = self.has_explicit_table_locks();
        let mode = self.tracking.transaction_info;
        let (isolation, access) = (self.next_txn_isolation, self.next_txn_read_only);
        let read_only = self.read_only_txn;
        self.finish_tracked_statement(result);
        let Some(t) = self.transaction_tracker() else {
            return;
        };
        let mut state = *b"________";
        if active {
            state[0] = if explicit { b'T' } else { b'I' };
            if t.read {
                state[2] = b'R';
            }
            if t.written {
                state[4] = b'W';
            }
            if t.result {
                state[6] = b'S';
            }
        }
        if locks {
            state[7] = b'L';
        }
        if t.previous.unwrap_or(*b"________") != state {
            encode(buf, SESSION_TRACK_TRANSACTION_STATE, &state);
        }
        t.previous = Some(state);
        if mode == CHARACTERISTICS {
            let mut sql = String::new();
            if let Some(level) = t.isolation.or(isolation) {
                sql.push_str("SET TRANSACTION ISOLATION LEVEL ");
                sql.push_str(&level.as_mysql_name().replace('-', " "));
                sql.push(';');
            }
            let access = t
                .access
                .or(access)
                .or((explicit && read_only).then_some(true));
            if explicit || access.is_some() {
                if !sql.is_empty() {
                    sql.push(' ');
                }
                sql.push_str(if explicit {
                    "START TRANSACTION"
                } else {
                    "SET TRANSACTION"
                });
                if explicit && t.snapshot {
                    sql.push_str(" WITH CONSISTENT SNAPSHOT");
                    if access.is_some() {
                        sql.push(',');
                    }
                }
                if let Some(ro) = access {
                    sql.push_str(if ro { " READ ONLY" } else { " READ WRITE" });
                }
                sql.push(';');
            }
            if t.characteristics.as_ref() != Some(&sql) {
                encode(
                    buf,
                    SESSION_TRACK_TRANSACTION_CHARACTERISTICS,
                    sql.as_bytes(),
                );
                t.characteristics = Some(sql);
            }
        }
    }
}
