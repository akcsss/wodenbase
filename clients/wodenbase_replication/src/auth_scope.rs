//! A database GRANT refers to a pattern unless partial_revokes is on.
//! Table, column and routine scopes always use literal schema names.
use super::*;
use definition::{identifier, tokens};
use std::collections::BTreeSet;

#[derive(Default, Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Rules {
    #[serde(rename = "partial_revokes")]
    pub partial: bool,
    #[serde(rename = "fold_identifiers")]
    pub fold: bool,
    #[serde(rename = "wodenbase")]
    pub wb: bool,
}

impl Rules {
    pub fn read(c: &mut Conn) -> Result<Self> {
        let (partial, case, version): (String, String, String) = c
            .query_first("SELECT @@GLOBAL.partial_revokes,@@lower_case_table_names,VERSION()")?
            .context("missing grant settings")?;
        ensure!(
            matches!(partial.as_str(), "0" | "1" | "OFF" | "ON"),
            "unknown partial_revokes value"
        );
        Ok(Self {
            partial: matches!(partial.as_str(), "1" | "ON"),
            fold: case != "0",
            wb: version.to_ascii_lowercase().contains("wodenbase"),
        })
    }

    pub fn eq(&self, a: &str, b: &str) -> bool {
        if self.fold {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    // An exact literal precedes a pattern. For MySQL patterns, use
    // the position of the first unescaped wildcard. Never guess a tie.
    pub fn score(&self, pattern: &str, db: &str) -> Option<usize> {
        if self.partial || !pattern.contains(['%', '_', '\\']) {
            return self.eq(pattern, db).then_some(usize::MAX);
        }
        let (parts, score) = pattern_parts(pattern, self.wb);
        let mut matched = vec![false; parts.len() + 1];
        matched[0] = true;
        for (i, p) in parts.iter().enumerate() {
            matched[i + 1] = matched[i] && *p == Part::Many;
        }
        for ch in units(db, self.wb) {
            let mut prev = matched[0];
            matched[0] = false;
            for (i, p) in parts.iter().enumerate() {
                let old = matched[i + 1];
                matched[i + 1] = match *p {
                    Part::Many => old || matched[i],
                    Part::One => prev,
                    Part::Literal(c) => {
                        prev && (c == ch || self.fold && c.eq_ignore_ascii_case(&ch))
                    }
                };
                prev = old;
            }
        }
        matched[parts.len()].then_some(score)
    }
}

#[derive(PartialEq, Eq)]
enum Part {
    Literal(char),
    One,
    Many,
}

// Database GRANT matching in MySQL consumes UTF-8 bytes for '_',
// while Wodenbase consumes one Unicode scalar value.
fn units(input: &str, wb: bool) -> Vec<char> {
    if wb {
        input.chars().collect()
    } else {
        input.bytes().map(char::from).collect()
    }
}

fn pattern_parts(pattern: &str, wb: bool) -> (Vec<Part>, usize) {
    let mut chars = units(pattern, wb).into_iter().enumerate();
    let mut score = usize::MAX;
    let mut parts = vec![];
    while let Some((pos, ch)) = chars.next() {
        parts.push(match ch {
            '\\' => Part::Literal(chars.next().map_or('\\', |(_, c)| c)),
            '%' | '_' => {
                score = score.min(pos);
                if ch == '%' {
                    Part::Many
                } else {
                    Part::One
                }
            }
            _ => Part::Literal(ch),
        });
    }
    (parts, score)
}

// Walk both patterns together, including names not yet in the catalog.
fn overlap(a: &[Part], b: &[Part]) -> bool {
    let mut reachable = vec![vec![false; b.len() + 1]; a.len() + 1];
    reachable[0][0] = true;
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            if !reachable[i][j] {
                continue;
            }
            let left = a.get(i);
            let right = b.get(j);
            let many_l = left == Some(&Part::Many);
            let many_r = right == Some(&Part::Many);
            if many_l {
                reachable[i + 1][j] = true;
            }
            if many_r {
                reachable[i][j + 1] = true;
            }
            if let (Some(l), Some(r)) = (left, right) {
                if matches!((l,r),(Part::Literal(x),Part::Literal(y)) if !x.eq_ignore_ascii_case(y))
                {
                    continue;
                }
                reachable[i + usize::from(!many_l)][j + usize::from(!many_r)] = true;
            }
        }
    }
    reachable[a.len()][b.len()]
}

pub fn compatible_names(
    sql: &str,
    source: Rules,
    target: Rules,
    schemas: &BTreeSet<String>,
) -> Result<()> {
    if let Scope::Database(name) = scope(sql)? {
        let pattern = identifier(name)?;
        for db in schemas {
            ensure!(
                source.score(&pattern, db).is_some() == target.score(&pattern, db).is_some(),
                "database grant {pattern} changes scope on {db} across servers"
            );
        }
    }
    Ok(())
}

