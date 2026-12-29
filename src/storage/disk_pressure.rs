//! Persistent recovery space and live write admission for a data volume.

use crate::error::catalog::{ER_DISK_FULL_NOWAIT, ER_WRONG_VALUE};
use crate::platform::file::OpenOptions;
use crate::types::QueryError;
use parking_lot::{Mutex, MutexGuard};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

const MIB: u64 = 1024 * 1024;
const RECOVERY_RESERVE_SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));
pub(crate) const DEFAULT_RECOVERY_RESERVE_BYTES: u64 = if RECOVERY_RESERVE_SUPPORTED {
    1024 * MIB
} else {
    0
};
const SAMPLE_MS: u64 = 10;
const RESERVE_FILE: &str = "system/disk-recovery.reserve";

#[derive(Clone, Copy, Debug)]
enum VolumeSpace {
    LowInodes,
    Available { bytes: u64, unit: u64 },
}

impl VolumeSpace {
    #[cfg(unix)]
    fn from_counts(files: u64, free_inodes: u64, free_blocks: u64, unit: u64) -> Self {
        if files != 0 && free_inodes < 32 {
            return Self::LowInodes;
        }
        let unit = unit.max(1);
        Self::Available {
            bytes: free_blocks.saturating_mul(unit),
            unit,
        }
    }

    fn online_bytes(self) -> Option<u64> {
        match self {
            // Releasing a single anonymous file cannot guarantee enough
            // inodes for WAL rotation and metadata staging.
            Self::LowInodes => None,
            Self::Available { bytes, .. } => Some(bytes),
        }
    }
}

#[derive(Debug)]
pub(crate) struct DiskPressure {
    root: PathBuf,
    reserve: AtomicU64,
    low: AtomicU64,
    wal_segment: AtomicU64,
    started: AtomicBool,
    armed: AtomicBool,
    limited: AtomicBool,
    available: AtomicU64,
    sampled_until: AtomicU64,
    clock: Instant,
    #[cfg(test)]
    test_space: Option<VolumeSpace>,
    // Only the sampler may change the allocation. Cleanup takes its own
    // lease first, so sampling must never block on the cleanup mutex.
    sampler: Mutex<Option<fs::File>>,
    cleanup: Mutex<()>,
    // Exclude new cleanup leases during a layout handoff without marking
    // the volume as under emergency cleanup to ordinary writers.
    handoff: Mutex<()>,
}

pub(crate) struct CleanupLease<'a> {
    _guard: MutexGuard<'a, ()>,
    binlog: Option<crate::binlog::LowSpaceDdlBinlog>,
}

impl CleanupLease<'_> {
    pub(crate) fn require_binlog_durability(&self) {
        if let Some(binlog) = &self.binlog {
            binlog.require_durability();
        }
    }
}

impl DiskPressure {
    pub(crate) fn open(root: &Path, wal_segment: u64) -> Result<Option<Self>, QueryError> {
        Self::open_with_sample(root, wal_segment, volume_space(root))
    }

