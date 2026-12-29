//! MySQL JSON path expressions, evaluated directly against `jsonb` bytes.
//!
//! Supported syntax (a practical superset of the previous text engine):
//!
//! ```text
//!   $                 the document root
//!   .name             member by key (unquoted)
//!   ."quoted name"    member by key (quoted; supports \" and \\)
//!   .*                all members of an object
//!   [N]               array element N
//!   [last]            last array element
//!   [last - N]        N-from-last array element
//!   [M to N]          inclusive array range (either bound may use `last`)
//!   [*]               all elements of an array
//!   **                recursive descent (must be followed by another leg)
//! ```
//!
//! Evaluation returns every matching node. A path that contains a wildcard
//! or `**` is flagged via [`JsonPath::has_wildcard`] so callers can apply
//! MySQL's "auto-wrap multiple matches into an array" rule.

use super::json_err;
use super::jsonb::{ArrayIter, JsonbRef, ObjectIter};
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::types::QueryError;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Leg {
    Member(String),
    MemberWild,
    Index(IdxSpec),
    Range(IdxSpec, IdxSpec),
    IndexWild,
    Recursive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdxSpec {
    FromStart(usize),
    FromLast(usize),
}

/// A concrete (wildcard-free) navigation leg. The mutators
/// (JSON_SET/INSERT/REPLACE/REMOVE/ARRAY_APPEND/ARRAY_INSERT), JSON_CONTAINS
/// and JSON_VALUE require a path that addresses at most one location; MySQL
/// rejects `*` / `**` / `[*]` there with error 3149.
#[derive(Debug, Clone)]
pub(crate) enum ConcreteLeg<'a> {
    /// `.key` / `."quoted key"`.
    Member(&'a str),
    /// `[N]` counted from the start of the array.
    Index(usize),
    /// `[last]` (offset 0) / `[last - N]` counted from the end.
    IndexFromLast(usize),
}

#[derive(Debug, Clone)]
pub(crate) struct JsonPath {
    legs: Vec<Leg>,
    pub(crate) has_wildcard: bool,
}

pub(crate) struct PathMatches<'a> {
    nodes: smallvec::SmallVec<[JsonbRef<'a>; 8]>,
    _memory: Option<ScopedCharge>,
}

impl<'a> std::ops::Deref for PathMatches<'a> {
    type Target = [JsonbRef<'a>];
    fn deref(&self) -> &Self::Target {
        &self.nodes
    }
}

// A frame retains the next sibling and its path position, never the full
// child list. Concrete legs need no frame.
enum Children<'a> {
    Array(ArrayIter<'a>),
    Range(std::iter::Take<std::iter::Skip<ArrayIter<'a>>>),
    Object(ObjectIter<'a>),
}

impl<'a> Children<'a> {
    fn next(&mut self) -> Option<JsonbRef<'a>> {
        match self {
            Self::Array(iter) => iter.next(),
            Self::Range(iter) => iter.next(),
            Self::Object(iter) => iter.next().map(|(_, value)| value),
        }
    }
}

impl JsonPath {
    /// Parse a MySQL JSON path. Returns error 3143 on malformed input,
    /// matching MySQL's "Invalid JSON path expression" error.
    pub(crate) fn parse(path: &str) -> Result<JsonPath, QueryError> {
        let path = path.trim();
        let bytes = path.as_bytes();
        if bytes.first() != Some(&b'$') {
            return Err(invalid_path(path));
        }
        let mut legs = Vec::new();
        let mut has_wildcard = false;
        let mut i = 1;
        let n = bytes.len();
        while i < n {
            match bytes[i] {
                b' ' | b'\t' | b'\n' | b'\r' => {
                    i += 1;
                }
                b'.' => {
                    i += 1;
                    skip_ws(bytes, &mut i);
                    if i >= n {
                        return Err(invalid_path(path));
                    }
                    if bytes[i] == b'*' {
                        legs.push(Leg::MemberWild);
                        has_wildcard = true;
                        i += 1;
                    } else if bytes[i] == b'"' {
                        let key = parse_quoted_key(bytes, &mut i, path)?;
                        legs.push(Leg::Member(key));
                    } else {
                        let start = i;
                        while i < n
                            && !matches!(
                                bytes[i],
                                b'.' | b'[' | b'*' | b' ' | b'\t' | b'\n' | b'\r'
                            )
                        {
                            i += 1;
                        }
                        if i == start {
                            return Err(invalid_path(path));
                        }
                        let raw = &path[start..i];
                        let key = if raw.contains('\\') {
                            // Unquoted identifiers use the same escape grammar
                            // as quoted keys. Validate the decoded identifier.
                            serde_json::from_str::<String>(&format!("\"{raw}\"")).map_err(
                                |err| invalid_path_at(path, start + err.column().saturating_sub(2)),
                            )?
                        } else {
                            raw.to_owned()
                        };
                        if !valid_unquoted_member(&key) {
                            return Err(invalid_path_at(path, start));
                        }
                        legs.push(Leg::Member(key));
                    }
                }
                b'[' => {
                    i += 1;
                    skip_ws(bytes, &mut i);
                    if i < n && bytes[i] == b'*' {
                        i += 1;
                        skip_ws(bytes, &mut i);
                        if i >= n || bytes[i] != b']' {
                            return Err(invalid_path(path));
                        }
                        i += 1;
                        legs.push(Leg::IndexWild);
                        has_wildcard = true;
                    } else {
                        let first = parse_index_spec(bytes, &mut i, path)?;
                        skip_ws(bytes, &mut i);
                        if consume_keyword(bytes, &mut i, b"to") {
                            if !bytes[i - 3].is_ascii_whitespace()
                                || !bytes.get(i).is_some_and(u8::is_ascii_whitespace)
                            {
                                return Err(invalid_path_at(path, i));
                            }
                            skip_ws(bytes, &mut i);
                            let last = parse_index_spec(bytes, &mut i, path)?;
                            skip_ws(bytes, &mut i);
                            if range_is_statically_descending(first, last) {
                                return Err(invalid_path_at(path, i));
                            }
                            expect(bytes, &mut i, b']', path)?;
                            legs.push(Leg::Range(first, last));
                            has_wildcard = true;
                        } else {
                            expect(bytes, &mut i, b']', path)?;
                            legs.push(Leg::Index(first));
                        }
                    }
                }
                b'*' => {
                    // `**` recursive descent.
                    if i + 1 < n && bytes[i + 1] == b'*' && bytes.get(i + 2) != Some(&b'*') {
                        legs.push(Leg::Recursive);
                        has_wildcard = true;
                        i += 2;
                    } else {
                        return Err(invalid_path(path));
                    }
                }
                _ => return Err(invalid_path(path)),
            }
        }
        // MySQL forbids a path that ends in `**`.
        if matches!(legs.last(), Some(Leg::Recursive)) {
            return Err(invalid_path(path));
        }
        Ok(JsonPath { legs, has_wildcard })
    }

    /// Navigate a concrete path without a result vector or traversal stack.
    /// Callers retain the general evaluator for wildcards, ranges and descent.
    pub(crate) fn eval_one<'a>(&self, node: JsonbRef<'a>) -> Option<JsonbRef<'a>> {
        self.eval_one_mode::<true>(node)
    }

    pub(crate) fn eval_one_without_auto_wrap<'a>(
        &self,
        node: JsonbRef<'a>,
    ) -> Option<JsonbRef<'a>> {
        self.eval_one_mode::<false>(node)
    }

    fn eval_one_mode<'a, const AUTO_WRAP: bool>(&self, node: JsonbRef<'a>) -> Option<JsonbRef<'a>> {
        Self::navigate::<AUTO_WRAP>(node, &self.legs)
    }

    fn navigate<'a, const AUTO_WRAP: bool>(
        mut node: JsonbRef<'a>,
        legs: &[Leg],
    ) -> Option<JsonbRef<'a>> {
        for leg in legs {
            node = match leg {
                Leg::Member(key) => node.get(key)?,
                Leg::Index(spec) => resolve_index::<AUTO_WRAP>(node, *spec)?,
                _ => return None,
            };
        }
        Some(node)
    }

    /// Evaluate the concrete arguments of a multi-path extraction together.
    /// Each request keeps its original output slot, even when separated by
    /// wildcard results in the SQL. Missing paths leave that slot empty.
    pub(crate) fn eval_many<'a, 'p>(
        root: JsonbRef<'a>,
        paths: impl ExactSizeIterator<Item = (usize, &'p Self)>,
        slots: &mut [Option<JsonbRef<'a>>],
    ) -> Result<(), QueryError> {
        let mut memory = ScopedCharge::tracked();
        let mut pending = smallvec::SmallVec::<[Request<'a, 'p>; 8]>::new();
        if paths.len() > pending.capacity() {
            memory.cover(paths.len().saturating_mul(std::mem::size_of::<Request>()))?;
            pending.reserve_exact(paths.len());
        }
        for (slot, path) in paths {
            debug_assert!(!path.has_wildcard);
            pending.push(Request {
                slot,
                node: Some(root),
                rest: &path.legs,
                rank: 0,
                key: "",
            });
        }
        while !pending.is_empty() {
            if pending.len() == 1 {
                let item = &pending[0];
                slots[item.slot] = item.node.and_then(|n| Self::navigate::<true>(n, item.rest));
                break;
            }
            pending.retain_mut(|item| item.advance(slots));
            pending.sort_unstable_by_key(|q| (q.node.unwrap().identity(), q.rank, q.key));
            for group in pending
                .chunk_by_mut(|a, b| a.node.unwrap().identity() == b.node.unwrap().identity())
            {
                let parent = group[0].node.unwrap();
                if parent.is_array() {
                    scan_group(
                        group,
                        parent.array_iter().enumerate().map(|(i, v)| (i, "", v)),
                    )?;
                } else {
                    scan_group(group, parent.object_iter().map(|(k, v)| (k.len(), k, v)))?;
                }
            }
        }
        Ok(())
    }

    /// A single array reached without branching. Let JSON_TABLE advance
    /// over its elements without building an intermediate match list.
    pub(crate) fn wildcard_array<'a>(&self, root: JsonbRef<'a>) -> Option<Option<JsonbRef<'a>>> {
        let (Leg::IndexWild, prefix) = self.legs.split_last()? else {
            return None;
        };
        if !prefix
            .iter()
            .all(|leg| matches!(leg, Leg::Member(_) | Leg::Index(_)))
        {
            return None;
        }
        Some(Self::navigate::<true>(root, prefix))
    }

    pub(super) fn array_member(&self) -> Option<Option<&str>> {
        match self.legs.as_slice() {
            [Leg::IndexWild] => Some(None),
            [Leg::Member(key), Leg::IndexWild] => Some(Some(key)),
            _ => None,
        }
    }

    pub(super) fn member(&self) -> Option<&str> {
        match self.legs.as_slice() {
            [Leg::Member(key)] => Some(key),
            _ => None,
        }
    }

    pub(crate) fn array_wildcard(&self) -> bool {
        matches!(self.legs.as_slice(), [Leg::IndexWild])
    }

    pub(crate) fn first_matches<'a>(
        &self,
        root: JsonbRef<'a>,
        limit: usize,
    ) -> Result<PathMatches<'a>, QueryError> {
        if limit == 0 {
            return Ok(PathMatches {
                nodes: smallvec::SmallVec::new(),
                _memory: None,
            });
        }
        if !self.has_wildcard {
            return self.eval(root);
        }
        if self.array_wildcard() && limit <= 8 {
            return Ok(PathMatches {
                nodes: root.array_iter().take(limit).collect(),
                _memory: None,
            });
        }
        self.eval_general_limited::<true>(root, limit)
    }

    /// All nodes matching the path under `root`, in document order.
    pub(crate) fn eval<'a>(&self, root: JsonbRef<'a>) -> Result<PathMatches<'a>, QueryError> {
        self.eval_mode::<true>(root)
    }

    pub(crate) fn eval_without_auto_wrap<'a>(
        &self,
        root: JsonbRef<'a>,
    ) -> Result<PathMatches<'a>, QueryError> {
        self.eval_mode::<false>(root)
    }

    fn eval_mode<'a, const AUTO_WRAP: bool>(
        &self,
        root: JsonbRef<'a>,
    ) -> Result<PathMatches<'a>, QueryError> {
        if !self.has_wildcard {
            return Ok(PathMatches {
                nodes: self.eval_one_mode::<AUTO_WRAP>(root).into_iter().collect(),
                _memory: None,
            });
        }
        self.eval_general::<AUTO_WRAP>(root)
    }

    fn eval_general<'a, const AUTO_WRAP: bool>(
        &self,
        root: JsonbRef<'a>,
    ) -> Result<PathMatches<'a>, QueryError> {
        self.eval_general_limited::<AUTO_WRAP>(root, usize::MAX)
    }
    fn eval_general_limited<'a, const AUTO_WRAP: bool>(
        &self,
        root: JsonbRef<'a>,
        limit: usize,
    ) -> Result<PathMatches<'a>, QueryError> {
        let mut memory = ScopedCharge::tracked();
        let mut nodes = smallvec::SmallVec::<[JsonbRef<'a>; 8]>::new();
        self.visit::<AUTO_WRAP>(root, memory.sibling(), |node| {
            if nodes.len() == nodes.capacity() {
                // Account for old and new buffers while SmallVec grows.
                memory.cover(
                    nodes
                        .len()
                        .saturating_mul(3 * std::mem::size_of::<JsonbRef>()),
                )?;
            }
            nodes.push(node);
            Ok(nodes.len() < limit)
        })?;
        Ok(PathMatches {
            nodes,
            _memory: Some(memory),
        })
    }

    /// JSON_LENGTH counts wildcard results without retaining their slices.
    pub(crate) fn count_matches(&self, root: JsonbRef<'_>) -> Result<usize, QueryError> {
        if let Some(array) = self.wildcard_array(root) {
            return Ok(array
                .filter(JsonbRef::is_array)
                .and_then(|n| n.container_len())
                .unwrap_or(0));
        }
        let mut count = 0;
        self.visit::<true>(root, ScopedCharge::tracked(), |_| {
            count += 1;
            Ok(true)
        })?;
        Ok(count)
    }

    /// Visit distinct matches in document order until the consumer stops.
    /// The step count also drives cancellation and lets tests verify early exit.
    fn visit<'a, const AUTO_WRAP: bool>(
        &self,
        root: JsonbRef<'a>,
        mut stack_memory: ScopedCharge,
        mut emit: impl FnMut(JsonbRef<'a>) -> Result<bool, QueryError>,
    ) -> Result<usize, QueryError> {
        let mut seen_memory = stack_memory.sibling();
        let first_recursive = self
            .legs
            .iter()
            .position(|leg| matches!(leg, Leg::Recursive));
        // With multiple ** legs, a later descent can start inside a subtree
        // already traversed for the same suffix. Cache one such interval per
        // leg. Forgetting an older interval can only cost another traversal.
        type Subtree = (usize, std::ops::Range<usize>);
        let mut covered = smallvec::SmallVec::<[Subtree; 4]>::new();
        let mut covered_memory = stack_memory.sibling();
        let mut seen = smallvec::SmallVec::<[usize; 8]>::new();
        let mut overflow: Option<std::collections::HashSet<usize>> = None;
        type Frame<'a> = (Children<'a>, usize, bool);
        let mut stack = smallvec::SmallVec::<[Frame<'a>; 8]>::new();
        let mut pending = Some((root, 0usize));
        let mut steps = 0usize;
        loop {
            let (node, pos, descending) = if let Some((node, pos)) = pending.take() {
                (node, pos, false)
            } else if let Some((children, resume, recursive)) = stack.last_mut() {
                let Some(child) = children.next() else {
                    stack.pop();
                    continue;
                };
                (child, *resume, *recursive)
            } else {
                break;
            };
            steps += 1;
            if steps & 1023 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            let Some(leg) = self.legs.get(pos) else {
                if first_recursive.is_some() {
                    let id = node.identity();
                    if let Some(set) = &mut overflow {
                        if set.len() == set.capacity() {
                            seen_memory.cover(set.len().saturating_mul(128))?;
                        }
                        if !set.insert(id) {
                            continue;
                        }
                    } else if seen.contains(&id) {
                        continue;
                    } else if seen.len() < seen.capacity() {
                        seen.push(id);
                    } else {
                        seen_memory.cover(16 * 64)?;
                        let mut set: std::collections::HashSet<_> = seen.iter().copied().collect();
                        set.insert(id);
                        overflow = Some(set);
                    }
                }
                if !emit(node)? {
                    break;
                }
                continue;
            };
            let next = pos + 1;
            let (children, resume) = match leg {
                Leg::Member(key) => {
                    pending = node.get(key).map(|child| (child, next));
                    continue;
                }
                Leg::Index(spec) => {
                    pending = resolve_index::<AUTO_WRAP>(node, *spec).map(|child| (child, next));
                    continue;
                }
                Leg::Range(first, last) => {
                    if !node.is_array() {
                        if AUTO_WRAP && resolve_range(*first, *last, 1).is_some() {
                            pending = Some((node, next));
                        }
                        continue;
                    }
                    let Some((start, end)) =
                        resolve_range(*first, *last, node.container_len().unwrap_or(0))
                    else {
                        continue;
                    };
                    (
                        Children::Range(node.array_iter().skip(start).take(end - start + 1)),
                        next,
                    )
                }
                Leg::MemberWild | Leg::IndexWild | Leg::Recursive => {
                    // Recursive descent processes the node before its children,
                    // then resumes the same leg for every strict child.
                    let recursive = matches!(leg, Leg::Recursive);
                    if recursive {
                        if !descending && first_recursive != Some(pos) {
                            // Depth-first evaluation completes a descent before
                            // another path can enter this leg from above.
                            let start = node.identity();
                            let subtree = start..start + node.as_bytes().len();
                            if let Some((_, prior)) =
                                covered.iter_mut().find(|(leg, _)| *leg == pos)
                            {
                                if prior.contains(&start) {
                                    continue;
                                }
                                *prior = subtree;
                            } else {
                                if covered.len() == covered.capacity() {
                                    covered_memory.cover(
                                        covered
                                            .len()
                                            .saturating_mul(3 * std::mem::size_of::<Subtree>()),
                                    )?;
                                }
                                covered.push((pos, subtree));
                            }
                        }
                        pending = Some((node, next));
                    }
                    let children = if node.is_array() && !matches!(leg, Leg::MemberWild) {
                        Children::Array(node.array_iter())
                    } else if node.is_object() && !matches!(leg, Leg::IndexWild) {
                        Children::Object(node.object_iter())
                    } else {
                        continue;
                    };
                    (children, if recursive { pos } else { next })
                }
            };
            if stack.len() == stack.capacity() {
                stack_memory.cover(stack.len().saturating_mul(3 * std::mem::size_of::<Frame>()))?;
            }
            stack.push((children, resume, resume == pos));
        }
        Ok(steps)
    }

    /// JSON_SEARCH keeps last-relative indices for concrete scopes only.
    /// Wildcard/range scopes report the actual absolute location of each hit.
    pub(crate) fn relative_search_prefix(&self) -> Option<String> {
        use std::fmt::Write;
        if self.has_wildcard
            || !self
                .legs
                .iter()
                .any(|l| matches!(l, Leg::Index(IdxSpec::FromLast(_))))
        {
            return None;
        }
        let mut out = String::from("$");
        for leg in &self.legs {
            match leg {
                Leg::Member(key) => append_json_path_key_leg(key, &mut out),
                Leg::Index(IdxSpec::FromStart(i)) => write!(out, "[{i}]").unwrap(),
                Leg::Index(IdxSpec::FromLast(0)) => out.push_str("[last]"),
                Leg::Index(IdxSpec::FromLast(i)) => write!(out, "[last-{i}]").unwrap(),
                _ => unreachable!("concrete path"),
            }
        }
        Some(out)
    }

    /// The path as concrete navigation legs, or error 3149 if it contains a
    /// wildcard / recursive-descent token. Used by the single-location
    /// operations (mutators, JSON_CONTAINS, JSON_VALUE) that MySQL forbids
    /// from using `*`, `**`, or `[*]`.
    pub(crate) fn concrete_legs(
        &self,
    ) -> Result<smallvec::SmallVec<[ConcreteLeg<'_>; 8]>, QueryError> {
        let mut out = smallvec::SmallVec::with_capacity(self.legs.len());
        for leg in &self.legs {
            out.push(match leg {
                Leg::Member(key) => ConcreteLeg::Member(key),
                Leg::Index(IdxSpec::FromStart(i)) => ConcreteLeg::Index(*i),
                Leg::Index(IdxSpec::FromLast(off)) => ConcreteLeg::IndexFromLast(*off),
                Leg::MemberWild | Leg::IndexWild | Leg::Range(_, _) | Leg::Recursive => {
                    return Err(json_err(
                        crate::error::catalog::ER_INVALID_JSON_PATH_WILDCARD,
                        "In this situation, path expressions may not contain the * and ** \
                         tokens or an array range.",
                    ));
                }
            });
        }
        Ok(out)
    }
}

