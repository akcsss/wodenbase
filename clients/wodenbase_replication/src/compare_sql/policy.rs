//! Lexical framing and recursive MySQL query admission. Never render an AST for replay.
use super::*;
use sqlparser::{
    ast::*,
    dialect::MySqlDialect,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};
use std::{collections::BTreeSet, ops::ControlFlow};

pub const MAX_SQL: usize = 256 * 1024;
pub type Reject = &'static str;
type Check<T> = std::result::Result<T, Reject>;

#[derive(Clone)]
pub struct QueryInfo {
    pub tables: BTreeSet<String>,
    pub fully_qualified: bool,
    pub ordered: bool,
    pub pagination: Vec<(String, Vec<String>)>,
    pub template: [u8; 32],
}

// Return offsets into the original buffer, not a reconstructed SQL string.
pub fn split(text: &str, emit: impl FnMut(usize, &str) -> Result<()>) -> Result<()> {
    scan(text, false, emit)
}

fn scan(
    text: &str,
    reject_hints: bool,
    mut emit: impl FnMut(usize, &str) -> Result<()>,
) -> Result<()> {
    let b = text.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i < b.len() {
        let c = b[i];
        match c {
            b';' => {
                emit(start, &text[start..i])?;
                i += 1;
                start = i;
            }
            b'\'' | b'"' | b'`' => {
                i += 1;
                loop {
                    ensure!(i < b.len(), "unterminated quote at byte {start}");
                    let x = b[i];
                    i += 1;
                    if x == c {
                        if b.get(i) != Some(&c) {
                            break;
                        }
                        i += 1;
                    } else if x == b'\\' && c != b'`' {
                        i += 1;
                    }
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                if reject_hints {
                    ensure!(
                        !matches!(b.get(i + 2), Some(b'!' | b'+'))
                            && !text[i + 2..].starts_with("M!"),
                        "executable comment"
                    );
                }
                let n = text[i + 2..]
                    .find("*/")
                    .context("unterminated block comment")?;
                ensure!(
                    !text[i + 2..i + 2 + n].contains("/*"),
                    "ambiguous nested comment"
                );
                i += 4 + n;
            }
            b'#' | b'-'
                if c == b'#'
                    || (b.get(i + 1) == Some(&b'-')
                        && b.get(i + 2).is_some_and(u8::is_ascii_whitespace)) =>
            {
                i += memchr::memchr(b'\n', &b[i..]).unwrap_or(b.len() - i);
            }
            _ => i += 1,
        }
        ensure!(
            i - start <= MAX_SQL,
            "statement exceeds 256 KiB at byte {start}"
        );
    }
    emit(start, &text[start..])
}

pub fn one(raw: &str) -> Check<&str> {
    let mut found = None;
    let mut multiple = false;
    let mut offset = None;
    split(raw, |i, s| {
        if !s.trim().is_empty() {
            if found.is_some() {
                multiple = true;
            }
            found = Some(i..i + s.len());
            offset = Some(i);
        }
        Ok(())
    })
    .map_err(|_| "BAD_FRAMING")?;
    if multiple || offset.is_some_and(|i| i > 0) {
        return Err("MULTI_STATEMENT");
    }
    Ok(raw[found.ok_or("EMPTY")?].trim())
}

fn tokens(sql: &str) -> Check<([u8; 32], Vec<sqlparser::tokenizer::TokenWithSpan>)> {
    if sql.len() > MAX_SQL || sql.contains('\0') {
        return Err("BAD_TEXT");
    }
    // The MySQL tokenizer expands versioned comments before exposing tokens.
    // Check the original lexical boundaries first, preserving quoted literals.
    if sql.contains("/*") {
        scan(sql, true, |_, _| Ok(())).map_err(|_| "EXECUTABLE_COMMENT")?;
    }
    let dialect = MySqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|_| "LEXICAL_ERROR")?;
    let mut h = blake3::Hasher::new();
    let mut first = true;
    let mut depth = 0usize;
    let mut count = 0;
    let mut spaced_function = false;
    let mut sensitive_name = false;
    for t in &tokens {
        if matches!(t.token, Token::Whitespace(_)) {
            spaced_function |= sensitive_name;
        } else {
            if spaced_function && t.token == Token::LParen {
                return Err("AMBIGUOUS_FUNCTION");
            }
            spaced_function = false;
            sensitive_name = false;
        }
        let part = match &t.token {
            Token::Whitespace(w) => {
                let w = w.to_string();
                if w.starts_with("/*!") || w.starts_with("/*+") || w.starts_with("/*M!") {
                    return Err("EXECUTABLE_COMMENT");
                }
                if w.starts_with("--") && !w.as_bytes().get(2).is_some_and(u8::is_ascii_whitespace)
                {
                    return Err("AMBIGUOUS_COMMENT");
                }
                continue;
            }
            Token::Word(w) => {
                let upper = w.value.to_ascii_uppercase();
                sensitive_name = matches!(
                    upper.as_str(),
                    "COUNT"
                        | "MAX"
                        | "MIN"
                        | "SUM"
                        | "TRIM"
                        | "SUBSTRING"
                        | "SUBSTR"
                        | "CAST"
                        | "POSITION"
                        | "EXTRACT"
                );
                if w.quote_style.is_none() && w.value.contains('@') {
                    return Err("SIDE_EFFECT_OR_STATE");
                }
                if first && matches!(upper.as_str(), "DELIMITER" | "SOURCE" | "USE") {
                    return Err("CLIENT_DIRECTIVE");
                }
                if first && upper=="CREATE" && tokens.iter().any(|t| matches!(&t.token,Token::Word(w) if w.quote_style.is_none() && matches!(w.value.to_ascii_uppercase().as_str(),"PROCEDURE"|"TRIGGER"|"FUNCTION"|"EVENT"))) {
                    return Err("COMPOUND_DDL")
                }
                if first && !matches!(upper.as_str(), "SELECT" | "WITH") {
                    return Err("NOT_QUERY");
                }
                if w.quote_style.is_none()
                    && matches!(
                        upper.as_str(),
                        "INTO"
                            | "LOCK"
                            | "SQL_CALC_FOUND_ROWS"
                            | "CURRENT_TIMESTAMP"
                            | "CURRENT_DATE"
                            | "CURRENT_TIME"
                            | "CURRENT_USER"
                            | "LOCALTIME"
                            | "LOCALTIMESTAMP"
                            | "UTC_TIMESTAMP"
                            | "UTC_TIME"
                            | "UTC_DATE"
                    )
                {
                    return Err("SIDE_EFFECT_OR_STATE");
                }
                if w.quote_style.is_none() && w.keyword != sqlparser::keywords::Keyword::NoKeyword {
                    upper
                } else {
                    w.to_string()
                }
            }
            Token::Number(n, _) => if n.contains(['e', 'E']) {
                "?float"
            } else if n.contains('.') {
                "?decimal"
            } else {
                "?integer"
            }
            .into(),
            Token::SingleQuotedString(_) | Token::DoubleQuotedString(_) => "?text".into(),
            Token::HexStringLiteral(_) => "?hex".into(),
            Token::LParen => {
                depth += 1;
                if depth > 64 {
                    return Err("TOO_DEEP");
                }
                "(".into()
            }
            Token::RParen => {
                depth = depth.checked_sub(1).ok_or("BAD_FRAMING")?;
                ")".into()
            }
            Token::Placeholder(_) => return Err("UNBOUND_PARAMETER"),
            x => {
                let value = x.to_string();
                if value.starts_with('@')
                    || value == ":="
                    || value == ";"
                    || value == "\\"
                    || value == "?"
                {
                    return Err("SIDE_EFFECT_OR_STATE");
                }
                value
            }
        };
        first = false;
        count += 1;
        if count > 4096 {
            return Err("TOKEN_LIMIT");
        }
        h.update(&(part.len() as u32).to_le_bytes());
        h.update(part.as_bytes());
    }
    if first {
        return Err("EMPTY");
    }
    Ok((*h.finalize().as_bytes(), tokens))
}