    fn open_with_sample(
        root: &Path,
        wal_segment: u64,
        sample: Option<VolumeSpace>,
    ) -> Result<Option<Self>, QueryError> {
        let reserve_file = root.join(RESERVE_FILE);
        use crate::engine::sysvar::builtin::systems::{recovery::early, Key};
        recover_layout(&reserve_file)?;
        let reserve = early(Key::Reserve)
            .or(config_bytes("WB_DISK_RECOVERY_RESERVE_BYTES")?)
            .unwrap_or(DEFAULT_RECOVERY_RESERVE_BYTES);
        if reserve == 0 {
            // Changing the startup configuration must not strand reserved
            // blocks. This path is reached with the data directory locked.
            remove_reserve(&reserve_file)?;
            return Ok(None);
        }
        check_volume(root)?;
        let low = early(Key::Disk)
            .or(config_bytes("WB_DISK_WRITE_MIN_FREE_BYTES")?)
            .filter(|v| *v != 0)
            .unwrap_or_else(|| wal_segment.saturating_mul(2).saturating_add(32 * MIB));
        if low < wal_segment.saturating_add(32 * MIB) {
            return Err(ER_WRONG_VALUE
                .error("disk_write_min_free_bytes must cover one WAL segment plus 32 MiB"));
        }
        // A known inode shortage must release the startup reserve just like
        // a block shortage. An unsuccessful statvfs must leave it intact.
        let sampled_free = sample.map(|space| match space {
            VolumeSpace::LowInodes => 0,
            VolumeSpace::Available { bytes, .. } => bytes,
        });
        let free = sampled_free.unwrap_or(0);
        let mut armed = reserve_is_allocated(&reserve_file, reserve)?;
        // Only startup, under the directory lock, may spend the recovery
        // reserve. A second crash simply leaves the physical reserve absent.
        // A differently sized but allocated reserve remains useful during
        // recovery. Replace it only after the replacement is durable.
        let usable_old = if !armed {
            match fs::symlink_metadata(&reserve_file) {
                Ok(meta) => meta.len() > 0 && reserve_is_allocated(&reserve_file, meta.len())?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(layout_io(e)),
            }
        } else {
            true
        };
        if !usable_old || sampled_free.is_some_and(|free| free < reserve || free < low) {
            remove_reserve(&reserve_file)?;
            armed = false;
        }
        Ok(Some(Self {
            root: root.to_owned(),
            reserve: AtomicU64::new(reserve),
            low: AtomicU64::new(low),
            wal_segment: AtomicU64::new(wal_segment),
            started: AtomicBool::new(false),
            armed: AtomicBool::new(armed),
            limited: AtomicBool::new(true),
            available: AtomicU64::new(free),
            sampled_until: AtomicU64::new(0),
            clock: Instant::now(),
            #[cfg(test)]
            test_space: None,
            sampler: Mutex::new(None),
            cleanup: Mutex::new(()),
            handoff: Mutex::new(()),
        }))
    }

    pub(crate) fn start(&self) {
        self.started.store(true, Ordering::Release);
        if self.reserve_bytes() == 0 {
            return;
        }
        if self.refresh(0, None) {
            self.log_write_pause();
        }
    }

    pub(crate) fn floor(&self) -> u64 {
        self.low.load(Ordering::Acquire)
    }
    pub(crate) fn validate_floor(&self, n: u64, dirty: u64) -> Result<u64, QueryError> {
        if self.reserve_bytes() == 0 {
            return Err(ER_WRONG_VALUE.error("disk protection is disabled"));
        }
        let n = if n == 0 {
            self.segment().saturating_mul(2).saturating_add(32 * MIB)
        } else {
            n
        };
        if n < self.segment().saturating_add(32 * MIB) {
            return Err(ER_WRONG_VALUE.error("disk floor must cover one WAL segment plus 32 MiB"));
        }
        let resume = n
            .checked_add((n / 8).max(4 * MIB))
            .and_then(|n| n.checked_add(dirty))
            .ok_or_else(|| ER_WRONG_VALUE.error("disk floor overflow"))?;
        if n > self.floor() && !volume_available(&self.root).is_some_and(|free| free >= resume) {
            return Err(ER_WRONG_VALUE.error("insufficient free space for disk floor"));
        }
        Ok(n)
    }
    pub(crate) fn set_floor(&self, floor: u64) {
        // Serialize against refresh so an earlier sample cannot mark the
        // old threshold fresh after this invalidation.
        let _sample = self.sampler.lock();
        self.low.store(floor, Ordering::Release);
        self.sampled_until.store(0, Ordering::Release);
    }
    pub(crate) fn available(&self) -> u64 {
        self.available.load(Ordering::Relaxed)
    }

    pub(crate) fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn cleanup_capacity(&self) -> u64 {
        // The purge decision and asynchronous file retirement each need
        // room for WAL rotation, even if the first consumes a full segment.
        self.segment().saturating_mul(2).saturating_add(32 * MIB)
    }

    pub(crate) fn cleanup_reserved_bytes(&self) -> u64 {
        if self.sampler.lock().is_some() {
            self.cleanup_capacity()
        } else {
            0
        }
    }

    pub(crate) fn limited(&self, dirty_bytes: u64) -> bool {
        self.started.load(Ordering::Acquire)
            && self.reserve_bytes() != 0
            && (self.refresh(dirty_bytes, None) || self.cleanup.is_locked())
    }

    #[cfg(unix)]
    pub(crate) fn spill_floor(&self, path: &Path, dirty_bytes: u64) -> u64 {
        use std::os::unix::fs::MetadataExt;
        if self.reserve_bytes() == 0 {
            return 0;
        }
        let data_dev = fs::metadata(&self.root).map(|metadata| metadata.dev());
        let spill_dev = fs::metadata(path).map(|metadata| metadata.dev());
        if matches!((data_dev, spill_dev), (Ok(a), Ok(b)) if a != b) {
            0
        } else {
            self.low.load(Ordering::Acquire).saturating_add(dirty_bytes)
        }
    }

