# `CHECKSUM TABLE`

## Description

Computes a table checksum or a versioned logical row digest over a consistent
read of each named table.

## Syntax

```ebnf
<checksum-table> ::= 'CHECKSUM TABLE' <table-list>
                     [ 'QUICK' | 'EXTENDED' | 'WB_DIGEST_V1' ]
                   | 'CHECKSUM TABLE' <table> 'WB_DIGEST_V1'
                     'RANGES' <column-position> <start> <width> <count>
```

## Behavior, Privileges, and Limitations

The default, `QUICK` and `EXTENDED` forms roll CRC32 over the display
bytes of visible fields in physical scan order, with field and row
separators. They return `Table` and `Checksum`. A missing table yields
a NULL checksum. A scan failure yields NULL and a warning. The result is
specific to Wodenbase. It can change if physical row order changes.
`QUICK` currently runs the same scan as the default form.

### Logical digest for direct migration

`WB_DIGEST_V1` is a Wodenbase extension used by
[`wodenbase_replication copy`](../../../clients/wodenbase_replication/README.md#direct-copy-from-mysql).
It returns one row per table.

| Column | Meaning |
| --- | --- |
| `Table` | Qualified table name |
| `Rows` | Number of visible rows scanned |
| `WB_DIGEST_V1` | Sum of per-row XXH3-128 values modulo 2^128, as 32 lowercase hexadecimal digits |
| `Workers` | Maximum scan degree used for an individual heap, 1 for a serial or empty scan |

The input to each unseeded hash is the unframed MySQL text-protocol row
payload in logical column order, including explicitly addressable invisible
columns and excluding dropped columns. It uses utf8mb4 and UTC timestamps.
SQL NULL has its own marker. Other fields have a length prefix, including
empty strings. The sum ignores row order and counts duplicates. An empty
table returns zero rows and an all-zero digest. This non-cryptographic
check is intended for migration consistency, not authentication.

The server divides large heaps into disjoint page ranges. Each worker
encodes one row at a time and returns a count and a partial digest.
Partitions are processed separately. The session's `wb_parallel_degree`
limits parallelism and small heaps may use fewer workers. This mode
requires a plain user table. System tables, active row security, generated
columns, JSON, geometry, vectors and intermediate column states are
unsupported. A missing table, unsupported input, interrupted scan or
worker failure returns an error without a partial digest.

### Range digests

For one table, `WB_DIGEST_V1 RANGES column_position start width count`
returns one row per bucket, including empty buckets, in increasing order.
The fifth result column, `Bucket`, is zero based. The integer column position
is one based in logical column order. NULL range keys are unsupported.
The start must fit a signed or unsigned 64-bit integer, the width must be
a positive unsigned 64-bit integer and the count must be between 1 and 4096.

Each row is assigned to `floor((value - start) / width)` clamped to
`[0, count - 1]`. This includes outlying values in the edge buckets.
All buckets use the same snapshot. Summing their row counts and combining
their digests modulo 2^128 reproduces the whole-table result.

## Privileges, Transaction, and Result Details

Requires SELECT on every target. All tables in a statement share a
protected read view, including under READ COMMITTED. This statement does
not perform an implicit commit. A subsequent rollback has no checksum
state to undo.

## Examples

```sql
CHECKSUM TABLE orders EXTENDED;
CHECKSUM TABLE customer QUICK;
CHECKSUM TABLE orders, customer WB_DIGEST_V1;
CHECKSUM TABLE orders WB_DIGEST_V1 RANGES 1 0 10000 64;
```

## See Also

- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
