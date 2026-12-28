//! Bind verified source metadata to the destination namespace in memory.
//! Keep SQL files and original INSERT prefixes in their source spelling.
use super::*;
use std::collections::BTreeMap;
use storage::Manifest;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Target {
    #[default]
    Exact,
    Preserve,
    Lower,
    Wodenbase,
}

impl Target {
    pub fn folds(self) -> bool {
        matches!(self, Self::Lower | Self::Wodenbase)
    }

    pub fn relation(self, s: &mut str) {
        if self.folds() {
            s.make_ascii_lowercase();
        }
    }

    pub fn object(self, kind: &str, name: &mut str) {
        if kind == "VIEW"
            || self == Self::Wodenbase && matches!(kind, "FUNCTION" | "PROCEDURE" | "EVENT")
        {
            self.relation(name);
        }
    }
}

// Mode 2 preserves the spelling in the catalog but resolves lookups without
// case. An alias must never bypass a conflict or authorize a destructive DDL.
pub fn check_spelling<'a>(
    m: &Manifest,
    database: &str,
    relations: impl Iterator<Item = &'a String>,
) -> Result<()> {
    if m.target != Target::Preserve {
        return Ok(());
    }
    ensure!(
        m.database == database,
        "database names collide on target: {} and {database}",
        m.database
    );
    let existing: BTreeMap<_, _> = relations.map(|n| (n.to_lowercase(), n)).collect();
    for name in relation_names(m) {
        if let Some(actual) = existing.get(&name.to_lowercase()) {
            ensure!(
                name == *actual,
                "table/view names collide on target in {database}: {name} and {actual}"
            );
        }
    }
    Ok(())
}

fn relation_names(m: &Manifest) -> impl Iterator<Item = &String> {
    m.tables.iter().map(|t| &t.name).chain(
        m.objects
            .iter()
            .filter(|o| o.kind == "VIEW")
            .map(|o| &o.name),
    )
}

#[derive(Default)]
struct Namespace {
    schemas: BTreeMap<String, String>,
    relations: BTreeMap<(String, String), String>,
}

fn register<K: Ord>(
    seen: &mut BTreeMap<K, String>,
    key: K,
    name: &str,
    scope: &str,
    reference: bool,
) -> Result<()> {
    match seen.entry(key) {
        std::collections::btree_map::Entry::Vacant(v) => {
            v.insert(name.to_owned());
        }
        std::collections::btree_map::Entry::Occupied(v) => {
            let other = v.get();
            ensure!(
                reference && other == name,
                "{scope} names collide on target: {other} and {name}"
            );
        }
    }
    Ok(())
}

impl Namespace {
    fn record(
        &mut self,
        target: Target,
        db: &str,
        table: Option<&str>,
        reference: bool,
    ) -> Result<()> {
        let key = |s: &str| {
            if target == Target::Wodenbase {
                s.to_ascii_lowercase()
            } else {
                s.to_lowercase()
            }
        };
        let schema = key(db);
        register(
            &mut self.schemas,
            schema.clone(),
            db,
            "database",
            reference || table.is_some(),
        )?;
        if let Some(name) = table {
            register(
                &mut self.relations,
                (schema, key(name)),
                name,
                &format!("table/view in {db}"),
                reference,
            )?;
        }
        Ok(())
    }
}

fn check(group: &[Manifest], configs: &[Config], target: Target) -> Result<()> {
    // A reference outside this restore can otherwise bind to a selected
    // table (or database) and silently follow a destructive replacement.
    let mut seen = Namespace::default();
    // Under lower_case_table_names=2 the catalog can retain mixed case
    // while a view uses lowercase. Normalize both sides for a folded
    // source. Distinct declarations must still fail on duplicate keys.
    let mut record = |m: &Manifest, db: &str, table: Option<&str>, reference| {
        if m.folded_source {
            seen.record(
                target,
                &db.to_ascii_lowercase(),
                table.map(str::to_ascii_lowercase).as_deref(),
                reference,
            )
        } else {
            seen.record(target, db, table, reference)
        }
    };
    for m in group {
        record(m, &m.database, None, false)?;
        for name in relation_names(m) {
            record(m, &m.database, Some(name), false)?;
        }
    }
    for (m, cfg) in group.iter().zip(configs) {
        for t in &m.tables {
            for key in foreign::parse(&m.database, &t.ddl.statement(&cfg.dir)?)?.values() {
                record(m, &key.database, Some(&key.parent), true)?;
            }
        }
        for (db, table) in views::references(m) {
            record(m, db, table, true)?;
        }
    }
    Ok(())
}

pub fn bind(c: &mut Conn, group: &mut [Manifest], configs: &[Config]) -> Result<Target> {
    let (case, version): (String, String) = c
        .query_first("SELECT @@lower_case_table_names,VERSION()")?
        .context("missing destination name policy")?;
    let target = match case.as_str() {
        "0" => return Ok(Target::Exact),
        "1" if version.to_ascii_lowercase().contains("wodenbase") => Target::Wodenbase,
        "1" => Target::Lower,
        "2" => Target::Preserve,
        _ => bail!("invalid lower_case_table_names value {case}"),
    };
    check(group, configs, target)?;
    for m in group {
        m.target = target;
        if target.folds() {
            m.source_database = Some(m.database.clone());
            target.relation(&mut m.database);
            for t in &mut m.tables {
                if t.name.bytes().any(|b| b.is_ascii_uppercase()) {
                    t.source_name = Some(t.name.clone());
                    target.relation(&mut t.name);
                }
                for parent in &mut t.parents {
                    target.relation(parent);
                }
            }
            for o in &mut m.objects {
                target.object(&o.kind, &mut o.name);
            }
            views::bind(&mut m.views, &mut m.programs, target)?;
        }
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mode_two_preserves_spelling_but_rejects_collisions() -> Result<()> {
        let target = Target::Preserve;
        let mut name = String::from("Item");
        target.relation(&mut name);
        assert_eq!(name, "Item");
        let mut ns = Namespace::default();
        ns.record(target, "App", Some(&name), false)?;
        assert!(ns.record(target, "App", Some("item"), false).is_err());
        assert!(ns.record(target, "app", Some("other"), false).is_err());
        Ok(())
    }

    #[test]
    fn namespace_matches_wodenbase_ascii_folding() -> Result<()> {
        let mut seen = Namespace::default();
        let t = Target::Wodenbase;
        seen.record(t, "db", Some("ASale"), false)?;
        assert!(seen.record(t, "db", Some("asale"), false).is_err());
        seen.record(t, "db", Some("ÁSale"), false)?;
        seen.record(t, "db", Some("áSale"), false)?;
        seen.record(t, "db", Some("ASale"), true)?;
        assert!(seen.record(t, "DB", Some("ASale"), true).is_err());
        assert!(seen.record(t, "db", Some("asale"), true).is_err());
        seen.record(t, "db2", Some("asale"), false)?;
        Ok(())
    }
}