// For object members (rank,key) is the JSONB storage order. For arrays
// rank is the resolved physical index, so [last] and [n-1] share a read.
struct Request<'a, 'p> {
    slot: usize,
    node: Option<JsonbRef<'a>>,
    rest: &'p [Leg],
    rank: usize,
    key: &'p str,
}

impl<'a> Request<'a, '_> {
    fn advance(&mut self, slots: &mut [Option<JsonbRef<'a>>]) -> bool {
        let Some(node) = self.node else { return false };
        while let Some((leg, rest)) = self.rest.split_first() {
            self.rest = rest;
            match leg {
                Leg::Member(key) if node.is_object() => {
                    self.rank = key.len();
                    self.key = key;
                }
                Leg::Index(spec) if node.is_array() => {
                    let len = node.container_len().unwrap_or(0);
                    let Some(index) = spec.resolve(len) else {
                        return false;
                    };
                    self.rank = index;
                    self.key = "";
                }
                // Virtual singleton array access does not consume a physical
                // level and must not split a group of sibling members.
                Leg::Index(spec) if spec.resolve(1).is_some() => continue,
                _ => return false,
            }
            return true;
        }
        slots[self.slot] = Some(node);
        false
    }
}

fn scan_group<'a>(
    pending: &mut [Request<'a, '_>],
    children: impl Iterator<Item = (usize, &'a str, JsonbRef<'a>)>,
) -> Result<(), QueryError> {
    let mut cursor = 0;
    for (visited, (rank, key, node)) in children.enumerate() {
        if visited & 1023 == 1023 {
            crate::engine::cancel::check_cancelled()?;
        }
        while let Some(request) = pending.get_mut(cursor) {
            match (request.rank, request.key).cmp(&(rank, key)) {
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Equal => request.node = Some(node),
                std::cmp::Ordering::Less => request.node = None,
            }
            cursor += 1;
        }
        if cursor == pending.len() {
            return Ok(());
        }
    }
    for request in &mut pending[cursor..] {
        request.node = None;
    }
    Ok(())
}

