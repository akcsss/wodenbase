//! The session at CREATE time is part of a stored object's semantics.
//! SHOW CREATE is read as UTF-8. Only the outgoing DDL uses the original
//! client encoding. Metadata and diagnostics stay in UTF-8.
use super::*;
use schema::Object;
use serde::{Deserialize, Serialize};
use wodenbase_charset::{decode_bytes, encode_string, resolve_client_charset, resolve_collation};

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Creation {
    pub character_set_client: String,
    pub collation_connection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_collation: Option<String>,
}

impl Creation {
    pub fn read(row: &mysql::Row, kind: &str) -> Result<Self> {
        let pos = match kind {
            "VIEW" => 2,
            "EVENT" => 4,
            _ => 3,
        };
        let value = Self {
            character_set_client: row.get(pos).context("missing character_set_client")?,
            collation_connection: row.get(pos + 1).context("missing collation_connection")?,
            database_collation: if kind == "VIEW" {
                None
            } else {
                Some(row.get(pos + 2).context("missing database collation")?)
            },
        };
        value.validate(kind)?;
        Ok(value)
    }

    pub fn validate(&self, kind: &str) -> Result<()> {
        ensure!(
            schema::KINDS.contains(&kind),
            "unexpected creation context on {kind}"
        );
        ensure!(
            (kind == "VIEW") == self.database_collation.is_none(),
            "invalid database collation on {kind}"
        );
        for value in [&self.character_set_client, &self.collation_connection]
            .into_iter()
            .chain(&self.database_collation)
        {
            ensure!(
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "invalid charset or collation name"
            );
        }
        resolve_client_charset(&self.character_set_client)?;
        resolve_collation(&self.collation_connection)?;
        if let Some(name) = &self.database_collation {
            resolve_collation(name)?;
        }
        Ok(())
    }
    pub fn encode(&self, sql: &str) -> Result<Vec<u8>> {
        let bytes = encode_string(&self.character_set_client, sql)?;
        ensure!(
            decode_bytes(&self.character_set_client, &bytes)? == sql,
            "lossy DDL encoding for {}",
            self.character_set_client
        );
        Ok(bytes)
    }
}

pub fn check_manifest(objects: &[Object]) -> Result<()> {
    for o in objects {
        let required = o.kind != sequence::KIND;
        ensure!(
            required == o.creation.is_some(),
            "inconsistent creation context for {} {}",
            o.kind,
            o.name
        );
        if let Some(ctx) = &o.creation {
            ctx.validate(&o.kind)?;
            ensure!(
                o.sql_mode.is_some() == (o.kind != "VIEW")
                    && o.time_zone.as_ref().is_some_and(|s| !s.is_empty()) == (o.kind == "EVENT")
                    && (o.kind == "EVENT" || o.time_zone.is_none()),
                "missing or inconsistent session settings for {} {}",
                o.kind,
                o.name
            );
        }
    }
    Ok(())
}

pub fn statement(o: &Object, cfg: &Config) -> Result<String> {
    let sql = o.ddl.statement(&cfg.dir)?;
    if o.kind == "EVENT" {
        Ok(schema::event_status(&sql)?.0)
    } else {
        Ok(sql)
    }
}

fn activate(c: &mut Conn, o: &Object) -> Result<()> {
    if let Some(ctx) = &o.creation {
        // Client charset and connection collation can belong to different
        // charsets. SET NAMES alone would overwrite both and change results.
        c.query_drop(format!(
            "SET SESSION character_set_client={}",
            lit(&ctx.character_set_client)
        ))?;
        c.query_drop(format!(
            "SET SESSION collation_connection={}",
            lit(&ctx.collation_connection)
        ))?;
        let actual: Option<(String, String)> =
            c.query_first("SELECT @@character_set_client,@@collation_connection")?;
        ensure!(
            actual
                .as_ref()
                .is_some_and(|(client, collation)| client == &ctx.character_set_client
                    && collation == &ctx.collation_connection),
            "target did not apply the requested charset and collation"
        );
    }
    if let Some(tz) = &o.time_zone {
        c.query_drop(format!("SET SESSION time_zone={}", lit(tz)))?;
    }
    if let Some(mode) = &o.sql_mode {
        ensure!(
            mode.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b',')),
            "invalid SQL mode"
        );
        c.query_drop(format!("SET SESSION sql_mode={}", lit(mode)))?;
    }
    Ok(())
}

