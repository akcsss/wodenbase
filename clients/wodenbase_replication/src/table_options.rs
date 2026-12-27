//! Logical table options outside the column list of SHOW CREATE TABLE.
//! MySQL can split one partition definition over several version comments.
use super::*;
use definition::{parens_end, tokens};

#[derive(Debug, PartialEq)]
pub struct Options {
    partition: Vec<String>,
    comment: String,
    pub next_id: Option<u64>,
}

fn expanded_tail<'a>(words: &[&'a str]) -> Result<Vec<&'a str>> {
    let open = words
        .iter()
        .position(|&s| s == "(")
        .context("missing column list")?;
    let end = open + parens_end(&words[open..])?;
    let mut tail = Vec::new();
    for &token in &words[end..] {
        if let Some(inner) = token.strip_prefix("/*!").and_then(|s| s.strip_suffix("*/")) {
            let inner = inner.trim_start_matches(|c: char| c.is_ascii_digit());
            tail.extend(tokens(inner, true)?);
        } else {
            tail.push(token)
        }
    }
    Ok(tail)
}

// The same apostrophe can be emitted as two quotes or as backslash-quote.
// Keep the quoting boundary so a character value cannot equal a keyword.
fn canonical(token: &str) -> String {
    if token.starts_with('\'') {
        let mut out = String::from("'");
        let mut chars = token[1..token.len() - 1].chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    out.push_str("''");
                }
                '\\' => match chars.next() {
                    Some('\'') => out.push_str("''"),
                    Some(v) => {
                        out.push('\\');
                        out.push(v);
                    }
                    None => out.push('\\'),
                },
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }
    if token.starts_with(char::from(96)) {
        return token[1..token.len() - 1]
            .replace("\x60\x60", "\x60")
            .to_ascii_lowercase();
    }
    token.to_ascii_lowercase()
}

fn partitions(mut t: &[&str]) -> Result<Vec<String>> {
    let mut out = vec![];
    while !t.is_empty() {
        match t {
            ["ENGINE", "=", engine, ..] if engine.eq_ignore_ascii_case("innodb") => t = &t[3..],
            ["KEY", "ALGORITHM", "=", "2", ..] => {
                out.push("key".into());
                t = &t[4..];
            }
            ["THAN", "MAXVALUE", ..] => {
                out.extend(
                    ["than", "(", "maxvalue", ")"]
                        .into_iter()
                        .map(str::to_owned),
                );
                t = &t[2..];
            }
            [method, "(", ..] if matches!(*method, "HASH" | "RANGE" | "LIST") => {
                // Some serializers fully parenthesize an arithmetic expression.
                let end = 1 + parens_end(&t[1..])?;
                let mut expr = &t[1..end];
                while expr.get(1) == Some(&"(") && parens_end(&expr[1..])? == expr.len() - 2 {
                    expr = &expr[1..expr.len() - 1];
                }
                out.extend(t[..1].iter().chain(expr).map(|s| canonical(s)));
                t = &t[end..];
            }
            [first, tail @ ..] => {
                out.push(canonical(first));
                t = tail;
            }
            [] => break,
        }
    }
    Ok(out)
}

pub fn parse(sql: &str) -> Result<Options> {
    let words = tokens(sql, true)?;
    let mut next_id = words.contains(&"AUTO_INCREMENT").then_some(1);
    let mut comment = "''".to_string();
    let mut partition = Vec::new();
    let tail = expanded_tail(&words)?;
    let mut rest = tail.as_slice();
    while !rest.is_empty() {
        match rest {
            ["PARTITION", "BY", ..] => {
                partition = partitions(rest)?;
                break;
            }
            ["COMMENT", "=", text, ..] => {
                comment = canonical(text);
                rest = &rest[3..];
            }
            ["AUTO_INCREMENT", "=", n, ..] => {
                next_id = Some(n.parse().context("invalid AUTO_INCREMENT counter")?);
                rest = &rest[3..];
            }
            _ => rest = &rest[1..],
        }
    }
    Ok(Options {
        partition,
        comment,
        next_id,
    })
}

pub fn compare(table: &str, source: &str, target: &str, counter: bool) -> Result<()> {
    let a = parse(source)?;
    let b = parse(target)?;
    ensure!(
        a.partition == b.partition,
        "partition definition mismatch: {table}"
    );
    ensure!(
        a.comment == b.comment,
        "table comment definition mismatch: {table}"
    );
    if counter {
        ensure!(
            a.next_id == b.next_id,
            "AUTO_INCREMENT counter mismatch: {table} expected {:?}, found {:?}",
            a.next_id,
            b.next_id
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compare_partition_renderings() -> Result<()> {
        let a="CREATE TABLE p (i int) /*!50100 PARTITION BY RANGE ((i + 1)) (PARTITION low VALUES LESS THAN (9) ENGINE=InnoDB, PARTITION high VALUES LESS THAN MAXVALUE ENGINE = InnoDB) */";
        let b="CREATE TABLE p (i int) PARTITION BY RANGE (i+1) (PARTITION low VALUES LESS THAN (9), PARTITION high VALUES LESS THAN (MAXVALUE))";
        compare("p", a, b, true)?;
        for bad in [
            b.replace("9", "8"),
            b.replace("i+1", "i+2"),
            b.replace("high", "other"),
            "CREATE TABLE p(i int)".into(),
        ] {
            assert!(compare("p", a, &bad, true).is_err());
        }
        let key="CREATE TABLE p(i int) /*!50100 PARTITION BY KEY */ /*!50611 ALGORITHM = 1 */ /*!50100 (i) PARTITIONS 2 */";
        let plain = "CREATE TABLE p(i int) PARTITION BY KEY (i) PARTITIONS 2";
        assert!(compare("p", key, plain, true).is_err());
        compare("p", &key.replace("= 1", "= 2"), plain, true)
    }

    #[test]
    fn options_do_not_confuse_strings_with_ddl() -> Result<()> {
        let s="CREATE TABLE p (id int AUTO_INCREMENT PRIMARY KEY, v text COMMENT 'PARTITION BY') AUTO_INCREMENT=77 COMMENT='a''b'";
        compare("p", s, &s.replace("a''b", "a\\'b"), true)?;
        assert!(compare("p", s, &s.replace("a''b", "A''b"), true).is_err());
        assert!(compare("p", s, &s.replace("77", "78"), true).is_err());
        compare("p", s, &s.replace("77", "78"), false)
    }
}
