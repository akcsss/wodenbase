//! Tokenize server-generated SHOW CREATE statements. Quoted strings and
//! identifiers are single tokens, even if they contain SQL-looking text.
use super::*;

fn quoted_end(b: &[u8], mut i: usize, escapes: bool) -> Result<usize> {
    let quote = b[i];
    i += 1;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c == quote {
            if b.get(i) != Some(&quote) {
                return Ok(i);
            }
            i += 1;
        } else if escapes && c == b'\\' && quote != 96 {
            i += 1;
        }
    }
    bail!("unterminated quote in SHOW CREATE")
}

pub fn tokens(sql: &str, escapes: bool) -> Result<Vec<&str>> {
    let b = sql.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let start = i;
        match b[i] {
            c if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            39 | 34 | 96 => i = quoted_end(b, i, escapes)?,
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let n = sql[i + 2..]
                    .find("*/")
                    .context("unterminated SQL comment")?;
                i += n + 4;
                // Executable comments and optimizer hints affect semantics.
                if !matches!(b[start + 2], b'!' | b'+') {
                    continue;
                }
            }
            b'#' | b'-'
                if b[i] == b'#'
                    || (b.get(i + 1) == Some(&b'-')
                        && b.get(i + 2).is_some_and(u8::is_ascii_whitespace)) =>
            {
                i += sql[i..].find('\n').unwrap_or(b.len() - i);
                continue;
            }
            c if word(c) => {
                i += 1;
                while i < b.len() && word(b[i]) {
                    i += 1;
                }
            }
            _ => i += 1,
        }
        out.push(&sql[start..i]);
    }
    Ok(out)
}

pub fn string_literal(token: &str, ansi: bool, escapes: bool) -> Option<String> {
    let quote = token.chars().next()?;
    if !(quote == '\'' || quote == '"' && !ansi) || token.len() < 2 {
        return None;
    }
    let raw = token.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut chars = raw.chars();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            if chars.next()? != quote {
                return None;
            }
            value.push(quote);
        } else if c == '\\' && escapes {
            match chars.next()? {
                '0' => value.push('\0'),
                'b' => value.push('\x08'),
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                'Z' => value.push('\x1a'),
                v @ ('_' | '%') => {
                    value.push('\\');
                    value.push(v);
                }
                v => value.push(v),
            }
        } else {
            value.push(c);
        }
    }
    Some(value)
}

fn word(c: u8) -> bool {
    !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$')
}

pub fn identifier(token: &str) -> Result<String> {
    if let Some(t) = token
        .strip_prefix(char::from(96))
        .and_then(|s| s.strip_suffix(char::from(96)))
    {
        return Ok(t.replace("\x60\x60", "\x60"));
    }
    ensure!(
        !token.is_empty() && token.bytes().all(word),
        "expected identifier"
    );
    Ok(token.to_owned())
}

// Split at the outer table's commas only. Parentheses in index expressions,
// enum values, generated columns and CHECKs do not delimit clauses.
pub fn clauses<'a>(sql: &[&'a str]) -> Result<Vec<Vec<&'a str>>> {
    let mut result = vec![];
    let mut start = sql
        .iter()
        .position(|&t| t == "(")
        .context("missing table body")?
        + 1;
    let mut level = 0usize;
    for (i, &token) in sql.iter().enumerate().skip(start) {
        match token {
            "(" => level += 1,
            "," | ")" if level == 0 => {
                result.push(sql[start..i].to_vec());
                if token == ")" {
                    return Ok(result);
                }
                start = i + 1;
            }
            ")" => level -= 1,
            _ => (),
        }
    }
    bail!("unterminated table body")
}

// Quotes around generated identifiers and whitespace between tokens differ
// between engines. Preserve literal contents, including case and punctuation.
fn normalized(t: &str) -> String {
    if t.starts_with(char::from(96)) {
        return t[1..t.len() - 1].replace("\x60\x60", "\x60");
    }
    if t.as_bytes().first().is_some_and(|&c| word(c)) {
        return t.to_ascii_lowercase();
    }
    t.to_owned()
}

