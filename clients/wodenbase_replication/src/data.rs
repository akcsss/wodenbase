use super::*;
use config::Format;
use mysql::Value;
use parquet::{
    basic::{Compression, Repetition, Type},
    data_type::{ByteArray, ByteArrayType},
    file::{
        properties::WriterProperties,
        reader::{FileReader, SerializedFileReader},
        writer::SerializedFileWriter,
    },
    record::Field,
    schema::types::Type as Schema,
};
use schema::Table;
use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Write},
    sync::Arc,
};
use storage::{Artifact, Output};

const MAX_BATCH: usize = 1024 * 1024;
// A zero-field Parquet row cannot carry a count. Use the same explicit
// row marker in CSV and Parquet, but no writable values in an INSERT.
const DEFAULT_ROW: &[u8] = b"DEFAULT";
type Values = Vec<Value>;

fn bytes(v: &Value) -> Option<&[u8]> {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(b),
        _ => unreachable!("text protocol"),
    }
}

// A Unicode-backed source can retain two characters which produce the
// same native octets. Keep the original Unicode spelling when decoding
// those octets would change it. A plain HEX field never starts with '!'.
fn text_alias(cs: &str, raw: &[u8], text: &[u8]) -> Result<Option<Vec<u8>>> {
    if matches!(
        cs,
        "ascii" | "ucs2" | "utf16" | "utf16le" | "utf32" | "latin1"
    ) {
        return Ok(None);
    }
    let native = hex::decode(raw).context("malformed native text hex")?;
    if wodenbase_charset::decode_bytes(cs, &native).is_ok_and(|s| s.as_bytes() == text) {
        return Ok(None);
    }
    let value = std::str::from_utf8(text).context("invalid Unicode text")?;
    ensure!(
        wodenbase_charset::encode_string(cs, value)? == native,
        "source text does not reproduce its {cs} bytes"
    );
    let mut field = Vec::with_capacity(2 + raw.len() + text.len() * 2);
    field.push(b'!');
    field.extend_from_slice(raw);
    field.push(b':');
    field.extend_from_slice(hex::encode(text).as_bytes());
    Ok(Some(field))
}

fn alias_value(cs: &str, field: &[u8]) -> Result<Value> {
    let parts = std::str::from_utf8(field)?
        .strip_prefix('!')
        .and_then(|s| s.split_once(':'))
        .context("invalid text alias")?;
    let text = hex::decode(parts.1)?;
    let native = wodenbase_charset::encode_string(cs, std::str::from_utf8(&text)?)?;
    ensure!(
        native == hex::decode(parts.0)?,
        "native bytes do not match Unicode text alias"
    );
    Ok(Value::Bytes(text))
}

// Hash the length-encoded row before the network buffer is released. Addition
// modulo 2^128 is order independent but retains duplicate multiplicity.
pub struct Decoder {
    typed_json: bool,
    live: bool,
    encoded_text: bool,
    pub unicode_source: bool,
    pub text_aliases: bool,
    pub quoted: bool,
    spatial: Vec<bool>,
    pub srids: spatial::Ids,
    canonical: Vec<u8>,
}
impl Decoder {
    pub fn new(t: &Table) -> Self {
        Self {
            live: false,
            quoted: false,
            spatial: if t.read_columns().any(schema::Column::spatial) {
                t.read_columns().map(schema::Column::spatial).collect()
            } else {
                vec![]
            },
            srids: Default::default(),
            unicode_source: false,
            text_aliases: false,
            encoded_text: t.has_encoded_text(),
            typed_json: !t.json_paths.is_empty(),
            canonical: vec![],
        }
    }
    pub fn live(t: &Table) -> Self {
        Self {
            live: true,
            ..Self::new(t)
        }
    }
    // This is the exact payload used by consume for the row digest. JSON
    // projections can contain auxiliary scalar type fields on the wire.
    pub fn canonical_row<'a>(&'a self, packet: &'a [u8]) -> &'a [u8] {
        if self.typed_json {
            &self.canonical
        } else {
            packet
        }
    }

