//! Data-directory identity and the pre-recovery format admission boundary.
use std::{
    fs,
    io::{self, Read},
    path::Path,
    sync::OnceLock,
};

use rand::RngCore;
use sha2::{Digest, Sha256};

use super::{error, format_versions as versions};
use crate::types::QueryError;

pub(crate) const PATH: &str = "system/storage.control";
const SIZE: usize = 128;
const MAGIC: &[u8; 8] = b"WBCTL2\0\0";

fn format_digest() -> &'static [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    DIGEST.get_or_init(|| Sha256::digest(versions::directory_compatibility()).into())
}

fn legacy_digest() -> &'static [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    DIGEST.get_or_init(|| Sha256::digest(versions::legacy_directory_compatibility()).into())
}

// The directory fingerprint alone cannot fence a pre-upgrade v13 engine:
// it understands new rows but cannot read a remaining v9 row or undo v15.
// Keep the mixed-format reader and writer requirement even after recovery.
const MIXED_ROWS: u64 = 1;
const RECOVERY_PENDING: u64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectoryFormat {
    Current,
    Legacy,
    Upgrading,
    Mixed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Control {
    pub(crate) format: DirectoryFormat,
    pub uuid: [u8; 16],
    pub initialized: bool,
}

pub(crate) fn uuid_for_system_file(path: &Path) -> Result<Option<[u8; 16]>, QueryError> {
    for directory in path.ancestors().skip(1) {
        if directory.file_name().is_some_and(|name| name == "system") {
            if let Some(root) = directory.parent() {
                return Control::load(root).map(|control| control.map(|control| control.uuid));
            }
        }
    }
    Ok(None)
}

fn corrupt(message: impl std::fmt::Display) -> QueryError {
    error(
        crate::error::catalog::ER_GET_ERRNO,
        format!("storage control: {message}"),
    )
}

impl Control {
    fn encode(self) -> [u8; SIZE] {
        let mut bytes = [0; SIZE];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..12].copy_from_slice(&versions::STORAGE_CONTROL_VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&(SIZE as u32).to_le_bytes());
        bytes[16..20].copy_from_slice(&(super::PAGE_SIZE as u32).to_le_bytes());
        bytes[20..24].copy_from_slice(&u32::from(self.initialized).to_le_bytes());
        if matches!(
            self.format,
            DirectoryFormat::Upgrading | DirectoryFormat::Mixed
        ) {
            let writer = if self.format == DirectoryFormat::Upgrading {
                MIXED_ROWS | RECOVERY_PENDING
            } else {
                MIXED_ROWS
            };
            bytes[24..32].copy_from_slice(&MIXED_ROWS.to_le_bytes());
            bytes[32..40].copy_from_slice(&writer.to_le_bytes());
        }
        bytes[40..56].copy_from_slice(&self.uuid);
        bytes[56..88].copy_from_slice(if self.format == DirectoryFormat::Legacy {
            legacy_digest()
        } else {
            format_digest()
        });
        bytes[88..92].copy_from_slice(&versions::CATALOG_VERSION.to_le_bytes());
        bytes[92..94].copy_from_slice(&versions::VIEW_QUERY_VERSION.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[..124]);
        bytes[124..].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    pub(crate) fn load(root: &Path) -> Result<Option<Self>, QueryError> {
        let file = match std::fs::File::open(root.join(PATH)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(corrupt(err)),
        };
        let mut bytes = Vec::with_capacity(SIZE + 1);
        file.take(SIZE as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(corrupt)?;
        Self::decode(&bytes).map(Some)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, QueryError> {
        if bytes.starts_with(b"MYDB") {
            return Err(corrupt("legacy mydb data directories are not supported; use a fresh wodenbase data directory"));
        }
        if bytes.len() != SIZE || &bytes[..8] != MAGIC {
            return Err(corrupt("invalid length or magic"));
        }
        let field = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        if crc32fast::hash(&bytes[..124]) != field(124) {
            return Err(corrupt("checksum mismatch"));
        }
        let version = field(8);
        if version != versions::STORAGE_CONTROL_VERSION {
            return Err(corrupt(format!(
                "unsupported control version {version}; expected {}",
                versions::STORAGE_CONTROL_VERSION
            )));
        }
        if field(12) != SIZE as u32 || field(16) != super::PAGE_SIZE as u32 {
            return Err(corrupt("unsupported control layout or page size"));
        }
        let catalog = field(88);
        let view = u16::from_le_bytes(bytes[92..94].try_into().unwrap());
        if catalog != versions::CATALOG_VERSION || view != versions::VIEW_QUERY_VERSION {
            return Err(corrupt(format!(
                "unsupported catalog/view format {catalog}/{view}; expected {}/{}",
                versions::CATALOG_VERSION,
                versions::VIEW_QUERY_VERSION,
            )));
        }
        let uuid = bytes[40..56].try_into().unwrap();
        if uuid == [0; 16] || field(20) > 1 || bytes[94..124] != [0; 30] {
            return Err(corrupt("invalid identity, flags or reserved bytes"));
        }
        let initialized = field(20) == 1;
        let reader = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
        let writer = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
        let format = if &bytes[56..88] == format_digest() {
            match (reader, writer) {
                (0, 0) => DirectoryFormat::Current,
                (MIXED_ROWS, MIXED_ROWS) if initialized => DirectoryFormat::Mixed,
                (MIXED_ROWS, w) if initialized && w == (MIXED_ROWS | RECOVERY_PENDING) => {
                    DirectoryFormat::Upgrading
                }
                _ => return Err(corrupt("unsupported required reader/writer features")),
            }
        } else if initialized && reader == 0 && writer == 0 && &bytes[56..88] == legacy_digest() {
            DirectoryFormat::Legacy
        } else {
            return Err(corrupt("incompatible data-directory format fingerprint"));
        };
        Ok(Self {
            format,
            uuid,
            initialized,
        })
    }

    fn persist(self, root: &Path) -> Result<(), QueryError> {
        fs::create_dir_all(root.join("system")).map_err(corrupt)?;
        let path = root.join(PATH);
        super::super::repl::durable::atomic_write_sync(
            &path,
            &path.with_extension("control.tmp"),
            &self.encode(),
        )
        .map_err(corrupt)?;
        crate::platform::fs::sync_path(root).map_err(corrupt)?;
        if let Some(parent) = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            crate::platform::fs::sync_path(parent).map_err(corrupt)?;
        }
        Ok(())
    }

    pub(crate) fn validate_existing(root: &Path) -> Result<Option<Self>, QueryError> {
        if let Some(value) = Self::load(root)? {
            return Ok(Some(value));
        }
        // Empty service directories and node-local replication configuration
        // can precede initial storage creation. Existing database bytes cannot.
        for name in [
            "objects",
            "schemas",
            "system/catalog",
            "system/wal",
            "system/undo",
            "system/object-owners",
        ] {
            if contains_file(&root.join(name)).map_err(corrupt)? {
                return Err(corrupt(
                    format!("missing control file with existing storage at '{}'; restore a valid data directory from backup or use an empty data directory", root.join(name).display()),
                ));
            }
        }
        for name in ["system/commit-ledger.v1", "system/history-index.v1"] {
            if root.join(name).try_exists().map_err(corrupt)? {
                return Err(corrupt(
                    "missing control file with existing temporal metadata",
                ));
            }
        }
        Ok(None)
    }

    /// Only the locked database open path may cross the format boundary.
    /// Validation and offline readers must never implicitly upgrade a root.
    pub(crate) fn begin_upgrade(
        mut self,
        root: &Path,
        _lock: &super::dir_lock::DataDirLock,
    ) -> Result<Self, QueryError> {
        // Re-publish even on retry: the previous rename may have succeeded
        // while the sync of the containing directory returned an error.
        if matches!(
            self.format,
            DirectoryFormat::Legacy | DirectoryFormat::Upgrading
        ) {
            self.format = DirectoryFormat::Upgrading;
            self.persist(root)?;
        }
        Ok(self)
    }

    pub(crate) fn finish_upgrade(mut self, root: &Path) -> Result<(), QueryError> {
        if self.format == DirectoryFormat::Upgrading {
            self.format = DirectoryFormat::Mixed;
            self.persist(root)?;
        }
        Ok(())
    }

    pub(crate) fn admit(root: &Path) -> Result<Self, QueryError> {
        if let Some(value) = Self::validate_existing(root)? {
            if value.format == DirectoryFormat::Legacy {
                return Err(corrupt(
                    "open the legacy directory through database recovery before writing",
                ));
            }
            return Ok(value);
        }
        let mut uuid = [0; 16];
        rand::rngs::OsRng.fill_bytes(&mut uuid);
        let value = Self {
            format: DirectoryFormat::Current,
            uuid,
            initialized: false,
        };
        value.persist(root)?;
        Ok(value)
    }

    pub(crate) fn finish_initialization(root: &Path) -> Result<(), QueryError> {
        let mut value =
            Self::load(root)?.ok_or_else(|| corrupt("missing initialization identity"))?;
        if !value.initialized {
            value.initialized = true;
            value.persist(root)?;
        }
        Ok(())
    }
}

fn contains_file(path: &Path) -> io::Result<bool> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || contains_file(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_mydb_control_is_rejected_before_creating_a_wodenbase_lock() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let root = dir.path();
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/legacy-mydb-control.bin");
        fs::create_dir(root.join("system")).unwrap();
        fs::write(root.join(PATH), old).unwrap();
        fs::write(root.join("system/mydb.lock"), b"legacy lock").unwrap();
        let error = crate::storage::Database::open(root).err().unwrap();
        assert!(error.message().contains("legacy mydb data directories"));
        assert_eq!(fs::read(root.join(PATH)).unwrap(), old);
        assert_eq!(
            fs::read(root.join("system/mydb.lock")).unwrap(),
            b"legacy lock"
        );
        assert!(!root.join("system/wodenbase.lock").exists());
        assert_eq!(fs::read_dir(root.join("system")).unwrap().count(), 2);
    }

    #[test]
    fn release_format_golden_control_file() {
        let bytes = Control {
            format: DirectoryFormat::Current,
            uuid: [0xa5; 16],
            initialized: true,
        }
        .encode();
        crate::storage::format_golden::golden!("control", &bytes);
    }

    fn assert_rejected_before_recovery(bytes: &[u8; SIZE], expected: &str) {
        let directory = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let root = directory.path();
        fs::create_dir(root.join("system")).unwrap();
        fs::write(root.join(PATH), bytes).unwrap();
        fs::write(root.join("system/wal-proof"), b"must remain untouched").unwrap();
        let error = crate::storage::Database::open(root).err().unwrap();
        assert!(error.message().contains(expected), "{error}");
        assert_eq!(fs::read(root.join(PATH)).unwrap(), bytes);
        assert_eq!(
            fs::read(root.join("system/wal-proof")).unwrap(),
            b"must remain untouched"
        );
        assert_eq!(fs::read_dir(root.join("system")).unwrap().count(), 2);
    }

    #[test]
    fn json_lob_v12_row_v18_undo_directory_is_rejected_before_recovery_writes() {
        let old =
            include_bytes!("../../tests/fixtures/storage-format-v1/mvcc-v12-undo-v18-control.bin");
        assert_rejected_before_recovery(old, "incompatible data-directory format fingerprint");
    }

    #[test]
    fn json_lob_v11_row_v17_undo_directory_is_rejected_before_recovery_writes() {
        let old =
            include_bytes!("../../tests/fixtures/storage-format-v1/mvcc-v11-undo-v17-control.bin");
        assert_rejected_before_recovery(old, "incompatible data-directory format fingerprint");
    }

    #[test]
    fn json_lob_v10_row_v16_undo_directory_is_rejected_before_recovery_writes() {
        let old =
            include_bytes!("../../tests/fixtures/storage-format-v1/mvcc-v10-undo-v16-control.bin");
        assert_rejected_before_recovery(old, "incompatible data-directory format fingerprint");
    }

    #[test]
    fn v9_v15_preflight_is_read_only_and_upgrade_is_restartable() {
        let old =
            include_bytes!("../../tests/fixtures/storage-format-v1/mvcc-v9-undo-v15-control.bin");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("system")).unwrap();
        fs::write(root.join(PATH), old).unwrap();
        let legacy = Control::validate_existing(root).unwrap().unwrap();
        assert_eq!(legacy.format, DirectoryFormat::Legacy);
        assert_eq!(legacy.encode(), *old);
        assert!(Control::admit(root).is_err());
        assert_eq!(fs::read(root.join(PATH)).unwrap(), *old);
        let lock = super::super::dir_lock::DataDirLock::acquire(root).unwrap();
        legacy.begin_upgrade(root, &lock).unwrap();
        let staged = Control::load(root).unwrap().unwrap();
        assert_eq!(staged.format, DirectoryFormat::Upgrading);
        assert_eq!(staged.uuid, legacy.uuid);
        staged
            .begin_upgrade(root, &lock)
            .unwrap()
            .finish_upgrade(root)
            .unwrap();
        let mixed = Control::load(root).unwrap().unwrap();
        assert_eq!(mixed.format, DirectoryFormat::Mixed);
        assert_eq!(mixed.uuid, legacy.uuid);
        assert_eq!(
            mixed.begin_upgrade(root, &lock).unwrap().encode(),
            mixed.encode()
        );
        for (at, value) in [(24, 0), (24, 2), (32, 0), (32, 5), (20, 0)] {
            let mut bad = mixed.encode();
            bad[at] = value;
            let crc = crc32fast::hash(&bad[..124]);
            bad[124..].copy_from_slice(&crc.to_le_bytes());
            assert!(Control::decode(&bad).is_err());
        }
    }

    #[test]
    fn fulltext_catalog_v77_directory_is_rejected_before_recovery_writes() {
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/catalog-v77-control.bin");
        assert_rejected_before_recovery(old, "unsupported catalog/view format 77/3");
    }

    #[test]
    fn fulltext_catalog_v78_directory_is_rejected_before_recovery_writes() {
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/catalog-v78-control.bin");
        assert_rejected_before_recovery(old, "unsupported catalog/view format 78/3");
    }

    #[test]
    fn functional_index_catalog_v79_directory_is_rejected_before_recovery_writes() {
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/catalog-v79-control.bin");
        assert_rejected_before_recovery(old, "unsupported catalog/view format 79/3");
    }

    fn assert_legacy_fingerprint_rejected(old: &[u8; SIZE]) {
        // Check the unmodified sample first. The catalog gate now precedes
        // the fingerprint gate. Isolate the latter in a test-only copy.
        assert_rejected_before_recovery(old, "unsupported catalog/view format 77/3");
        let mut isolated = *old;
        isolated[88..92].copy_from_slice(&versions::CATALOG_VERSION.to_le_bytes());
        let checksum = crc32fast::hash(&isolated[..124]);
        isolated[124..].copy_from_slice(&checksum.to_le_bytes());
        assert_rejected_before_recovery(
            &isolated,
            "incompatible data-directory format fingerprint",
        );
    }

    #[test]
    fn graph_v1_directory_is_rejected_before_recovery_writes() {
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/graph-v1-control.bin");
        assert_legacy_fingerprint_rejected(old);
    }

    #[test]
    fn json_unquote_collation_v4_directory_is_rejected_before_recovery_writes() {
        let old = include_bytes!("../../tests/fixtures/storage-format-v1/collation-v4-control.bin");
        assert_legacy_fingerprint_rejected(old);
    }

    #[test]
    fn mainstream_collation_directories_are_rejected_before_recovery_writes() {
        for old in [
            include_bytes!("../../tests/fixtures/storage-format-v1/collation-v5-control.bin"),
            include_bytes!("../../tests/fixtures/storage-format-v1/collation-v6-control.bin"),
        ] {
            assert_legacy_fingerprint_rejected(old);
        }
    }

    #[test]
    fn release_format_startup_rejection_preserves_existing_recovery_files() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let root = dir.path();
        let control = Control::admit(root).unwrap();
        let reserve = root.join("system/disk-recovery.reserve");
        let wal = root.join("system/wal/wal-fixture.log");
        fs::create_dir_all(wal.parent().unwrap()).unwrap();
        fs::write(&reserve, b"recovery reserve").unwrap();
        fs::write(&wal, b"existing WAL").unwrap();
        for (offset, expected) in [
            (8, "unsupported control version"),
            (24, "unsupported required reader/writer features"),
            (56, "incompatible data-directory format fingerprint"),
            (92, "unsupported catalog/view format"),
            (124, "checksum mismatch"),
        ] {
            let mut bytes = control.encode();
            bytes[offset] ^= 1;
            if offset != 124 {
                let checksum = crc32fast::hash(&bytes[..124]);
                bytes[124..].copy_from_slice(&checksum.to_le_bytes());
            }
            fs::write(root.join(PATH), bytes).unwrap();
            let error = crate::storage::Database::open(root)
                .err()
                .expect("incompatible storage should fail to open");
            assert!(error.message().contains(expected), "{error}");
            assert_eq!(fs::read(root.join(PATH)).unwrap(), bytes);
            assert_eq!(fs::read(&reserve).unwrap(), b"recovery reserve");
            assert_eq!(fs::read(&wal).unwrap(), b"existing WAL");
        }
    }

    #[test]
    fn release_format_control_rejects_missing_corrupt_and_future_roots() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let value = Control::admit(dir.path()).unwrap();
        assert_ne!(value.uuid, [0; 16]);
        Control::finish_initialization(dir.path()).unwrap();
        let original = fs::read(dir.path().join(PATH)).unwrap();
        for offset in [8, 16, 24, 32, 40, 56, 124] {
            let mut bytes = original.clone();
            bytes[offset] ^= 1;
            fs::write(dir.path().join(PATH), &bytes).unwrap();
            assert!(Control::admit(dir.path()).is_err());
            assert_eq!(fs::read(dir.path().join(PATH)).unwrap(), bytes);
        }
        fs::remove_file(dir.path().join(PATH)).unwrap();
        fs::create_dir_all(dir.path().join("objects/tables/1")).unwrap();
        fs::write(dir.path().join("objects/tables/1/1.heap"), b"existing").unwrap();
        assert!(Control::admit(dir.path()).is_err());
    }
}
