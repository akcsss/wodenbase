//! WKB uses the axis order of the referenced system. Identical SRIDs
//! and WKB are insufficient when the two servers define the axes differently.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use storage::{Artifact, Manifest};

pub type Ids = BTreeSet<u32>;
type Systems = BTreeMap<u32, Definition>;

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
struct Definition {
    name: String,
    definition: String,
    organization: Option<String>,
    organization_id: Option<u32>,
    description: Option<String>,
}

impl Definition {
    fn create(&self, id: u32) -> Result<String> {
        ensure!(id != 0, "SRID 0 is reserved");
        let mut sql = format!(
            "CREATE SPATIAL REFERENCE SYSTEM {id} NAME {} DEFINITION {}",
            lit(&self.name),
            lit(&self.definition)
        );
        match (&self.organization, self.organization_id) {
            (Some(org), Some(code)) => {
                sql.push_str(&format!(" ORGANIZATION {} IDENTIFIED BY {code}", lit(org)))
            }
            (None, None) => (),
            _ => bail!("incomplete organization for SRID {id}"),
        }
        if let Some(text) = &self.description {
            sql.push_str(&format!(" DESCRIPTION {}", lit(text)));
        }
        Ok(sql)
    }
}

fn read(c: &mut Conn, ids: &Ids) -> Result<Systems> {
    let mut systems = Systems::new();
    let values: Vec<_> = ids.iter().map(u32::to_string).collect();
    for batch in values.chunks(512) {
        let sql = format!(
            "SELECT SRS_ID,SRS_NAME,DEFINITION,ORGANIZATION,ORGANIZATION_COORDSYS_ID,DESCRIPTION \
             FROM information_schema.ST_SPATIAL_REFERENCE_SYSTEMS WHERE SRS_ID IN ({})",
            batch.join(",")
        );
        for row in c.query_iter(sql)? {
            let (id, name, definition, organization, organization_id, description) =
                mysql::from_row_opt(row?)?;
            let entry = Definition {
                name,
                definition,
                organization,
                organization_id,
                description,
            };
            ensure!(systems.insert(id, entry).is_none(), "duplicate SRID {id}");
        }
    }
    Ok(systems)
}

#[derive(Default, Serialize, Deserialize)]
struct References {
    tables: BTreeMap<String, Ids>,
    objects: Ids,
}