    pub fn consume(
        &mut self,
        packet: &[u8],
        t: &Table,
        mut writer: Option<&mut Writer>,
    ) -> Result<u128> {
        use mysql_common::io::{BufMutExt, ParseBuf};
        if !self.typed_json
            && !self.encoded_text
            && self.spatial.is_empty()
            && t.generated.is_empty()
        {
            if let Some(Writer::Local(block)) = &mut writer {
                if csv_scan::plain_row(block, packet, t.columns.len()) {
                    return Ok(xxhash_rust::xxh3::xxh3_128(packet));
                }
            }
            if let Some(Writer::Csv(w, block)) = &mut writer {
                if csv_scan::plain_row(block, packet, t.columns.len()) {
                    if block.len() >= MAX_BATCH {
                        w.write_all(block)?;
                        block.clear();
                    }
                    return Ok(xxhash_rust::xxh3::xxh3_128(packet));
                }
            }
        }
        if self.typed_json || self.encoded_text || writer.is_some() || !t.generated.is_empty() {
            self.canonical.clear();
            let mut buf = ParseBuf(packet);
            let mut values = vec![];

            let mut next = || -> Result<Option<&[u8]>> {
                match buf.0.first() {
                    Some(0xfb) => {
                        buf.eat_u8();
                        Ok(None)
                    }
                    Some(0xff) | None => bail!("missing or invalid field"),
                    _ => Ok(Some(
                        buf.checked_eat_lenenc_str().context("truncated text row")?,
                    )),
                }
            };
            for (i, col) in t.read_columns().enumerate() {
                let raw = next().with_context(|| format!("reading {}", col.name))?;
                if writer.is_some() && self.spatial.get(i) == Some(&true) {
                    if let Some(bytes) = raw {
                        self.srids.insert(geometry(bytes)?.0);
                    }
                }
                let encoded;
                let value = if self.typed_json && col.json() {
                    let paths = t.json_paths.get(&col.name);
                    encoded = json::encode(raw, paths, self.live, &mut next)
                        .with_context(|| format!("reading JSON {}.{}", t.name, col.name))?;
                    encoded.as_deref()
                } else {
                    raw
                };
                if self.typed_json {
                    match value {
                        Some(b) => self.canonical.put_lenenc_str(b),
                        None => self.canonical.push(0xfb),
                    }
                }
                let mut alias = None;
                if col.encoded_text() {
                    let text = next().with_context(|| {
                        format!("reading decoded text for {}.{}", t.name, col.name)
                    })?;
                    ensure!(
                        raw.is_none() == text.is_none(),
                        "inconsistent text NULL in {}.{}",
                        t.name,
                        col.name
                    );
                    if self.unicode_source && writer.is_some() && i < t.columns.len() {
                        if let (Some(cs), Some(b), Some(text)) = (&col.charset, raw, text) {
                            alias = text_alias(cs, b, text)?;
                            self.text_aliases |= alias.is_some();
                        }
                    }
                    // Non-JSON digests already cover both fields in the
                    // complete wire packet. File encoding never changes the digest.
                    if self.typed_json {
                        match text {
                            Some(b) => self.canonical.put_lenenc_str(b),
                            None => self.canonical.push(0xfb),
                        }
                    }
                }
                if i >= t.columns.len() {
                    continue;
                }
                let value = alias.as_deref().or(value);
                match &mut writer {
                    Some(Writer::Local(block)) => {
                        if i != 0 {
                            block.push(b',');
                        }
                        local_field(block, value);
                    }
                    Some(Writer::Csv(_, line)) => {
                        if i != 0 {
                            line.push(b',')
                        }
                        self.quoted |= csv_field(line, value)
                    }
                    Some(_) => values.push(value.map_or(Value::NULL, |b| Value::Bytes(b.to_vec()))),
                    None => (),
                }
            }
            ensure!(buf.0.is_empty(), "unexpected extra fields for {}", t.name);
            match writer {
                Some(Writer::Csv(w, line)) => {
                    if t.columns.is_empty() {
                        line.extend_from_slice(DEFAULT_ROW);
                    }
                    line.push(b'\n');
                    if line.len() >= MAX_BATCH {
                        w.write_all(line)?;
                        line.clear();
                    }
                }
                Some(Writer::Local(block)) => block.push(b'\n'),
                Some(w) => w.push(t, values)?,
                None => (),
            }
        }
        Ok(xxhash_rust::xxh3::xxh3_128(self.canonical_row(packet)))
    }
}

// Direct LOAD uses no enclosure. A literal NULL and an empty string
// remain text, while only the unescaped marker represents SQL NULL.
fn local_field(out: &mut Vec<u8>, field: Option<&[u8]>) {
    let Some(bytes) = field else {
        out.extend_from_slice(br"\N");
        return;
    };
    if !csv_scan::special(bytes) {
        out.extend_from_slice(bytes);
        return;
    }
    for &b in bytes {
        match b {
            b'\n' => out.extend_from_slice(br"\n"),
            b'\r' => out.extend_from_slice(br"\r"),
            0 => out.extend_from_slice(br"\0"),
            b'\\' | b',' => {
                out.push(b'\\');
                out.push(b);
            }
            _ => out.push(b),
        }
    }
}

