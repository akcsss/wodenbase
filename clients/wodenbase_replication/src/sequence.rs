//! Native sequence definitions and counters for offline Wodenbase transfers.
//! Preserve the last allocated cache boundary, never an individual session's
//! currval. Taking the snapshot must not allocate a value on the source.
use super::*;
use schema::Object;
use storage::Artifact;

pub const KIND: &str = "SEQUENCE";

pub fn names(c: &mut Conn, db: &str) -> Result<Vec<String>> {
    if !c
        .query_first::<String, _>("SELECT VERSION()")?
        .is_some_and(|v| v.to_lowercase().contains("wodenbase"))
    {
        return Ok(vec![]);
    }
    Ok(c.query(format!(
        "SELECT SEQUENCE_NAME FROM information_schema.WB_SEQUENCES WHERE SEQUENCE_SCHEMA={} ORDER BY SEQUENCE_NAME",lit(db)
    ))?)
}

fn definition(c: &mut Conn, db: &str, name: &str) -> Result<String> {
    let ddl: String = schema::show(c, KIND, name)?
        .get(1)
        .context("missing sequence definition")?;
    let query = format!(
        "SELECT ALLOCATED_VALUE,RESUME_VALUE,IS_CALLED,IS_PENDING
         FROM information_schema.WB_SEQUENCES WHERE SEQUENCE_SCHEMA={} AND SEQUENCE_NAME={}",
        lit(db),
        lit(name)
    );
    let (allocated, resume, called, pending) = c
        .query_first::<(Option<i64>, i64, u8, u8), _>(query)?
        .with_context(|| format!("missing state for sequence {name}"))?;
    ensure!(
        pending == 0,
        "unresolved synchronization for sequence {name}"
    );
    let value = if called == 0 {
        resume
    } else {
        // On replicas the allocated boundary is unknown. The recovery
        // position is the last reservation and may leave a safe gap.
        allocated.unwrap_or(resume)
    };
    Ok(format!(
        "{ddl};\nSELECT SETVAL({},{value},{})",
        lit(name),
        called != 0
    ))
}

pub fn export(c: &mut Conn, cfg: &Config, name: String, id: usize) -> Result<Object> {
    let sql = definition(c, &cfg.database, &name)?;
    let ddl = Artifact::sql(&cfg.dir, format!("schema/SEQUENCE/{id:06}.sql"), &sql)?;
    Ok(Object {
        kind: KIND.into(),
        name,
        definer: String::new(),
        sql_mode: None,
        time_zone: None,
        enabled: false,
        creation: None,
        ddl,
    })
}

pub struct Plan {
    create: String,
    owner: Option<String>,
    state: String,
}

impl Plan {
    fn parse(name: &str, sql: &str) -> Result<Self> {
        let (ddl, state) = sql
            .rsplit_once(";\nSELECT SETVAL(")
            .context("missing sequence counter")?;
        let prefix = format!("CREATE SEQUENCE {} ", ident(name));
        let tail = ddl
            .strip_prefix(&prefix)
            .context("unexpected sequence name")?;
        let (create, owner) = match tail.split_once(" OWNED BY ") {
            None => (ddl.to_owned(), None),
            Some((body, owner)) => (
                format!("{prefix}{body}"),
                Some(format!("ALTER SEQUENCE {} OWNED BY {owner}", ident(name))),
            ),
        };
        Ok(Self {
            create,
            owner,
            state: format!("SELECT SETVAL({state}"),
        })
    }
    pub fn read(o: &Object, cfg: &Config) -> Result<Self> {
        Self::parse(&o.name, &o.ddl.statement(&cfg.dir)?)
    }
    pub fn create(&self, c: &mut Conn) -> Result<()> {
        checked(c, &self.create).context("creating sequence")?;
        Ok(())
    }
    pub fn finish(&self, c: &mut Conn) -> Result<()> {
        if let Some(owner) = &self.owner {
            checked(c, owner).context("linking sequence owner")?;
        }
        checked(c, &self.state).context("restoring sequence counter")?;
        Ok(())
    }
}

pub fn verify(c: &mut Conn, db: &str, o: &Object, cfg: &Config) -> Result<()> {
    let expected = o.ddl.statement(&cfg.dir)?;
    let actual = definition(c, db, &o.name)?;
    ensure!(
        expected == actual,
        "sequence definition or counter mismatch: {}",
        o.name
    );
    Ok(())
}

#[test]
fn ownership_is_deferred_and_names_are_quoted() {
    let plan = Plan::parse(
        "seq OWNED BY x",
        "CREATE SEQUENCE `seq OWNED BY x` START WITH 7 OWNED BY t.id;\nSELECT SETVAL('seq',9,true)",
    )
    .unwrap();
    assert!(plan.create.ends_with("START WITH 7"));
    assert!(plan.owner.unwrap().ends_with(" OWNED BY t.id"));
    assert_eq!(plan.state, "SELECT SETVAL('seq',9,true)");
    assert!(Plan::parse("test", "CREATE SEQUENCE other").is_err());
}