// MySQL selects one database pattern while Wodenbase combines matches.
// Reject incompatible unrestricted grants before any accounts are created.
pub fn check_overlap<'a>(statements: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut scopes = std::collections::BTreeMap::<String, BTreeSet<String>>::new();
    for sql in statements {
        if let Scope::Database(token) = scope(sql)? {
            let db = identifier(token)?;
            scopes
                .entry(db)
                .or_default()
                .insert(replace_scope(sql, token, "", true));
        }
    }
    if scopes.len() < 2 {
        return Ok(());
    }
    for wb in [false, true] {
        let patterns = scopes
            .iter()
            .map(|(s, grants)| (s, pattern_parts(s, wb), grants))
            .collect::<Vec<_>>();
        for (i, (a, (left, x), lhs)) in patterns.iter().enumerate() {
            if *x == usize::MAX {
                continue;
            }
            for (j, (b, (right, y), rhs)) in patterns.iter().enumerate() {
                if i == j || (*y != usize::MAX && j < i) || lhs == rhs {
                    continue;
                }
                ensure!(
                    !overlap(left,right),
                    "overlapping database grants {a} and {b} with different privileges cannot be replayed across engines; choose related for a single database"
                );
            }
        }
    }
    Ok(())
}

fn literal_scope(db: &str, partial: bool) -> String {
    if partial {
        return ident(db);
    }
    let mut name = String::new();
    for ch in db.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            name.push('\\');
        }
        name.push(ch);
    }
    ident(&name)
}

enum Scope<'a> {
    Database(&'a str),
    Object(&'a str),
    Other,
}

fn scope(sql: &str) -> Result<Scope<'_>> {
    let t = tokens(sql, true)?;
    let Some(on) = t.iter().position(|&s| s == "ON") else {
        return Ok(Scope::Other);
    };
    let mut tail = &t[on + 1..];
    if matches!(tail.first(), Some(&"PROCEDURE" | &"FUNCTION" | &"TABLE")) {
        tail = &tail[1..];
    }
    Ok(match tail {
        [name, ".", "*", ..] if *name != "*" => Scope::Database(name),
        [name, ".", _, ..] if *name != "*" => Scope::Object(name),
        _ => Scope::Other,
    })
}

fn replace_scope(sql: &str, token: &str, db: &str, partial: bool) -> String {
    let offset = token.as_ptr() as usize - sql.as_ptr() as usize;
    format!(
        "{}{}{}",
        &sql[..offset],
        literal_scope(db, partial),
        &sql[offset + token.len()..]
    )
}

// Materialize only the privileges for one account in one selected database.
// Never replay a matching wildcard unchanged into another server.
pub fn project<'a>(
    grants: impl IntoIterator<Item = &'a str>,
    rules: Rules,
    db: &str,
) -> Result<BTreeSet<String>> {
    let mut selected = BTreeSet::new();
    let mut database = BTreeSet::new();
    let mut best = None;
    for sql in grants {
        match scope(sql)? {
            Scope::Database(name) => {
                let Some(score) = rules.score(&identifier(name)?, db) else {
                    continue;
                };
                if !rules.wb {
                    if best.is_some_and(|prev| prev > score) {
                        continue;
                    }
                    if best != Some(score) {
                        database.clear();
                        best = Some(score);
                    }
                }
                database.insert(replace_scope(sql, name, db, rules.partial));
            }
            Scope::Object(name) if rules.eq(&identifier(name)?, db) => {
                selected.insert(sql.to_owned());
            }
            _ => (),
        }
    }
    if database.len() > 1 {
        ensure!(
            rules.wb,
            "ambiguous database grants for {db}: overlapping MySQL patterns of equal priority"
        );
        let opts = database
            .iter()
            .map(|sql| sql.ends_with(" WITH GRANT OPTION"))
            .collect::<BTreeSet<_>>();
        ensure!(
            opts.len() == 1,
            "overlapping database grants with mixed grant options for {db}"
        );
    }
    selected.extend(database);
    Ok(selected)
}

pub fn for_target(
    sql: &str,
    db: &str,
    related: bool,
    source: Rules,
    target: Rules,
) -> Result<String> {
    if let Scope::Database(name) = scope(sql)? {
        if related {
            ensure!(
                name == literal_scope(db, source.partial),
                "unexpected database grant outside related scope for {db}"
            );
            let mut destination = db.to_owned();
            if target.fold {
                destination.make_ascii_lowercase();
            }
            return Ok(replace_scope(sql, name, &destination, target.partial));
        }
        if source.partial != target.partial {
            ensure!(
                !identifier(name)?.contains(['_', '%', '\\']) && !sql.starts_with("REVOKE "),
                "database grant requires matching partial_revokes settings"
            );
        }
    }
    if related {
        if let Scope::Object(schema) = scope(sql)? {
            ensure!(
                source.eq(&identifier(schema)?, db),
                "unexpected object grant outside related scope for {db}"
            );
            if target.fold || source.fold {
                return folded_scope(sql);
            }
        }
    }
    Ok(sql.to_owned())
}

