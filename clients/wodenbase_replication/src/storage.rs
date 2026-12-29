use super::*;
use crate::{
    auth::Auth,
    config::{Format, JsonMode},
    schema::{Object, Table},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path},
};

pub const MANIFEST_VERSION: u32 = 3;

// Before json_mode was recorded, v3 always required typed path metadata.
fn legacy_json_mode() -> JsonMode {
    JsonMode::Typed
}

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    #[serde(skip)]
    pub target: names::Target,
    #[serde(skip)]
    pub source_database: Option<String>,
    #[serde(default)]
    pub folded_source: bool,
    pub version: u32,
    pub database: String,
    pub format: Format,
    #[serde(default = "legacy_json_mode")]
    pub json_mode: JsonMode,
    pub create_db: Artifact,
    pub tables: Vec<Table>,
    #[serde(default, skip_serializing_if = "spatial::Catalog::is_empty")]
    pub spatial: spatial::Catalog,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_checksum: Option<String>,
    pub objects: Vec<Object>,
    #[serde(default, skip_serializing_if = "views::Views::is_empty")]
    pub views: views::Views,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_checksum: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<views::Program>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_checksum: Option<String>,
    pub auth: Auth,
    pub parts: Vec<Part>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Artifact {
    pub path: String,
    pub blake3: String,
    #[serde(skip)]
    pub inline: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Part {
    pub table: usize,
    pub file: Artifact,
    pub rows: u64,
    pub digest: u128,
    pub quoted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_aliases: bool,
}

impl Manifest {
    pub fn publish(&self, root: &Path) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut tmp, self)?;
        tmp.flush()?;
        tmp.persist_noclobber(root.join("manifest.json"))?;
        Ok(())
    }
    pub fn read(cfg: &Config) -> Result<Self> {
        let m: Self = serde_json::from_reader(
            File::open(cfg.dir.join("manifest.json")).context("missing completed manifest")?,
        )?;
        ensure!(!m.database.is_empty(), "unsupported manifest");
        ensure!(
            m.version == MANIFEST_VERSION,
            "unsupported manifest version {} (expected {MANIFEST_VERSION}); export again from the original database",
            m.version
        );
        if let Some(mode) = cfg.json_mode {
            ensure!(
                mode == m.json_mode,
                "--json-mode conflicts with the dump manifest"
            );
        }
        creation::check_manifest(&m.objects)?;
        views::validate(&m)?;
        ensure!(
            !matches!(
                m.database.to_lowercase().as_str(),
                "mysql" | "sys" | "information_schema" | "performance_schema" | "__wb_recyclebin__"
            ),
            "system database"
        );
        let mut names = std::collections::HashSet::new();
        for t in &m.tables {
            ensure!(
                !t.name.is_empty()
                    && (!t.columns.is_empty() || !t.generated.is_empty())
                    && names.insert(&t.name),
                "invalid or duplicate table {}",
                t.name
            );
        }
        let mut seen = std::collections::HashSet::new();
        let mut counts = vec![0u64; m.tables.len()];
        for part in &m.parts {
            ensure!(
                part.rows > 0 && seen.insert(&part.file.path),
                "empty or duplicate part"
            );
            let ext = format!("{:?}", m.format).to_ascii_lowercase();
            ensure!(
                part.file.path.ends_with(&format!(".{ext}")),
                "incorrect part format {}",
                part.file.path
            );
            let total = counts.get_mut(part.table).context("bad table index")?;
            *total = total.checked_add(part.rows).context("invalid row count")?;
        }
        for (table, count) in m.tables.iter().zip(counts) {
            ensure!(count == table.rows, "missing data for {}", table.name);
            table.ddl.verify(&cfg.dir)?;
            table.check_layout(&table.ddl.statement(&cfg.dir)?)?;
            json::validate(table, m.json_mode)?;
        }
        ensure!(
            schema::text_checksum(&m.tables, &m.parts)? == m.text_checksum,
            "text encoding metadata checksum mismatch: {}",
            m.database
        );
        m.create_db.verify(&cfg.dir)?;
        for o in &m.objects {
            o.ddl.verify(&cfg.dir)?;
        }
        for a in &m.auth.statements {
            a.sql.verify(&cfg.dir)?;
        }
        spatial::validate(&m, cfg)?;
        let failed = Mutex::new(None);
        let parts = Mutex::new(m.parts.iter());
        std::thread::scope(|s| {
            for _ in 0..cfg.threads.min(m.parts.len()) {
                s.spawn(|| {
                    let mut buffer = if m.format == Format::Sql {
                        vec![]
                    } else {
                        vec![0; 1024 * 1024]
                    };
                    loop {
                        let Some(p) = parts.lock().unwrap().next() else {
                            break;
                        };
                        let sql_table = (m.format == Format::Sql).then(|| &m.tables[p.table]);
                        if let Err(e) = p.file.verify_with_buffer(&cfg.dir, &mut buffer, sql_table)
                        {
                            worker_error(&e);
                            *failed.lock().unwrap() = Some(e);
                            break;
                        }
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner().unwrap() {
            return Err(e);
        }
        Ok(m)
    }
}

struct HashedFile {
    file: File,
    hash: blake3::Hasher,
}

impl Read for HashedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

impl Artifact {
    pub fn sql(cfg: &Config, path: String, sql: &str) -> Result<Self> {
        if matches!(cfg.command, config::Command::Copy) {
            return Ok(Self {
                path,
                blake3: String::new(),
                inline: Some(sql.trim().trim_end_matches(';').to_owned()),
            });
        }
        Self::write_sql(&cfg.dir, path, sql)
    }
    fn write_sql(root: &Path, path: String, sql: &str) -> Result<Self> {
        let mut w = Output::new(root, path)?;
        writeln!(w, "{};", sql.trim().trim_end_matches(';'))?;
        w.finish()
    }
    pub fn open(&self, root: &Path) -> Result<File> {
        let p = Path::new(&self.path);
        ensure!(
            p.components().all(|c| matches!(c, Component::Normal(_))),
            "invalid artifact path"
        );
        let full = root
            .join(p)
            .canonicalize()
            .with_context(|| self.path.clone())?;
        ensure!(
            full.starts_with(root.canonicalize()?) && full.is_file(),
            "invalid artifact {}",
            self.path
        );
        Ok(File::open(full)?)
    }
    pub fn statement(&self, root: &Path) -> Result<String> {
        if let Some(sql) = &self.inline {
            return Ok(sql.clone());
        }
        let mut s = String::new();
        self.open(root)?.read_to_string(&mut s)?;
        Ok(s.trim_end().trim_end_matches(';').to_owned())
    }
    pub(crate) fn verify(&self, root: &Path) -> Result<()> {
        self.verify_with_buffer(root, &mut [0; 8192], None)
    }
    fn verify_with_buffer(
        &self,
        root: &Path,
        buf: &mut [u8],
        sql_table: Option<&Table>,
    ) -> Result<()> {
        let mut input = HashedFile {
            file: self.open(root)?,
            hash: blake3::Hasher::new(),
        };
        let parsed = if let Some(t) = sql_table {
            let result = data::check_sql(t, &mut input);
            // Corruption must still report the checksum failure even if the
            // SQL reader rejected a truncated statement before reaching EOF.
            if result.is_err() {
                io::copy(&mut input, &mut io::sink())?;
            }
            result
        } else {
            while input.read(buf)? != 0 {}
            Ok(())
        };
        ensure!(
            input.hash.finalize().to_hex().as_str() == self.blake3,
            "checksum mismatch: {}",
            self.path
        );
        parsed.with_context(|| format!("checking SQL part {}", self.path))
    }
}

pub struct Output {
    file: tempfile::NamedTempFile,
    hash: blake3::Hasher,
    path: String,
    target: std::path::PathBuf,
}
impl Output {
    pub fn new(root: &Path, path: String) -> Result<Self> {
        let target = root.join(&path);
        let parent = target.parent().unwrap();
        fs::create_dir_all(parent)?;
        let file = tempfile::NamedTempFile::new_in(parent)?;
        #[cfg(windows)]
        if path.starts_with("auth/") {
            crate::windows::restrict(file.path())?;
        }
        Ok(Self {
            file,
            hash: blake3::Hasher::new(),
            path,
            target,
        })
    }
    pub fn finish(mut self) -> Result<Artifact> {
        self.flush()?;
        self.file.persist_noclobber(&self.target)?;
        Ok(Artifact {
            inline: None,
            path: self.path,
            blake3: self.hash.finalize().to_hex().to_string(),
        })
    }
}
impl Write for Output {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.file.write(b)?;
        self.hash.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checksum_and_no_overwrite() -> Result<()> {
        let d = tempfile::tempdir()?;
        let a = Artifact::write_sql(d.path(), "schema/1.sql".into(), "SELECT 1")?;
        a.verify(d.path())?;
        assert!(Artifact::write_sql(d.path(), a.path.clone(), "SELECT 2").is_err());
        fs::write(d.path().join(&a.path), "bad")?;
        assert!(a.verify(d.path()).is_err());
        Ok(())
    }
}
