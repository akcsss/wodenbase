use super::*;

#[test]
fn preview_preserves_incomplete_tail_until_writer_open() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let mut manager = LogManager::open(dir.path()).unwrap();
    manager.append(0, WalPayload::EndTxn).unwrap();
    let target = manager.last_lsn();
    let log = Arc::new(LogMutex::new(manager));
    LogManager::sync_durable_to(&log, target).unwrap();
    let path = log.lock().path().to_owned();
    drop(log);
    let end = LogManager::scan_replay_with_mode(dir.path(), WalReadMode::Strict)
        .unwrap()
        .end_offset;
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(end)).unwrap();
    file.write_all(b"incomplete frame").unwrap();
    file.set_len(end + 16).unwrap();
    file.sync_all().unwrap();
    drop(file);
    // Admission itself is non-destructive; only opening the admitted writer
    // trims the incomplete frame.
    let scan = LogManager::scan_replay(dir.path()).unwrap();
    assert_eq!(scan.next_lsn, target + 1);
    assert_eq!(fs::metadata(&path).unwrap().len(), end + 16);
    drop(scan);
    let reopened = LogManager::open(dir.path()).unwrap();
    assert_eq!(reopened.last_lsn(), target);
    assert_eq!(
        LogManager::scan_replay_with_mode(dir.path(), WalReadMode::Strict)
            .unwrap()
            .next_lsn,
        target + 1
    );
}

#[test]
fn reject_zero_and_middle_gap_before_modifying_segments() {
    let source = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let mut log = LogManager::open(source.path()).unwrap();
    log.set_max_segment_bytes(512);
    for _ in 0..100 {
        log.append(0, WalPayload::EndTxn).unwrap();
    }
    let last = log.last_lsn();
    let log = Arc::new(LogMutex::new(log));
    LogManager::sync_durable_to(&log, last).unwrap();
    crate::storage::control::Control::finish_initialization(source.path()).unwrap();
    drop(log);
    let segments = discover_segments(&source.path().join("system/wal")).unwrap();
    assert!(segments.len() > 3);
    assert!(!source.path().join("system/wal-durability.v1").exists());
    let control = fs::read(source.path().join(crate::storage::control::PATH)).unwrap();
    assert_eq!(&control[24..40], &[0; 16]);
    assert_eq!(
        LogManager::scan_replay_with_mode(source.path(), WalReadMode::Strict)
            .unwrap()
            .next_lsn,
        last + 1
    );
    for damage in ["middle", "zero"] {
        let target = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
        fs::create_dir_all(target.path().join("system/wal")).unwrap();
        {
            let name = crate::storage::control::PATH;
            fs::copy(source.path().join(name), target.path().join(name)).unwrap();
        }
        for (_, path) in &segments {
            fs::copy(
                path,
                target
                    .path()
                    .join("system/wal")
                    .join(path.file_name().unwrap()),
            )
            .unwrap();
        }
        // A rotation may leave a valid empty active segment. Damage the
        // last segment containing acknowledged records, not that spare.
        let copied: Vec<_> = segments
            .iter()
            .filter(|(id, path)| {
                !scan_segment_inner_with_mode(path, *id, false, WalReadMode::Strict)
                    .unwrap()
                    .records
                    .is_empty()
            })
            .map(|(_, path)| {
                target
                    .path()
                    .join("system/wal")
                    .join(path.file_name().unwrap())
            })
            .collect();
        match damage {
            "middle" => {
                fs::remove_file(&copied[copied.len() / 2]).unwrap();
            }
            "zero" => {
                fs::write(copied.last().unwrap(), []).unwrap();
            }
            _ => unreachable!(),
        }
        let before: Vec<_> = copied.iter().map(|p| fs::read(p).ok()).collect();
        assert!(
            LogManager::scan_replay(target.path()).is_err(),
            "accepted {damage}"
        );
        let after: Vec<_> = copied.iter().map(|p| fs::read(p).ok()).collect();
        assert_eq!(before, after, "rejected {damage} modified WAL");
    }
}

// These fixtures rotate explicitly. Bound their disk usage even on
// filesystems that reserve the entire segment when it is created.
fn rotation_fixture(dir: &Path) -> LogManager {
    let mut log = LogManager::open(dir).unwrap();
    log.set_max_segment_bytes(4096);
    log
}

fn decision() -> WalPayload {
    WalPayload::CommitTxn {
        commit_scn: 2,
        commit_unix_us: 3,
        binlog: None,
    }
}

