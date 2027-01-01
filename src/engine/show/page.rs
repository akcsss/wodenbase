//! Ordered, bounded scans for the fixed SHOW statements used by metadata tools.
use super::{
    col, is_system_schema, require_show_database, show_tables_columns, table_listing_row,
    view_listing_row,
};
use crate::{
    engine::{
        api::{QueryResponse, ResultSet, SessionContext},
        cancel::check_cancelled,
        executor::mem_budget::estimate_row_bytes,
        information_schema::{self as schema, SystemTableDef},
    },
    storage::{naming::table_key_namespaces, Catalog, Database, TableSchema},
    types::{Column, ColumnType, QueryError, Value},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug)]
pub(crate) struct MetadataPage {
    pub prefix: String,
    pub offset: usize,
    pub limit: usize,
    /// None until the executor has actually applied this request.
    pub has_more: Option<bool>,
}

// Never reserve from the caller's offset. Only these lightweight entries
// cross the catalog lock. In particular, do not clone view definitions.
const BATCH: usize = 128;
const MAX_RESTARTS: usize = 3;
enum Entry {
    Database(String),
    Table(Arc<TableSchema>),
    View(String),
    System(&'static SystemTableDef),
}

impl Entry {
    fn name(&self) -> &str {
        match self {
            Self::Database(name) | Self::View(name) => name,
            Self::Table(table) => &table.name,
            Self::System(def) => def.name,
        }
    }

    fn row(self, db: &Database) -> Result<Vec<Value>, QueryError> {
        Ok(match self {
            Self::Database(name) => vec![Value::String(name)],
            Self::Table(table) => table_listing_row(db, &table, true)?,
            Self::View(name) => view_listing_row(name, true),
            Self::System(def) => schema::system_listing_row(def, true),
        })
    }
}

fn merge(
    left: impl Iterator<Item = Entry>,
    right: impl Iterator<Item = Entry>,
) -> impl Iterator<Item = Entry> {
    let (mut left, mut right) = (left.peekable(), right.peekable());
    std::iter::from_fn(move || match (left.peek(), right.peek()) {
        (Some(a), Some(b)) if a.name() <= b.name() => left.next(),
        (Some(_), None) => left.next(),
        _ => right.next(),
    })
}

fn range<'a, T>(
    map: &'a BTreeMap<String, T>,
    namespace: &str,
    prefix: &str,
    start: &str,
) -> impl Iterator<Item = &'a T> {
    let key_prefix = format!("{namespace}{prefix}");
    map.range(format!("{namespace}{start}")..)
        .take_while(move |(key, _)| key.starts_with(&key_prefix))
        .map(|(_, value)| value)
}

fn user_objects<'a>(
    catalog: &'a Catalog,
    namespace: &str,
    prefix: &str,
    start: &str,
    mysql: bool,
) -> impl Iterator<Item = Entry> + 'a {
    let tables = range(&catalog.tables, namespace, prefix, start)
        .filter(move |table| !mysql || schema::mysql_extension_table(table))
        .map(|table| Entry::Table(Arc::clone(table)));
    let views =
        range(&catalog.views, namespace, prefix, start).map(|view| Entry::View(view.name.clone()));
    merge(tables, views)
}

// Only immutable built-in definitions are indexed. Grants and catalog
// objects are read anew for every request.
fn system_objects(database: &str, start: &str) -> &'static [&'static SystemTableDef] {
    static INDEX: OnceLock<Vec<&'static SystemTableDef>> = OnceLock::new();
    let defs = INDEX.get_or_init(|| {
        let mut defs: Vec<_> = schema::system_table_definitions()
            .filter(|def| !def.hidden)
            .collect();
        defs.sort_by_key(|def| (def.schema, def.name));
        defs
    });
    let first = defs.partition_point(|def| (def.schema, def.name) < (database, start));
    &defs[first..]
}

