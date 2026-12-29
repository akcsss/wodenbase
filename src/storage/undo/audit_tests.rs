use super::purge_tests::make_record;
use super::*;

#[test]
fn undo_resident_admission_rejection_does_not_wait_for_accounting_owner() {
    let undo = UndoManager::default();
    let admission = undo.resident_admission();
    let held = undo.resident_charge.lock();
    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result =
            crate::engine::executor::mem_budget::with_test_effective_memory_limit(1, || {
                admission.reserve(&make_record(1, 1, 1, None))
            });
        sender.send(result.map(|_| ())).unwrap();
    });
    let rejected = receiver.recv_timeout(std::time::Duration::from_secs(1));
    drop(held);
    worker.join().unwrap();
    assert!(rejected
        .expect("memory admission must finish before taking the accounting owner")
        .is_err());
    assert_eq!(undo.resident_charge_bytes(), 0);
}

#[test]
fn refactor_undo_full_and_metadata_share_headers_lobs_and_reject_truncated_tail() {
    let mut record = make_record(17, 3, 5, Some(11));
    record.kind = UndoKind::Update;
    record.before_values = Some(vec![Value::String("汉字".into()), Value::Int(-7)]);
    record.before_header = Some(RowHeader {
        flags: 0,
        last_txn_id: 2,
        undo_ptr: Some(9),
    });
    record.before_external = vec![(
        1,
        LobRef {
            delta: Default::default(),
            first_page_id: 3,
            last_page_id: 4,
            total_len: 8192,
            generation: 7,
        },
    )];
    record.borrowed_external = record.before_external.clone();
    record.chain_depth = 13;
    let bytes = encode_undo_record(&record).unwrap();
    assert!(decode_undo_record(&bytes[..bytes.len() - 4]).is_err());
    assert!(decode_undo_record_metadata(&bytes[..bytes.len() - 4]).is_err());
    for (frame, depth) in [(&bytes[..], 13)] {
        let full = decode_undo_record(frame).unwrap();
        let metadata = decode_undo_record_metadata(frame).unwrap();
        assert_eq!(
            (full.id, full.txn_id, full.prev_undo_ptr),
            (metadata.id, metadata.txn_id, metadata.prev_undo_ptr)
        );
        assert_eq!(full.before_header, metadata.before_header);
        assert_eq!(full.before_external, metadata.before_external);
        assert_eq!(full.borrowed_external, metadata.borrowed_external);
        assert_eq!(full.chain_depth, depth);
        assert_eq!(metadata.chain_depth, depth);
        assert!(metadata.before_values.is_none());
        assert!(full.resident);
        assert!(!metadata.resident);
    }
    assert_eq!(
        encode_undo_record(&decode_undo_record(&bytes).unwrap()).unwrap(),
        bytes
    );
}

fn tempdir() -> tempfile::TempDir {
    std::fs::create_dir_all("/tmp/mydb/undo-fix").unwrap();
    tempfile::tempdir_in("/tmp/mydb/undo-fix").unwrap()
}

#[test]
fn undo_audit_oversize_append_is_atomic() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    let before = undo.disk_bytes;
    let bytes = vec![0; MAX_UNDO_FRAME_PAYLOAD + 1];
    assert!(undo
        .append_record_preencoded(make_record(0, 1, 1, None), bytes.clone(), true)
        .is_err());
    assert_eq!(undo.disk_bytes, before);
    assert_eq!(undo.record_count(), 0);
    let shard = undo.begin_concurrent_persistent_append().unwrap().unwrap();
    let offset = shard.lock().active_offset;
    assert!(UndoManager::write_concurrent_persistent_frame(&shard, &mut bytes.clone()).is_err());
    assert_eq!(shard.lock().active_offset, offset);
}

#[test]
fn undo_audit_compaction_preserves_chain_depth() {
    check_compaction_depth(false);
}

#[test]
fn undo_audit_compaction_preserves_evicted_chain_depth() {
    check_compaction_depth(true);
}