fn csv_field(out: &mut Vec<u8>, v: Option<&[u8]>) -> bool {
    let Some(b) = v else {
        out.extend_from_slice(br"\N");
        return false;
    };
    if !b.is_empty() && b != b"NULL" {
        if !csv_scan::special(b) {
            out.extend_from_slice(b);
            return false;
        }
        // Commas need enclosing quotes but no changes to the payload.
        if memchr::memchr3(b'\n', b'\r', 0, b).is_none()
            && memchr::memchr2(b'\\', b'"', b).is_none()
        {
            out.push(b'"');
            out.extend_from_slice(b);
            out.push(b'"');
            return true;
        }
    }
    out.push(b'"');
    for &ch in b {
        match ch {
            b'\n' => out.extend_from_slice(br"\n"),
            b'\r' => out.extend_from_slice(br"\r"),
            0 => out.extend_from_slice(br"\0"),
            b'\\' | b'"' => {
                out.push(b'\\');
                out.push(ch)
            }
            _ => out.push(ch),
        }
    }
    out.push(b'"');
    true
}

fn csv_parse(mut line: &[u8]) -> Result<Values> {
    let mut values = vec![];
    loop {
        if let Some(rest) = line.strip_prefix(br"\N") {
            values.push(Value::NULL);
            line = rest
        } else if !line.starts_with(b"\"") {
            let end = memchr::memchr2(b',', b'\n', line).context("truncated CSV")?;
            values.push(Value::Bytes(line[..end].to_vec()));
            line = &line[end..];
        } else {
            line = line.strip_prefix(b"\"").context("expected quoted field")?;
            let mut out = vec![];
            loop {
                let (&b, rest) = line.split_first().context("unclosed CSV field")?;
                line = rest;
                match b {
                    b'"' => break,
                    b'\\' => {
                        let (&ch, rest) = line.split_first().context("truncated escape")?;
                        line = rest;
                        out.push(match ch {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b'0' => 0,
                            b'"' | b'\\' => ch,
                            _ => bail!("invalid CSV escape"),
                        })
                    }
                    _ => out.push(b),
                }
            }
            values.push(Value::Bytes(out));
        }
        if line == b"\n" {
            return Ok(values);
        }
        line = line.strip_prefix(b",").context("expected CSV delimiter")?;
    }
}

fn geometry(raw: &[u8]) -> Result<(u32, &[u8])> {
    let colon = memchr::memchr(b':', raw).context("missing geometry SRID")?;
    let srid = std::str::from_utf8(&raw[..colon])?.parse::<u32>()?;
    Ok((srid, &raw[colon + 1..]))
}

fn write_cell(
    sql: &mut String,
    col: &schema::Column,
    v: &Value,
    spatial: bool,
    domains: bool,
    expressions: &mut std::slice::Iter<'_, String>,
) -> Result<()> {
    if domains && domain::numeric(col) && *v != Value::NULL {
        let raw = std::str::from_utf8(bytes(v).context("missing numeric domain value")?)?;
        let n = raw
            .parse::<u64>()
            .context("invalid ENUM ordinal or SET mask")?;
        ensure!(
            raw == n.to_string() && (!domain::is_enum(col) || n <= 65535),
            "invalid numeric domain for {}",
            col.name
        );
        sql.push_str(raw);
    } else if col.json() && bytes(v).is_some_and(|b| b.starts_with(b"!")) {
        sql.push_str(expressions.next().context("missing JSON expression")?);
    } else if spatial && *v != Value::NULL {
        let raw = bytes(v).context("expected geometry bytes")?;
        let (srid, wkb) = geometry(raw)?;
        ensure!(
            wkb.len() >= 10 && wkb.len().is_multiple_of(2) && wkb.iter().all(u8::is_ascii_hexdigit),
            "invalid WKB hex for {}",
            col.name
        );
        sql.push_str("ST_GeomFromWKB(UNHEX('");
        sql.push_str(std::str::from_utf8(wkb)?);
        sql.push_str("'),");
        sql.push_str(&srid.to_string());
        sql.push(')');
    } else if col.encoded_text() && bytes(v).is_some_and(|v| v.starts_with(b"!")) {
        let cs = col.charset.as_deref().context("missing alias charset")?;
        sql.push_str(&alias_value(cs, bytes(v).context("invalid alias")?)?.as_sql(false));
    } else if col.hex_input() && *v != Value::NULL {
        sql.push_str("UNHEX(");
        sql.push_str(&v.as_sql(false));
        sql.push(')');
    } else {
        sql.push_str(&v.as_sql(false))
    }
    Ok(())
}

pub(crate) fn repair_insert(c: &mut Conn, t: &Table, rows: &[(Vec<Value>, u64)]) -> Result<u64> {
    with_inserts(c, t, |mut emit| {
        let mut batch = Inserts::new(t);
        for (values, count) in rows {
            for _ in 0..*count {
                batch.add(t, values, &mut emit)?;
            }
        }
        batch.flush(emit)
    })
}