#[test]
fn damaged_final_decisions_never_become_short_tails() {
    for payload in [
        decision(),
        WalPayload::TxnBatch {
            records: vec![WalPayload::BeginTxn { start_scn: 1 }, decision()],
        },
        WalPayload::PrepareTxn {
            xid: crate::xa::Xid::new(1, b"prepare".to_vec(), vec![]).unwrap(),
            prepare_scn: 2,
            locks: vec![],
            mdl_locks: vec![],
            binlog: None,
        },
    ] {
        for pending in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut log = rotation_fixture(dir.path());
            log.append(0, WalPayload::EndTxn).unwrap();
            if pending {
                log.rotate_segment().unwrap();
            }
            let offset = log.active_info.size_bytes as usize;
            log.append_pre_encoded(LogManager::pre_encode_record(7, payload.clone()).unwrap())
                .unwrap();
            let path = log.path().to_owned();
            let end = log.active_info.size_bytes as usize;
            drop(log);
            let good = fs::read(&path).unwrap();
            for padding in [0, 4096] {
                for field in [0, 7, 44, 48] {
                    let mut bytes = good[..end].to_vec();
                    bytes.resize(end + padding, 0);
                    if field == 48 {
                        bytes[offset..offset + 48].fill(0);
                    } else {
                        bytes[offset + field] ^= 1;
                    }
                    fs::write(&path, &bytes).unwrap();
                    for _ in 0..2 {
                        assert!(
                            LogManager::open(dir.path()).is_err(),
                            "{payload:?} field={field}"
                        );
                        assert_eq!(fs::read(&path).unwrap(), bytes);
                    }
                }
            }
            fs::write(&path, good).unwrap();
            assert!(LogManager::open(dir.path()).is_ok());
        }
    }
}

#[test]
fn single_archive_failure_never_leaves_a_segment_gap() {
    for id in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let mut log = rotation_fixture(dir.path());
        for _ in 0..4 {
            log.append(0, WalPayload::EndTxn).unwrap();
            log.rotate_segment().unwrap();
        }
        let last = log.append(0, WalPayload::EndTxn).unwrap();
        log.flush().unwrap();
        let archive = dir.path().join("archive");
        log.archive.enable(archive.clone()).unwrap();
        let block = archive.join(format!("arch-{id:016x}.log"));
        fs::create_dir(&block).unwrap();
        let log = Arc::new(LogMutex::new(log));
        assert!(LogManager::prune_checkpoint_segments(&log, last).is_err());
        assert_eq!(LogManager::open(dir.path()).unwrap().last_lsn(), last);
        assert!(log
            .lock()
            .segment_snapshot()
            .iter()
            .any(|s| s.segment_id == id + 1));
        fs::remove_dir(block).unwrap();
        LogManager::prune_checkpoint_segments(&log, last).unwrap();
        assert_eq!(log.lock().segment_count(), 1);
    }
}

#[test]
fn failed_successor_does_not_accept_decisions() {
    for batch in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut log = LogManager::open(dir.path()).unwrap();
        let first = log
            .append(9, WalPayload::BeginTxn { start_scn: 1 })
            .unwrap();
        log.set_max_segment_bytes(128);
        let path = segment_path(&log.dir, 2).with_extension("log.pending");
        fs::create_dir(&path).unwrap();
        let append = |log: &mut LogManager| {
            if batch {
                log.append_txn_batch(9, vec![decision()])
            } else {
                log.append(9, decision())
            }
        };
        assert!(append(&mut log).is_err());
        fs::remove_dir(path).unwrap();
        assert_eq!(log.last_lsn(), first);
        assert_eq!(log.next_lsn(), first + 1);
        assert_eq!(log.last_txn_lsn(9), first);
        assert_eq!(LogManager::scan(dir.path()).unwrap().records.len(), 1);
        assert_eq!(append(&mut log).unwrap(), first + 1);
        log.flush().unwrap();
        assert_eq!(
            LogManager::scan(dir.path()).unwrap().records[1].prev_txn_lsn,
            first
        );
    }
}