fn check_compaction_depth(evict: bool) {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    let mut chain = Vec::new();
    for _ in 0..20 {
        undo.next_shard.store(0, Ordering::Relaxed);
        let mut record = make_record(0, 1, 1, chain.last().copied());
        record.kind = UndoKind::Update;
        record.before_values = Some(vec![Value::String("x".repeat(128))]);
        let (id, _, _) = undo.append_record(record, true).unwrap();
        chain.push(id);
    }
    undo.flush().unwrap();
    let active = undo.active_segment_ids();
    let candidates = undo
        .segment_file_bytes
        .keys()
        .copied()
        .filter(|id| !active.contains(id))
        .collect::<Vec<_>>();
    assert!(!candidates.is_empty());
    if evict {
        undo.set_mem_cache_limit_bytes(1);
        undo.evict_to_cache_budget();
        assert!(undo.evicted_records > 0);
    }
    undo.compact_segments(&candidates).unwrap();
    for (i, id) in chain.iter().enumerate() {
        assert_eq!(
            undo.records[&undo.canonical_ptr(*id)].chain_depth,
            i as u32 + 1
        );
    }
    undo.flush().unwrap();
    let reopened = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    for (i, id) in chain.iter().enumerate() {
        assert_eq!(reopened.get(*id).unwrap().chain_depth, i as u32 + 1);
    }
}

#[test]
fn undo_audit_reorder_entries_are_bounded() {
    let mut undo = UndoManager::default();
    let bytes = encode_undo_record(&make_record(0, 1, 1, None)).unwrap();
    for id in 1..=4096 {
        undo.queue_replicated_frame(id, &bytes).unwrap();
    }
    let charged = undo.resident_charge_bytes();
    undo.queue_replicated_frame(1, &bytes).unwrap();
    assert!(undo.apply_replicated_wal_record(4097, &bytes).is_err());
    assert_eq!(undo.replicated_pending_frames.len(), 4096);
    assert_eq!(undo.resident_charge_bytes(), charged);
    assert_eq!(undo.record_count(), 0);
}

#[test]
fn undo_audit_discard_survives_segment_and_wal_reload_without_id_reuse() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    let (id, bytes, _) = undo
        .append_record(make_record(0, 7, 1, None), true)
        .unwrap();
    let wal = vec![WalRecord {
        source_time_us: 0,
        lsn: 1,
        txn_id: 7,
        prev_txn_lsn: 0,
        payload: WalPayload::UndoRecord { undo_id: id, bytes },
    }];
    // Leave the append buffered: discard must persist the allocation itself.
    undo.discard_unpublished_record(id).unwrap();
    assert_eq!(undo.record_count(), 0);
    assert_eq!(undo.txn_undo_bytes(7), 0);
    drop(undo);
    let no_wal = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    assert_eq!(no_wal.record_count(), 0);
    let shard = &no_wal.write_shards[shard_of_segment(undo_ptr_segment(id)) as usize];
    assert!(shard.lock().active_offset > undo_ptr_offset(id));
    drop(no_wal);
    let mut reopened = UndoManager::open_with_segments(&wal, dir.path(), 1024).unwrap();
    assert_eq!(reopened.record_count(), 0);
    reopened.next_shard.store(
        shard_of_segment(undo_ptr_segment(id)) as u64,
        Ordering::Relaxed,
    );
    let (next, _, _) = reopened
        .append_record(make_record(0, 8, 2, None), true)
        .unwrap();
    assert_ne!(next, id);
    assert!(reopened.get(id).is_none());
}

#[test]
fn undo_audit_payload_boundary_and_reorder_byte_budget() {
    assert!(validate_undo_payload_len(MAX_UNDO_FRAME_PAYLOAD).is_ok());
    assert!(validate_undo_payload_len(MAX_UNDO_FRAME_PAYLOAD + 1).is_err());
    assert!(validate_undo_payload_len(0).is_err());
    let mut record = make_record(0, 7, 1, None);
    record.before_values = Some(vec![Value::String("x".repeat(MAX_UNDO_FRAME_PAYLOAD))]);
    assert!(encode_undo_record(&record).is_err());
    let mut undo = UndoManager::default();
    // Two individually valid frames can exhaust the independent byte budget.
    let frame = vec![0; MAX_REPLICATED_PENDING_BYTES / 2];
    undo.queue_replicated_frame(1, &frame).unwrap();
    undo.queue_replicated_frame(2, &frame).unwrap();
    let charged = undo.resident_charge_bytes();
    assert!(undo.queue_replicated_frame(3, &[1]).is_err());
    assert_eq!(undo.replicated_pending_bytes, MAX_REPLICATED_PENDING_BYTES);
    assert_eq!(undo.resident_charge_bytes(), charged);
}