pub fn in_context<T>(
    c: &mut Conn,
    o: &Object,
    operation: impl FnOnce(&mut Conn) -> Result<T>,
) -> Result<T> {
    let result = activate(c, o).and_then(|()| operation(c));
    // Reset even on errors before retrying a cross-schema view dependency.
    c.query_drop(config::RESET_SQL_MODE)?;
    c.query_drop("SET SESSION time_zone='+00:00'")?;
    if o.creation.is_some() {
        c.query_drop("SET NAMES utf8mb4")?;
    }
    result
}

pub fn database_collation(c: &mut Conn, db: &str) -> Result<String> {
    c.query_first(format!(
        "SELECT DEFAULT_COLLATION_NAME FROM information_schema.schemata WHERE SCHEMA_NAME={}",
        lit(db)
    ))?
    .with_context(|| format!("missing database {db}"))
}

fn recorded(o: &Object) -> Option<&str> {
    o.creation.as_ref()?.database_collation.as_deref()
}

// A historical database default cannot be emulated by SET NAMES. MySQL
// binds parameter and local declarations to the database at CREATE time.
pub struct DatabaseDefaults {
    database: String,
    original: String,
    reset: String,
}

fn alter_sql(db: &str, collation: &str) -> Result<String> {
    let info = resolve_collation(collation)?;
    Ok(format!(
        "ALTER DATABASE {} CHARACTER SET {} COLLATE {}",
        ident(db),
        info.charset,
        info.name
    ))
}

impl DatabaseDefaults {
    fn differs(&self, o: &Object) -> bool {
        recorded(o).is_some_and(|value| value != self.original)
    }

    fn expect(&self, c: &mut Conn, expected: &str) -> Result<()> {
        let found = database_collation(c, &self.database)?;
        ensure!(
            found == expected,
            "unexpected default collation for {}: expected {expected}, found {found}",
            self.database
        );
        Ok(())
    }

    pub fn check_alter(&self, c: &mut Conn, create: &[&Object]) -> Result<()> {
        if create.iter().any(|o| self.differs(o)) {
            // Exercise ALTER with the unchanged definition before dropping
            // anything. Effective grants may be inherited from roles.
            self.expect(c, &self.original)?;
            checked(c, &self.reset).with_context(|| {
                format!(
                    "ALTER required for historical defaults on {}",
                    self.database
                )
            })?;
            self.expect(c, &self.original)?;
        }
        Ok(())
    }

    fn reset(&self, c: &mut Conn) -> Result<()> {
        checked(c, &self.reset)?;
        self.expect(c, &self.original)
    }

    pub fn create(
        &self,
        c: &mut Conn,
        cfg: &Config,
        o: &Object,
        op: impl FnOnce(&mut Conn) -> Result<()>,
    ) -> Result<()> {
        let Some(historical) = recorded(o).filter(|x| *x != self.original) else {
            return op(c);
        };
        let change = alter_sql(&self.database, historical)?;
        self.expect(c, &self.original)?;
        // ALTER DATABASE is persistent DDL. Print the recovery statement
        // before sending it, including for an interrupted client.
        eprintln!(
            "temporary database collation for {} {}: {historical}; recovery SQL: {};",
            o.kind, o.name, self.reset
        );
        let result = (|| {
            checked(c, &change)?;
            self.expect(c, historical)?;
            op(c)
        })();
        // The server might have applied an ALTER even when its reply was
        // lost. Never continue to another object until reset is confirmed.
        if let Err(first) = self.reset(c) {
            let retry = (|| -> Result<()> {
                let mut fresh = cfg.connect()?;
                let actual = database_collation(&mut fresh, &self.database)?;
                if actual == self.original {
                    return Ok(());
                }
                ensure!(
                    actual == historical,
                    "unexpected concurrent default change to {actual}"
                );
                self.reset(&mut fresh)
            })();
            let cause = match result {
                Err(e) => format!("object error: {e:#}"),
                Ok(()) => "object was created".to_owned(),
            };
            if let Err(second) = retry {
                bail!("{cause}; database default restoration not confirmed: {first:#}; reconnect: {second:#}; inspect before resuming, recovery SQL: {};",self.reset);
            }
            bail!("{cause}; database default restored on a separate connection after error: {first:#}; verify before resuming");
        }
        result
    }
}