// Reuse the dump/insert value codec, including WKB and typed JSON. Explicit
// assignments also preserve ON UPDATE timestamps when another column changes.
pub(crate) fn repair_update(
    c: &mut Conn,
    t: &Table,
    key: &[usize],
    values: &[Value],
    predicate: &str,
    changed: impl Fn(&str) -> bool,
) -> Result<Option<String>> {
    ensure!(
        values.len() == t.columns.len() && !key.is_empty() && !predicate.is_empty(),
        "invalid update layout"
    );
    let mut helpers = Vec::new();
    let mut fields = vec![];
    for (i, (col, v)) in t.columns.iter().zip(values).enumerate() {
        let preserve_time = col.base_type().eq_ignore_ascii_case("timestamp")
            || col.base_type().eq_ignore_ascii_case("datetime");
        if key.contains(&i) || (!preserve_time && !changed(&col.name)) {
            continue;
        }
        let mut field = format!("{}=", ident(&col.name));
        let mut expressions = vec![];
        if col.json() {
            if let Some(raw) = bytes(v).filter(|b| b.starts_with(b"!")) {
                expressions.push(json::expression(raw, i, t, &mut helpers)?);
            }
        }
        write_cell(
            &mut field,
            col,
            v,
            col.spatial(),
            true,
            &mut expressions.iter(),
        )?;
        fields.push(field);
    }
    ensure!(!fields.is_empty(), "no writable columns to repair");
    let sql = format!(
        "UPDATE {} SET {} WHERE {predicate}",
        ident(&t.name),
        fields.join(",")
    );
    if helpers.is_empty() {
        return Ok(Some(sql));
    }
    let count = with_inserts(c, t, |mut emit| {
        for helper in &helpers {
            helper.setup(&mut emit)?;
        }
        emit(&sql)?;
        for helper in helpers {
            emit(&helper.drop_sql())?;
        }
        Ok(())
    })?;
    ensure!(count == 1, "update count mismatch on {}", t.name);
    Ok(None)
}

pub(crate) struct Inserts {
    prefix: String,
    spatial: Vec<bool>,
    domains: bool,
    sql: String,
    count: usize,
}
impl Inserts {
    fn new(t: &Table) -> Self {
        Self {
            domains: t.has_domains(),
            spatial: t.columns.iter().map(|column| column.spatial()).collect(),
            prefix: format!("INSERT INTO {} ({}) VALUES ", ident(&t.name), t.names()),
            sql: String::new(),
            count: 0,
        }
    }
    fn add(
        &mut self,
        t: &Table,
        values: &[Value],
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let zero = self.domains
            && t.columns
                .iter()
                .zip(values)
                .any(|(col, v)| domain::is_enum(col) && bytes(v) == Some(b"0"));
        let mut helpers = vec![];
        let mut expressions = vec![];
        if !t.json_paths.is_empty() {
            for (i, (col, value)) in t.columns.iter().zip(values).enumerate() {
                if col.json() {
                    if let Some(raw) = bytes(value).filter(|b| b.starts_with(b"!")) {
                        expressions.push(json::expression(raw, i, t, &mut helpers)?);
                    }
                }
            }
        }
        if zero || !helpers.is_empty() {
            self.flush(&mut emit)?;
        }
        self.push(t, values, &expressions)?;
        for helper in &helpers {
            helper.setup(&mut emit)?;
        }
        if zero {
            self.sql.insert_str("INSERT".len(), " IGNORE");
        }
        if zero || !helpers.is_empty() || self.full() {
            self.flush(&mut emit)?;
        }
        for helper in &helpers {
            emit(&helper.drop_sql())?;
        }
        Ok(())
    }

    fn file_row(
        &mut self,
        t: &Table,
        values: &[Value],
        emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        if t.columns.is_empty() {
            ensure!(
                values.len() == 1 && bytes(&values[0]) == Some(DEFAULT_ROW),
                "invalid generated-only row marker"
            );
            self.add(t, &[], emit)
        } else {
            self.add(t, values, emit)
        }
    }

    fn push(&mut self, t: &Table, values: &[Value], expressions: &[String]) -> Result<()> {
        let mut expressions = expressions.iter();
        ensure!(values.len() == t.columns.len(), "wrong column count");
        if self.count == 0 {
            self.sql.push_str(&self.prefix)
        } else {
            self.sql.push(',')
        }
        self.sql.push('(');
        for (i, (col, v)) in t.columns.iter().zip(values).enumerate() {
            if i != 0 {
                self.sql.push(',')
            }
            write_cell(
                &mut self.sql,
                col,
                v,
                self.spatial[i],
                self.domains,
                &mut expressions,
            )?;
        }
        self.sql.push(')');
        self.count += 1;
        Ok(())
    }
    fn full(&self) -> bool {
        self.count >= 1000 || self.sql.len() >= MAX_BATCH
    }
    fn flush(&mut self, mut f: impl FnMut(&str) -> Result<()>) -> Result<()> {
        if self.count > 0 {
            f(&self.sql)?;
            self.sql.clear();
            self.count = 0;
        }
        Ok(())
    }
}

