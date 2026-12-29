//! Local, operator-triggered replacement of configuration and TLS handles.
//! The option file remains the durable source. Never expose path contents,
//! key material or parsing errors via SQL or the reload completion log.

use crate::util::logging::log_message;
use std::collections::BTreeMap;
use std::io::{Error, Result};
use std::path::Path;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio_rustls::TlsAcceptor;

pub(crate) type Settings = BTreeMap<String, String>;
pub(crate) const OPTIONS: &[&str] = &[
    "WB_AI_LOCAL_CONFIG",
    "WB_HTTP_LOCAL_CONFIG",
    "WB_BACKUP_REMOTE_SPOOL_DIR",
    "WB_OBJECT_STORE_CONFIG",
    "WB_REPL_TLS_CA",
    "WB_REPL_TLS_CERT",
    "WB_REPL_TLS_KEY",
    "WB_REPL_TLS_MODE",
    "WB_REPL_TLS_SERVER_NAME",
    "WB_SSL_CA",
    "WB_SSL_CERT",
    "WB_SSL_KEY",
    "WB_SSL_MODE",
    "WB_REST_SSL_CERT",
    "WB_REST_SSL_KEY",
    "WB_REST_TLS_MODE",
    "WB_BACKUP_KEY_FILE",
    "WB_REST_PREVIOUS_KEYS_FILE",
];

struct Listeners {
    mysql: Option<TlsAcceptor>,
    rest: Option<TlsAcceptor>,
}
static LISTENERS: arc_swap::ArcSwapOption<Listeners> = arc_swap::ArcSwapOption::const_empty();
pub(crate) fn mysql(initial: &Option<TlsAcceptor>) -> Option<TlsAcceptor> {
    LISTENERS
        .load()
        .as_ref()
        .map_or(initial, |v| &v.mysql)
        .clone()
}
pub(crate) fn mysql_enabled(initial: bool) -> bool {
    LISTENERS
        .load()
        .as_ref()
        .map_or(initial, |v| v.mysql.is_some())
}
pub(crate) fn rest(initial: &Option<TlsAcceptor>) -> Option<TlsAcceptor> {
    LISTENERS
        .load()
        .as_ref()
        .map_or(initial, |v| &v.rest)
        .clone()
}

fn listeners(values: &Settings) -> Result<()> {
    let pair = |cert: &str, key: &str| match (values.get(cert), values.get(key)) {
        (Some(c), Some(k)) => Ok(Some((Path::new(c), Path::new(k)))),
        (None, None) => Ok(None),
        _ => Err(Error::other("incomplete TLS identity")),
    };
    let ca = values.get("WB_SSL_CA").map(Path::new);
    let main = pair("WB_SSL_CERT", "WB_SSL_KEY")?;
    let independent = pair("WB_REST_SSL_CERT", "WB_REST_SSL_KEY")?;
    let sql_tls = !matches!(
        values.get("WB_SSL_MODE").map(String::as_str),
        Some("disabled" | "disable" | "off" | "0" | "false")
    );
    let http_tls = values
        .get("WB_REST_TLS_MODE")
        .is_none_or(|v| v == "required");
    let startup = crate::rest::RestConfig::from_startup()?;
    if (!sql_tls && main.is_some())
        || (!http_tls
            && (independent.is_some()
                || !startup.addr.ip().is_loopback()
                || startup.loopback_http_addr.is_some()))
    {
        return Err(Error::other("invalid listener TLS settings"));
    }
    use crate::mysql::server::create_acceptor;
    let mysql = sql_tls.then(|| create_acceptor(main, ca)).transpose()?;
    let rest = if http_tls {
        let acceptor = match (&mysql, independent) {
            (Some(acceptor), None) => acceptor.clone(),
            _ => create_acceptor(independent.or(main), ca)?,
        };
        let mut tls = (**acceptor.config()).clone();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Some(TlsAcceptor::from(Arc::new(tls)))
    } else {
        None
    };
    LISTENERS.store(Some(Arc::new(Listeners { mysql, rest })));
    Ok(())
}