pub fn parens_end(t: &[&str]) -> Result<usize> {
    ensure!(t.first() == Some(&"("), "missing opening parenthesis");
    let mut depth = 0;
    for (i, x) in t.iter().enumerate() {
        match *x {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i + 1);
                }
            }
            _ => (),
        }
    }
    bail!("missing closing parenthesis")
}

fn characteristic(t: &[&str]) -> Option<(usize, bool)> {
    Some(match t {
        ["NOT", "DETERMINISTIC", ..] | ["CONTAINS", "SQL", ..] | ["LANGUAGE", "SQL", ..] => {
            (2, false)
        }
        ["SQL", "SECURITY", "DEFINER", ..] => (3, false),
        ["SQL", "SECURITY", "INVOKER", ..] | ["READS" | "MODIFIES", "SQL", "DATA", ..] => (3, true),
        ["COMMENT", _, ..] | ["NO", "SQL", ..] => (2, true),
        ["DETERMINISTIC", ..] => (1, true),
        _ => return None,
    })
}

// Information schema can return decoded routine text, losing doubled
// quotes in nested SQL strings. Slice the original SHOW CREATE instead.
pub fn program_body<'a>(sql: &'a str, kind: &str, mode: &str) -> Result<&'a str> {
    let t = tokens(
        sql,
        !mode
            .split(',')
            .any(|s| s.eq_ignore_ascii_case("NO_BACKSLASH_ESCAPES")),
    )?;
    let start = t
        .iter()
        .position(|&s| s == kind)
        .context("missing stored object header")?;
    let tail = &t[start + 1..];
    let pos = match kind {
        "PROCEDURE" | "FUNCTION" => {
            let open = tail
                .iter()
                .position(|&s| s == "(")
                .context("missing parameters")?;
            let mut end = open + parens_end(&tail[open..])?;
            if kind == "FUNCTION" {
                end += tail[end..]
                    .iter()
                    .position(|s| {
                        s.eq_ignore_ascii_case("RETURN") || s.eq_ignore_ascii_case("BEGIN")
                    })
                    .context("missing function body")?;
            } else {
                while let Some((n, _)) = characteristic(&tail[end..]) {
                    end += n;
                }
            }
            end
        }
        "TRIGGER" => {
            tail.windows(3)
                .position(|w| w == ["FOR", "EACH", "ROW"])
                .context("missing trigger header")?
                + 3
        }
        "EVENT" => {
            tail.iter()
                .position(|&s| s == "DO")
                .context("missing event body")?
                + 1
        }
        _ => bail!("unexpected program kind"),
    };
    let first = tail.get(pos).context("empty stored program body")?;
    Ok(&sql[first.as_ptr() as usize - sql.as_ptr() as usize..])
}

fn routine(t: &[&str], kind: usize) -> Result<Vec<String>> {
    let start = kind + 2;
    let end = start + parens_end(t.get(start..).context("missing parameter list")?)?;
    let mut result: Vec<String> = t[..=start].iter().map(|s| normalized(s)).collect();
    if t[kind] == "PROCEDURE" && end > start + 2 {
        // MySQL preserves omitted IN. Wodenbase renders it explicitly.
        // Only the first token of a parameter can be its direction.
        for (index, param) in clauses(&t[start..end])?.iter().enumerate() {
            if index != 0 {
                result.push(",".into());
            }
            let first = param.first().context("empty procedure parameter")?;
            if !["IN", "OUT", "INOUT"]
                .iter()
                .any(|mode| first.eq_ignore_ascii_case(mode))
            {
                result.push("in".into());
            }
            result.extend(param.iter().map(|s| normalized(s)));
        }
        result.push(")".into());
    } else {
        result.extend(t[start + 1..end].iter().map(|s| normalized(s)));
    }
    let mut i = end;
    if t[kind] == "FUNCTION" {
        ensure!(t.get(i) == Some(&"RETURNS"), "missing function return type");
        while i < t.len()
            && !matches!(
                t[i],
                "DETERMINISTIC"
                    | "NOT"
                    | "CONTAINS"
                    | "READS"
                    | "MODIFIES"
                    | "NO"
                    | "SQL"
                    | "COMMENT"
                    | "LANGUAGE"
                    | "RETURN"
                    | "BEGIN"
            )
        {
            result.push(normalized(t[i]));
            i += 1;
        }
    }
    // SHOW CREATE in Wodenbase spells out the default characteristics.
    // Only consume header clauses, never rewrite words in a routine body.
    let mut characteristics = Vec::new();
    while i < t.len() {
        let Some((n, explicit)) = characteristic(&t[i..]) else {
            break;
        };
        if explicit {
            characteristics.push(t[i..i + n].to_vec());
        }
        i += n;
    }
    characteristics.sort();
    result.extend(characteristics.into_iter().flatten().map(normalized));
    result.extend(t[i..].iter().map(|s| normalized(s)));
    Ok(result)
}