impl References {
    fn all(&self) -> Ids {
        self.tables
            .values()
            .flatten()
            .chain(&self.objects)
            .copied()
            .collect()
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Catalog {
    refs: References,
    systems: Systems,
    #[serde(skip_serializing_if = "Option::is_none")]
    ddl: Option<Artifact>,
    checksum: String,
}

impl Catalog {
    pub fn is_empty(&self) -> bool {
        self.refs.tables.is_empty()
            && self.refs.objects.is_empty()
            && self.systems.is_empty()
            && self.ddl.is_none()
            && self.checksum.is_empty()
    }
    fn hash(&self) -> Result<String> {
        let bytes = serde_json::to_vec(&(&self.refs, &self.systems, &self.ddl))?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }
    fn sql(&self) -> Result<String> {
        let mut statements = vec![];
        for (&id, system) in &self.systems {
            if id != 0 {
                statements.push(system.create(id)?);
            }
        }
        Ok(statements.join(";\n"))
    }
}

// The caller has already uppercased the function token.
pub fn constructor(name: &str) -> bool {
    if matches!(
        name,
        "ST_GEOMCOLLFROMTXT" | "ST_GEOMFROMGEOJSON" | "ST_POINTFROMGEOHASH"
    ) {
        return true;
    }
    matches!(
        name.strip_suffix("FROMTEXT")
            .or_else(|| name.strip_suffix("FROMWKB")),
        Some(
            "ST_GEOM"
                | "ST_GEOMETRY"
                | "ST_POINT"
                | "ST_LINE"
                | "ST_LINESTRING"
                | "ST_POLY"
                | "ST_POLYGON"
                | "ST_GEOMCOLL"
                | "ST_GEOMETRYCOLLECTION"
                | "ST_MPOINT"
                | "ST_MULTIPOINT"
                | "ST_MLINE"
                | "ST_MULTILINESTRING"
                | "ST_MPOLY"
                | "ST_MULTIPOLYGON"
        )
    )
}

fn literal(mut arg: &[&str]) -> Option<u32> {
    while let ["(", inner @ .., ")"] = arg {
        arg = inner;
    }
    let value = match arg {
        [v] => *v,
        [cs, v] if cs.starts_with('_') && v.starts_with(char::from(39)) => *v,
        _ => return None,
    };
    let numeric = value
        .strip_prefix(char::from(39))
        .and_then(|s| s.strip_suffix(char::from(39)))
        .unwrap_or(value);
    numeric.parse().ok()
}

// Only take a literal when it is the complete argument. Nested calls and
// commas in quoted WKT or column names must not shift the argument index.
fn expressions(tokens: &[&str], ids: &mut Ids) {
    for (pos, pair) in tokens.windows(2).enumerate() {
        if pair[1] != "("
            || !pair[0]
                .get(..3)
                .is_some_and(|v| v.eq_ignore_ascii_case("ST_"))
        {
            continue;
        }
        let function = pair[0].to_ascii_uppercase();
        let index = match function.as_str() {
            "ST_SRID" | "ST_TRANSFORM" => 1,
            "ST_GEOMFROMGEOJSON" => 2,
            name if constructor(name) => 1,
            _ => continue,
        };
        let mut level = 0;
        let mut start = pos + 2;
        let mut argument = 0;
        for (n, token) in tokens.iter().enumerate().skip(start) {
            match *token {
                "(" => level += 1,
                ")" | "," if level == 0 => {
                    if argument == index {
                        if let Some(id) = literal(&tokens[start..n]) {
                            ids.insert(id);
                        }
                        break;
                    }
                    if *token == ")" {
                        if function == "ST_GEOMFROMGEOJSON" {
                            ids.insert(4326);
                        }
                        break;
                    }
                    start = n + 1;
                    argument += 1;
                }
                ")" => level -= 1,
                _ => (),
            }
        }
    }
}

fn declared(ddl: &str) -> Result<Ids> {
    let words = definition::tokens(ddl, true)?;
    let mut ids = Ids::new();
    for clause in definition::clauses(&words)? {
        if !clause
            .first()
            .is_some_and(|name| name.starts_with(char::from(96)))
        {
            continue;
        }
        for (i, &word) in clause.iter().enumerate() {
            if let Some(id) = word
                .strip_prefix("/*!80003 SRID ")
                .and_then(|v| v.strip_suffix(" */"))
            {
                ids.insert(id.parse().context("invalid SRID comment")?);
            } else if word.eq_ignore_ascii_case("SRID") {
                ids.insert(
                    clause
                        .get(i + 1)
                        .context("missing SRID")?
                        .parse()
                        .context("invalid SRID")?,
                );
            }
        }
    }
    expressions(&words, &mut ids);
    Ok(ids)
}

fn references(m: &Manifest, cfg: &Config) -> Result<References> {
    let mut refs = References::default();
    for table in &m.tables {
        let ddl = table.ddl.statement(&cfg.dir)?;
        let spatial = table.read_columns().any(schema::Column::spatial);
        if !spatial
            && !ddl
                .as_bytes()
                .windows(3)
                .any(|s| s.eq_ignore_ascii_case(b"ST_"))
        {
            continue;
        }
        let ids = declared(&ddl)?;
        if spatial || !ids.is_empty() {
            refs.tables.insert(table.name.clone(), ids);
        }
    }
    for object in &m.objects {
        let sql = object.ddl.statement(&cfg.dir)?;
        if sql
            .as_bytes()
            .windows(3)
            .any(|s| s.eq_ignore_ascii_case(b"ST_"))
        {
            let escapes = !object
                .sql_mode
                .as_deref()
                .unwrap_or("")
                .split(',')
                .any(|s| s.eq_ignore_ascii_case("NO_BACKSLASH_ESCAPES"));
            expressions(&definition::tokens(&sql, escapes)?, &mut refs.objects);
        }
    }
    Ok(refs)
}

pub fn capture(
    c: &mut Conn,
    m: &Manifest,
    cfg: &Config,
    observed: BTreeMap<usize, Ids>,
) -> Result<Catalog> {
    let mut refs = references(m, cfg)?;
    for (i, ids) in observed {
        refs.tables
            .get_mut(&m.tables[i].name)
            .context("unexpected spatial data")?
            .extend(ids);
    }
    let ids = refs.all();
    let mut catalog = Catalog {
        refs,
        systems: read(c, &ids)?,
        ..Default::default()
    };
    for id in ids {
        ensure!(
            catalog.systems.contains_key(&id),
            "missing source spatial reference system {id}"
        );
    }
    if !catalog.is_empty() {
        let sql = catalog.sql()?;
        if !sql.is_empty() {
            catalog.ddl = Some(Artifact::sql(&cfg.dir, "schema/spatial.sql".into(), &sql)?);
        }
        catalog.checksum = catalog.hash()?;
    }
    Ok(catalog)
}

pub fn validate(m: &Manifest, cfg: &Config) -> Result<()> {
    let required = references(m, cfg)?;
    let catalog = &m.spatial;
    if catalog.is_empty() {
        ensure!(
            required.tables.is_empty() && required.objects.is_empty(),
            "missing spatial reference metadata; re-export from the source"
        );
        return Ok(());
    }
    ensure!(
        catalog.hash()? == catalog.checksum,
        "spatial reference metadata checksum mismatch"
    );
    let refs = &catalog.refs;
    ensure!(
        required.objects == refs.objects
            && required.tables.len() == refs.tables.len()
            && required
                .tables
                .iter()
                .all(|(name, ids)| refs.tables.get(name).is_some_and(|v| ids.is_subset(v)))
            && refs.all().iter().eq(catalog.systems.keys()),
        "inconsistent spatial reference dependencies"
    );
    let ddl = if let Some(sql) = &catalog.ddl {
        sql.verify(&cfg.dir)?;
        sql.statement(&cfg.dir)?
    } else {
        String::new()
    };
    ensure!(ddl == catalog.sql()?, "inconsistent spatial reference SQL");
    Ok(())
}

pub fn check<'a>(
    c: &mut Conn,
    group: impl Iterator<Item = (&'a Manifest, &'a HashSet<usize>)>,
    is_wb: bool,
    create: bool,
) -> Result<()> {
    let mut required = BTreeMap::new();
    for (m, skip) in group {
        let catalog = &m.spatial;
        if catalog.is_empty() {
            continue;
        }
        let refs = &catalog.refs;
        let ids = m
            .tables
            .iter()
            .enumerate()
            .filter(|(i, _)| !skip.contains(i))
            .filter_map(|(_, t)| refs.tables.get(t.file_name()))
            .flatten()
            .chain(&refs.objects);
        for &id in ids {
            let system = &catalog.systems[&id];
            if let Some(previous) = required.insert(id, system) {
                ensure!(
                    previous == system,
                    "conflicting spatial reference system {id} in restore group"
                );
            }
        }
    }
    let actual = read(c, &required.keys().copied().collect())?;
    let mut missing = Ids::new();
    for (&id, &expected) in &required {
        if let Some(found) = actual.get(&id) {
            ensure!(expected == found, "spatial reference system {id} differs on target; refusing to change its definition");
        } else {
            ensure!(
                !is_wb,
                "missing spatial reference system {id} in Wodenbase's built-in catalog"
            );
            ensure!(create && id != 0, "missing spatial reference system {id} on target; provision it before loading or use --create-missing-srs on MySQL");
            missing.insert(id);
        }
    }
    // Check the entire group before issuing any server-wide DDL. Never use
    // OR REPLACE or DROP, even when replacing the tables in a database.
    for &id in &missing {
        checked(c, &required[&id].create(id)?)
            .with_context(|| format!("creating spatial reference system {id}"))?;
        eprintln!("created server-wide spatial reference system {id}");
    }
    if !missing.is_empty() {
        let created = read(c, &missing)?;
        for id in missing {
            ensure!(
                created.get(&id) == Some(required[&id]),
                "spatial reference system {id} changed on creation"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn srids_cover_both_dialects_and_nested_expressions() -> Result<()> {
        let sql="CREATE TABLE \x60t\x60 (\x60a\x60 point /*!80003 SRID 4326 */, \x60b\x60 POINT SRID 0, \x60g\x60 geometry GENERATED ALWAYS AS (ST_Transform(ST_GeomFromText('POINT(1 2)', 4258), 3857)) STORED, \x60v\x60 text COMMENT 'SRID 124')";
        assert_eq!(declared(sql)?, Ids::from([0, 3857, 4258, 4326]));
        Ok(())
    }
    #[test]
    fn quoted_srid_and_default_geojson_srs() -> Result<()> {
        let mut ids = Ids::new();
        expressions(&definition::tokens("SELECT ST_GeomFromText(x,_utf8mb4'2333'), ST_GeomFromGeoJSON(v), ST_PointFromWKB(p,('9001')), ST_UserFromText(a,2)",true)?, &mut ids);
        assert_eq!(ids, Ids::from([2333, 4326, 9001]));
        Ok(())
    }
    #[test]
    fn quoted_calls_and_partial_literals_do_not_add_dependencies() -> Result<()> {
        let mut ids = Ids::new();
        expressions(&definition::tokens("SELECT 'st_srid(p,9)',ST_SRID(p,3+n),ST_GeomFromGeoJSON(json_object('type',v),1,4326),ST_PointFromWKB(UNHEX(x),99)",true)?,&mut ids);
        assert_eq!(ids, Ids::from([99, 4326]));
        Ok(())
    }
}