pub(crate) struct Parquet {
    file: SerializedFileWriter<Output>,
    rows: Vec<Values>,
    size: usize,
}
impl Parquet {
    fn new(file: Output, t: &Table) -> Result<Self> {
        let fields = t
            .columns
            .iter()
            .map(|col| col.name.as_str())
            .chain(t.columns.is_empty().then_some("__wr_default"))
            .map(|name| {
                Schema::primitive_type_builder(name, Type::BYTE_ARRAY)
                    .with_repetition(Repetition::OPTIONAL)
                    .build()
                    .map(Arc::new)
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let schema = Schema::group_type_builder("row")
            .with_fields(fields)
            .build()?;
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .build();
        Ok(Self {
            file: SerializedFileWriter::new(file, Arc::new(schema), Arc::new(props))?,
            rows: vec![],
            size: 0,
        })
    }
    fn group(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let mut group = self.file.next_row_group()?;
        for i in 0..self.rows[0].len() {
            let mut col = group.next_column()?.context("missing Parquet column")?;
            let mut data = Vec::with_capacity(self.rows.len());
            let mut levels = Vec::with_capacity(self.rows.len());
            for row in &mut self.rows {
                if let Value::Bytes(b) = std::mem::replace(&mut row[i], Value::NULL) {
                    data.push(ByteArray::from(b));
                    levels.push(1)
                } else {
                    levels.push(0)
                }
            }
            col.typed::<ByteArrayType>()
                .write_batch(&data, Some(&levels), None)?;
            col.close()?;
        }
        group.close()?;
        self.rows.clear();
        self.size = 0;
        Ok(())
    }
}

pub enum Writer {
    Local(Vec<u8>),
    Row(Values),
    Csv(Output, Vec<u8>),
    Sql(BufWriter<Output>, Box<Inserts>),
    Parquet(Box<Parquet>),
}
impl Writer {
    pub fn new(cfg: &Config, t: &Table, path: String) -> Result<Self> {
        let out = Output::new(&cfg.dir, path)?;
        Ok(match cfg.format {
            Format::Csv => Self::Csv(out, Vec::with_capacity(MAX_BATCH + 4096)),
            Format::Sql => Self::Sql(BufWriter::new(out), Box::new(Inserts::new(t))),
            Format::Parquet => Self::Parquet(Box::new(Parquet::new(out, t)?)),
        })
    }
    pub fn push(&mut self, t: &Table, values: Values) -> Result<()> {
        match self {
            Self::Csv(..) | Self::Local(..) => unreachable!("CSV consumes borrowed fields"),
            Self::Row(row) => *row = values,
            Self::Sql(w, b) => {
                b.add(t, &values, |sql| Ok(writeln!(w, "{sql};")?))?;
            }
            Self::Parquet(p) => {
                let values = if t.columns.is_empty() {
                    vec![Value::Bytes(DEFAULT_ROW.to_vec())]
                } else {
                    values
                };
                p.size += values
                    .iter()
                    .map(|v| bytes(v).map_or(0, <[u8]>::len) + 32)
                    .sum::<usize>();
                p.rows.push(values);
                if p.rows.len() >= 16384 || p.size >= 8 * MAX_BATCH {
                    p.group()?
                }
            }
        }
        Ok(())
    }
    pub fn finish(self) -> Result<Artifact> {
        let out = match self {
            Self::Local(..) | Self::Row(..) => bail!("direct streams have no file"),
            Self::Csv(mut w, b) => {
                w.write_all(&b)?;
                w
            }
            Self::Sql(mut w, mut b) => {
                b.flush(|sql| Ok(writeln!(w, "{sql};")?))?;
                w.into_inner().map_err(|e| e.into_error())?
            }
            Self::Parquet(mut p) => {
                p.group()?;
                p.file.into_inner()?
            }
        };
        out.finish()
    }
}

// The v3 writer escapes LF in values but keeps quoted identifiers verbatim.
// Match the exact generated header, including embedded ";\n" and doubled
// backticks, before looking for the end of the single-line VALUES payload.
fn read_sql(
    t: &Table,
    source: &str,
    mut reader: impl BufRead,
    mut emit: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let columns = t.names();
    let header = format!("INSERT INTO {} ({columns}) VALUES ", ident(source));
    let ignore = t
        .has_domains()
        .then(|| format!("INSERT IGNORE INTO {} ({columns}) VALUES ", ident(source)));
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if !t.json_paths.is_empty()
            && line
                .strip_suffix(";\n")
                .is_some_and(|s| json::helper_sql(s).is_some())
        {
            emit(&line[..line.len() - 2])?;
            line.clear();
            continue;
        }
        let (op, prefix) = if line.starts_with("INSERT IGNORE ") {
            (
                "INSERT IGNORE",
                ignore.as_deref().context("unexpected INSERT IGNORE")?,
            )
        } else {
            ("INSERT", header.as_str())
        };
        let mut checked = 0;
        while line.len() < prefix.len()
            && prefix.as_bytes()[checked..].starts_with(&line.as_bytes()[checked..])
        {
            checked = line.len();
            ensure!(
                reader.read_line(&mut line)? > 0,
                "unterminated INSERT header"
            );
        }
        let sql = line.strip_suffix(";\n").context("unterminated INSERT")?;
        let values = sql
            .strip_prefix(prefix)
            .with_context(|| format!("invalid SQL header for {source}"))?;
        ensure!(
            values.starts_with('(') && values.ends_with(')'),
            "invalid SQL values for {source}"
        );
        if source == t.name {
            emit(sql)?;
        } else {
            emit(&format!(
                "{op} INTO {} ({columns}) VALUES {values}",
                ident(&t.name)
            ))?;
        }
        line.clear();
    }
    Ok(())
}

// Check the same statement boundaries and helper ordering before any DDL.
pub fn check_sql(t: &Table, file: impl std::io::Read) -> Result<()> {
    let mut helpers = json::Helpers::default();
    let mut has_insert = false;
    read_sql(
        t,
        &t.name,
        BufReader::with_capacity(MAX_BATCH, file),
        |sql| {
            if let Some((id, action)) = json::helper_sql(sql) {
                helpers.step(id, action)?;
            } else {
                has_insert = true;
            }
            Ok(())
        },
    )?;
    helpers.finish()?;
    ensure!(has_insert, "SQL part contains no data statements");
    Ok(())
}

pub fn insert_file(c: &mut Conn, t: &Table, format: Format, file: File) -> Result<u64> {
    insert_file_named(c, t, format, file, t.file_name())
}

// During a preflight, only replace the exact generated INSERT header.
// Never replace occurrences of the source name in column values.
pub fn insert_file_named(
    c: &mut Conn,
    t: &Table,
    format: Format,
    file: File,
    source: &str,
) -> Result<u64> {
    with_inserts(c, t, |mut insert| {
        if format == Format::Sql {
            return read_sql(t, source, BufReader::with_capacity(MAX_BATCH, file), insert);
        }
        let mut batch = Inserts::new(t);
        if format == Format::Parquet {
            let reader = SerializedFileReader::new(file)?;
            for row in reader.get_row_iter(None)? {
                let values = row?
                    .into_columns()
                    .into_iter()
                    .map(|(_, field)| match field {
                        Field::Null => Ok(Value::NULL),
                        Field::Bytes(b) => Ok(Value::Bytes(b.data().to_vec())),
                        _ => bail!("unexpected Parquet physical type"),
                    })
                    .collect::<Result<Vec<_>>>()?;
                batch.file_row(t, &values, &mut insert)?;
            }
        } else {
            let mut reader = BufReader::with_capacity(MAX_BATCH, file);
            let mut line = vec![];
            while reader.read_until(b'\n', &mut line)? > 0 {
                batch.file_row(t, &csv_parse(&line)?, &mut insert)?;
                line.clear();
            }
        }
        batch.flush(&mut insert)?;
        Ok(())
    })
}

pub fn insert_stream(
    c: &mut Conn,
    t: &Table,
    source: &mut Conn,
    query: &str,
    progress: &mut copy::Progress<'_>,
    failed: &AtomicBool,
) -> Result<(u64, u128)> {
    let mut decoder = Decoder::new(t);
    let mut writer = Writer::Row(Vec::new());
    let mut result = source.query_iter(query)?;
    result.enable_result_metadata();
    let mut next = |writer: &mut Writer| -> Result<Option<(u128, u64)>> {
        match result.next_text_packet(|packet| {
            decoder
                .consume(packet, t, Some(writer))
                .map(|hash| (hash, packet.len() as u64))
        }) {
            Some(row) => Ok(Some(row?.inspect_err(|_| result.abort())?)),
            None => {
                ensure!(
                    result.completed_result().is_some_and(|r| r.warnings() == 0),
                    "incomplete result or warnings while reading {}",
                    t.name
                );
                Ok(None)
            }
        }
    };
    let mut digest = 0u128;
    let mut pending = next(&mut writer)?;
    let mut statement = Inserts::new(t);
    while pending.is_some() {
        if let Err(err) = c.query_drop("START TRANSACTION") {
            result.abort();
            return Err(err.into());
        }
        let mut batch = copy::Batch::default();
        let write = with_inserts(c, t, |mut insert| {
            while let Some((hash, size)) = pending {
                // Keep a row that would cross the byte limit for the next transaction.
                if !batch.push(progress.limits, size) {
                    break;
                }
                let Writer::Row(values) = &writer else {
                    unreachable!()
                };
                statement.add(t, values, &mut insert)?;
                digest = digest.wrapping_add(hash);
                if batch.full(progress.limits) {
                    pending = None;
                    break;
                }
                pending = next(&mut writer)?;
            }
            statement.flush(insert)
        })
        .and_then(|loaded| {
            ensure!(
                loaded == batch.rows,
                "expected {} rows, inserted {loaded}",
                batch.rows
            );
            Ok(())
        });
        if let Err(err) = write {
            failed.store(true, Ordering::Release);
            result.abort();
            return Err(rollback_after_error(
                c,
                err.context(format!("copying {}", progress.table)),
            ));
        }
        // Losing the COMMIT response does not mean the batch rolled back.
        if let Err(err) = c.query_drop("COMMIT") {
            result.abort();
            return Err(err).context("commit outcome unknown");
        }
        progress.committed(batch);
        if batch.full(progress.limits) {
            pending = next(&mut writer)?;
        }
    }
    Ok((progress.rows, digest))
}

fn with_inserts(
    c: &mut Conn,
    t: &Table,
    write: impl FnOnce(&mut dyn FnMut(&str) -> Result<()>) -> Result<()>,
) -> Result<u64> {
    let mut total = 0;
    let mut helpers = json::Helpers::default();
    let mut insert = |sql: &str| -> Result<()> {
        if !t.json_paths.is_empty() {
            if let Some((id, action)) = json::helper_sql(sql) {
                helpers.step(id, action)?;
                checked(c, sql)?;
                return Ok(());
            }
        }
        total += if sql.starts_with("INSERT IGNORE ") {
            domain::insert_zero(c, t, sql)?
        } else {
            checked(c, sql)?
        };
        Ok(())
    };
    write(&mut insert)?;
    helpers.finish()?;
    Ok(total)
}

#[test]
fn alternate_spelling_matches_original_octets() -> Result<()> {
    assert!(text_alias("sjis", b"8160", "〜".as_bytes())?.is_none());
    let tagged = text_alias("sjis", b"8160", "～".as_bytes())?.unwrap();
    assert_eq!(tagged, b"!8160:efbd9e");
    assert_eq!(alias_value("sjis", &tagged)?, Value::from("～"));
    assert!(alias_value("sjis", b"!8161:efbd9e").is_err());
    assert!(alias_value("sjis", b"!8160:ff").is_err());
    Ok(())
}

#[test]
fn csv_roundtrip() {
    let v = vec![
        Value::NULL,
        Value::Bytes(vec![]),
        Value::from(r"\N"),
        Value::from("a,\"\n\\\r\0字"),
        Value::from("NULL"),
    ];
    let mut out = vec![];
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            out.push(b',')
        }
        csv_field(&mut out, bytes(x));
    }
    out.push(b'\n');
    assert_eq!(csv_parse(&out).unwrap(), v);
    assert!(csv_parse(b"\"unfinished").is_err())
}