fn projected_names(query: &[&str]) -> Vec<String> {
    let mut names = vec![];
    let mut depth = 0;
    let mut start = 0;
    for i in 0..=query.len() {
        let token = query.get(i).copied().unwrap_or("FROM");
        if depth == 0
            && (token == ","
                || token.eq_ignore_ascii_case("FROM")
                || token.eq_ignore_ascii_case("UNION"))
        {
            let expr = &query[start..i];
            let Some(last) = expr.last() else {
                return vec![];
            };
            if expr.len() > 1
                && !expr[expr.len() - 2].eq_ignore_ascii_case("AS")
                && expr[expr.len() - 2] != "."
            {
                return vec![];
            }
            names.push(normalized(last));
            if token != "," {
                break;
            }
            start = i + 1;
        }
        match token {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => (),
        }
    }
    names
}

fn view(t: &[&str], kind: usize, db: &str) -> Result<Vec<String>> {
    let mut body = kind + 2;
    let mut result: Vec<String> = t[..body].iter().map(|s| normalized(s)).collect();
    let mut columns = Vec::new();
    if t.get(body) == Some(&"(") {
        let end = body + parens_end(&t[body..])?;
        columns.extend(
            t[body + 1..end - 1]
                .iter()
                .filter(|&&s| s != ",")
                .map(|s| normalized(s)),
        );
        body = end;
    }
    ensure!(t.get(body) == Some(&"AS"), "missing view SELECT");
    let schema = ident(db);
    let mut query = vec![];
    // Remove this schema only from fully-qualified names and FROM targets.
    while body < t.len() {
        if t[body] == schema
            && t.get(body + 1) == Some(&".")
            && (matches!(t.get(body + 3), Some(&".") | Some(&"("))
                || t[..body]
                    .iter()
                    .rev()
                    .find(|&&s| s != "(")
                    .is_some_and(|s| {
                        s.eq_ignore_ascii_case("FROM") || s.eq_ignore_ascii_case("JOIN")
                    }))
        {
            body += 2;
            continue;
        }
        query.push(t[body]);
        body += 1;
    }
    let select = query
        .get(1)
        .is_some_and(|s| s.eq_ignore_ascii_case("SELECT"));
    let from = query
        .iter()
        .position(|s| s.eq_ignore_ascii_case("FROM"))
        .unwrap_or(query.len());
    let single = select
        && query
            .iter()
            .filter(|s| s.eq_ignore_ascii_case("SELECT"))
            .count()
            == 1;
    if !single {
        // SHOW CREATE on MySQL can omit the view column list when its
        // names match the first SELECT. Preserve explicit renames.
        if columns.is_empty() && select {
            columns = projected_names(&query[2..]);
        }
        result.extend(columns);
        result.extend(query.into_iter().map(normalized));
        return Ok(result);
    }
    // MySQL may render FROM db.T AS t when the relation is stored in
    // uppercase. After target case folding this is a redundant self-alias.
    // Keep genuine aliases and the schema qualifier in the signature.
    if query.get(from + 2) == Some(&".") {
        if let Some(&name) = query.get(from + 3).filter(|s| s.starts_with('`')) {
            let start = from + 4;
            let alias = start
                + usize::from(
                    query
                        .get(start)
                        .is_some_and(|s| s.eq_ignore_ascii_case("AS")),
                );
            if query.get(alias) == Some(&name) {
                query.drain(start..=alias);
            }
        }
    }
    // A simple single-table view is expanded by MySQL to table.column AS
    // column. Retain all qualifiers on joins, subqueries and aliased tables.
    let table = if query.get(from + 2).is_none_or(|s| {
        matches!(
            s.to_ascii_uppercase().as_str(),
            "WHERE" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "WITH"
        )
    }) {
        query.get(from + 1).map(|s| normalized(s))
    } else {
        None
    };
    let mut i = 2;
    let mut ordinal = 0;
    let mut depth = 0;
    let mut expr = Vec::<String>::new();
    while i <= from {
        if i == from || (depth == 0 && query[i] == ",") {
            let alias = if expr.len() >= 3 && expr[expr.len() - 2] == "as" {
                let alias = expr.pop();
                expr.pop();
                alias
            } else {
                expr.last().cloned()
            };
            result.push(",".into());
            result.append(&mut expr);
            result.push("as".into());
            result.push(
                columns
                    .get(ordinal)
                    .cloned()
                    .or(alias)
                    .context("empty view expression")?,
            );
            ordinal += 1;
        } else {
            let tok = normalized(query[i]);
            if table.as_ref() == Some(&tok) && query.get(i + 1) == Some(&".") {
                i += 2;
                continue;
            }
            match query[i] {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => (),
            }
            expr.push(tok);
        }
        i += 1;
    }
    for (offset, s) in query[from..].iter().enumerate() {
        if offset > 1
            && (table.as_ref() == Some(&normalized(s))
                && query.get(from + offset + 1) == Some(&".")
                || *s == "." && table.as_ref() == Some(&normalized(query[from + offset - 1])))
        {
            continue;
        }
        result.push(normalized(s))
    }
    Ok(result)
}
pub fn object_signature(sql: &str, db: &str, kind: &str, escapes: bool) -> Result<Vec<String>> {
    target_signature(sql, db, kind, escapes, names::Target::Exact)
}

