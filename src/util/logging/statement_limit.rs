//! Bound automatic failure diagnostics independently of SQL shape/connection.
use std::borrow::Cow;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(1);
const MAX_FAILURES: u32 = 8;
const MAX_TEXT_BYTES: usize = 4096;

struct FailureLimit {
    start: Instant,
    emitted: u32,
    suppressed: u64,
}
impl FailureLimit {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            emitted: 0,
            suppressed: 0,
        }
    }
    fn admit(&mut self, now: Instant) -> (bool, u64) {
        let summary = if now.duration_since(self.start) >= WINDOW {
            self.start = now;
            self.emitted = 0;
            std::mem::take(&mut self.suppressed)
        } else {
            0
        };
        if self.emitted < MAX_FAILURES {
            self.emitted += 1;
            (true, summary)
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            (false, summary)
        }
    }
}

/// Admit before redaction/formatting. The short lock protects counters only;
/// log I/O remains on the asynchronous writer after releasing it.
pub(crate) fn admit_failure() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        crate::util::env::var("WB_FAILED_SQL_LOG").is_ok_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    }) {
        return false;
    }
    static LIMIT: OnceLock<Mutex<FailureLimit>> = OnceLock::new();
    let now = Instant::now();
    let (admitted, suppressed) = LIMIT
        .get_or_init(|| Mutex::new(FailureLimit::new(now)))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .admit(now);
    if suppressed != 0 {
        super::log_message(format_args!("[failed-sql] suppressed {suppressed} failure diagnostics during the previous rate-limit window"));
    }
    admitted
}

pub(crate) fn bounded_text(text: &str) -> Cow<'_, str> {
    if text.len() <= MAX_TEXT_BYTES {
        return Cow::Borrowed(text);
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{} [truncated]", &text[..end]))
}

/// A separate, process-wide limit for numeric memory admission events.
/// Only an error returned by a completed statement can reach this gate.
/// Neither SQL text nor the client error message is a diagnostic input.
pub(crate) struct MemoryFailureLog {
    connection: u32,
    failure: crate::engine::executor::mem_budget::AdmissionFailure,
    digest: Option<std::sync::Arc<str>>,
    suppressed: u64,
}

impl MemoryFailureLog {
    pub(crate) fn admit(connection: u32, error: &crate::types::QueryError) -> Option<Self> {
        let failure = error.memory_failure()?;
        static LIMIT: OnceLock<Mutex<FailureLimit>> = OnceLock::new();
        let now = Instant::now();
        let (admitted, suppressed) = LIMIT
            .get_or_init(|| Mutex::new(FailureLimit::new(now)))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .admit(now);
        admitted.then(|| Self {
            connection,
            failure,
            suppressed,
            digest: None,
        })
    }

    pub(crate) fn set_digest(&mut self, digest: &std::sync::Arc<str>) {
        if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            self.digest = Some(digest.clone());
        }
    }
}

impl std::fmt::Display for MemoryFailureLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::engine::executor::mem_budget;
        let (available, pending, _, critical) = crate::engine::memory_reclaimer::pressure_status();
        let rejection = &self.failure;
        write!(f, "[memory-rejection] errno=1037 conn={} digest={} category={:?} boundary={:?} requested_bytes={} used_bytes={} limit_bytes={} controlled_bytes={} sql_limit_bytes={} host_available_bytes={} pending_growth_bytes={} host_critical={} suppressed={} site=",
            self.connection, self.digest.as_deref().unwrap_or("-"),
            rejection.category, rejection.boundary, rejection.requested,
            rejection.used, rejection.limit, mem_budget::controlled_bytes(),
            mem_budget::operational_memory_limit_bytes(), available, pending,
            critical, self.suppressed)?;
        match rejection.site {
            Some(site) => write!(f, "{}:{}", site.file(), site.line()),
            None => f.write_str("-"),
        }
    }
}

// Digest collection may be disabled. Even on those early returns, report
// the admission failure once, without hashing SQL or allocating a new digest.
impl Drop for MemoryFailureLog {
    fn drop(&mut self) {
        super::log_message(&*self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failure_log_limit_bounds_distinct_errors_and_reports_suppression() {
        let now = Instant::now();
        let mut limit = FailureLimit::new(now);
        for _ in 0..MAX_FAILURES {
            assert_eq!(limit.admit(now), (true, 0));
        }
        for _ in 0..100_000 {
            assert_eq!(limit.admit(now), (false, 0));
        }
        assert_eq!(limit.admit(now + WINDOW), (true, 100_000));
        assert_eq!(limit.admit(now + WINDOW), (true, 0));
    }
    #[test]
    fn failure_log_text_limit_preserves_utf8_boundaries() {
        assert_eq!(bounded_text("small"), "small");
        let long = "界".repeat(5000);
        let bounded = bounded_text(&long);
        assert!(bounded.len() <= MAX_TEXT_BYTES + 12);
        assert!(bounded.ends_with(" [truncated]"));
    }

    #[test]
    fn memory_report_keeps_original_charge_and_never_includes_statement_text() {
        use crate::engine::executor::mem_budget::{self, MemBudget, ScopedCharge};
        use std::sync::Arc;
        let error = mem_budget::with_query_budget(Arc::new(MemBudget::new(256)), || {
            ScopedCharge::new(0).add(4096).unwrap_err()
        });
        let unrelated =
            crate::types::QueryError::user_defined(1037, "HY001", "private payload").unwrap();
        assert!(MemoryFailureLog::admit(42, &unrelated).is_none());
        let error = error.clone().map_message(|_| "private payload".into());
        let mut report = MemoryFailureLog::admit(42, &error).unwrap();
        report.set_digest(&Arc::from("SELECT 'private payload'"));
        let text = report.to_string();
        assert!(text.contains("errno=1037 conn=42 digest=-"));
        assert!(text.contains("requested_bytes=4096 used_bytes=0 limit_bytes=256"));
        assert!(text.contains("statement_limit.rs:"));
        assert!(!text.contains("private"));
        let hash: Arc<str> = "a".repeat(64).into();
        report.set_digest(&hash);
        assert!(report.to_string().contains(&format!("digest={hash}")));
    }
}
