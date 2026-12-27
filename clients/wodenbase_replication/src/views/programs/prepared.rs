//! Read PREPARE text without running expressions on either server.
//! Track only consecutive assignments of known strings. Any other
//! statement or control-flow boundary invalidates the bindings.
use super::{identifier, word, BTreeMap};

const MAX_DEPTH: usize = 32;
// Repeated CONCAT(@x,@x) can expand far beyond the size of a routine.
const MAX_BYTES: usize = 4 * 1024 * 1024;

struct Strings {
    vars: BTreeMap<String, String>,
    remaining: usize,
    ansi: bool,
    escapes: bool,
}

impl Strings {
    fn literal(&self, token: &str) -> Option<String> {
        if token.len().saturating_sub(2) > self.remaining {
            return None;
        }
        crate::definition::string_literal(token, self.ansi, self.escapes)
    }

    fn variable(&self, t: &[&str], pos: &mut usize) -> Option<String> {
        if t.get(*pos) != Some(&"@") {
            return None;
        }
        let name = t.get(*pos + 1)?;
        let name = identifier(name, self.ansi).or_else(|| self.literal(name))?;
        *pos += 2;
        Some(name.to_ascii_lowercase())
    }

    fn append(&mut self, out: &mut String, s: &str) -> Option<()> {
        self.remaining = self.remaining.checked_sub(s.len())?;
        out.push_str(s);
        Some(())
    }

    fn expression(
        &mut self,
        t: &[&str],
        pos: &mut usize,
        out: &mut String,
        depth: usize,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let tok = *t.get(*pos)?;
        if tok == "@" {
            let name = self.variable(t, pos)?;
            let value = self.vars.get(&name)?;
            self.remaining = self.remaining.checked_sub(value.len())?;
            out.push_str(value);
        } else if tok == "(" || tok.eq_ignore_ascii_case("concat") {
            let concat = tok != "(";
            if concat {
                *pos += 1;
            }
            if t.get(*pos) != Some(&"(") {
                return None;
            }
            loop {
                *pos += 1;
                self.expression(t, pos, out, depth + 1)?;
                match t.get(*pos) {
                    Some(&",") if concat => continue,
                    Some(&")") => {
                        *pos += 1;
                        break;
                    }
                    _ => return None,
                }
            }
        } else {
            // SQL permits adjacent string literals.
            let start = *pos;
            while let Some(text) = t.get(*pos).and_then(|s| self.literal(s)) {
                self.append(out, &text)?;
                *pos += 1;
            }
            if *pos == start {
                return None;
            }
        }
        Some(())
    }

    fn value(&mut self, t: &[&str]) -> Option<String> {
        let mut out = String::new();
        let mut pos = 0;
        self.expression(t, &mut pos, &mut out, 0)?;
        (pos == t.len()).then_some(out)
    }

    fn assign(&mut self, t: &[&str]) -> Option<()> {
        if !word(t, 0, "SET") {
            return None;
        }
        let mut pos = 1;
        loop {
            let name = self.variable(t, &mut pos)?;
            if t.get(pos) == Some(&":") {
                pos += 1;
            }
            if t.get(pos) != Some(&"=") {
                return None;
            }
            pos += 1;
            let mut out = String::new();
            self.expression(t, &mut pos, &mut out, 0)?;
            self.vars.insert(name, out);
            match t.get(pos) {
                Some(&",") => pos += 1,
                None => return Some(()),
                _ => return None,
            }
        }
    }
}

// Keys refer to PREPARE token positions in the parent scanner, so its
// temporary table visibility applies at the correct point in the body.
pub(super) fn texts(
    t: &[&str],
    ansi: bool,
    escapes: bool,
    executable_comments: bool,
) -> BTreeMap<usize, Option<String>> {
    let mut state = Strings {
        vars: BTreeMap::new(),
        remaining: MAX_BYTES,
        ansi,
        escapes,
    };
    let mut result = BTreeMap::new();
    let mut start = 0;
    for stmt in t.split(|s| *s == ";") {
        let offset = start;
        start += stmt.len() + 1;
        if stmt.is_empty() {
            continue;
        }
        for (i, tok) in stmt.iter().enumerate() {
            if !tok.eq_ignore_ascii_case("PREPARE") || !word(stmt, i + 2, "FROM") {
                continue;
            }
            if i != 0 {
                state.vars.clear();
            }
            let value = if executable_comments {
                None
            } else {
                state.value(&stmt[i + 3..])
            };
            result.insert(offset + i, value);
        }
        // BEGIN may introduce an unconditional run of SET statements;
        // never propagate a binding into the next branch or past a call.
        let mut stmt = stmt;
        if word(stmt, 0, "BEGIN") {
            state.vars.clear();
            stmt = &stmt[1..];
        }
        if executable_comments || state.assign(stmt).is_none() {
            state.vars.clear();
        }
    }
    result
}