fn body_ok(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(s) => {
            s.into.is_none()
                && s.optimizer_hint.is_none()
                && s.select_modifiers.is_none()
                && s.top.is_none()
                && s.lateral_views.is_empty()
        }
        SetExpr::Query(_) => true,
        SetExpr::SetOperation { left, right, .. } => body_ok(left) && body_ok(right),
        _ => false,
    }
}
fn table_name<'a>(name: &'a ObjectName, db: &str) -> Check<&'a str> {
    if name.0.len() == 2 && name.0[0].as_ident().is_none_or(|x| x.value != db) {
        return Err("CROSS_SCHEMA");
    }
    if !(1..=2).contains(&name.0.len()) {
        return Err("CROSS_SCHEMA");
    }
    let id = name
        .0
        .last()
        .and_then(|p| p.as_ident())
        .ok_or("UNKNOWN_TABLE")?;
    if id.value.eq_ignore_ascii_case("dual") || id.value.is_empty() {
        return Err("NO_TABLE");
    }
    Ok(&id.value)
}

fn pagination(q: &Query, db: &str) -> Check<(String, Vec<String>)> {
    let err = "UNSTABLE_LIMIT";
    let s = q.body.as_select().ok_or(err)?;
    let [from] = s.from.as_slice() else {
        return Err(err);
    };
    let TableFactor::Table { name, .. } = &from.relation else {
        return Err(err);
    };
    if !from.joins.is_empty()
        || q.with.is_some()
        || s.projection
            .iter()
            .any(|p| matches!(p, SelectItem::ExprWithAlias { .. }))
    {
        return Err(err);
    }
    let OrderByKind::Expressions(items) = &q.order_by.as_ref().ok_or(err)?.kind else {
        return Err(err);
    };
    let mut cols = Vec::new();
    for item in items {
        let col = match &item.expr {
            Expr::Identifier(id) => id,
            Expr::CompoundIdentifier(ids) => ids.last().ok_or(err)?,
            _ => return Err(err),
        };
        cols.push(col.value.to_lowercase());
    }
    Ok((table_name(name, db)?.to_owned(), cols))
}