    pub(crate) fn check_write(&self, dirty_bytes: u64) -> Result<(), QueryError> {
        if self.limited(dirty_bytes) {
            return Err(limited_error(format!(
                "ordinary writes are paused ({} bytes available, minimum {} bytes plus pending data pages)",
                self.available(), self.low.load(Ordering::Acquire),
            )));
        }
        Ok(())
    }

    pub(crate) fn allows_wal_preallocation(&self, dirty_bytes: u64) -> bool {
        self.reserve_bytes() == 0
            || !self.limited(dirty_bytes)
                && self.available()
                    >= self
                        .low
                        .load(Ordering::Acquire)
                        .saturating_add(dirty_bytes)
                        .saturating_add(self.segment())
    }

    pub(crate) fn cleanup(
        &self,
        dirty_bytes: u64,
        manifest_bytes: u64,
        files: usize,
        binlogged_ddl: bool,
    ) -> Result<Option<CleanupLease<'_>>, QueryError> {
        if !self.started.load(Ordering::Acquire) {
            return Ok(None);
        }
        let layout = self.handoff.lock();
        let guard = self
            .cleanup
            .try_lock()
            .ok_or_else(|| limited_error("another cleanup is running"))?;
        drop(layout);
        if self.reserve_bytes() == 0 {
            return Ok(None);
        }
        let binlog = if binlogged_ddl {
            crate::binlog::budget_low_space_ddl()?
        } else {
            None
        };
        // Cover segment rotation and the catalog/undo/redo and directory
        // effects of a bounded object retirement, plus pending data pages.
        // Inodes are checked by the volume probe even for small objects.
        let mut required = self
            .segment()
            .saturating_add(24 * MIB)
            .saturating_add(manifest_bytes.saturating_mul(16))
            .saturating_add((files as u64).saturating_mul(64 * 1024))
            .saturating_add(dirty_bytes);
        if let Some(binlog) = &binlog {
            let VolumeSpace::Available {
                bytes: available,
                unit,
            } = volume_space(&binlog.directory)
                .ok_or_else(|| limited_error("cannot determine available binary log space"))?
            else {
                return Err(limited_error(
                    "insufficient free inodes on the binary log volume",
                ));
            };
            let needed = binlog.required_bytes(unit);
            if same_volume(&self.root, &binlog.directory)? {
                required = required.saturating_add(needed);
            } else if available < needed {
                return Err(limited_error(format!(
                    "cleanup needs {needed} bytes on the binary log volume ({available} available)",
                )));
            }
        }
        self.refresh(dirty_bytes, Some(required));
        if self.available() < required {
            let scope = if binlog.is_some() {
                " including binary log space"
            } else {
                ""
            };
            return Err(limited_error(format!(
                "cleanup needs at least {required} bytes of headroom{scope} ({} available)",
                self.available()
            )));
        }
        Ok(Some(CleanupLease {
            _guard: guard,
            binlog,
        }))
    }

    fn refresh(&self, dirty_bytes: u64, cleanup_required: Option<u64>) -> bool {
        let force = cleanup_required.is_some();
        let now = self.clock.elapsed().as_millis() as u64;
        let free = self.available();
        // Account for unmaterialized dirty pages even between samples.
        if free < self.low.load(Ordering::Acquire).saturating_add(dirty_bytes) {
            self.limited.store(true, Ordering::Release);
        }
        if !force && now < self.sampled_until.load(Ordering::Acquire) {
            return self.limited.load(Ordering::Acquire);
        }
        let mut reserve = self.sampler.lock();
        if self.reserve_bytes() == 0 {
            return false;
        }
        if !force && now < self.sampled_until.load(Ordering::Acquire) {
            return self.limited.load(Ordering::Acquire);
        }
        let sample = volume_space(&self.root);
        #[cfg(test)]
        let sample = self.test_space.or(sample);
        let sampled = sample.and_then(VolumeSpace::online_bytes);
        let mut free = sampled.unwrap_or(0);
        if let Some(required) = cleanup_required {
            // Do not spend the reserve for a failed probe, an oversized
            // request or cleanup that can already proceed. Closing the
            // anonymous file need not return every block immediately.
            if sampled.is_some()
                && reserve.is_some()
                && free < required
                && required <= free.saturating_add(self.cleanup_capacity())
            {
                drop(reserve.take());
                free = volume_available(&self.root).unwrap_or(0);
            }
        }
        if self.is_armed()
            && !reserve_is_allocated(&self.root.join(RESERVE_FILE), self.reserve_bytes())
                .unwrap_or(false)
        {
            self.armed.store(false, Ordering::Release);
        }
        let low = self.low.load(Ordering::Acquire);
        let resume = low
            .saturating_add((low / 8).max(4 * MIB))
            .saturating_add(dirty_bytes);
        if !force && (!self.is_armed() || reserve.is_none()) {
            let mut needed = resume;
            if !self.is_armed() {
                needed = needed.saturating_add(self.reserve_bytes());
            }
            if reserve.is_none() {
                needed = needed.saturating_add(self.cleanup_capacity());
            }
            if free >= needed {
                if let Some(_cleanup) = self.cleanup.try_lock() {
                    if !self.is_armed() {
                        self.rearm();
                    }
                    if self.is_armed() && reserve.is_none() {
                        match self.create_cleanup_reserve() {
                            Ok(file) => *reserve = Some(file),
                            Err(err) => crate::util::logging::log_message(format_args!(
                                "disk cleanup reserve: {err}"
                            )),
                        }
                    }
                    free = volume_available(&self.root).unwrap_or(0);
                }
            }
        }
        self.available.store(free, Ordering::Relaxed);
        let threshold = if self.limited.load(Ordering::Acquire) {
            resume
        } else {
            low.saturating_add(dirty_bytes)
        };
        let limited = !self.is_armed() || reserve.is_none() || free < threshold;
        let prior = self.limited.swap(limited, Ordering::Release);
        if prior != limited && limited {
            self.log_write_pause();
        }
        self.sampled_until
            .store(now.saturating_add(SAMPLE_MS), Ordering::Release);
        limited
    }

    fn create_cleanup_reserve(&self) -> io::Result<fs::File> {
        self.allocate_cleanup(self.cleanup_capacity())
    }
    fn allocate_cleanup(&self, bytes: u64) -> io::Result<fs::File> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // No persistent name or recovery dependency. Process exit also
            // returns these blocks before startup performs WAL recovery.
            let file = tempfile::tempfile_in(self.root.join("system"))?;
            crate::wal::allocate_physical_range(&file, bytes)?;
            if file.metadata()?.blocks().saturating_mul(512) < bytes {
                return Err(io::Error::other(
                    "cleanup reserve was not physically allocated",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        Err(io::ErrorKind::Unsupported.into())
    }

    fn log_write_pause(&self) {
        crate::util::logging::log_message(format_args!(
            "disk protection: ordinary writes paused; {} bytes available",
            self.available(),
        ));
    }

    fn rearm(&self) {
        let path = self.root.join(RESERVE_FILE);
        let result = (|| {
            if !path.try_exists().map_err(layout_io)? {
                return create_reserve(&path, self.reserve_bytes());
            }
            if reserve_is_allocated(&path, self.reserve_bytes())? {
                return Ok(());
            }
            // A persisted size change may have reached disk just before
            // shutdown. Keep the old blocks while rebuilding after redo.
            let stage = path.with_extension("reserve.staged");
            create_reserve(&stage, self.reserve_bytes())?;
            if let Err(e) = replace_allocation(&path, true) {
                let _ = remove_reserve(&stage);
                return Err(e);
            }
            remove_reserve(&path.with_extension("reserve.retiring"))?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.armed.store(true, Ordering::Release);
            }
            Err(err) => {
                crate::util::logging::log_message(format_args!("disk recovery reserve: {err}"));
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn phase6_startup_preserves_old_blocks_until_rearm() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        let path = dir.path().join(RESERVE_FILE);
        create_reserve(&path, 2 * MIB).unwrap();
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (3 * MIB).to_string());
        let pressure = DiskPressure::open(dir.path(), MIB).unwrap().unwrap();
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
        assert!(reserve_is_allocated(&path, 2 * MIB).unwrap());
        pressure.start();
        assert!(pressure.is_armed());
        assert!(reserve_is_allocated(&path, 3 * MIB).unwrap());
    }
    #[test]
    fn phase6_reserve_rename_rollback_and_crash_reconciliation() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let path = dir.path().join("disk-recovery.reserve");
        let old = path.with_extension("reserve.retiring");
        let stage = path.with_extension("reserve.staged");
        create_reserve(&path, 2 * MIB).unwrap();
        // A missing candidate fails after moving the old allocation aside.
        assert!(replace_allocation(&path, true).is_err());
        assert!(reserve_is_allocated(&path, 2 * MIB).unwrap());
        create_reserve(&stage, 3 * MIB).unwrap();
        fs::rename(&path, &old).unwrap();
        recover_layout(&path).unwrap();
        assert!(reserve_is_allocated(&path, 2 * MIB).unwrap());
        assert!(!stage.exists());
        create_reserve(&stage, 3 * MIB).unwrap();
        replace_allocation(&path, true).unwrap();
        recover_layout(&path).unwrap();
        assert!(reserve_is_allocated(&path, 3 * MIB).unwrap());
        assert!(!old.exists());
    }

    #[test]
    fn full_volume_allows_one_cleanup_but_keeps_ordinary_writes_paused() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        let mut pressure = DiskPressure::open(dir.path(), MIB).unwrap().unwrap();
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
        pressure.start();
        assert!(pressure.check_write(0).is_ok());
        let capacity = pressure.cleanup_reserved_bytes();
        assert_eq!(capacity, 34 * MIB);
        pressure.test_space = Some(VolumeSpace::from_counts(100, 32, 30 * MIB / 4096, 4096));
        drop(pressure.cleanup(0, 1024, 2, false).unwrap().unwrap());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        pressure.test_space = Some(VolumeSpace::from_counts(100, 31, 0, 4096));
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        assert!(pressure.check_write(0).is_err());
        // Simulate another process taking all free blocks. The initial
        // sample for each cleanup is empty, subsequent probes see real space.
        pressure.test_space = Some(VolumeSpace::from_counts(100, 32, 0, 4096));
        assert!(pressure.cleanup(0, u64::MAX, 1, false).is_err());
        assert!(pressure.cleanup(12 * MIB, 1024, 2, false).is_err());
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
        let lease = pressure.cleanup(0, 1024, 2, false).unwrap().unwrap();
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        assert!(pressure.check_write(0).is_err());
        assert!(reserve_is_allocated(&dir.path().join(RESERVE_FILE), 2 * MIB).unwrap());
        drop(lease);
        assert_eq!(pressure.cleanup_reserved_bytes(), 0);
        assert!(pressure.check_write(0).is_err());
        assert!(pressure.cleanup(0, 1024, 2, false).is_err());
        pressure.test_space = None;
        pressure.sampled_until.store(0, Ordering::Release);
        pressure.check_write(0).unwrap();
        assert_eq!(pressure.cleanup_reserved_bytes(), capacity);
    }

    #[test]
    fn report1204_failed_disk_sample_keeps_allocated_recovery_reserve() {
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        let path = dir.path().join(RESERVE_FILE);
        create_reserve(&path, 2 * MIB).unwrap();
        let protection = DiskPressure::open_with_sample(dir.path(), MIB, None)
            .unwrap()
            .unwrap();
        assert!(protection.is_armed());
        assert!(reserve_is_allocated(&path, 2 * MIB).unwrap());
        drop(protection);
        let protection = DiskPressure::open_with_sample(
            dir.path(),
            MIB,
            Some(VolumeSpace::from_counts(100, 32, 0, 4096)),
        )
        .unwrap()
        .unwrap();
        assert!(!protection.is_armed());
        assert!(!path.exists());
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
    }

    #[test]
    fn low_inodes_release_startup_reserve_even_when_free_blocks_are_plentiful() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir(dir.path().join("system")).unwrap();
        let path = dir.path().join(RESERVE_FILE);
        std::env::set_var("WB_DISK_RECOVERY_RESERVE_BYTES", (2 * MIB).to_string());
        for blocks in [0, 65536] {
            create_reserve(&path, 2 * MIB).unwrap();
            let sample = VolumeSpace::from_counts(100, 31, blocks, 4096);
            let pressure = DiskPressure::open_with_sample(dir.path(), MIB, Some(sample))
                .unwrap()
                .unwrap();
            assert!(!pressure.is_armed());
            assert!(!path.exists());
        }
        std::env::remove_var("WB_DISK_RECOVERY_RESERVE_BYTES");
    }

    #[test]
    fn recovery_space_is_allocated_and_released_independently_of_wal() {
        let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        let system = dir.path().join("system");
        fs::create_dir(&system).unwrap();
        let wal = system.join("wal");
        fs::create_dir(&wal).unwrap();
        let record = wal.join("existing.wal");
        fs::write(&record, b"retained").unwrap();
        let reserve = dir.path().join(RESERVE_FILE);
        create_reserve(&reserve, 2 * MIB).unwrap();
        assert!(reserve_is_allocated(&reserve, 2 * MIB).unwrap());
        assert!(remove_reserve(&reserve).unwrap());
        assert!(!remove_reserve(&reserve).unwrap());
        assert_eq!(fs::read(&record).unwrap(), b"retained");
    }
}