impl IdxSpec {
    fn resolve(self, len: usize) -> Option<usize> {
        match self {
            Self::FromStart(i) => (i < len).then_some(i),
            Self::FromLast(off) => len.checked_sub(1)?.checked_sub(off),
        }
    }
}

fn resolve_index<const AUTO_WRAP: bool>(node: JsonbRef<'_>, spec: IdxSpec) -> Option<JsonbRef<'_>> {
    if node.is_array() {
        node.index(spec.resolve(node.container_len()?)?)
    } else {
        (AUTO_WRAP && spec.resolve(1).is_some()).then_some(node)
    }
}

fn parse_quoted_key(bytes: &[u8], i: &mut usize, path: &str) -> Result<String, QueryError> {
    // Let serde's RFC 8259 string decoder own escapes, including `\uXXXX`
    // surrogate pairs. The path grammar uses the same double-quoted string
    // representation; sharing the decoder also rejects unknown escapes.
    let start = *i;
    *i += 1;
    let mut escaped = false;
    while *i < bytes.len() {
        let c = bytes[*i];
        *i += 1;
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if c == b'"' {
            return serde_json::from_slice::<String>(&bytes[start..*i])
                .map_err(|_| invalid_path_at(path, start));
        }
    }
    Err(invalid_path(path))
}

fn parse_index_spec(bytes: &[u8], i: &mut usize, path: &str) -> Result<IdxSpec, QueryError> {
    skip_ws(bytes, i);
    // Optional `last` keyword.
    if bytes[*i..].len() >= 4 && &bytes[*i..*i + 4] == b"last" {
        *i += 4;
        skip_ws(bytes, i);
        let mut off = 0usize;
        if *i < bytes.len() && bytes[*i] == b'-' {
            *i += 1;
            skip_ws(bytes, i);
            off = parse_uint(bytes, i, path)?;
            skip_ws(bytes, i);
        }
        return Ok(IdxSpec::FromLast(off));
    }
    let v = parse_uint(bytes, i, path)?;
    Ok(IdxSpec::FromStart(v))
}

fn consume_keyword(bytes: &[u8], i: &mut usize, keyword: &[u8]) -> bool {
    let end = (*i).saturating_add(keyword.len());
    if end <= bytes.len() && &bytes[*i..end] == keyword {
        *i = end;
        true
    } else {
        false
    }
}

// MySQL 8.0.46's identifier classifier uses the low byte for the
// utf8mb4 letter/digit tests, but full code points for explicit exceptions.
// For example, café and α are bare while 中 and 键 are quoted.
fn mysql_identifier(key: &str) -> bool {
    let start = |ch: char| {
        let byte = ch as u8;
        matches!(ch, '_' | '$')
            || (!matches!(ch, '\u{300}'..='\u{36f}')
                && (byte.is_ascii_alphabetic() || (0x80..=0xfe).contains(&byte)))
    };
    let mut chars = key.chars();
    chars.next().is_some_and(start)
        && chars.all(|ch| {
            start(ch)
                || (ch as u8).is_ascii_digit()
                || matches!(ch, '\u{300}'..='\u{36f}' | '\u{200c}' | '\u{200d}'
                | '\u{203f}'..='\u{2040}' | '\u{2054}' | '\u{30fb}'
                | '\u{fe33}'..='\u{fe34}' | '\u{fe4d}'..='\u{fe4f}' | '\u{ff3f}' | '\u{ff65}')
        })
}

fn valid_unquoted_member(key: &str) -> bool {
    if mysql_identifier(key) {
        return true;
    }
    // Preserve existing unquoted Unicode paths, including Chinese identifiers.
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch == '$' || ch.is_alphabetic())
        && chars.all(|ch| {
            ch == '_'
                || ch == '$'
                || ch.is_alphanumeric()
                || unicode_normalization::char::is_combining_mark(ch)
                || matches!(ch, '\u{200c}' | '\u{200d}')
        })
}