// Fold only identifiers in relation positions. Column names, projected
// labels, accounts, literals and stored program bodies keep their spelling.
pub fn target_signature(
    sql: &str,
    db: &str,
    kind: &str,
    escapes: bool,
    target: names::Target,
) -> Result<Vec<String>> {
    let mut t = tokens(sql, escapes)?;
    let pos = t
        .iter()
        .position(|&x| x == kind)
        .context("unexpected SHOW CREATE header")?;
    ensure!(pos + 2 <= t.len(), "incomplete SHOW CREATE header");
    let mut replacements = Vec::new();
    if target.folds() && kind == "VIEW" {
        if let Some(start) = t.iter().position(|&s| s == "AS") {
            for i in start + 1..t.len() {
                if !t[i].starts_with(char::from(96)) {
                    continue;
                }
                let mut prev = i;
                while prev > 0 && t[prev - 1] == "(" {
                    prev -= 1;
                }
                let relation = |idx: usize| {
                    idx > 0
                        && ["FROM", "JOIN", "STRAIGHT_JOIN"]
                            .iter()
                            .any(|s| t[idx - 1].eq_ignore_ascii_case(s))
                };
                if t.get(i + 1) == Some(&".")
                    || relation(prev)
                    || (i >= 2 && t[i - 1] == "." && relation(i - 2))
                {
                    replacements.push((i, t[i].to_ascii_lowercase()));
                }
            }
        }
    }
    if target.folds() && kind == "TRIGGER" {
        let on = t
            .iter()
            .skip(pos + 2)
            .position(|s| s.eq_ignore_ascii_case("ON"))
            .context("missing trigger owner")?
            + pos
            + 2;
        for i in [on + 1, on + 3] {
            if i == on + 3 && t.get(on + 2) != Some(&".") {
                break;
            }
            replacements.push((
                i,
                t.get(i)
                    .context("missing trigger owner")?
                    .to_ascii_lowercase(),
            ));
        }
    }
    for (i, token) in &replacements {
        t[*i] = token;
    }
    let mut signature = match kind {
        "FUNCTION" | "PROCEDURE" => routine(&t, pos),
        "VIEW" => view(&t, pos, db),
        "TRIGGER" => {
            // Identity is resolved against the target inventory separately.
            // Only the trigger name can use the target's folded spelling.
            let mut signature: Vec<_> = t.iter().map(|s| normalized(s)).collect();
            signature[pos + 1].make_ascii_lowercase();
            Ok(signature)
        }
        _ => Ok(t.into_iter().map(normalized).collect()),
    }?;
    if matches!(kind, "FUNCTION" | "PROCEDURE") {
        signature[pos + 1].make_ascii_lowercase();
    } else {
        target.object(kind, &mut signature[pos + 1]);
    }
    Ok(signature)
}