pub(crate) fn limited_error(message: impl std::fmt::Display) -> QueryError {
    ER_DISK_FULL_NOWAIT.diagnostic(
        format!("Disk space protection: {message}"),
        "WB-DIAG-DISK-PRESSURE",
        "free space on the data volume or request an eligible single-object cleanup",
    )
}

fn config_bytes(name: &str) -> Result<Option<u64>, QueryError> {
    let Some(value) = crate::startup_config::var_os(name) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|raw| crate::startup_config::parse_scaled_u64(raw, 1))
        .filter(|&bytes| bytes <= i64::MAX as u64)
        .map(Some)
        .ok_or_else(|| ER_WRONG_VALUE.error(format!("invalid byte count for {name}")))
}

fn volume_available(path: &Path) -> Option<u64> {
    volume_space(path)?.online_bytes()
}

fn same_volume(a: &Path, b: &Path) -> Result<bool, QueryError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let device = |path: &Path| {
            fs::metadata(path)
                .map(|meta| meta.dev())
                .map_err(|err| crate::util::io_error::map_io_error("cleanup volume", err))
        };
        Ok(device(a)? == device(b)?)
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        Err(limited_error("cannot identify cleanup volumes"))
    }
}

fn volume_space(path: &Path) -> Option<VolumeSpace> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: both pointers are valid for statvfs and the result is
        // initialized when it succeeds.
        if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
            return None;
        }
        let info = unsafe { info.assume_init() };
        Some(VolumeSpace::from_counts(
            info.f_files as u64,
            info.f_favail as u64,
            info.f_bavail as u64,
            info.f_frsize as u64,
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn reserve_is_allocated(path: &Path, bytes: u64) -> Result<bool, QueryError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(crate::util::io_error::map_io_error(
                "disk recovery reserve",
                err,
            ))
        }
    };
    if !meta.is_file() {
        return Err(ER_WRONG_VALUE.error("disk recovery reserve must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(meta.nlink() == 1 && meta.len() == bytes && meta.blocks().saturating_mul(512) >= bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = bytes;
        Ok(false)
    }
}

fn remove_reserve(path: &Path) -> Result<bool, QueryError> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::remove_file(path)
            .and_then(|()| crate::platform::fs::sync_path(path.parent().unwrap())),
        Ok(_) => return Err(ER_WRONG_VALUE.error("disk recovery reserve must be a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => Err(err),
    };
    result
        .map(|()| true)
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))
}