pub(crate) fn append_json_path_key_leg(key: &str, out: &mut String) {
    out.push('.');
    if mysql_identifier(key) && !key.ends_with(char::is_whitespace) {
        out.push_str(key);
    } else {
        super::append_quoted_text(key, out);
    }
}

fn range_is_statically_descending(first: IdxSpec, last: IdxSpec) -> bool {
    match (first, last) {
        (IdxSpec::FromStart(a), IdxSpec::FromStart(b)) => a > b,
        // A larger last-relative offset addresses an earlier element.
        (IdxSpec::FromLast(a), IdxSpec::FromLast(b)) => a < b,
        _ => false,
    }
}

fn resolve_range(first: IdxSpec, last: IdxSpec, len: usize) -> Option<(usize, usize)> {
    if len == 0 {
        return None;
    }
    let resolve_start = |spec| match spec {
        IdxSpec::FromStart(idx) => (idx < len).then_some(idx),
        IdxSpec::FromLast(off) => Some(len.saturating_sub(1).saturating_sub(off)),
    };
    let resolve_end = |spec| match spec {
        IdxSpec::FromStart(idx) => Some(idx.min(len - 1)),
        IdxSpec::FromLast(off) => (len - 1).checked_sub(off),
    };
    let start = resolve_start(first)?;
    let end = resolve_end(last)?;
    (start <= end).then_some((start, end))
}