pub fn verify_object(
    c: &mut Conn,
    db: &str,
    o: &schema::Object,
    cfg: &Config,
    target: names::Target,
) -> Result<()> {
    let row = schema::show(c, &o.kind, &o.name)?;
    if let Some(expected) = &o.creation {
        let actual = creation::Creation::read(&row, &o.kind)?;
        ensure!(
            actual == *expected,
            "creation environment mismatch: {} {} expected {:?}, found {:?}",
            o.kind,
            o.name,
            expected,
            actual
        );
    }
    let idx = match o.kind.as_str() {
        "VIEW" => 1,
        "EVENT" => 3,
        _ => 2,
    };
    let sql = row
        .get::<Option<String>, _>(idx)
        .flatten()
        .context("target definition hidden")?;
    let mut expected = o.ddl.statement(&cfg.dir)?;
    if o.kind == "EVENT" {
        expected = schema::event_status(&expected)?.0;
        ensure!(
            o.time_zone == row.get::<String, _>(2),
            "event time zone mismatch: {}",
            o.name
        );
    }
    let mut escapes = true;
    if let Some(mode) = &o.sql_mode {
        let actual: String = row.get(1).context("missing target SQL mode")?;
        let a: std::collections::BTreeSet<_> = mode.split(',').collect();
        let b: std::collections::BTreeSet<_> = actual.split(',').collect();
        ensure!(a == b, "SQL mode mismatch: {} {}", o.kind, o.name);
        escapes = !a.contains("NO_BACKSLASH_ESCAPES");
    }
    if sql == expected {
        return Ok(());
    }
    let a = target_signature(&expected, db, &o.kind, escapes, target)?;
    let b = target_signature(&sql, db, &o.kind, escapes, target)?;
    ensure!(a == b, "definition mismatch: {} {}", o.kind, o.name);
    Ok(())
}

// Keep constraints and index clauses independent of SHOW CREATE ordering.
// Wodenbase emits plain clauses where MySQL uses versioned comments.
fn table_signature(sql: &str) -> Result<Vec<Vec<String>>> {
    declaration_signature(&tokens(sql, true)?, true)
}

