//! Online backup key source. A resolved key belongs to the open repository,
//! including across rotation. Offline --key-file remains command-local.
use super::*;
use zeroize::{Zeroize, Zeroizing};

enum Source {
    Single(Zeroizing<[u8; 32]>),
    Named(BTreeMap<String, Zeroizing<[u8; 32]>>),
}
fn decode(text: &str) -> Result<Zeroizing<[u8; 32]>, QueryError> {
    let value =
        Zeroizing::new(decode_hex(text).map_err(|_| backup_err("invalid backup key encoding"))?);
    let mut bytes = Zeroizing::new([0; 32]);
    if value.len() != bytes.len() {
        return Err(backup_err("invalid backup key size"));
    }
    bytes.copy_from_slice(&value);
    Ok(bytes)
}
impl Source {
    fn load(path: &Path) -> Result<Self, QueryError> {
        let invalid = || backup_err("cannot load managed backup keys");
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(path).map_err(|_| invalid())?;
        let meta = file.metadata().map_err(|_| invalid())?;
        if !meta.is_file() || meta.len() > 65536 {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 {
                return Err(invalid());
            }
        }
        let mut raw = Zeroizing::new(Vec::new());
        file.take(65537)
            .read_to_end(&mut raw)
            .map_err(|_| invalid())?;
        if raw.len() > 65536 {
            return Err(invalid());
        }
        if let Ok(mut file) = serde_json::from_slice::<KeyFile>(&raw) {
            let mut keys = BTreeMap::new();
            let parsed = (|| {
                for (id, value) in &file.keys {
                    validate_id(id).map_err(|_| invalid())?;
                    if id.eq_ignore_ascii_case("plain") {
                        return Err(invalid());
                    }
                    keys.insert(id.clone(), decode(value)?);
                }
                Ok(Self::Named(keys))
            })();
            for v in file.keys.values_mut() {
                v.zeroize();
            }
            parsed
        } else {
            Ok(Self::Single(decode(
                std::str::from_utf8(&raw).map_err(|_| invalid())?.trim(),
            )?))
        }
    }
    fn get(&self, id: &str) -> Result<CryptoKey, QueryError> {
        let bytes = match self {
            Self::Single(key) => **key,
            Self::Named(keys) => **keys
                .get(id)
                .ok_or_else(|| backup_err("required backup key missing"))?,
        };
        Ok(CryptoKey {
            id: id.into(),
            bytes,
        })
    }
}

#[derive(Default)]
struct Live {
    installed: bool,
    source: Option<Source>,
    // A repository already used in this process may be between archive
    // batches. Its key must remain usable even without an open handle.
    dependencies: BTreeMap<String, String>,
}
static LIVE: std::sync::LazyLock<parking_lot::Mutex<Live>> =
    std::sync::LazyLock::new(Default::default);
pub(super) fn resolve(id: &str) -> Result<Option<CryptoKey>, QueryError> {
    let mut live = LIVE.lock();
    if !live.installed {
        return Ok(None);
    }
    let key = live
        .source
        .as_ref()
        .ok_or_else(|| backup_err("no managed backup key source"))?
        .get(id)?;
    live.dependencies.insert(id.into(), sha256_hex(&key.bytes));
    Ok(Some(key))
}
pub(crate) fn initialize_keys(path: &Path) -> Result<(), QueryError> {
    let source = Source::load(path)?;
    let mut live = LIVE.lock();
    live.source = Some(source);
    live.installed = true;
    Ok(())
}
pub(crate) fn switch_keys(db: &Database, path: Option<&Path>) -> Result<(), QueryError> {
    let candidate = path.map(Source::load).transpose()?;
    let required = |id: &str| {
        candidate
            .as_ref()
            .ok_or_else(|| backup_err("backup key source still in use"))?
            .get(id)
    };
    if let Some(control) = coordinator::read_control(db.data_dir())? {
        let repo = repository::Repository::open_at(&control.repository, None)?;
        if repo.header.id != control.repository_id {
            return Err(backup_err("repository identity changed"));
        }
        if let Some(id) = &repo.header.wal_key_id {
            repo.check_key(&required(id)?)?;
        }
    }
    let mut live = LIVE.lock();
    for (id, expected) in &live.dependencies {
        if sha256_hex(&required(id)?.bytes) != *expected {
            return Err(backup_err("backup key changed for existing repository"));
        }
    }
    live.source = candidate;
    live.installed = true;
    Ok(())
}
