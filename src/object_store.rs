//! Database startup-configuration adapter for the independent object store.

use std::path::Path;

pub(crate) use wodenbase_object_store::{Error, Location, Store};

pub(crate) fn validate_config() -> Result<(), Error> {
    let path = crate::startup_config::var_os("WB_OBJECT_STORE_CONFIG");
    wodenbase_object_store::validate_config(path.as_deref().map(Path::new))
}

static PATH: parking_lot::RwLock<Option<Option<std::path::PathBuf>>> =
    parking_lot::RwLock::new(None);
pub(crate) fn switch(path: Option<std::path::PathBuf>) -> Result<(), Error> {
    let mut active = PATH.write();
    wodenbase_object_store::reload_config(path.as_deref())?;
    *active = Some(path);
    Ok(())
}
pub(crate) fn open(location: &Location) -> Result<Store, Error> {
    let active = PATH.read();
    if let Some(path) = &*active {
        return Store::open(location, path.as_deref());
    }
    let path = crate::startup_config::var_os("WB_OBJECT_STORE_CONFIG");
    Store::open(location, path.as_deref().map(Path::new))
}