pub fn declaration_signature(
    raw: &[&str],
    include_indexes_and_checks: bool,
) -> Result<Vec<Vec<String>>> {
    let mut out = vec![];
    for clause in clauses(raw)? {
        let mut sig = vec![];
        match clause.as_slice() {
            ["CONSTRAINT", _, "CHECK", ..]
            | ["PRIMARY" | "FULLTEXT" | "UNIQUE" | "SPATIAL" | "KEY", ..]
                if include_indexes_and_checks => {}
            [name, ..] if name.starts_with(char::from(96)) => {
                // Generated expressions must match in addition to their computed values.
                if !clause
                    .windows(3)
                    .any(|x| x == ["GENERATED", "ALWAYS", "AS"])
                {
                    sig.push(normalized(name));
                    if clause.windows(2).any(|x| x == ["NOT", "NULL"]) {
                        sig.push("not null".into())
                    }
                    if clause.contains(&"AUTO_INCREMENT") {
                        sig.push("auto_increment".into())
                    }
                    if clause
                        .iter()
                        .any(|t| matches!(*t, "INVISIBLE" | "/*!80023 INVISIBLE */"))
                    {
                        sig.push("invisible".into())
                    }
                    for (pos, &word) in clause.iter().enumerate() {
                        if let Some(srid) = word
                            .strip_prefix("/*!80003 SRID ")
                            .and_then(|v| v.strip_suffix(" */"))
                        {
                            sig.extend(["srid".into(), srid.to_owned()]);
                        }
                        if word == "SRID" {
                            sig.push(normalized(word));
                            sig.push(normalized(
                                clause.get(pos + 1).context("missing column attribute")?,
                            ));
                        }
                        if word == "DEFAULT" && clause.get(pos + 1) != Some(&"NULL")
                            || word == "ON" && clause.get(pos + 1) == Some(&"UPDATE")
                        {
                            let mut depth = 0;
                            for &v in &clause[pos..] {
                                if depth == 0
                                    && matches!(
                                        v,
                                        "COMMENT"
                                            | "INVISIBLE"
                                            | "/*!80023 INVISIBLE */"
                                            | "AUTO_INCREMENT"
                                    )
                                {
                                    break;
                                }
                                match v {
                                    "(" => depth += 1,
                                    ")" => depth -= 1,
                                    _ => (),
                                }
                                sig.push(normalized(v));
                            }
                            break;
                        }
                    }
                    if let Some(pair) = clause.windows(2).find(|p| p[0] == "COMMENT") {
                        // MySQL can print an escaped newline where Wodenbase
                        // prints the literal character. Compare decoded text
                        // during readback, preserving v3 dependency digests.
                        let comment = if include_indexes_and_checks {
                            string_literal(pair[1], false, true)
                                .context("invalid column comment")?
                        } else {
                            pair[1].to_owned()
                        };
                        sig.extend(["comment".into(), comment]);
                    }
                    out.push(sig);
                    continue;
                }
            }
            _ => continue,
        }
        // SHOW CREATE may omit the default collation of an explicitly
        // declared character set. Remove only that redundant declaration,
        // never a COLLATE in the generated expression. The effective
        // collation is also checked against information_schema.
        let redundant_collation = clause
            .iter()
            .position(|&t| t == "GENERATED")
            .and_then(|end| {
                clause[..end].windows(5).enumerate().find_map(|(i, w)| {
                    let ["CHARACTER", "SET", cs, "COLLATE", collation] = w else {
                        return None;
                    };
                    let info = wodenbase_charset::resolve_charset(cs).ok()?;
                    info.default_collation
                        .eq_ignore_ascii_case(collation)
                        .then_some(i + 3)
                })
            });
        let mut literal_args = Vec::new();
        for (i, &tok) in clause.iter().enumerate() {
            if redundant_collation.is_some_and(|pos| i == pos || i == pos + 1) {
                continue;
            }
            if let Some(srid) = tok
                .strip_prefix("/*!80003 SRID ")
                .and_then(|v| v.strip_suffix(" */"))
            {
                sig.extend(["srid".into(), srid.to_owned()]);
                continue;
            }
            let previous = i.checked_sub(1).and_then(|j| clause.get(j)).copied();
            if tok == "(" {
                literal_args.push(previous.is_some_and(|name| {
                    let function = name.to_ascii_uppercase();
                    spatial::constructor(&function)
                        || matches!(
                            function.as_str(),
                            "JSON_OBJECT"
                                | "JSON_ARRAY"
                                | "JSON_EXTRACT"
                                | "JSON_SET"
                                | "JSON_REPLACE"
                                | "JSON_INSERT"
                        )
                }));
            } else if tok == ")" {
                literal_args.pop();
            }
            // The transfer session uses SET NAMES utf8mb4. MySQL includes
            // the implicit introducer on a literal JSON or spatial argument, while
            // Wodenbase may omit it. Leave expressions and other charsets alone.
            if tok.starts_with('\'')
                && literal_args.last() == Some(&true)
                && matches!(previous, Some("(" | ","))
                && matches!(clause.get(i + 1), Some(&"," | &")"))
            {
                sig.push("_utf8mb4".into());
            }
            // MySQL prints introduced UTF-8 literals as text. Wodenbase
            // can print the same bytes in hex. Retain the introducer and
            // compare exact original bytes, including case and escapes.
            if matches!(
                sig.last().map(String::as_str),
                Some("_utf8mb4" | "_utf8mb3" | "_utf8")
            ) && tok.starts_with('\'')
            {
                let value =
                    string_literal(tok, false, true).context("invalid introduced literal")?;
                sig.push(format!("0x{}", hex::encode(value.as_bytes())));
                continue;
            }
            match tok {
                "/*!80000 INVISIBLE */" => sig.push("invisible".into()),
                "/*!80016 NOT ENFORCED */" => sig.extend(["not".into(), "enforced".into()]),
                _ => sig.push(normalized(tok)),
            }
        }
        out.push(sig);
    }
    out.sort();
    Ok(out)
}