#[test]
fn malformed_packets_do_not_create_empty_fields() {
    let t = Table {
        json_paths: Default::default(),
        json_checksum: None,
        source_name: None,
        name: "t".into(),
        ddl: Artifact {
            path: String::new(),
            blake3: String::new(),
            inline: None,
        },
        columns: vec![schema::Column {
            name: "j".into(),
            sql_type: "json".into(),
            binary: false,
            charset: None,
        }],
        generated: vec![],
        split_key: None,
        parents: vec![],
        rows: 0,
        indexes: vec![],
    };
    let mut decoder = Decoder::new(&t);
    for packet in [b"".as_slice(), &[0xff], &[0xfd, 0], &[0xfb, 1], &[3, b'1']] {
        assert!(decoder
            .consume(packet, &t, Some(&mut Writer::Local(Vec::new())))
            .is_err());
    }
    assert_ne!(
        decoder.consume(&[0xfb], &t, None).unwrap(),
        decoder.consume(b"\x04null", &t, None).unwrap()
    );
}

#[cfg(test)]
mod generated_tests {
    use super::*;
    fn fixture(writable: bool) -> Table {
        let col = |name: &str, ty: &str| schema::Column {
            name: name.into(),
            sql_type: ty.into(),
            binary: false,
            charset: None,
        };
        Table {
            json_paths: Default::default(),
            json_checksum: None,
            source_name: None,
            name: "t".into(),
            ddl: Artifact {
                path: String::new(),
                blake3: String::new(),
                inline: None,
            },
            columns: if writable {
                vec![col("a", "int")]
            } else {
                vec![]
            },
            generated: vec![schema::Generated {
                ordinal: if writable { 2 } else { 1 },
                column: col("g", "json"),
            }],
            split_key: None,
            parents: vec![],
            rows: 0,
            indexes: vec![],
        }
    }