#[test]
fn force_recovery_cannot_bridge_a_corrupt_sealed_segment() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = rotation_fixture(dir.path());
    let path = log.path().to_owned();
    for _ in 0..3 {
        log.append(0, WalPayload::EndTxn).unwrap();
    }
    log.rotate_segment().unwrap();
    log.append(0, WalPayload::EndTxn).unwrap();
    log.flush().unwrap();
    drop(log);
    let mut bytes = fs::read(&path).unwrap();
    bytes[WAL_HEADER_LEN + WAL_FRAME_HEADER_LEN + 44] ^= 1;
    fs::write(&path, &bytes).unwrap();
    std::env::set_var("WB_WAL_FORCE_RECOVER", "1");
    let result = LogManager::open(dir.path());
    std::env::remove_var("WB_WAL_FORCE_RECOVER");
    assert!(result.is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn caught_up_reader_keeps_its_offset_and_never_flushes_newer_data() {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(LogMutex::new(LogManager::open(dir.path()).unwrap()));
    log.lock().set_write_buffer_enabled(true).unwrap();
    let mut reader = WalReader::open(&log, 1).unwrap();
    for _ in 0..4 {
        let end = log.lock().append(0, WalPayload::EndTxn).unwrap();
        LogManager::sync_durable_to(&log, end).unwrap();
        let offset = log.lock().active_info.size_bytes;
        assert_eq!(
            reader
                .next_durable_chunk(end, 4096)
                .unwrap()
                .unwrap()
                .end_lsn,
            end
        );
        assert_eq!(reader.current_offset, offset);
        assert!(reader.current_file.is_some());
        assert_eq!(log.lock().stats().reader_positions, 0);
    }
}

#[test]
fn unlink_failure_preserves_the_remaining_prefix_across_restart() {
    for id in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = rotation_fixture(dir.path());
        for _ in 0..4 {
            manager.append(0, WalPayload::EndTxn).unwrap();
            manager.rotate_segment().unwrap();
        }
        let last = manager.append(0, WalPayload::EndTxn).unwrap();
        manager.flush().unwrap();
        let path = segment_path(&manager.dir, id);
        let parked = path.with_extension("saved");
        let log = Arc::new(LogMutex::new(manager));
        let result = LogManager::prune_checkpoint_segments_with(&log, last, || {
            fs::rename(&path, &parked).unwrap();
            fs::create_dir(&path).unwrap();
            let mut guard = log.lock();
            guard.rotate_segment().unwrap();
            guard.append(0, WalPayload::EndTxn).unwrap();
        });
        fs::remove_dir(&path).unwrap();
        fs::rename(&parked, &path).unwrap();
        assert!(result.is_err());
        assert_eq!(log.lock().stats().cleanup_failures, 1);
        assert_eq!(log.lock().segments[0].segment_id, id);
        drop(log);
        let mut log = LogManager::open(dir.path()).unwrap();
        assert_eq!(log.last_lsn(), last + 1);
        log.prune_segments_below_lsn(last).unwrap();
        assert_eq!(log.segment_count(), 2);
    }
}

#[test]
fn active_force_recovery_saves_original_and_allows_normal_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = LogManager::open(dir.path()).unwrap();
    let path = log.path().to_owned();
    for _ in 0..3 {
        log.append(0, WalPayload::EndTxn).unwrap();
    }
    log.flush().unwrap();
    drop(log);
    let offset = WAL_HEADER_LEN + WAL_FRAME_HEADER_LEN;
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset + 44] ^= 1;
    fs::write(&path, &bytes).unwrap();
    std::env::set_var("WB_WAL_FORCE_RECOVER", "1");
    let opened = LogManager::open(dir.path());
    std::env::remove_var("WB_WAL_FORCE_RECOVER");
    assert_eq!(opened.unwrap().last_lsn(), 1);
    let backup = path.with_extension(format!(
        "log.force-recover-{}-{offset}.bak",
        std::process::id()
    ));
    assert_eq!(fs::read(backup).unwrap(), bytes);
    assert_eq!(LogManager::open(dir.path()).unwrap().last_lsn(), 1);
}

#[test]
fn reopen_syncs_published_predecessor_before_pending_publication() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = rotation_fixture(dir.path());
    for _ in 0..2 {
        log.append(0, WalPayload::EndTxn).unwrap();
        log.rotate_segment().unwrap();
    }
    let end = log.append(0, WalPayload::EndTxn).unwrap();
    drop(log);
    TEST_WAL_SYNCS.with(|n| n.set(0));
    DIRECTORY_SYNC_TEST_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| {
            TEST_WAL_SYNCS.with(|n| assert_eq!(n.get(), 3));
        }))
    });
    let log = LogManager::open(dir.path()).unwrap();
    assert_eq!(log.durable_lsn(), end);
    assert!(log.pending_publications.is_empty());
    assert_eq!(log.stats().directory_syncs, 1);
    DIRECTORY_SYNC_TEST_HOOK.with(|hook| assert!(hook.borrow().is_none()));
}