fn create_reserve(path: &Path, bytes: u64) -> Result<(), QueryError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))?;
    let result = crate::wal::allocate_physical_range(&file, bytes)
        .and_then(|()| crate::platform::fs::sync_file_at(&file, path))
        .and_then(|()| crate::platform::fs::sync_path(path.parent().unwrap()));
    drop(file);
    let result = result
        .map_err(|err| crate::util::io_error::map_io_error("disk recovery reserve", err))
        .and_then(|()| {
            if reserve_is_allocated(path, bytes)? {
                Ok(())
            } else {
                Err(limited_error(
                    "filesystem could not physically allocate the recovery reserve",
                ))
            }
        });
    if result.is_err() {
        remove_reserve(path)?;
    }
    result
}

fn check_volume(root: &Path) -> Result<(), QueryError> {
    if !RECOVERY_RESERVE_SUPPORTED {
        return Err(ER_WRONG_VALUE.error("disk recovery reserves require Linux or macOS"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let actual_device = |path: &Path| {
            fs::metadata(path)
                .map(|meta| meta.dev())
                .map_err(|err| crate::util::io_error::map_io_error("disk protection volume", err))
        };
        let device = actual_device(root)?;
        for directory in [
            "system",
            "system/wal",
            "system/undo",
            "objects",
            "system/catalog",
        ] {
            let path = root.join(directory);
            if path.exists() && actual_device(&path)? != device {
                return Err(ER_WRONG_VALUE.error(
                    "disk recovery reserves require data and WAL files on the same filesystem",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_layout(
    segment: u64,
    reserve: u64,
    requested: u64,
) -> Result<(u64, u64), QueryError> {
    if segment < 128 || segment > i64::MAX as u64 || reserve > i64::MAX as u64 {
        return Err(ER_WRONG_VALUE.error("invalid WAL segment or reserve size"));
    }
    let cleanup = segment
        .checked_mul(2)
        .and_then(|n| n.checked_add(32 * MIB))
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(|| ER_WRONG_VALUE.error("WAL cleanup reserve overflow"))?;
    if reserve == 0 {
        return Ok((0, 0));
    }
    if !RECOVERY_RESERVE_SUPPORTED {
        return Err(ER_WRONG_VALUE.error("disk recovery reserves require Linux or macOS"));
    }
    let low = if requested == 0 { cleanup } else { requested };
    if low < segment + 32 * MIB
        || low
            .checked_add((low / 8).max(4 * MIB))
            .and_then(|n| n.checked_add(cleanup))
            .and_then(|n| n.checked_add(reserve))
            .is_none()
    {
        return Err(ER_WRONG_VALUE.error("invalid disk floor or recovery headroom"));
    }
    Ok((low, cleanup))
}

fn layout_io(err: io::Error) -> QueryError {
    crate::util::io_error::map_io_error("disk reserve replacement", err)
}

// Private siblings are only used during the rename window. The original
// file is restored if a crash occurred before publication. Startup can
// safely spend an allocation under the existing recovery rules.
fn recover_layout(path: &Path) -> Result<(), QueryError> {
    let old = path.with_extension("reserve.retiring");
    let stage = path.with_extension("reserve.staged");
    if old.try_exists().map_err(layout_io)? {
        if path.try_exists().map_err(layout_io)? {
            remove_reserve(&old)?;
        } else {
            if !fs::symlink_metadata(&old).map_err(layout_io)?.is_file() {
                return Err(ER_WRONG_VALUE.error("invalid retiring reserve"));
            }
            fs::rename(&old, path).map_err(layout_io)?;
            crate::platform::fs::sync_path(path.parent().unwrap()).map_err(layout_io)?;
        }
    }
    if stage.try_exists().map_err(layout_io)? {
        remove_reserve(&stage)?;
    }
    Ok(())
}

fn replace_allocation(path: &Path, enabled: bool) -> Result<(), QueryError> {
    let old = path.with_extension("reserve.retiring");
    let stage = path.with_extension("reserve.staged");
    let dir = path.parent().unwrap();
    if old.try_exists().map_err(layout_io)? {
        return Err(limited_error("previous reserve retirement incomplete"));
    }
    let had_file = path.try_exists().map_err(layout_io)?;
    if had_file {
        fs::rename(path, &old).map_err(layout_io)?;
    }
    let mut installed = false;
    let result = (|| -> io::Result<()> {
        crate::platform::fs::sync_path(dir)?;
        if enabled {
            fs::rename(&stage, path)?;
            installed = true;
            crate::platform::fs::sync_path(dir)?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        if installed {
            fs::rename(path, &stage).map_err(layout_io)?;
        }
        if had_file {
            fs::rename(&old, path).map_err(layout_io)?;
        }
        crate::platform::fs::sync_path(dir).map_err(layout_io)?;
        return Err(layout_io(err));
    }
    Ok(())
}

impl DiskPressure {
    pub(crate) fn disabled(root: &Path, segment: u64) -> Self {
        Self {
            root: root.to_owned(),
            reserve: AtomicU64::new(0),
            low: AtomicU64::new(0),
            wal_segment: AtomicU64::new(segment),
            started: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            limited: AtomicBool::new(false),
            available: AtomicU64::new(0),
            sampled_until: AtomicU64::new(0),
            clock: Instant::now(),
            #[cfg(test)]
            test_space: None,
            sampler: Mutex::new(None),
            cleanup: Mutex::new(()),
            handoff: Mutex::new(()),
        }
    }
    pub(crate) fn segment(&self) -> u64 {
        self.wal_segment.load(Ordering::Acquire)
    }
    pub(crate) fn reserve_bytes(&self) -> u64 {
        self.reserve.load(Ordering::Acquire)
    }
    pub(crate) fn change_layout(
        &self,
        segment: u64,
        reserve: u64,
        requested: u64,
        pending: impl Fn() -> u64,
        log: &crate::wal::LogMutex,
        save: &mut dyn FnMut() -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let (low, cleanup) = validate_layout(segment, reserve, requested)?;
        let previous = self.reserve_bytes();
        if previous == reserve && self.segment() == segment && self.floor() == low {
            return save();
        }
        let dirty = pending();
        if previous > 0 && self.limited(dirty) {
            return Err(limited_error(
                "cannot replace reserves while writes are paused",
            ));
        }
        if reserve > 0 {
            check_volume(&self.root)?;
        }
        let path = self.root.join(RESERVE_FILE);
        let stage = path.with_extension("reserve.staged");
        let replace = reserve != previous;
        let replace_cleanup = segment != self.segment() || previous == 0;
        let need = low
            .checked_add((low / 8).max(4 * MIB))
            .and_then(|n| n.checked_add(dirty))
            .ok_or_else(|| limited_error("disk layout overflow"))?;
        let extra = if replace { reserve } else { 0 };
        let peak = need
            .checked_add(extra)
            .and_then(|n| n.checked_add(if replace_cleanup { cleanup } else { 0 }))
            .ok_or_else(|| limited_error("disk layout overflow"))?;
        if reserve > 0 && volume_available(&self.root).is_none_or(|n| n < peak) {
            return Err(limited_error(
                "insufficient space for concurrent disk reserves",
            ));
        }
        // The systems writer serializes preparations. Ordinary traffic can
        // use the old reserves while the candidate is allocated.
        let new_cleanup = if reserve > 0 && replace_cleanup {
            Some(self.allocate_cleanup(cleanup).map_err(layout_io)?)
        } else {
            None
        };
        if replace && reserve > 0 {
            create_reserve(&stage, reserve)?;
        }
        let result = (|| {
            save()?;
            let _layout = self.handoff.lock();
            if self.cleanup.is_locked() {
                return Err(limited_error("disk cleanup in progress"));
            }
            let mut file = self.sampler.lock();
            if previous > 0
                && (!self.is_armed()
                    || file.is_none()
                    || self.limited.load(Ordering::Acquire)
                    || !reserve_is_allocated(&path, previous)?)
            {
                return Err(limited_error("old recovery reserves not available"));
            }
            // Concurrent commits can dirty more pages during allocation.
            // Even an explicit disable must not bypass an intervening pause.
            let pending = pending();
            let current_floor = self.floor().saturating_add(pending);
            let required = if reserve == 0 {
                current_floor.max(segment)
            } else {
                (need - dirty).saturating_add(pending).max(current_floor)
            };
            if RECOVERY_RESERVE_SUPPORTED
                && volume_available(&self.root).is_none_or(|n| n < required)
            {
                return Err(limited_error("disk headroom changed during preparation"));
            }
            if replace {
                if let Err(err) = replace_allocation(&path, reserve > 0) {
                    if previous > 0 && !reserve_is_allocated(&path, previous).unwrap_or(false) {
                        self.armed.store(false, Ordering::Release);
                        self.limited.store(true, Ordering::Release);
                    }
                    return Err(err);
                }
            }
            // All fallible I/O is complete. Keep cleanup excluded and the
            // old allocation alive through the WAL threshold handoff.
            log.lock().change_segment_limit(segment);
            self.wal_segment.store(segment, Ordering::Release);
            self.low.store(low, Ordering::Release);
            if reserve == 0 || replace_cleanup {
                *file = new_cleanup;
            }
            self.armed.store(reserve > 0, Ordering::Release);
            self.limited.store(false, Ordering::Release);
            self.sampled_until.store(0, Ordering::Release);
            self.reserve.store(reserve, Ordering::Release);
            Ok(())
        })();
        if result.is_err() && replace && reserve > 0 {
            let _ = remove_reserve(&stage);
        }
        if result.is_ok() && replace && previous > 0 {
            if let Err(e) = remove_reserve(&path.with_extension("reserve.retiring")) {
                crate::util::logging::log_message(format_args!(
                    "retiring disk reserve cleanup deferred: {}",
                    e.code()
                ));
            }
        }
        result
    }
}