    #[test]
    fn sql_headers_follow_the_writer_across_identifier_newlines() -> Result<()> {
        let mut t = fixture(true);
        t.columns[0].name = "a`;\nb".into();
        t.columns[0].sql_type = "enum('x','y')".into();
        let source = "Old\nTable";
        let input = "INSERT INTO `Old\nTable` (`a``;\nb`) VALUES (1);\nINSERT IGNORE INTO `Old\nTable` (`a``;\nb`) VALUES (0);\n";
        let mut statements = Vec::new();
        read_sql(
            &t,
            source,
            BufReader::with_capacity(3, input.as_bytes()),
            |sql| {
                statements.push(sql.to_owned());
                Ok(())
            },
        )?;
        assert_eq!(
            statements,
            [
                "INSERT INTO `t` (`a``;\nb`) VALUES (1)",
                "INSERT IGNORE INTO `t` (`a``;\nb`) VALUES (0)",
            ]
        );
        for bad in [
            "INSERT INTO `Old\n",
            "INSERT INTO `Old\nTable` (`a``;\nc`) VALUES (1);\n",
            "INSERT IGNORE INTO `wrong` (`a``;\nb`) VALUES (0);\n",
            "INSERT INTO `Old\nTable` (`a``;\nb`) VALUES (1)",
        ] {
            assert!(read_sql(&t, source, bad.as_bytes(), |_| panic!(
                "unexpected statement"
            ))
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn encoded_text_hash_checks_bytes_and_spelling_with_and_without_json() -> Result<()> {
        let mut t = fixture(true);
        t.columns[0].sql_type = "varchar(20)".into();
        t.columns[0].charset = Some("cp932".into());
        for json in [true, false] {
            if !json {
                t.generated.clear();
            }
            let mut d = Decoder::new(&t);
            let hash = |decoder: &mut Decoder, fields: &[u8]| {
                let mut row = fields.to_vec();
                if json {
                    row.extend_from_slice(b"\x02[]");
                }
                decoder.consume(&row, &t, None)
            };
            let reference = hash(&mut d, b"\x04EEEF\x03\xe2\x85\xb0")?;
            assert_ne!(reference, hash(&mut d, b"\x04FA40\x03\xe2\x85\xb0")?);
            assert_ne!(reference, hash(&mut d, b"\x04EEEF\x03\xe2\x85\xb1")?);
            assert_ne!(hash(&mut d, b"\xfb\xfb")?, hash(&mut d, b"\x00\x00")?);
            assert!(hash(&mut d, b"\xfb\x00").is_err());
            assert!(hash(&mut d, b"\x04EEEF").is_err());
        }
        Ok(())
    }

    #[test]
    fn generated_json_is_in_the_row_digest_but_not_the_insert() -> Result<()> {
        let mut t = fixture(true);
        let mut text = Decoder::new(&t);
        let packet = b"\x011\x05[ 1 ]";
        text.consume(packet, &t, None)?;
        assert_eq!(text.canonical_row(packet), packet);
        t.json_paths
            .insert("g".into(), json::Projection::Fixed(vec![]));
        let mut d = Decoder::new(&t);
        assert_eq!(t.names(), "`a`");
        assert_eq!(t.select("db"), "SELECT `a`,`g` FROM `db`.`t`");
        let h = d.consume(b"\x011\x03[1]", &t, None)?;
        assert_eq!(h, d.consume(b"\x011\x05[ 1 ]", &t, None)?);
        assert_ne!(h, d.consume(b"\x011\x03[2]", &t, None)?);
        assert_ne!(h, d.consume(b"\x011\xfb", &t, None)?);
        assert!(d.consume(b"\x011", &t, None).is_err());
        Ok(())
    }

    #[test]
    fn generated_only_rows_have_no_insert_parameters() -> Result<()> {
        let t = fixture(false);
        let mut batch = Inserts::new(&t);
        for _ in 0..3 {
            batch.file_row(&t, &[Value::from("DEFAULT")], |_| unreachable!())?;
        }
        assert_eq!(batch.sql, "INSERT INTO `t` () VALUES (),(),()");
        assert!(batch
            .file_row(&t, &[Value::from("42")], |_| unreachable!())
            .is_err());
        assert!(batch
            .file_row(&t, &[Value::NULL], |_| unreachable!())
            .is_err());
        Ok(())
    }

    #[test]
    fn layout_checks_the_original_column_order() -> Result<()> {
        let mut t = fixture(true);
        let sql =
            "CREATE TABLE `t` (`a` int, `g` json GENERATED ALWAYS AS (json_array(`a`)) VIRTUAL)";
        t.check_layout(sql)?;
        t.generated[0].ordinal = 1;
        assert!(t.check_layout(sql).is_err());
        t.generated.clear();
        assert!(t.check_layout(sql).is_err());
        Ok(())
    }
}
