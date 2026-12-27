# `ALTER SYSTEM FLUSH SQL_CACHE`

## Description

Clears parsed statements, shared execution plans, prepared DML plans and batches, preparation shortcuts, and compiled expression programs.

## Syntax

```ebnf
<flush-sql-cache> ::= 'ALTER SYSTEM FLUSH SQL_CACHE'
```

## Behavior, Privileges, and Limitations

- The caller drops its expression L1 and clears the shared L2. Other workers discard old L1 programs on their next expression cache access. Reading statistics leaves stale entries and their charges intact. A compilation started before the flush cannot repopulate the new L2 generation.
- Plans that use views are invalidated with other plans. View definitions remain in the catalog. Function caches such as compiled regular expressions and JSON paths have independent lifetimes and can be reclaimed under memory pressure.
- Prepared statement definitions and user data are not deleted; subsequent executions re-parse/re-plan on demand.
- Repeated concurrent flushes can invalidate a plan while a MySQL statement waits for workload admission. If the plan fails eight consecutive validity checks during admission, the server returns `ER_NEED_REPREPARE` (1615) before executing the statement. This can also affect plain text queries.
- This is for the wodenbase SQL cache, not the deprecated MySQL query cache commands.

## Privileges, Transaction, and Result Details

Requires global SYSTEM_VARIABLES_ADMIN. It does not implicitly commit the caller's transaction. An OK invalidates SQL caches, not named SQL PREPARE definitions, binary statement handles, data pages or privileges. A subsequent prepared execution revalidates dependencies as needed. SHOW WB MEMORY reports logical cache accounting, which can include shared allocations and delayed per-thread invalidation.

## Examples

```sql
ALTER SYSTEM FLUSH SQL_CACHE;
```

## See Also

- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