pub fn verify_table(c: &mut Conn, t: &schema::Table, ddl: &str, counter: bool) -> Result<()> {
    let actual: String = schema::show(c, "TABLE", &t.name)?
        .get(1)
        .context("missing target table definition")?;
    if ddl == actual {
        return Ok(());
    }
    table_options::compare(&t.name, ddl, &actual, counter)?;
    let source = table_signature(&schema::mysql_table_ddl(ddl))?;
    let target = table_signature(&schema::mysql_table_ddl(&actual))?;
    ensure!(
        source == target,
        "constraint or column definition mismatch: {}",
        t.name
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_projection_and_qualification() -> Result<()> {
        let sig = |s| object_signature(s, "app", "VIEW", true);
        let a = sig("CREATE VIEW `v` AS select `t`.`id` as `id`, `f`(`t`.`a`) as `x` from `t`")?;
        let b = sig("CREATE VIEW `v` (`id`, `x`) AS SELECT id, f(a) AS x FROM `app`.`t`")?;
        assert_eq!(a, b);
        assert_ne!(
            a,
            sig("CREATE VIEW `v` (id,y) AS SELECT id, f(a) AS x FROM t")?
        );
        assert_ne!(
            a,
            sig("CREATE VIEW `v` (id,x) AS SELECT id, f(a) AS x FROM other.t")?
        );
        Ok(())
    }

    #[test]
    fn folded_view_ignores_only_identical_relation_aliases() -> Result<()> {
        let sig = |from: &str| {
            target_signature(
                &format!("CREATE VIEW `v` AS SELECT `s`.`t`.`x` FROM {from} WHERE `s`.`t`.`x`=1"),
                "app",
                "VIEW",
                true,
                names::Target::Wodenbase,
            )
        };
        let plain = sig("`s`.`t`")?;
        assert_eq!(plain, sig("`s`.`T` `t`")?);
        assert_eq!(plain, sig("`s`.`T` AS `t`")?);
        assert_ne!(plain, sig("`s`.`T` `other`")?);
        assert_ne!(plain, sig("`other`.`T` `t`")?);
        Ok(())
    }

    #[test]
    fn procedure_parameter_modes() -> Result<()> {
        let sig = |s: &str| object_signature(s, "app", "PROCEDURE", true);
        let sql = "CREATE PROCEDURE p(a DECIMAL(10,2),b VARCHAR(10),OUT c INT) SELECT a IN (1,2)";
        let explicit =
            "CREATE PROCEDURE p(IN a DECIMAL(10,2),in b VARCHAR(10),OUT c INT) SELECT a IN (1,2)";
        assert_eq!(sig(sql)?, sig(explicit)?);
        assert_ne!(sig(sql)?, sig(&explicit.replace("OUT c", "INOUT c"))?);
        assert_ne!(sig(sql)?, sig(&explicit.replace("a IN", "a NOT IN"))?);
        Ok(())
    }

    #[test]
    fn literal_case_and_quoted_comments() -> Result<()> {
        let sig = |s| object_signature(s, "a", "PROCEDURE", true);
        let a = sig("CREATE PROCEDURE p() SELECT 'Ab--,cd'")?;
        assert_eq!(a,sig("CREATE PROCEDURE `p` () NOT DETERMINISTIC CONTAINS SQL SQL SECURITY DEFINER SELECT /* comment */ 'Ab--,cd'")?);
        assert_ne!(a, sig("CREATE PROCEDURE p() SELECT 'ab--,cd'")?);
        assert_ne!(
            a,
            sig("CREATE PROCEDURE p() SQL SECURITY INVOKER SELECT 'Ab--,cd'")?
        );
        assert!(tokens("SELECT 'bad", true).is_err());
        assert!(tokens("SELECT /* bad", true).is_err());
        Ok(())
    }

    #[test]
    fn column_comments_compare_data_instead_of_sql_spelling() -> Result<()> {
        let sig =
            |text: &str| table_signature(&format!("CREATE TABLE t (`v` int COMMENT '{text}')"));
        assert_eq!(sig(r"one\ntwo''s")?, sig("one\ntwo\\'s")?);
        assert_ne!(sig(r"one\\ntwo")?, sig("one\ntwo")?);
        assert_ne!(sig("one\ntwo")?, sig("one\nTwo")?);
        Ok(())
    }

    #[test]
    fn generated_text_compares_the_effective_collation() -> Result<()> {
        let sig = |decl: &str, expr: &str| {
            table_signature(&format!("CREATE TABLE t (\x60g\x60 varchar(10) CHARACTER SET gbk {decl} GENERATED ALWAYS AS ({expr}) STORED)"))
        };
        assert_eq!(sig("", "src")?, sig("COLLATE gbk_chinese_ci", "src")?);
        assert_ne!(sig("", "src")?, sig("COLLATE gbk_bin", "src")?);
        assert_ne!(sig("", "src")?, sig("", "src COLLATE gbk_bin")?);
        Ok(())
    }

    #[test]
    fn generated_geometry_checks_srid_and_literal_bytes() -> Result<()> {
        let sig = |point: &str, srid: &str| {
            table_signature(&format!("CREATE TABLE t (\x60p\x60 point GENERATED ALWAYS AS (ST_GeomFromText({point},4326)) STORED {srid})"))
        };
        let original = sig("'POINT(12 45)'", "SRID 4326")?;
        assert_eq!(
            original,
            sig("_utf8mb4'POINT(12 45)'", "/*!80003 SRID 4326 */")?
        );
        assert_ne!(original, sig("_utf8mb4'POINT(45 12)'", "SRID 4326")?);
        assert_ne!(original, sig("_latin1'POINT(12 45)'", "SRID 4326")?);
        assert_ne!(original, sig("'POINT(12 45)'", "/*!80003 SRID 4258 */")?);
        Ok(())
    }
    #[test]
    fn generated_json_key_bytes_preserve_case_and_charset() -> Result<()> {
        let sig = |value: &str| {
            table_signature(&format!("CREATE TABLE t (\x60j\x60 json GENERATED ALWAYS AS (json_object({value},\x60d\x60)) STORED)"))
        };
        assert_eq!(sig("_utf8mb4'when'")?, sig("_utf8mb4 0x7768656E")?);
        assert_eq!(sig("'when'")?, sig("_utf8mb4'when'")?);
        assert_ne!(sig("'when'")?, sig("_utf8mb4'When'")?);
        assert_ne!(sig("'when'")?, sig("_utf8mb3'when'")?);
        assert_eq!(sig("_utf8mb4'a''b'")?, sig("_utf8mb4 0x612762")?);
        assert_ne!(sig("_utf8mb4'When'")?, sig("_utf8mb4 0x7768656E")?);
        assert_ne!(sig("_utf8mb3'when'")?, sig("_utf8mb4 0x7768656E")?);
        Ok(())
    }

    #[test]
    fn column_and_index_visibility() -> Result<()> {
        let a = table_signature(
            "CREATE TABLE t (`c` int /*!80023 INVISIBLE */, KEY `k` (`c`) /*!80000 INVISIBLE */)",
        )?;
        let b = table_signature("CREATE TABLE t (`c` int INVISIBLE,KEY `k` (`c`) INVISIBLE)")?;
        assert_eq!(a, b);
        assert_ne!(
            a,
            table_signature("CREATE TABLE t (`c` int INVISIBLE, KEY `k` (`c`))")?
        );
        Ok(())
    }
}