#[test]
fn stream_refuses_invalid_length_before_allocating_and_retries_from_first_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut manager = LogManager::open(dir.path()).unwrap();
    manager.append(0, WalPayload::EndTxn).unwrap();
    let second = manager.active_info.size_bytes;
    manager.append_txn_batch(3, vec![decision()]).unwrap();
    manager.flush().unwrap();
    let path = manager.path().to_owned();
    let bytes = fs::read(&path).unwrap();
    let log = Arc::new(LogMutex::new(manager));
    LogManager::sync_durable_to(&log, 2).unwrap();
    let mut reader = WalReader::open(&log, 1).unwrap();
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    for length in [u32::MAX, 1 << 20] {
        write_all_at(&file, &length.to_le_bytes(), second + 4).unwrap();
        assert!(WalReader::open(&log, 2).is_err());
        assert!(reader.next_durable_chunk(2, usize::MAX).is_err());
        assert_eq!(reader.cursor_lsn(), 1);
    }
    write_all_at(&file, &bytes[second as usize..], second).unwrap();
    let memory = || {
        crate::engine::executor::mem_budget::controlled_category_bytes(
            ControlledMemoryCategory::NativeReplicationTransient,
        )
    };
    let before = memory();
    let chunk = reader.next_durable_chunk(2, usize::MAX).unwrap().unwrap();
    assert_eq!(chunk.frame_count, 2);
    assert!(memory() >= before + chunk.bytes.capacity());
    drop(chunk);
    assert_eq!(memory(), before);
    let mut reader = WalReader::open(&log, 2).unwrap();
    assert_eq!(reader.next_durable_chunk(2, 1).unwrap().unwrap().end_lsn, 2);
}

#[test]
fn unused_reservation_can_reopen_but_cannot_be_exported_as_contiguous() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = LogManager::open(dir.path()).unwrap();
    log.append(0, WalPayload::EndTxn).unwrap();
    assert_eq!(log.reserve_lsn().unwrap(), 2);
    log.append(0, WalPayload::EndTxn).unwrap();
    log.flush().unwrap();
    drop(log);
    let manager = LogManager::open(dir.path()).unwrap();
    assert_eq!(manager.last_lsn(), 3);
    let file = File::open(manager.path()).unwrap();
    assert!(
        backup::visit_raw_prefix(&file, manager.active_info.size_bytes, |_, _, _| Ok(())).is_err()
    );
    let log = Arc::new(LogMutex::new(manager));
    let mut reader = WalReader::open(&log, 1).unwrap();
    assert!(matches!(
        reader.next_durable_chunk(3, 4096),
        Err(WalReaderError::MissingLsn { requested: 2 })
    ));
    assert_eq!(reader.cursor_lsn(), 1);
}

#[test]
fn caught_up_reader_follows_checkpoint_replacement_without_repeating_records() {
    let dir = tempfile::tempdir().unwrap();
    let log = Arc::new(LogMutex::new(rotation_fixture(dir.path())));
    let mut reader = WalReader::open(&log, 1).unwrap();
    for _ in 0..3 {
        let end = log.lock().append(0, WalPayload::EndTxn).unwrap();
        let chunk = reader.next_chunk(end, 4096).unwrap().unwrap();
        assert_eq!((chunk.start_lsn, chunk.end_lsn), (end, end));
        let checkpoint = end + 1;
        log.lock()
            .compact_to_checkpoint(checkpoint, 50, 100)
            .unwrap();
        let chunk = reader
            .next_durable_chunk(checkpoint, 4096)
            .unwrap()
            .unwrap();
        assert_eq!((chunk.start_lsn, chunk.end_lsn), (checkpoint, checkpoint));
        assert!(reader.next_chunk(checkpoint, 4096).unwrap().is_none());
    }
}

#[test]
fn zero_padding_checks_every_block_and_the_last_partial_byte() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = LogManager::open(dir.path()).unwrap();
    let expected = log.append(0, WalPayload::EndTxn).unwrap();
    let end = log.active_info.size_bytes;
    let path = log.path().to_owned();
    drop(log);

    let block = 64 * 1024;
    let mut bytes = fs::read(&path).unwrap();
    bytes.resize(2 * block + 17, 0);
    for index in [block - 1, block, block + 1, 2 * block, bytes.len() - 1] {
        bytes[index] = 1;
        fs::write(&path, &bytes).unwrap();
        assert!(LogManager::open(dir.path()).is_err(), "offset {index}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        bytes[index] = 0;
    }
    fs::write(&path, &bytes).unwrap();
    assert_eq!(LogManager::open(dir.path()).unwrap().last_lsn(), expected);
    assert_eq!(fs::metadata(path).unwrap().len(), end);
}