struct Guard<'a> {
    db: &'a str,
    info: QueryInfo,
    scopes: Vec<Vec<(String, bool)>>,
}
type Flow = ControlFlow<Reject>;
impl Visitor for Guard<'_> {
    type Break = Reject;
    fn pre_visit_query(&mut self, q: &Query) -> Flow {
        if !body_ok(&q.body)
            || !q.locks.is_empty()
            || q.fetch.is_some()
            || q.for_clause.is_some()
            || q.settings.is_some()
            || q.format_clause.is_some()
            || !q.pipe_operators.is_empty()
        {
            return ControlFlow::Break("UNSUPPORTED_QUERY");
        }
        if q.limit_clause.is_some() {
            match pagination(q, self.db) {
                Ok(key) => self.info.pagination.push(key),
                Err(e) => return ControlFlow::Break(e),
            }
        }
        let mut scope = vec![];
        if let Some(w) = &q.with {
            if w.recursive {
                return ControlFlow::Break("RECURSIVE_CTE");
            }
            for c in &w.cte_tables {
                scope.push((c.alias.name.value.to_lowercase(), false))
            }
        }
        self.scopes.push(scope);
        ControlFlow::Continue(())
    }
    fn post_visit_query(&mut self, _: &Query) -> Flow {
        if self.scopes.pop().unwrap().iter().any(|(_, used)| !*used) {
            return ControlFlow::Break("UNUSED_CTE");
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_table_factor(&mut self, t: &TableFactor) -> Flow {
        match t {
            TableFactor::Table {
                name,
                args: None,
                sample: None,
                version: None,
                with_hints,
                ..
            } if with_hints.is_empty() => {
                let table = match table_name(name, self.db) {
                    Ok(s) => s,
                    Err(e) => return ControlFlow::Break(e),
                };
                if name.0.len() == 1 {
                    let key = table.to_lowercase();
                    if let Some((_, used)) = self
                        .scopes
                        .iter_mut()
                        .rev()
                        .flatten()
                        .find(|(s, _)| *s == key)
                    {
                        *used = true;
                        return ControlFlow::Continue(());
                    }
                }
                self.info.fully_qualified &= name.0.len() == 2;
                self.info.tables.insert(table.into());
            }
            TableFactor::Derived { sample: None, .. } | TableFactor::NestedJoin { .. } => {}
            _ => return ControlFlow::Break("UNSUPPORTED_TABLE"),
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_expr(&mut self, x: &Expr) -> Flow {
        use Expr::*;
        match x {
            Function(f) => {
                let Some(id) = f.name.0.first().and_then(|p| p.as_ident()) else {
                    return ControlFlow::Break("UNKNOWN_FUNCTION");
                };
                let n = id.value.to_ascii_uppercase();
                let FunctionArguments::List(args) = &f.args else {
                    return ControlFlow::Break("UNKNOWN_FUNCTION");
                };
                let arity = args.args.len();
                let allowed = match n.as_str() {
                    "IF" => arity == 3,
                    "IFNULL" | "NULLIF" | "LEFT" | "RIGHT" | "MOD" => arity == 2,
                    "ROUND" => (1..=2).contains(&arity),
                    "SUBSTRING" | "SUBSTR" => (2..=3).contains(&arity),
                    "COALESCE" | "CONCAT" => arity > 0,
                    "JSON_EXTRACT" | "CONCAT_WS" | "GREATEST" | "LEAST" => arity >= 2,
                    "COUNT" => {
                        arity == 1
                            || (arity > 1
                                && args.duplicate_treatment == Some(DuplicateTreatment::Distinct))
                    }
                    "SUM" | "AVG" | "MIN" | "MAX" | "ABS" | "CHAR_LENGTH" | "LENGTH" | "LOWER"
                    | "UPPER" | "DATE" | "YEAR" | "MONTH" | "DAY" | "JSON_UNQUOTE" | "TRIM"
                    | "FLOOR" | "CEIL" | "CEILING" | "HEX" => arity == 1,
                    _ => false,
                };
                if let Some(over) = &f.over {
                    if !matches!(over,WindowType::WindowSpec(w) if w.window_name.is_none() && w.window_frame.is_none())
                    {
                        return ControlFlow::Break("UNSTABLE_WINDOW");
                    }
                }
                if f.name.0.len() != 1
                    || id.quote_style.is_some()
                    || !allowed
                    || f.uses_odbc_syntax
                    || !matches!(f.parameters, FunctionArguments::None)
                    || !args.clauses.is_empty()
                    || f.filter.is_some()
                    || !f.within_group.is_empty()
                {
                    return ControlFlow::Break("UNKNOWN_FUNCTION");
                }
            }
            Identifier(_)
            | CompoundIdentifier(_)
            | IsFalse(_)
            | IsTrue(_)
            | IsNull(_)
            | IsNotNull(_)
            | IsNotTrue(_)
            | IsNotFalse(_)
            | IsUnknown(_)
            | IsNotUnknown(_)
            | InList { .. }
            | InSubquery { .. }
            | Between { .. }
            | BinaryOp { .. }
            | Like { .. }
            | RLike { .. }
            | UnaryOp { .. }
            | Convert { .. }
            | Cast { .. }
            | Extract { .. }
            | Ceil { .. }
            | Floor { .. }
            | Position { .. }
            | Substring { .. }
            | Trim { .. }
            | Collate { .. }
            | Nested(_)
            | Value(_)
            | TypedString(_)
            | Case { .. }
            | Exists { .. }
            | Subquery(_)
            | Tuple(_)
            | Interval(_)
            | Wildcard(_)
            | QualifiedWildcard(..) => {}
            _ => return ControlFlow::Break("UNSUPPORTED_EXPR"),
        }
        ControlFlow::Continue(())
    }
}

pub fn check(sql: &str, db: &str) -> Check<QueryInfo> {
    let (template, tokens) = tokens(sql)?;
    let stmts = Parser::new(&MySqlDialect {})
        .with_recursion_limit(64)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|_| "UNSUPPORTED_AST")?;
    let [Statement::Query(q)] = stmts.as_slice() else {
        return Err("NOT_QUERY");
    };
    let mut guard = Guard {
        db,
        scopes: vec![],
        info: QueryInfo {
            tables: BTreeSet::new(),
            fully_qualified: true,
            ordered: q.order_by.is_some(),
            pagination: vec![],
            template,
        },
    };
    if let ControlFlow::Break(reason) = q.visit(&mut guard) {
        return Err(reason);
    }
    if guard.info.tables.is_empty() {
        return Err("NO_TABLE");
    }
    Ok(guard.info)
}

#[test]
fn only_table_reads() {
    for sql in [
        "select * from t",
        "select '/*! literal */' from t",
        "select sum(id) over(partition by v) from t",
        "WITH x AS (SELECT v FROM db.t) SELECT * FROM x",
        "select (select max(v) from t)",
        "select a from t union select b from u",
        "select count(*) from t where a=';?@'",
        "select * from t order by id limit 2",
    ] {
        assert!(
            check(sql, "db").is_ok(),
            "{sql}: {:?}",
            check(sql, "db").err()
        );
    }
    for sql in [
        "select 1",
        "select 1 from dual",
        "select 'from t'",
        "select * from (select 2) x",
        "with x as (select 1) select * from x",
        "with x as (select * from t) select 1",
        "set @a=1",
        "show tables",
        "desc t",
        "explain select * from t",
        "help select",
        "delete from t",
        "create table t as select * from u",
        "select * from t for update",
        "select * from t where id in (select id from other.t)",
        "select * from t limit 1",
        "select sleep(1) from t",
        "select * from t where id=?",
        "select * from t into outfile 'x'",
        "select * from t /*! LIMIT 1 */",
        "select * from t union select f() from u",
        "select @v from t",
        "select id from t /*! WHERE id = 1 */",
        "select count (*) from t",
        "select sum(id) over(order by id rows 1 preceding) from t",
        "select * from t;drop table t",
    ] {
        assert!(check(sql, "db").is_err(), "{sql}")
    }
}