#[test]
fn undo_audit_ordered_replication_drains_at_limit_and_releases_budget() {
    let source_dir = tempdir();
    let target_dir = tempdir();
    let mut source = UndoManager::open_with_segments(&[], source_dir.path(), 1024 * 1024).unwrap();
    let mut target = UndoManager::open_with_segments(&[], target_dir.path(), 1024 * 1024).unwrap();
    let mut first = None;
    for _ in 0..MAX_REPLICATED_PENDING_FRAMES + 1 {
        let (id, bytes, _) = source
            .append_record(make_record(0, 7, 1, None), true)
            .unwrap();
        first.get_or_insert(id);
        target.apply_replicated_wal_record(id, &bytes).unwrap();
        assert!(target.replicated_pending_frames.len() <= MAX_REPLICATED_PENDING_FRAMES);
    }
    target.drain_replicated_pending_frames().unwrap();
    assert_eq!(target.replicated_pending_bytes, 0);
    assert!(target.replicated_pending_frames.is_empty());
    // The common WAL repair helper itself persists frames; no target.flush().
    let reopened = UndoManager::open_with_segments(&[], target_dir.path(), 1024 * 1024).unwrap();
    assert_eq!(reopened.record_count(), MAX_REPLICATED_PENDING_FRAMES + 1);
    assert!(reopened.get(first.unwrap()).is_some());
}

#[test]
fn release1106_replicated_undo_missing_prefix_survives_limit_and_restart() {
    let source_dir = tempdir();
    let target_dir = tempdir();
    let mut source =
        UndoManager::open_with_segments(&[], source_dir.path(), 8 * 1024 * 1024).unwrap();
    let mut target =
        UndoManager::open_with_segments(&[], target_dir.path(), 8 * 1024 * 1024).unwrap();
    // An allocated predecessor never enters WAL (source crash / uncommitted txn).
    for lane in 0..source.write_shards.len() {
        source.next_shard.store(lane as u64, Ordering::Relaxed);
        source
            .append_record(make_record(0, 1, 1, None), true)
            .unwrap();
    }
    let mut ids = Vec::new();
    for n in 0..MAX_REPLICATED_PENDING_FRAMES + 8 {
        let (id, bytes, _) = source
            .append_record(make_record(0, 7, n as u64 + 1, None), true)
            .unwrap();
        target.apply_replicated_wal_record(id, &bytes).unwrap();
        ids.push(id);
        assert!(target.replicated_pending_frames.len() <= MAX_REPLICATED_PENDING_FRAMES);
    }
    target.persist_replicated_frames_for_promotion().unwrap();
    drop(target);
    let reopened =
        UndoManager::open_with_segments(&[], target_dir.path(), 8 * 1024 * 1024).unwrap();
    for id in ids {
        assert!(reopened.get(id).is_some(), "missing {id}");
    }
}

#[test]
fn release1106_source_recovery_never_reuses_published_undo_identity() {
    for persisted in [false, true] {
        let source_dir = tempdir();
        let target_dir = tempdir();
        let mut source =
            UndoManager::open_with_segments(&[], source_dir.path(), 1024 * 1024).unwrap();
        source.next_shard.store(0, Ordering::Relaxed);
        let mut record = make_record(0, 7, 1, None);
        record.kind = UndoKind::Insert;
        let (old, bytes, _) = source.append_record(record, true).unwrap();
        if persisted {
            source.flush().unwrap();
        }
        let wal = vec![WalRecord {
            source_time_us: 0,
            lsn: 1,
            txn_id: 7,
            prev_txn_lsn: 0,
            payload: WalPayload::UndoRecord {
                undo_id: old,
                bytes: bytes.clone(),
            },
        }];
        let mut target =
            UndoManager::open_with_segments(&[], target_dir.path(), 1024 * 1024).unwrap();
        target.apply_replicated_wal_record(old, &bytes).unwrap();
        target.drain_replicated_pending_frames().unwrap();
        drop(source);
        let mut source = UndoManager::open_with_segments_for_recovery(
            &wal,
            source_dir.path(),
            1024 * 1024,
            &HashSet::new(),
            false,
        )
        .unwrap();
        source.next_shard.store(0, Ordering::Relaxed);
        let (new, bytes, _) = source
            .append_record(make_record(0, 8, 1, None), true)
            .unwrap();
        assert_ne!(
            old, new,
            "replicas may still retain frames from the previous source process"
        );
        target.apply_replicated_wal_record(new, &bytes).unwrap();
        target.drain_replicated_pending_frames().unwrap();
        target.set_mem_cache_limit_bytes(1);
        target.evict_to_cache_budget();
        assert_eq!(target.load_owned(new).unwrap().txn_id, 8);
    }
}