fn read_batch(
    catalog: &Catalog,
    database: Option<&str>,
    prefix: &str,
    start: &str,
    count: usize,
    out: &mut Vec<Entry>,
) {
    let Some(database) = database else {
        out.extend(
            catalog
                .databases
                .range(start.to_owned()..)
                .take_while(|(name, _)| name.starts_with(prefix))
                .take(count)
                .map(|(name, _)| Entry::Database(name.clone())),
        );
        return;
    };
    let system = is_system_schema(database);
    let defs = if system {
        system_objects(database, start)
    } else {
        &[]
    };
    let builtin = defs
        .iter()
        .copied()
        .take_while(|def| def.schema == database && def.name.starts_with(prefix))
        .map(Entry::System);
    let mysql = database == "mysql";
    if system && !mysql {
        out.extend(builtin.take(count));
        return;
    }
    let (compact, escaped) = table_key_namespaces(database);
    let ordinary = compact
        .iter()
        .flat_map(|key| user_objects(catalog, key, prefix, start, mysql));
    let dotted = user_objects(catalog, &escaped, prefix, start, mysql);
    let mut objects = merge(builtin, merge(ordinary, dotted)).peekable();
    out.extend(objects.by_ref().take(count));
    // A mysql extension can share a name with a built-in. Resume strictly
    // after the last name without dropping a tie at a batch boundary.
    while objects
        .peek()
        .is_some_and(|next| out.last().is_some_and(|last| last.name() == next.name()))
    {
        out.push(objects.next().unwrap());
    }
}

pub(crate) fn execute(
    db: &Database,
    session: &mut SessionContext,
    database: Option<&str>,
) -> Result<QueryResponse, QueryError> {
    let page = session.show_page.as_deref().expect("paged SHOW");
    let columns = if let Some(database) = database {
        require_show_database(db, database)?;
        show_tables_columns(database, true)
    } else {
        vec![col("Database", ColumnType::VarString)]
    };
    let database = database.map(crate::storage::normalize_name);
    let database = database.as_deref();
    let (result, more) = scan(db, database, page, columns, |name| {
        schema::object_visible_to_session(
            db,
            session,
            database.unwrap_or(name),
            database.map(|_| name),
        )
    })?;
    session.show_page.as_mut().unwrap().has_more = Some(more);
    Ok(QueryResponse::ResultSet(result))
}

