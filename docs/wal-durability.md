# WAL recovery checks

Strict commits wait for WAL synchronization and the required directory
publication barriers. Group commit shares those barriers. Recovery uses the
released WAL, storage control, checkpoint and replication formats. It adds no
per-commit metadata file or extra synchronization barrier.

On startup, the server checks retained segment numbers after accounting for
checkpoint replacement, rejects empty segment files and requires increasing
record LSNs. Reserved LSNs can be unused. An initialized database needs
recoverable WAL and a valid start of history. Recovery accounts for native
base copies and checks the manifest range in restore workspaces. On ordinary
local recovery, a surviving commit ledger entry can reveal that the WAL ends
before a recorded commit. A replica can also detect local WAL behind its
durable progress.

These checks cannot prove that the final segment survived. If a complete
suffix disappears before data pages or other records reflect it, the remaining
bytes can match a legitimate crash. This is particularly relevant with
temporal tracking disabled. The active segment may end in a partial frame
header (fewer than 48 bytes) or unused zero padding. A complete header with
invalid magic or a declared payload beyond EOF prevents normal startup,
even if an interrupted write caused the damage. A zero header terminates
history only when the entire remaining extent is zero. A read failure
inside the captured extent is fatal. Sealed segments always require strict
validation. On reopening pending rotations the server synchronizes the
published predecessor and pending suffix before publishing the new names.
Keep verified backups and preserve the original directory on suspected
loss. [Forced recovery](configuration.md) can discard data and cannot
reconstruct missing WAL.

## Commit outcomes and retention

Rotation prepares a successor before accepting the frame that reaches the
segment limit. A single large frame can occupy an otherwise empty segment.
A failed durability barrier after commit publication leaves the transaction
outcome unknown. Verify the outcome after recovery before retrying. When
binlog publication fails after a durable commit, the transaction remains
committed. Checkpoint cleanup removes only a contiguous prefix, making each
removal durable before attempting the next. A failed cleanup can be retried.

Local recovery permits unused reservations. Native replication and physical
WAL export require contiguous ranges and report gaps rather than skipping
records. A replication chunk may exceed its requested size for one atomic
frame, subject to memory admission and the existing 64 MiB message payload
limit including the 24-byte chunk prefix.

## Monitoring

In `information_schema.WB_ENGINE_STATUS`, `current_lsn` is the next allocation
and `wal_appended_lsn` is the last accepted record. Durability lag and
checkpoint ages measure LSN distance from the latter. These counters cover
the current writer lifetime, including checkpoint replacements.

- `wal_directory_syncs` and `wal_directory_sync_total_us` count directory
  publication attempts and elapsed time, separate from cleanup.
- `wal_cleanup_failures` counts failed segment reclamation passes.
- `wal_reader_positions` counts reader searches from a segment header.
- `durability_queue_wait_total_us` sums queued request waiting time until
  batch dispatch or completion of a barrier already underway.

## Compatibility

Existing released directories need no WAL conversion. Review
[persisted expressions](changing-versions.md#persisted-expression-migration)
before switching builds. Directories written by the experimental build that
set a required witness feature are incompatible. The released reader rejects
unknown required features. Never clear control bits or delete evidence.
Use the matching experimental binary on an isolated copy for logical export,
or restore a verified backup taken before the experiment.