#[test]
fn undo_review_volatile_ids_remain_resident_after_persistent_appends() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    undo.append_record(make_record(0, 1, 1, None), true)
        .unwrap();
    let mut record = make_record(0, 2, 2, None);
    record.kind = UndoKind::Update;
    record.before_values = Some(vec![Value::String("before".repeat(100))]);
    let (id, _, _) = undo.append_record(record, false).unwrap();
    assert_eq!(undo_ptr_segment(id), 0);
    undo.set_mem_cache_limit_bytes(1);
    let loaded = undo
        .prepare_load_owned(id)
        .unwrap()
        .unwrap()
        .finish()
        .unwrap()
        .unwrap();
    assert!(loaded.resident);
    assert!(loaded.before_values.is_some());
}

#[test]
fn undo_review_batch_cleanup_survives_metadata_decode_and_eviction() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    let mut record = make_record(0, 8, 1, None);
    let row_ids: Vec<_> = (0..10).map(|i| RowId::new(0, i)).collect();
    record.kind = UndoKind::InsertBatch {
        row_ids: row_ids.clone(),
    };
    let bytes = encode_undo_record(&record).unwrap();
    let meta = decode_undo_record_metadata(&bytes).unwrap();
    assert_eq!(record_size(&meta), estimate_undo_record_bytes(&record));
    assert!(matches!(meta.kind, UndoKind::InsertBatch { row_ids: ids } if ids.is_empty()));
    let (id, _, _) = undo.append_record(record, true).unwrap();
    undo.set_mem_cache_limit_bytes(1);
    undo.mark_compensated(&[id]);
    let outcome = undo.apply_purge(&[id], &BTreeMap::new());
    assert_eq!(outcome.reclaim_targets.len(), 10);
}

#[test]
fn undo_review_transaction_cap_uses_logical_bytes_at_boundary() {
    for cap in [250, 251] {
        let mut undo = UndoManager::default();
        undo.set_txn_max_bytes(cap);
        let mut record = make_record(0, 8, 1, None);
        record.kind = UndoKind::InsertBatch {
            row_ids: (0..10).map(|i| RowId::new(0, i)).collect(),
        };
        let result = undo.append_record(record, false);
        assert_eq!(result.is_ok(), cap == 251);
        assert_eq!(undo.txn_undo_bytes(8), if cap == 251 { 251 } else { 0 });
    }
}

#[test]
fn undo_review_reopen_preserves_deep_chain_and_logical_size() {
    let dir = tempdir();
    let (head, bytes);
    {
        let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
        let mut previous = None;
        for _ in 0..150 {
            let mut record = make_record(0, 8, 1, previous);
            record.kind = UndoKind::UpdateDelta {
                before_cols: vec![0, 1],
            };
            record.before_values = Some(vec![Value::Null, Value::String("abc".into())]);
            let (id, _, _) = undo.append_record(record, true).unwrap();
            previous = Some(id);
        }
        head = previous.unwrap();
        bytes = undo.txn_undo_bytes(8);
        undo.flush().unwrap();
    }
    let undo = UndoManager::open_with_segments_for_recovery(
        &[],
        dir.path(),
        1024,
        &HashSet::from([8]),
        true,
    )
    .unwrap();
    assert_eq!(undo.records[&head].chain_depth, 150);
    assert_eq!(undo.txn_undo_bytes(8), bytes);
}

#[test]
fn undo_review_guarantee_accounts_for_rotation_header() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 128).unwrap();
    undo.set_retention_guarantee(true);
    undo.next_shard.store(0, Ordering::Relaxed);
    undo.append_record(make_record(0, 1, 1, None), true)
        .unwrap();
    let before = undo.disk_bytes;
    undo.set_tablespace_max_bytes(before + 85);
    undo.next_shard.store(0, Ordering::Relaxed);
    assert!(undo
        .append_record(make_record(0, 2, 1, None), true)
        .is_err());
    assert_eq!(undo.disk_bytes, before);
    assert_eq!(undo.record_count(), 1);
}