fn parse_uint(bytes: &[u8], i: &mut usize, path: &str) -> Result<usize, QueryError> {
    let start = *i;
    while *i < bytes.len() && bytes[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == start {
        return Err(invalid_path(path));
    }
    std::str::from_utf8(&bytes[start..*i])
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n as usize)
        .ok_or_else(|| invalid_path(path))
}

fn expect(bytes: &[u8], i: &mut usize, want: u8, path: &str) -> Result<(), QueryError> {
    if *i < bytes.len() && bytes[*i] == want {
        *i += 1;
        Ok(())
    } else {
        Err(invalid_path(path))
    }
}

#[inline]
fn skip_ws(bytes: &[u8], i: &mut usize) {
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t' | b'\n' | b'\r') {
        *i += 1;
    }
}

fn invalid_path(path: &str) -> QueryError {
    invalid_path_at(path, 1)
}

fn invalid_path_at(path: &str, byte_pos: usize) -> QueryError {
    let byte_pos = path.floor_char_boundary(byte_pos.min(path.len()));
    let char_pos = path[..byte_pos].chars().count();
    json_err(
        crate::error::catalog::ER_INVALID_JSON_PATH,
        format!(
            "Invalid JSON path expression. The error is around character position {char_pos} in '{path}'."
        ),
    )
}