const GROUPS: [&str; 8] = [
    "ai",
    "http",
    "spool",
    "object_store",
    "repl_tls",
    "listener_tls",
    "backup_keys",
    "rest_previous_keys",
];
static VERSIONS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static FAILURES: AtomicU64 = AtomicU64::new(0);
pub(crate) fn metrics() -> Vec<(String, String)> {
    let mut result = vec![
        (
            "config_reload_attempts".into(),
            ATTEMPTS.load(Ordering::Acquire).to_string(),
        ),
        (
            "config_reload_failures".into(),
            FAILURES.load(Ordering::Acquire).to_string(),
        ),
    ];
    for (i, group) in GROUPS.iter().enumerate() {
        result.push((
            format!("config_reload_{group}_version"),
            VERSIONS[i].load(Ordering::Acquire).to_string(),
        ));
    }
    result
}

// Keep at most one more request queued while file I/O is in progress.
#[cfg(unix)]
pub(crate) fn request() {
    static TX: std::sync::OnceLock<tokio::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                if tokio::task::spawn_blocking(apply).await.is_err() {
                    log_message(format_args!("SIGHUP reload worker failed"));
                }
            }
        });
        tx
    });
    let _ = tx.try_send(());
}

#[cfg(unix)]
fn apply() {
    let Ok(values) = crate::startup_config::reload_settings() else {
        FAILURES.fetch_add(1, Ordering::Release);
        ATTEMPTS.fetch_add(1, Ordering::Release);
        log_message(format_args!("SIGHUP rejected invalid option file"));
        return;
    };
    let mut failed = false;
    for (i, group) in GROUPS.iter().enumerate() {
        let keys = match i {
            0..=3 => &OPTIONS[i..=i],
            4 => &OPTIONS[4..9],
            5 => &OPTIONS[9..16],
            6 => &OPTIONS[16..17],
            _ => &OPTIONS[17..],
        };
        if VERSIONS[i].load(Ordering::Acquire) == 0
            && !keys.iter().any(|key| {
                values.contains_key(*key) || crate::startup_config::var_os(key).is_some()
            })
        {
            continue;
        }
        let path = || values.get(keys[0]).cloned();
        let ok = match i {
            0 | 1 if values.get(keys[0]).is_some_and(String::is_empty) => false,
            0 => crate::engine::ai::config::LocalConfig::switch(path()).is_ok(),
            1 => crate::engine::http::config::switch(path().unwrap_or_default()).is_ok(),
            2 => crate::backup::switch_spool(path().map(Into::into)).is_ok(),
            3 => crate::object_store::switch(path().map(Into::into)).is_ok(),
            4 => crate::repl::tls::switch(&values).is_ok(),
            5 => listeners(&values).is_ok(),
            _ => DATABASE
                .get()
                .and_then(std::sync::Weak::upgrade)
                .is_some_and(|db| {
                    let file = values.get(keys[0]).map(Path::new);
                    if i == 6 {
                        crate::backup::switch_keys(&db, file).is_ok()
                    } else {
                        crate::engine::access_keys::switch_previous(&db, file).is_ok()
                    }
                }),
        };
        if ok {
            VERSIONS[i].fetch_add(1, Ordering::Release);
        } else {
            failed = true;
            log_message(format_args!(
                "SIGHUP rejected {group}, previous version retained"
            ));
        }
    }
    if failed {
        FAILURES.fetch_add(1, Ordering::Release);
    }
    let n = ATTEMPTS.fetch_add(1, Ordering::Release) + 1;
    log_message(format_args!("SIGHUP reload {n} completed, errors={failed}"));
}

static DATABASE: std::sync::OnceLock<std::sync::Weak<crate::storage::Database>> =
    std::sync::OnceLock::new();
pub(crate) fn initialize_keys(
    db: &Arc<crate::storage::Database>,
) -> std::result::Result<(), crate::types::QueryError> {
    DATABASE.set(Arc::downgrade(db)).map_err(|_| {
        crate::error::catalog::ER_WRONG_VALUE_FOR_VAR.error("managed keys already initialized")
    })?;
    if let Ok(path) = crate::startup_config::var("WB_BACKUP_KEY_FILE") {
        crate::backup::initialize_keys(Path::new(&path))?;
    }
    if crate::startup_config::var_os("WB_REST_ENCRYPT_KEY").is_some() {
        let path = crate::startup_config::var("WB_REST_PREVIOUS_KEYS_FILE").ok();
        crate::engine::access_keys::switch_previous(db, path.as_deref().map(Path::new))?;
    }
    Ok(())
}