// Wodenbase stores the submitted GRANT spelling even when the catalog
// folds identifiers. Keep grant patterns, escaping, grantees, columns
// and WITH GRANT OPTION intact. Only fold schema and object tokens.
pub fn folded_scope(sql: &str) -> Result<String> {
    let (token, len) = match scope(sql)? {
        Scope::Database(schema) => (schema, schema.len()),
        Scope::Object(schema) => {
            let offset = schema.as_ptr() as usize - sql.as_ptr() as usize;
            let t = tokens(&sql[offset..], true)?;
            let [_, ".", object, ..] = t.as_slice() else {
                bail!("missing grant object")
            };
            (
                schema,
                object.as_ptr() as usize - schema.as_ptr() as usize + object.len(),
            )
        }
        Scope::Other => return Ok(sql.to_owned()),
    };
    let offset = token.as_ptr() as usize - sql.as_ptr() as usize;
    let mut out = sql.to_owned();
    out[offset..offset + len].make_ascii_lowercase();
    Ok(out)
}

pub fn relevant(sql: &str, rules: Rules, db: &str) -> Result<bool> {
    Ok(match scope(sql)? {
        Scope::Object(name) => rules.eq(&identifier(name)?, db),
        Scope::Database(name) => rules.score(&identifier(name)?, db).is_some(),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folding_grants_preserves_principals_and_privilege_details() -> Result<()> {
        assert_eq!(folded_scope("GRANT SELECT (\x60Note\x60) ON \x60AbC\x60.\x60MiX\x60 TO \x60User\x60@\x60Host\x60 WITH GRANT OPTION")?,
            "GRANT SELECT (\x60Note\x60) ON \x60abc\x60.\x60mix\x60 TO \x60User\x60@\x60Host\x60 WITH GRANT OPTION");
        assert_eq!(
            folded_scope(
                "GRANT EXECUTE ON PROCEDURE \x60Db\x60.\x60Run\x60 TO \x60A\x60@\x60%\x60"
            )?,
            "GRANT EXECUTE ON PROCEDURE \x60db\x60.\x60run\x60 TO \x60A\x60@\x60%\x60"
        );
        assert_eq!(
            folded_scope("GRANT INSERT ON \x60Db\\\\_%\x60.* TO \x60A\x60@\x60%\x60")?,
            "GRANT INSERT ON \x60db\\\\_%\x60.* TO \x60A\x60@\x60%\x60"
        );
        Ok(())
    }
    #[test]
    fn overlap_checks_all_possible_names() {
        for (a, b, expected) in [
            ("p%", "p\\_db", true),
            ("db\\_%", "dbx%", false),
            ("a%z", "ab%", true),
            ("a%z", "ab%k", false),
            ("_猫", "a_", true),
            ("\\%", "x", false),
            ("a%b", "ab", true),
        ] {
            assert_eq!(
                overlap(&pattern_parts(a, true).0, &pattern_parts(b, true).0),
                expected,
                "{a} and {b}"
            );
        }
    }

    #[test]
    fn ambiguous_scopes_do_not_combine_privileges() {
        let grants = [
            "GRANT SELECT ON `app%`.* TO `u`@`%`",
            "GRANT INSERT ON `app_a`.* TO `u`@`%`",
        ];
        assert!(project(grants, Rules::default(), "app_a").is_err());
        assert!(check_overlap(grants.into_iter()).is_err());
        assert!(
            check_overlap([grants[0], "GRANT SELECT ON `app_a`.* TO `u`@`%`"].into_iter()).is_ok()
        );
    }
    #[test]
    fn schema_patterns_are_scoped_and_unicode_aware() {
        let r = Rules::default();
        assert_eq!(r.score("a\\_b", "a_b"), Some(usize::MAX));
        assert_eq!(r.score("a\\_b", "axb"), None);
        assert!(r.score("a_b", "a猫b").is_none());
        assert!(r.score("a___b", "a猫b").is_some());
        assert!(Rules { wb: true, ..r }.score("a_b", "a猫b").is_some());
        assert!(r.score("a\\%b", "a%b").is_some());
        assert!(r.score("a%_b", "ab").is_none());
        assert!(r.score("%", "abc").is_some());
        assert!(Rules { partial: true, ..r }.score("a_b", "axb").is_none());
        assert_eq!(literal_scope("a_b%c", false), "`a\\_b\\%c`");
    }
    #[test]
    fn literal_db_takes_precedence_and_object_names_are_never_patterns() -> Result<()> {
        let rows = [
            "GRANT SELECT ON `a%`.* TO `u`@`%`",
            "GRANT INSERT ON `a\\_b`.* TO `u`@`%`",
            "GRANT DELETE ON `a%`.`t` TO `u`@`%`",
        ];
        let selected = project(rows, Rules::default(), "a_b")?;
        assert_eq!(selected.into_iter().collect::<Vec<_>>(), [rows[1]]);
        assert_eq!(
            project(
                rows,
                Rules {
                    wb: true,
                    ..Default::default()
                },
                "a_b"
            )?
            .len(),
            2
        );
        assert_eq!(
            for_target(
                rows[1],
                "a_b",
                true,
                Rules::default(),
                Rules {
                    partial: true,
                    ..Default::default()
                }
            )?,
            "GRANT INSERT ON `a_b`.* TO `u`@`%`"
        );
        assert!(for_target(rows[0], "a_b", true, Rules::default(), Rules::default()).is_err());
        Ok(())
    }
}