#[cfg(test)]
mod concrete_read_tests {
    use super::*;

    #[test]
    fn allocation_free_navigation_matches_general_traversal_for_every_json_kind() {
        let paths = [
            "$",
            "$[0]",
            "$[last]",
            "$[last-1]",
            "$[2]",
            "$.a",
            "$.a[0]",
            "$.a[last]",
            "$.a[1].b",
            "$.missing",
            "$.\"a.b\"",
            "$.\"中文\"",
            "$.a[0][0][last]",
        ];
        let mut docs = vec![
            "null".to_owned(),
            "true".into(),
            "false".into(),
            "[]".into(),
            "{}".into(),
            "\"文🙂\\n\"".into(),
            "18446744073709551615".into(),
            "-9223372036854775808".into(),
            "123.456700".into(),
            "1e-308".into(),
        ];
        for seed in 0..128 {
            docs.push(serde_json::json!({"a":[seed,{"b":[null,true,"text"]},[1,2,3]],"a.b":seed,"中文":{"a":seed}}).to_string());
        }
        for doc in docs {
            let bytes = crate::engine::json::parse_text(&doc, 1, "test").unwrap();
            let root = JsonbRef::new(&bytes).unwrap();
            for path in paths {
                let path = JsonPath::parse(path).unwrap();
                let expected = path
                    .eval_general::<true>(root)
                    .unwrap()
                    .iter()
                    .map(|v| v.to_owned_bytes())
                    .collect::<Vec<_>>();
                let actual = path
                    .eval_one(root)
                    .into_iter()
                    .map(|v| v.to_owned_bytes())
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "{doc}");
            }
        }
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::json::parse_text;
    use std::sync::Arc;