fn scan(
    db: &Database,
    database: Option<&str>,
    page: &MetadataPage,
    columns: Vec<Column>,
    mut visible: impl FnMut(&str) -> bool,
) -> Result<(ResultSet, bool), QueryError> {
    let mut result = ResultSet::new(columns, Vec::new());
    let mut restarts = 0;
    let mut start = page.prefix.clone();
    let mut skip = page.offset;
    let mut batch = Vec::new();
    let mut epoch = None;
    let mut min_batch = 1;
    let more = 'scan: loop {
        check_cancelled()?;
        let count = skip
            .saturating_add(page.limit - result.rows.len())
            .saturating_add(1)
            .clamp(min_batch, BATCH);
        {
            let catalog = db.catalog_read()?;
            let current = db.catalog_publication_epoch();
            if epoch
                .replace(current)
                .is_some_and(|previous| previous != current)
            {
                // Nothing has been delivered yet. Retry only this read-only
                // scan, keeping the original cancellation token and deadline.
                drop(catalog);
                if restarts < MAX_RESTARTS {
                    if let Some(database) = database {
                        require_show_database(db, database)?;
                    }
                    restarts += 1;
                    epoch = None;
                    result = ResultSet::new(result.columns, Vec::new());
                    start.clone_from(&page.prefix);
                    skip = page.offset;
                    min_batch = 1;
                    continue;
                }
                return Err(crate::storage::error(
                    crate::error::catalog::ER_TABLE_DEF_CHANGED,
                    "Catalog changed during metadata scan, please retry",
                ));
            }
            read_batch(&catalog, database, &page.prefix, &start, count, &mut batch);
        }
        // No grants, metadata descriptor reads or statistics I/O under the
        // catalog guard. A single visible lookahead determines continuation.
        let exhausted = batch.len() < count;
        if let Some(last) = batch.last() {
            start.clear();
            start.push_str(last.name());
            // NUL is the smallest suffix and cannot occur in an identifier.
            start.push('\0');
        }
        for entry in batch.drain(..) {
            check_cancelled()?;
            if !visible(entry.name()) {
                // For sparse grants keep looking ahead in bounded batches
                // instead of re-seeking once per invisible object.
                min_batch = BATCH;
                continue;
            }
            if skip != 0 {
                skip -= 1;
            } else if result.rows.len() == page.limit {
                break 'scan true;
            } else {
                let row = entry.row(db)?;
                let unused = (row.capacity() - row.len()) * std::mem::size_of::<Value>();
                result
                    .memory
                    .grow(estimate_row_bytes(&row).saturating_add(unused))?;
                result.rows.push(row);
            }
        }
        if exhausted {
            break false;
        }
    };
    let unused = (result.rows.capacity() - result.rows.len()) * std::mem::size_of::<Vec<Value>>();
    result.memory.grow(unused)?;
    Ok((result, more))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{catalog::empty_catalog, table_key};

    #[test]
    fn metadata_page_restarts_after_ddl_and_bounds_repeated_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::storage::StorageConfig::from_env();
        config.durability = crate::storage::DurabilityMode::Memory;
        config.buffer_pool_pages = 512;
        let db = Database::open_with_config(dir.path(), config).unwrap();
        for i in 0..BATCH + 4 {
            db.create_database(&format!("page_{i:03}"), false).unwrap();
        }
        let page = MetadataPage {
            prefix: "page_".into(),
            offset: 1,
            limit: BATCH,
            has_more: None,
        };
        let mut changed = false;
        let (result, more) = scan(&db, None, &page, vec![], |name| {
            // A preceding insertion changes the first returned name. No rows
            // or skip count from the interrupted scan may survive.
            if !changed && name == "page_010" {
                db.create_database("page_0", false).unwrap();
                changed = true;
            }
            true
        })
        .unwrap();
        assert!(changed && more);
        assert_eq!(result.rows.len(), BATCH);
        for (i, row) in result.rows.iter().enumerate() {
            assert_eq!(row[0], Value::String(format!("page_{i:03}")));
        }
        let mut changes = 0;
        let error = scan(&db, None, &page, vec![], |name| {
            if name == "page_010" {
                changes += 1;
                db.create_database(&format!("other_{changes}"), false)
                    .unwrap();
            }
            true
        })
        .unwrap_err();
        assert_eq!(error.code(), 1412);
        assert_eq!(changes, MAX_RESTARTS + 1);
    }

    #[test]
    fn ordered_ranges_merge_dotted_keys_and_keep_schema_boundaries() {
        // Use storage identities directly. SQL name parsing has stricter
        // rules than the set of names representable by the catalog.
        let mut catalog = empty_catalog();
        for schema in ["shop", "shop.a", "业务.db", "shop2"] {
            for name in ["a", "a.b", "a.z", "a0", "b"] {
                let mut table = TableSchema::system_table(1000, name, Vec::new());
                table.system = false;
                table.database = schema.to_owned();
                catalog
                    .tables
                    .insert(table_key(schema, name), Arc::new(table));
            }
        }
        for schema in ["shop", "shop.a", "业务.db"] {
            let mut batch = Vec::new();
            read_batch(&catalog, Some(schema), "a", "a", 2, &mut batch);
            assert_eq!(
                batch.iter().map(Entry::name).collect::<Vec<_>>(),
                ["a", "a.b"]
            );
            batch.clear();
            read_batch(&catalog, Some(schema), "a", "a.b\0", 10, &mut batch);
            assert_eq!(
                batch.iter().map(Entry::name).collect::<Vec<_>>(),
                ["a.z", "a0"]
            );
            batch.clear();
            read_batch(&catalog, Some(schema), "a.", "a.", 10, &mut batch);
            assert_eq!(
                batch.iter().map(Entry::name).collect::<Vec<_>>(),
                ["a.b", "a.z"]
            );
            assert!(batch
                .iter()
                .all(|entry| matches!(entry, Entry::Table(t) if t.database == schema)));
        }
    }
}