#[test]
fn undo_review_empty_active_segment_reclaims_under_guarantee() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    undo.set_retention_guarantee(true);
    let (id, _, _) = undo
        .append_record(make_record(0, 1, 1, None), true)
        .unwrap();
    undo.apply_purge(&[id], &BTreeMap::new());
    undo.set_tablespace_max_bytes(undo.disk_bytes);
    let (next, _, _) = undo
        .append_record(make_record(0, 2, 1, None), true)
        .unwrap();
    assert_ne!(id, next);
    assert!(undo.disk_bytes <= undo.tablespace_max_bytes);
}

#[test]
fn undo_review_metadata_size_matches_all_value_lanes() {
    let values = vec![
        Value::Null,
        Value::Int(-3),
        Value::UInt(8),
        Value::Float(1.25),
        Value::Double(1.5),
        Value::String("汉字".into()),
        Value::Bytes(vec![0; 140]),
        Value::Decimal("1.20".into()),
        Value::DecimalCompact(120, 2),
        Value::Decimal128(120, 2),
        Value::Date(1),
        Value::Time(2),
        Value::DateTime(3),
        Value::Timestamp(4),
        Value::Year(126),
    ];
    for value in values {
        let mut record = make_record(9, 8, 1, Some(2));
        record.kind = UndoKind::UpdateDelta {
            before_cols: vec![0],
        };
        record.before_header = Some(RowHeader {
            flags: 0,
            last_txn_id: 7,
            undo_ptr: Some(1),
        });
        record.before_values = Some(vec![value]);
        let metadata = decode_undo_record_metadata(&encode_undo_record(&record).unwrap()).unwrap();
        assert_eq!(
            record_size(&metadata),
            estimate_undo_record_bytes(&record),
            "{:?}",
            record.before_values
        );
    }
}

#[test]
fn undo_review_compensated_batch_cleanup_survives_restart() {
    let dir = tempdir();
    let id;
    {
        let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
        let mut record = make_record(0, 8, 1, None);
        record.kind = UndoKind::InsertBatch {
            row_ids: (0..10).map(|i| RowId::new(0, i)).collect(),
        };
        id = undo.append_record(record, true).unwrap().0;
        undo.mark_compensated(&[id]);
        undo.flush().unwrap();
    }
    let mut reopened =
        UndoManager::open_with_segments_for_recovery(&[], dir.path(), 1024, &HashSet::new(), true)
            .unwrap();
    let outcome = reopened.apply_purge(&[id], &BTreeMap::new());
    assert_eq!(outcome.reclaim_targets.len(), 10);
}

#[test]
fn undo_review_failed_retirement_keeps_disk_accounting_and_retries() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 128).unwrap();
    undo.next_shard.store(0, Ordering::Relaxed);
    let id = undo
        .append_record(make_record(0, 8, 1, None), true)
        .unwrap()
        .0;
    undo.next_shard.store(0, Ordering::Relaxed);
    undo.append_record(make_record(0, 9, 1, None), true)
        .unwrap();
    let before = undo.disk_bytes;
    let outcome = undo.apply_purge(&[id], &BTreeMap::new());
    assert!(!outcome.removable_segments.is_empty());
    assert_eq!(
        undo.disk_bytes, before,
        "pending unlinks still occupy disk space"
    );
    UNDO_FAIL_UNLINK.with(|flag| flag.set(true));
    undo.unlink_detached(&outcome.removable_segments);
    assert_eq!(undo.disk_bytes, before);
    assert_eq!(undo.purge_errors, 1);
    let retry = undo.apply_purge(&[], &BTreeMap::new());
    undo.unlink_detached(&retry.removable_segments);
    assert!(undo.disk_bytes < before);
}

