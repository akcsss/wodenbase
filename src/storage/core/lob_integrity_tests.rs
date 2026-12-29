use super::*;

#[test]
fn lob_payload_crc_and_chain_links_are_checked_on_every_read_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let data = vec![13; OVFL_PAGE_PAYLOAD * 3];
        let lob = file.allocate_chain_compressible(&data, false)?;
        let pid = lob.first_page_id + 1;
        let original = file.read_raw_page(pid)?;
        let mut bad = original.clone();
        bad[OVFL_HEADER_SIZE] ^= 1;
        file.buffer_pool.store_page(file.page_key(pid), bad, 0)?;
        assert!(file.read_chain(&lob).is_err());
        assert!(file
            .read_chain_range(&lob, OVFL_PAGE_PAYLOAD as u64 - 1, 2)
            .is_err());
        assert!(file.visit_chain(&lob, |_| Ok(())).is_err());
        assert!(file.validate_structure().is_err());
        let mut bad = original.clone();
        write_u16(&mut bad, OVFL_OFF_FLAGS, OVFL_FLAG_HEAD);
        refresh_page_checksum(&mut bad);
        file.buffer_pool.store_page(file.page_key(pid), bad, 0)?;
        assert!(file.read_chain(&lob).is_err());
        assert!(file
            .read_chain_range(&lob, OVFL_PAGE_PAYLOAD as u64, 1)
            .is_err());
        file.buffer_pool
            .store_page(file.page_key(pid), original, 0)?;
        assert_eq!(file.read_chain(&lob)?, data);
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_partial_growth_prefix_does_not_publish_unformatted_pages() {
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let live = file.allocate_chain_compressible(b"live", false)?;
        let initial = file.page_count;
        let (_, reserved) = file.reserve_chain_pages(5)?;
        let head =
            encode_overflow_page(OVFL_FLAG_HEAD, reserved[1], 0, &vec![42; OVFL_PAGE_PAYLOAD]);
        file.write_page_logged_inner(reserved[0], head, true)?;
        // Reopen at a prefix including only the first chain page. Use the
        // same buffer pool so the test also sees unflushed redo images.
        let mut reopened = OverflowFile::open_with_buffer_pool(
            file.path.clone(),
            id,
            file.log.clone(),
            file.durability,
            file.buffer_pool.clone(),
        )?;
        assert_eq!(reopened.page_count, initial);
        reopened.validate_structure()?;
        let data = vec![11; OVFL_PAGE_PAYLOAD * 5];
        let next = reopened.allocate_chain_compressible(&data, false)?;
        assert_eq!(next.first_page_id, reserved[0]);
        assert_eq!(reopened.read_chain(&next)?, data);
        assert_eq!(reopened.read_chain(&live)?, b"live");
        reopened.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_failed_statement_reclaim_retries_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (id, live, dead) = {
        let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
        let id = m3_lob_table(&db);
        let (live, dead) = db
            .with_overflow_mut(id, |file| {
                let live = file.allocate_chain_compressible(b"live", false)?;
                let dead = file.allocate_chain_compressible(&vec![5; 33000], false)?;
                let other = file.allocate_chain_compressible(b"other", false)?;
                file.free_chain(&other)?;
                Ok((live, dead))
            })
            .unwrap();
        FAIL_LOB_META_ONCE.with(|flag| flag.set(true));
        db.free_lob_chains(id, std::slice::from_ref(&dead));
        db.flush_dirty_data().unwrap();
        (id, live, dead)
    };
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    db.retry_lob_reclaims();
    db.with_overflow_mut(id, |file| {
        assert!(file.free_list_contains(dead.first_page_id)?);
        file.free_chain(&dead)?;
        assert_eq!(file.count_free_list()?, 4);
        assert_eq!(file.read_chain(&live)?, b"live");
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_extent_verification_continues_beyond_start_window() {
    std::env::set_var("WB_LOB_EXTENT_SCAN_PAGES", "4");
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let data = vec![7; 70000];
        let first = file.allocate_chain_compressible(&data, false)?;
        let prefix = file.allocate_chain_compressible(b"prefix", false)?;
        file.free_chain(&first)?;
        file.free_chain(&prefix)?;
        for _ in 0..3 {
            let reused = file.allocate_chain_compressible(&data, false)?;
            assert_eq!(reused.first_page_id, first.first_page_id);
            assert_eq!(file.page_count(), 7);
            assert_eq!(file.count_free_list()?, 1);
            assert_eq!(file.read_chain(&reused)?, data);
            file.free_chain(&reused)?;
        }
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_compressed_slice_matches_full_decode_across_ring_wraps() {
    std::env::set_var("WB_LOB_COMPRESSION", "lz4");
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let mut state = 42u32;
        for period in [1, 3, 251, 16_333, 47_983, 65_000] {
            let pattern = (0..period)
                .map(|_| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    (state >> 24) as u8
                })
                .collect::<Vec<_>>();
            let data = pattern
                .iter()
                .copied()
                .cycle()
                .take(300_031)
                .collect::<Vec<_>>();
            let lob = file.allocate_chain_compressible(&data, true)?;
            assert_ne!(file.chain_flags(&lob)? & OVFL_FLAG_COMPRESSED, 0);
            assert_eq!(
                file.read_chain_range(&lob, 16319, 275001)?,
                data[16319..291320]
            );
            assert_eq!(file.read_chain(&lob)?, data);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn lob_slice_and_shrink_reject_memory_pressure_before_mutation() {
    use crate::engine::executor::mem_budget::with_test_ordinary_storage_pressure;
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let live = file.allocate_chain_compressible(&vec![8; 70000], false)?;
        let dead = file.allocate_chain_compressible(b"tail", false)?;
        file.free_chain(&dead)?;
        let pages = file.page_count();
        with_test_ordinary_storage_pressure(|| {
            assert!(file
                .read_chain_range(&live, 0, 60000)
                .unwrap_err()
                .is(crate::error::catalog::ER_OUTOFMEMORY));
            assert!(file
                .shrink_to_fit(1)
                .unwrap_err()
                .is(crate::error::catalog::ER_OUTOFMEMORY));
        });
        assert_eq!(file.page_count(), pages);
        assert_eq!(file.shrink_to_fit(1)?, 1);
        assert_eq!(file.read_chain_range(&live, 0, 60000)?, vec![8; 60000]);
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_cancelled_allocation_keeps_reclaim_intent_when_cleanup_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (id, live) = {
        let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
        let id = m3_lob_table(&db);
        let live = db.allocate_lob_bytes(id, b"retained", false).unwrap();
        {
            let _scope =
                crate::engine::cancel::enter(crate::engine::cancel::QueryCancelToken::noop());
            CANCEL_LOB_BEFORE_RETURN.with(|flag| flag.set(true));
            let err = db
                .allocate_lob_bytes(id, &vec![23; 33000], false)
                .unwrap_err();
            assert_eq!(err.code(), 1317);
        }
        db.flush_dirty_data().unwrap();
        (id, live)
    };
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    db.retry_lob_reclaims();
    db.with_overflow_mut(id, |file| {
        assert_eq!(file.count_free_list()?, 3);
        assert_eq!(file.read_chain(&live)?, b"retained");
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_reclaim_resumes_after_tail_link_before_meta() {
    let dir = tempfile::tempdir().unwrap();
    let (id, live, dead) = {
        let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
        let id = m3_lob_table(&db);
        let live = db.allocate_lob_bytes(id, b"live", false).unwrap();
        let dead = db.allocate_lob_bytes(id, &vec![5; 33000], false).unwrap();
        let old = db.allocate_lob_bytes(id, b"old free head", false).unwrap();
        db.enqueue_lob_reclaim(LobReclaimEntry {
            table_id: id,
            lob: dead.clone(),
            attempts: 1,
        });
        db.with_overflow_mut(id, |file| {
            file.free_chain(&old)?;
            let mut tail = file.read_raw_page(dead.last_page_id)?;
            write_u64(&mut tail, OVFL_OFF_NEXT, file.free_head);
            file.write_page_logged(dead.last_page_id, tail)
        })
        .unwrap();
        db.flush_dirty_data().unwrap();
        (id, live, dead)
    };
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    db.retry_lob_reclaims();
    db.with_overflow_mut(id, |file| {
        assert_eq!(file.count_free_list()?, 4);
        assert!(file.free_list_contains(dead.first_page_id)?);
        assert_eq!(file.read_chain(&live)?, b"live");
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_rejects_invalid_continuation_flags_even_with_valid_crc() {
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let lob = file.allocate_chain_compressible(&vec![3; 33000], false)?;
        let pid = lob.first_page_id + 1;
        let mut image = file.read_raw_page(pid)?;
        write_u16(&mut image, OVFL_OFF_FLAGS, OVFL_FLAG_COMPRESSED);
        file.write_page_logged(pid, image)?;
        assert!(file.read_chain(&lob).is_err());
        assert!(file.read_chain_range(&lob, 16320, 2).is_err());
        assert!(file.visit_chain(&lob, |_| Ok(())).is_err());
        Ok(())
    })
    .unwrap();
}

#[test]
fn lob_free_list_cannot_escape_published_extent() {
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let old = file.allocate_chain_compressible(b"first", false)?;
        file.free_chain(&old)?;
        let outside = file.page_count;
        file.set_file_len(outside + 1)?;
        file.write_page_logged(outside, encode_overflow_page(0, 0, 1, &[]))?;
        let mut image = file.read_raw_page(old.first_page_id)?;
        write_u64(&mut image, OVFL_OFF_NEXT, outside);
        file.write_page_logged(old.first_page_id, image)?;
        assert!(file.count_free_list().is_err());
        Ok(())
    })
    .unwrap();
}

#[test]
fn lob_reclaim_retry_keeps_the_reallocated_successor_live() {
    let dir = tempfile::tempdir().unwrap();
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    let id = m3_lob_table(&db);
    db.with_overflow_mut(id, |file| {
        let dead = file.allocate_chain_compressible(&vec![3; 17000], false)?;
        let live = file.allocate_chain_compressible(b"live", false)?;
        let mut tail = file.read_raw_page(dead.last_page_id)?;
        write_u64(&mut tail, OVFL_OFF_NEXT, live.first_page_id);
        file.write_page_logged(dead.last_page_id, tail)?;
        assert!(file.free_chain_inner(&dead, true).is_err());
        assert_eq!(file.read_chain(&live)?, b"live");
        let free = file.allocate_chain_compressible(b"old", false)?;
        file.free_chain(&free)?;
        let mut tail = file.read_raw_page(dead.last_page_id)?;
        write_u64(&mut tail, OVFL_OFF_NEXT, file.free_head);
        file.write_page_logged(dead.last_page_id, tail)?;
        // A writer can reuse the old head before a deferred retry is run.
        let new = file.allocate_chain_compressible(b"new", false)?;
        assert_eq!(new.first_page_id, free.first_page_id);
        assert!(file.free_chain(&dead).is_err());
        file.free_chain_inner(&dead, true)?;
        assert_eq!(file.count_free_list()?, 2);
        assert!(!file.free_list_contains(new.first_page_id)?);
        assert_eq!(file.read_chain(&new)?, b"new");
        file.validate_structure()
    })
    .unwrap();
}

#[test]
fn lob_double_write_failure_cannot_publish_a_hole_on_next_insert() {
    let dir = tempfile::tempdir().unwrap();
    let (id, live, next) = {
        let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
        let id = m3_lob_table(&db);
        db.with_overflow_mut(id, |file| {
            let live = file.allocate_chain_compressible(b"keep", false)?;
            let original = file.page_count;
            FAIL_LOB_CHAIN_PAGE.with(|page| page.set(2));
            FAIL_LOB_RECLAIM_PAGE_ONCE.with(|flag| flag.set(true));
            let err = file
                .allocate_chain_compressible(&vec![5; OVFL_PAGE_PAYLOAD * 4], false)
                .unwrap_err();
            assert!(err
                .message()
                .contains("injected LOB cleanup page write failure"));
            let next = file.allocate_chain_compressible(b"after", false)?;
            assert_eq!(next.first_page_id, original);
            file.validate_structure()?;
            Ok((id, live, next))
        })
        .unwrap()
    };
    let db = m4_open_db(dir.path(), DurabilityMode::Relaxed);
    db.with_overflow_mut(id, |file| {
        assert_eq!(file.read_chain(&live)?, b"keep");
        assert_eq!(file.read_chain(&next)?, b"after");
        file.validate_structure()
    })
    .unwrap();
}