    #[test]
    fn wildcard_stops_without_buffering_siblings() {
        let doc = format!("[{}]", vec![r#"{"x":1}"#; 32768].join(","));
        let bytes = parse_text(&doc, 1, "test").unwrap();
        let root = JsonbRef::new(&bytes).unwrap();
        let budget = Arc::new(MemBudget::new(4096));
        with_query_budget(budget.clone(), || {
            // Array and range paths visit the root, then an item and its
            // field per hit. Descent also tests the suffix at each node.
            for (path, bounds) in [
                ("$[*].x", [3, 5]),
                ("$[0 to last].x", [3, 5]),
                ("$**.x", [5, 10]),
            ] {
                let path = JsonPath::parse(path).unwrap();
                for limit in [1, 2] {
                    let mut count = 0;
                    let steps = path
                        .visit::<true>(root, ScopedCharge::tracked(), |_| {
                            count += 1;
                            Ok(count < limit)
                        })
                        .unwrap();
                    assert_eq!(count, limit);
                    assert!(
                        steps <= bounds[limit - 1],
                        "{path:?} visited {steps} states"
                    );
                    assert_eq!(path.first_matches(root, limit).unwrap().len(), limit);
                }
            }
            assert_eq!(
                JsonPath::parse("$[*].x")
                    .unwrap()
                    .count_matches(root)
                    .unwrap(),
                32768
            );
            assert_eq!(
                JsonPath::parse("$[*].y")
                    .unwrap()
                    .count_matches(root)
                    .unwrap(),
                0
            );
            assert_eq!(budget.peak_used(), 0);
        });
    }

    #[test]
    fn repeated_descent_skips_already_visited_subtrees() {
        let mut doc = r#"{"x":1}"#.to_owned();
        for _ in 0..24 {
            doc = format!(r#"{{"x":1,"a":{doc}}}"#);
        }
        let bytes = parse_text(&doc, 1, "test").unwrap();
        let root = JsonbRef::new(&bytes).unwrap();
        let path = JsonPath::parse("$**.a**.a**.x").unwrap();
        let mut count = 0;
        let steps = path
            .visit::<true>(root, ScopedCharge::tracked(), |_| {
                count += 1;
                Ok(true)
            })
            .unwrap();
        assert_eq!(count, 23);
        assert!(steps < 500, "visited {steps} states");
        assert_eq!(path.eval(root).unwrap().len(), count);
    }

    #[test]
    fn limited_and_counted_results_preserve_order_and_identity() {
        let doc = r#"{"a":[{"x":1},{"x":1},{"x":2}],"b":{"x":0,"c":{"x":1}},"x":8}"#;
        let bytes = parse_text(doc, 1, "test").unwrap();
        let root = JsonbRef::new(&bytes).unwrap();
        for (path, expected) in [
            ("$**.x", vec![8, 1, 1, 2, 0, 1]),
            ("$.*.x", vec![0]),
            ("$.a[last-1 to last].x", vec![1, 2]),
            ("$.x[0 to 2]", vec![8]),
            ("$**[0]**.x", vec![8, 1, 1, 2, 0, 1]),
        ] {
            let p = JsonPath::parse(path).unwrap();
            assert_eq!(p.count_matches(root).unwrap(), expected.len(), "{path}");
            for n in 0..=expected.len() + 1 {
                let got = p.first_matches(root, n).unwrap();
                assert_eq!(
                    got.iter().map(|x| x.as_i64().unwrap()).collect::<Vec<_>>(),
                    &expected[..n.min(expected.len())],
                    "{path}"
                );
            }
        }
    }
}

#[cfg(test)]
mod multi_path_tests {
    use super::*;
    use crate::engine::json::parse_text;

    #[test]
    fn grouped_lookups_match_individual_navigation_in_original_slots() {
        let paths = [
            "$.x[0].b",
            "$.t[last].a",
            "$.x.a",
            "$.t[0]",
            "$.x.A",
            "$.x.aa",
            "$.x.b",
            "$.x.missing",
            "$",
            "$.x",
            "$.t[1].a",
            "$.t[last-1].a",
            "$.t[last-9]",
            "$.t[20]",
            "$.x.b",
            "$.x.\"中\"",
            "$.x.\"a.b\"",
            "$.x.\"\"",
            "$[0].x[last].b",
            "$.t[1].a[last][0]",
            "$[last-1]",
        ]
        .map(|p| JsonPath::parse(p).unwrap());
        for doc in [
            r#"{"x":{"a":1,"b":null,"A":3,"aa":[1,2],"中":true,"a.b":"v","":0},"t":[{"a":2},{"a":4}]}"#,
            r#"{"x":[{"b":1}],"t":[true,null,{"a":1}]}"#,
            r#"[{"x":{"b":3}},{"t":1}]"#,
            "null",
            "[]",
            "{}",
            "2",
        ] {
            let bytes = parse_text(doc, 1, "test").unwrap();
            let root = JsonbRef::new(&bytes).unwrap();
            for size in 1..=paths.len() {
                let mut slots = vec![None; size];
                JsonPath::eval_many(root, paths[..size].iter().enumerate(), &mut slots).unwrap();
                for (slot, path) in slots.iter().zip(&paths) {
                    assert_eq!(
                        slot.map(JsonbRef::identity),
                        path.eval_one(root).map(JsonbRef::identity),
                        "{doc}: {path:?}"
                    );
                }
            }
        }
    }
}