#[test]
fn undo_review_cleanup_memory_rejection_retains_retryable_frame() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 1024).unwrap();
    let mut record = make_record(0, 8, 1, None);
    record.kind = UndoKind::InsertBatch {
        row_ids: (0..100).map(|i| RowId::new(0, i)).collect(),
    };
    let id = undo.append_record(record, true).unwrap().0;
    undo.set_mem_cache_limit_bytes(1);
    undo.mark_compensated(&[id]);
    let reads = undo.prepare_purge_cleanup(&[id], &BTreeMap::new());
    assert_eq!(reads.len(), 1);
    let cleanup = crate::engine::executor::mem_budget::with_test_effective_memory_limit(1, || {
        UndoManager::finish_purge_cleanup(reads)
    });
    let failed = undo.apply_purge_victims_with_cleanup(&[id], &BTreeMap::new(), cleanup);
    assert!(failed.reclaim_targets.is_empty());
    assert_eq!(undo.record_count(), 1);
    assert_eq!(undo.purge_errors, 1);
    let success = undo.apply_purge(&[id], &BTreeMap::new());
    assert_eq!(success.reclaim_targets.len(), 100);
    assert_eq!(undo.record_count(), 0);
}

#[test]
fn undo_review_failed_retirement_preserves_compensation_after_restart() {
    let dir = tempdir();
    let id;
    {
        let mut undo = UndoManager::open_with_segments(&[], dir.path(), 128).unwrap();
        undo.next_shard.store(0, Ordering::Relaxed);
        let mut record = make_record(0, 8, 1, None);
        record.kind = UndoKind::Update;
        record.before_values = Some(vec![Value::Null]);
        record.before_external = vec![(
            0,
            LobRef {
                delta: Default::default(),
                first_page_id: 3,
                last_page_id: 4,
                total_len: 8192,
                generation: 7,
            },
        )];
        id = undo.append_record(record, true).unwrap().0;
        undo.next_shard.store(0, Ordering::Relaxed);
        undo.append_record(make_record(0, 9, 1, None), true)
            .unwrap();
        undo.mark_compensated(&[id]);
        undo.flush().unwrap();
        let outcome = undo.apply_purge(&[id], &BTreeMap::new());
        assert!(outcome.freed_chains.is_empty());
        assert!(!outcome.removable_segments.is_empty());
        UNDO_FAIL_UNLINK.with(|flag| flag.set(true));
        undo.unlink_detached(&outcome.removable_segments);
        assert!(
            undo.compensated.contains(&id),
            "a surviving frame must retain its rollback ownership marker"
        );
        undo.checkpoint_sync_manifest().unwrap();
    }
    let mut reopened =
        UndoManager::open_with_segments_for_recovery(&[], dir.path(), 128, &HashSet::new(), true)
            .unwrap();
    assert!(reopened.compensated.contains(&id));
    let outcome = reopened.apply_purge(&[id], &BTreeMap::new());
    assert!(
        outcome.freed_chains.is_empty(),
        "reopening a failed retirement must not free a restored LOB"
    );
}

#[test]
fn undo_review_retirement_sync_failure_retains_original_disk_charge() {
    let dir = tempdir();
    let mut undo = UndoManager::open_with_segments(&[], dir.path(), 128).unwrap();
    undo.next_shard.store(0, Ordering::Relaxed);
    let id = undo
        .append_record(make_record(0, 8, 1, None), true)
        .unwrap()
        .0;
    undo.next_shard.store(0, Ordering::Relaxed);
    undo.append_record(make_record(0, 9, 1, None), true)
        .unwrap();
    undo.mark_compensated(&[id]);
    undo.flush().unwrap();
    let before = undo.disk_bytes;
    let reclaimed = undo.reclaimed_bytes;
    let outcome = undo.apply_purge(&[id], &BTreeMap::new());
    UNDO_FAIL_RETIRE_SYNC.with(|flag| flag.set(true));
    undo.unlink_detached(&outcome.removable_segments);
    assert!(
        !outcome.removable_segments[0].exists(),
        "unlink completed before the injected sync failure"
    );
    assert_eq!(
        undo.disk_bytes, before,
        "missing stat information must not undercharge a failed retirement"
    );
    assert_eq!(undo.reclaimed_bytes, reclaimed);
    assert!(undo.compensated.contains(&id));
    let retry = undo.apply_purge(&[], &BTreeMap::new());
    undo.unlink_detached(&retry.removable_segments);
    assert!(undo.disk_bytes < before);
    assert!(undo.reclaimed_bytes > reclaimed);
    assert!(undo
        .apply_purge(&[], &BTreeMap::new())
        .removable_segments
        .is_empty());
    assert!(!undo.compensated.contains(&id));
}