pub fn preflight(
    c: &mut Conn,
    cfg: &Config,
    m: &storage::Manifest,
) -> Result<Option<DatabaseDefaults>> {
    if m.objects.is_empty() {
        return Ok(None);
    }
    let defaults = collation::Collations::read(c, &m.database)?;
    let original = defaults.database_default(&m.create_db.statement(&cfg.dir)?)?;
    let mut historical = std::collections::BTreeSet::new();
    for o in m.objects.iter().filter(|o| o.kind != sequence::KIND) {
        let sql = statement(o, cfg)?;
        if let Some(ctx) = &o.creation {
            if let Some(db) = recorded(o).filter(|db| *db != original) {
                ensure!(
                    cfg.restore_database_collations,
                    "{} {} was created under a different database collation ({db}); review the source and use --restore-database-collations only on an offline target",
                    o.kind,
                    o.name
                );
                historical.insert(db);
            }
            ctx.encode(&sql)
                .with_context(|| format!("encoding {} {}", o.kind, o.name))?;
        }
        in_context(c, o, |_| Ok(())).with_context(|| {
            format!("unsupported creation environment for {} {}", o.kind, o.name)
        })?;
    }
    if historical.is_empty() {
        return Ok(None);
    }
    historical.insert(&original);
    for name in historical {
        let info = resolve_collation(name)?;
        let charset: Option<String> = c.query_first(format!(
            "SELECT CHARACTER_SET_NAME FROM information_schema.collations WHERE COLLATION_NAME={}",
            lit(name)
        ))?;
        ensure!(
            info.name == name && charset.as_deref() == Some(info.charset),
            "unsupported database collation {name}"
        );
    }
    Ok(Some(DatabaseDefaults {
        database: m.database.clone(),
        reset: alter_sql(&m.database, &original)?,
        original,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routine(collation: &str) -> Object {
        Object {
            kind: "FUNCTION".into(),
            name: "norm".into(),
            definer: "owner@%".into(),
            sql_mode: Some(String::new()),
            time_zone: None,
            enabled: false,
            ddl: storage::Artifact {
                path: "schema/FUNCTION/000000.sql".into(),
                blake3: String::new(),
                inline: None,
            },
            creation: Some(Creation {
                character_set_client: "utf8mb4".into(),
                collation_connection: collation.into(),
                database_collation: Some("utf8mb4_0900_ai_ci".into()),
            }),
        }
    }

    #[test]
    fn all_programs_require_creation_settings() -> Result<()> {
        let mut objects = vec![routine("utf8mb4_0900_ai_ci"), routine("utf8mb4_bin")];
        check_manifest(&objects)?;
        objects[1].sql_mode = None;
        assert!(check_manifest(&objects).is_err());
        objects.pop();
        objects[0].creation = None;
        assert!(check_manifest(&objects).is_err());
        check_manifest(&[])
    }

    #[test]
    fn client_encoding_is_distinct_from_connection_collation() -> Result<()> {
        let mut ctx = routine("latin1_bin").creation.unwrap();
        ctx.validate("FUNCTION")?;
        assert_eq!(ctx.encode("é")?, [0xc3, 0xa9]);
        ctx.character_set_client = "latin1".into();
        assert_eq!(ctx.encode("é")?, [0xe9]);
        assert!(ctx.encode("中文").is_err());
        ctx.character_set_client = "gbk".into();
        assert_eq!(ctx.encode("中文")?, [0xd6, 0xd0, 0xce, 0xc4]);
        ctx.character_set_client = "not-valid".into();
        assert!(ctx.validate("FUNCTION").is_err());
        Ok(())
    }
}
