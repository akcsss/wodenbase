# 100-million-row migration to Wodenbase and MySQL

On the Apple M4 test host, the MySQL to Wodenbase transfer delivered **1.136× export** and
**1.949× import** throughput relative to mydumper and myloader. The two-command target of strictly more than 2.00× was not met.
All three paired runs per destination passed the row count, content digest and index checks.
See the [MySQL destination comparison](#changing-the-target-from-wodenbase-to-mysql) for the second target.
The [measurements](benchmark-100m.json) include process CPU time, peak RSS,
binary identity, benchmark order and the separate optimization experiments.

| Stage | Client seconds | Baseline seconds | Client rows/s | Baseline rows/s | Ratio | Gain | Above 2× |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| Export | 33.143 | 37.636 | 3,017,217 | 2,656,997 | 1.136× | +13.6% | No |
| Load command | 80.887 | 157.664 | 1,236,286 | 634,258 | 1.949× | +94.9% | No |
| Load and full readback | 80.887 | 179.889 | 1,236,286 | 555,900 | 2.224× | +122.4% | Yes |

The primary measurements run from process launch to exit. Each ratio divides
the baseline median by the client median. The client always verifies every
table inside load. The third comparison adds the standalone verification
time to myloader in each round before taking the median. This checks the
paired dump files, index key parts and all restored rows. Neither comparison
uses an intermediate commit time as the end of the migration.

To exceed 2× at these baseline medians, export must finish in less than
18.818 s and load in less than 78.832 s. The earlier build measured
22.504 s and 84.363 s respectively on the same logical data.
The previous and current measurements were separate runs with varying
cache and disk conditions.

The client's median peak RSS was 54.3 MiB during export and
35.5 MiB during import. These figures exclude both server processes.

Client CPU time (user plus system) per export had a median of
45.97 s versus
90.13 s for mydumper.
Aggregate CPU time sums time on different cores. It is distinct from elapsed
time and does not include MySQL, Wodenbase or operating-system background work.

## Timings in seconds

| Round | dump | mydumper | load | myloader | verify after myloader | myloader + verify |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 20.314 | 22.295 | 66.157 | 133.920 | 25.659 | 159.578 |
| 2 | 34.890 | 40.340 | 80.887 | 157.664 | 22.224 | 179.889 |
| 3 | 33.143 | 37.636 | 95.012 | 170.052 | 26.301 | 196.353 |
| Median | 33.143 | 37.636 | 80.887 | 157.664 | 25.659 | 179.889 |

| Round | Validate files | Setup, write and early reads | Secondary indexes | Remaining readback |
| --- | ---: | ---: | ---: | ---: |
| 1 | 6.309 | 44.254 | 8.447 | 7.127 |
| 2 | 5.908 | 51.338 | 9.408 | 14.215 |
| 3 | 6.466 | 65.816 | 9.631 | 13.079 |
| Median | 6.309 | 51.338 | 9.408 | 13.079 |

The phase timers start inside the client. They exclude launch and shutdown.
Each phase has its own median, so the medians need not add up to the command
median. The first three independent tables finished readback while other
tables were loading. The client checked the rest after building indexes.

## Changing the target from Wodenbase to MySQL

The same client loaded the same 100 million rows in **253.081 s on MySQL**
versus **80.887 s on Wodenbase**. Its throughput on MySQL changed by
-68.0%. The largest phase difference was setup and data writing,
which took 186.197 s versus 51.338 s. Each number is the median of
three independent restores. No extra export was performed.

| Destination | load seconds | myloader seconds | load rows/s | myloader rows/s | Command ratio | With full readback |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Wodenbase 1.1.5 | 80.887 | 157.664 | 1,236,286 | 634,258 | 1.949× | 2.224× |
| MySQL 8.0.46 | 253.081 | 255.439 | 395,130 | 391,483 | 1.009× | 1.103× |

On MySQL the client changed throughput by +0.9% relative to myloader
by command duration, and +10.3% if both perform full readback. For myloader,
changing the destination from Wodenbase to MySQL changed its command
throughput by -38.3%.

| MySQL trial | load | myloader | verify after myloader | myloader + verify |
| --- | ---: | ---: | ---: | ---: |
| 1 | 270.109 | 257.942 | 26.532 | 284.474 |
| 2 | 253.081 | 247.020 | 23.722 | 270.742 |
| 3 | 251.189 | 255.439 | 23.696 | 279.135 |
| Median | 253.081 | 255.439 | 23.722 | 279.135 |

| Median seconds | Check files | Setup and write | Build indexes | Remaining readback |
| --- | ---: | ---: | ---: | ---: |
| Wodenbase | 6.309 | 51.338 | 9.408 | 13.079 |
| MySQL | 7.049 | 186.197 | 40.170 | 19.653 |

The Wodenbase path combines clean CSV parts per table and overlaps up to
three early readbacks. The MySQL path loads individual parts inside transactions.
Process-list samples showed concurrent writes to different ranges of one
InnoDB table in the client and writes to several tables in myloader. This
observation does not isolate the effect of scheduling. The comparison
includes differences in the engines, execution paths and server settings.

Each MySQL trial used fresh InnoDB data directories and the paired files
from the corresponding Wodenbase trial. Both clients used eight workers,
TLS, LOCAL INFILE, binlog off, a 4 GiB buffer pool, 4 GiB redo capacity,
256 MiB log buffer, I/O capacity 5000 (maximum 20000), flush neighbors 2
and commit flushing 1. The log writer threads were disabled for both loaders
before measured trials. In a discarded test with log writer threads enabled,
the server reported 50,487 log waits at about 2.9 million inserted rows.
The pretest was stopped and its partial database discarded.

Both loaders passed all three complete content and index checks. The benchmark
also checked that each MySQL target had 20 index entries across the ten tables.
The same file inputs and executable hashes were checked across destinations.
Use the [destination comparison instructions](README.md#changing-only-the-destination)
to repeat this test.

## Bottleneck analysis

- **Export**. A separate macOS sampling run on the 100-million-row export
  found frequent socket waits, BLAKE3 hashing and file writes. Sample counts
  include blocked threads. They are unsuitable as percentages of CPU time.
  The client transfers complete rows over TLS and writes about 19.38 GB
  even when the packet scan is fast.
- **Load**. A development sample of the original client on three million
  rows was dominated by socket writes and receives. Wodenbase captures
  replay data for LOCAL loads. On suitable empty tables, its dedicated
  ordered index worker requires a parallel degree of at least three.
  The client requests that degree for eligible integer keys after deferring
  ordinary secondary indexes, and checks content using spare connections.
- **Safety**. File hashing stays enabled. The CSV encoder writes bounded blocks
  synchronously. A part must finish successfully before publication.
  Only isolated, fully committed tables can start early readback. All index
  checks still run after the deferred DDL.

## Isolating the source path

The [read-only probe](examples/source_scan.rs) read the same 400 integer
ranges through eight TLS connections. It checked the row count and digest
of every table against the release manifest. It omitted CSV encoding,
file hashing and output writes. Three runs took 13.511, 13.847 and
13.440 seconds. The median was 13.511 seconds. These runs took place
between development trials and the final benchmark on the same frozen
fixture. A different cache state can affect their timing. Concurrent
stages overlap, so subtracting the probe from export would not isolate
the CPU cost of encoding.

## Same-session export comparison with the previous client

After the main runs, the two client builds took turns exporting the same
100 million frozen rows with eight database workers. Both used TLS and
250,000 rows per file. Each manifest had to match the primary benchmark.
These additional exports are excluded from the mydumper comparison.

| Client | Elapsed seconds, three trials | Median seconds | Median process CPU seconds |
| --- | --- | ---: | ---: |
| Previous | 27.179, 36.082, 33.564 | 33.564 | 51.890 |
| Final | 43.591, 28.237, 37.562 | 37.562 | 47.424 |

Relative to the previous client in these alternating trials, throughput
changed by -10.6%.
This comparison measures the complete client builds. It cannot isolate SIMD.

## SIMD experiment

The release-mode CPU test encodes 1,048,576 clean four-field text packets
per sample. It rotates the method order, discards warmup, checks byte
equality, and reports seven-sample medians. It excludes server queries,
network, file checksums and disk writes.

| Encoding method | ns/row | Throughput vs previous field encoder |
| --- | ---: | ---: |
| Previous per-field memchr | 30.94 | 1.00× |
| Scalar whole-row scan | 91.52 | 0.34× |
| Whole-row memchr | 14.98 | 2.06× |
| Whole-row AArch64 NEON | 12.80 | 2.42× |

NEON increased throughput 17.1% over the same whole-row approach
with memchr. The larger difference against the previous implementation also
includes the change in encoding algorithm. Two 100-million-row probes per
variant measured 22.16 s with synchronous output and
21.54 s with the bounded writer.
The difference was small. A further three-pair comparison measured
27.031 s for the previous build and 29.348 s for the asynchronous candidate.
Its median peak memory was also higher (68.6 vs 54.0 MiB). The shipped build
keeps synchronous writes. These probes are excluded from the main medians.

In separate 100-million-row load trials the degree-three candidate using
post-load verification took 70.826 s. The candidate overlapping three
readbacks took 68.834 s on the same files. This is one pair, so the
difference alone is insufficient to establish a stable speedup.

## Reproduction

- Apple M4, 10 CPU cores, 32 GiB memory, macOS 26.5.1. The clients and both
  servers ran on one host over TCP with TLS. No global cache flush was used.
- MySQL 8.0.46 with a 4 GiB InnoDB pool. Generation used temporary loading
  settings on an isolated instance. Commit flushing was restored to 1,
  the original I/O settings were restored, and logs were flushed before testing.
  The source remained frozen.
- Wodenbase 1.1.5 build 20261225, fresh data directory for each loader,
  4 GiB memory target. Binary logging was off on both databases.
- mydumper and myloader 1.0.19-1. Eight client database workers, uncompressed
  CSV, 250,000 target rows per part. Both used LOCAL INFILE. Our client
  additionally uses bounded local output threads. Ten independent tables
  ran in two waves of five, each with server-side LOAD degree three.
- The client ran first in rounds one and three. The baseline ran first in
  round two. The same release executable was checked before every pair.
- Ten InnoDB tables each had ten million rows, a dense integer primary key,
  an indexed integer and two padded CHAR fields (120 and 60 characters).
  These clean fields favor the fast path. Timings do not predict quoted CSV,
  remote deployments, other schemas or Parquet and SQL transfers.
- The client produced 400 CSV parts. All three manifests matched the previous
  build byte for byte, including BLAKE3 file checksums. Each loader's contents
  matched the counts and order-independent sum of XXH3-128 row digests and
  index keys, column positions and uniqueness in that manifest.
- Client SHA-256 `c7739b4accf0d0000cefcf4313a61ed11851757c3d9481bce0f5fd25f4643e6e`.

Follow the [test instructions](README.md#100-million-row-test). Generation
here used batched TSV loading followed by index creation. The optional SQL
fixture produces the same logical rows, with potentially different layout.
