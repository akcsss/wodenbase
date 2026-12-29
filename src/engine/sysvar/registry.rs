//! The central system variable registry.
//!
//! Initialised once via `OnceLock` at first access. Per-process, lock-free
//! reads after init. All lookups are case-insensitive (MySQL standard).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

use super::backend::SysVar;
use super::builtin::VISIBLE_ALIASES;
use super::builtin::{admission, execution, systems, tuning};
use super::ctx::{ReadCtx, WriteCtx};
use super::errors::{access_denied, unknown_system_variable};
use super::meta::{Access, Scope, SetScope};
use super::persist::PersistedVariables;
use super::value::SysVarValue;
use crate::engine::api::SessionContext;
use crate::engine::auth::{Privilege, PrivilegeScope, RequiredPrivilege};
use crate::storage::Database;
use crate::types::{QueryError, Value};

// Registered names are fixed at initialization; lookups never insert user keys.
type NameIndex<V> = HashMap<&'static str, V, ahash::RandomState>;

#[cold]
#[inline(never)]
fn unbox_read_error(error: Box<QueryError>) -> QueryError {
    *error
}

/// Snapshot row used by `SHOW VARIABLES`, `information_schema.global_variables`,
/// `performance_schema.global_variables`. Returned by
/// `Registry::snapshot_for_show`.
#[derive(Debug, Clone)]
pub struct VariableRow {
    pub name: &'static str,
    pub value: String,
}

#[derive(Clone)]
pub(crate) struct VariableProvenance {
    pub source: &'static str,
    pub path: Option<String>,
    pub set_time: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
}

/// A visible name refers to the same definition as its canonical spelling.
/// The pair index lets a full scan sample each shared backend only once.
struct ShowEntry {
    name: &'static str,
    var: Arc<SysVar>,
    pair: Option<usize>,
}

pub struct Registry {
    provenance:
        crate::engine::perf_native::ObservedRwLock<HashMap<&'static str, VariableProvenance>>,
    /// Lowercase canonical name → entry.
    by_name: NameIndex<Arc<SysVar>>,
    /// Alias name → canonical name. Aliases share the same entry.
    aliases: NameIndex<&'static str>,
    /// Stable iteration order for `SHOW VARIABLES`. Sorted by name to
    /// match MySQL's output.
    shown: Vec<ShowEntry>,
    session_initializers: Vec<super::backend::WriteFn>,
}

impl Registry {
    fn new() -> Self {
        let mut reg = Registry {
            provenance: Default::default(),
            by_name: NameIndex::default(),
            aliases: NameIndex::default(),
            shown: Vec::new(),
            session_initializers: Vec::new(),
        };
        super::builtin::register_all(&mut reg);
        reg.finalize();
        reg
    }

    pub(crate) fn register(&mut self, var: SysVar) {
        let name = var.def.name;
        debug_assert!(
            !self.by_name.contains_key(name),
            "duplicate sysvar registration: {name}"
        );
        for &alias in var.def.aliases {
            debug_assert!(
                !self.aliases.contains_key(alias),
                "duplicate sysvar alias: {alias}"
            );
            self.aliases.insert(alias, name);
        }
        self.by_name.insert(name, Arc::new(var));
    }

    fn finalize(&mut self) {
        let mut pairs = NameIndex::default();
        for (index, &(legacy, current)) in VISIBLE_ALIASES.iter().enumerate() {
            assert!(self.by_name.contains_key(current) && !self.by_name.contains_key(legacy));
            assert!(self.aliases.insert(legacy, current).is_none());
            assert!(pairs.insert(current, index).is_none());
        }
        self.shown = self
            .by_name
            .keys()
            .copied()
            .chain(VISIBLE_ALIASES.iter().map(|&(legacy, _)| legacy))
            .map(|name| {
                let var = self.get(name).expect("registered SHOW variable");
                ShowEntry {
                    name,
                    pair: pairs.get(var.def.name).copied(),
                    var,
                }
            })
            .collect();
        self.shown.sort_unstable_by_key(|e| e.name);
        self.session_initializers = self.iter().filter_map(|var| var.inherit.clone()).collect();
    }

    pub(crate) fn visible_names(&self) -> impl ExactSizeIterator<Item = &'static str> + '_ {
        self.shown.iter().map(|e| e.name)
    }

    pub(crate) fn provenance_lock_snapshot(&self) -> (u64, Option<u64>, u64) {
        self.provenance.snapshot()
    }
    pub(crate) fn provenance(&self, name: &str) -> Option<VariableProvenance> {
        let canonical = self.get_entry(name)?.def.name;
        self.provenance.read().get(canonical).cloned()
    }

    pub(crate) fn startup_provenance(
        &self,
        name: &str,
        source: &'static str,
        path: Option<String>,
    ) {
        if let Some(var) = self.get(name) {
            self.provenance.write().insert(
                var.def.name,
                VariableProvenance {
                    source,
                    path,
                    set_time: None,
                    user: None,
                    host: None,
                },
            );
        }
    }

    /// Look up a variable by its canonical or alias name (case-insensitive).
    /// Allocates only when the name needs case folding.
    pub fn get(&self, name: &str) -> Option<Arc<SysVar>> {
        self.get_entry(name).map(Arc::clone)
    }

    /// Borrow a registry entry without touching its `Arc` reference count.
    /// The registry is process-global and immutable after `OnceLock`
    /// initialization, so SELECT-side readers never need ownership. Avoiding
    /// the shared atomic increment/decrement is material under concurrent
    /// `SELECT @@var` workloads where every connection probes the same entry.
    fn get_entry(&self, name: &str) -> Option<&Arc<SysVar>> {
        // Fast path — common case is exact lowercase match.
        if let Some(var) = self.by_name.get(name) {
            return Some(var);
        }
        if let Some(canon) = self.aliases.get(name) {
            if let Some(var) = self.by_name.get(canon) {
                return Some(var);
            }
        }
        // Slow path — fold case.
        let lower = name.to_ascii_lowercase();
        if let Some(var) = self.by_name.get(lower.as_str()) {
            return Some(var);
        }
        if let Some(canon) = self.aliases.get(lower.as_str()) {
            if let Some(var) = self.by_name.get(canon) {
                return Some(var);
            }
        }
        None
    }

    /// Is the name a known canonical or alias? Cheap predicate that avoids
    /// the Arc clone of `get`.
    pub fn contains(&self, name: &str) -> bool {
        if self.by_name.contains_key(name) || self.aliases.contains_key(name) {
            return true;
        }
        let lower = name.to_ascii_lowercase();
        self.by_name.contains_key(lower.as_str()) || self.aliases.contains_key(lower.as_str())
    }

    /// Iterator over all canonical variables in name-sorted order.
    pub fn iter(&self) -> impl Iterator<Item = Arc<SysVar>> + '_ {
        self.shown
            .iter()
            .filter(|e| e.name == e.var.def.name)
            .map(|e| Arc::clone(&e.var))
    }

    /// Snapshot every variable's current value for `SHOW VARIABLES` /
    /// `information_schema.global_variables`.
    pub fn snapshot_for_show(
        &self,
        scope: Scope,
        session: Option<&SessionContext>,
        db: Option<&Database>,
    ) -> Result<Vec<VariableRow>, QueryError> {
        self.snapshot_matching(scope, session, db, None)
    }

    pub(crate) fn snapshot_matching(
        &self,
        scope: Scope,
        session: Option<&SessionContext>,
        db: Option<&Database>,
        name: Option<&str>,
    ) -> Result<Vec<VariableRow>, QueryError> {
        let binlog = super::builtin::binlog::Snapshot::default();
        let mut ctx = ReadCtx::new(session, db, scope);
        ctx.binlog = Some(&binlog);
        let execution = execution::current();
        ctx.execution = Some(&execution);
        let publication = systems::PUBLICATION.read();
        let admission = *admission::read();
        ctx.admission = Some(&admission);
        let tuning = *tuning::read();
        ctx.tuning = Some(&tuning);
        let systems = systems::snapshot();
        ctx.systems = Some(&systems);
        drop(publication);
        let names = match name {
            None => self.shown.as_slice(),
            Some(name) => {
                // Lookup-only aliases must stay hidden in filtered scans too.
                let lower = name.to_ascii_lowercase();
                let Ok(index) = self.shown.binary_search_by(|e| e.name.cmp(lower.as_str())) else {
                    return Ok(Vec::new());
                };
                &self.shown[index..=index]
            }
        };
        let mut rows: Vec<VariableRow> = Vec::with_capacity(names.len());
        let mut first_row: [Option<usize>; VISIBLE_ALIASES.len()] = [None; VISIBLE_ALIASES.len()];
        for entry in names {
            let var = &entry.var;
            let effective_scope = match (scope, var.scope()) {
                // Session-scope view of a Global-only var: still return
                // the global value (MySQL behaviour).
                (Scope::Session, Scope::Global) => Scope::Global,
                // Global-scope view of a Session-only var: MySQL also
                // returns the (global default) value, which for us is
                // whatever the backend gives without a session context.
                (Scope::Global, Scope::Session) => continue,
                _ => scope,
            };
            if let Some(pair) = entry.pair {
                if let Some(index) = first_row[pair] {
                    rows.push(VariableRow {
                        name: entry.name,
                        value: rows[index].value.clone(),
                    });
                    continue;
                }
                first_row[pair] = Some(rows.len());
            }
            ctx.scope = effective_scope;
            let value = (var.read)(&ctx).map_err(unbox_read_error)?;
            rows.push(VariableRow {
                name: entry.name,
                value: match value {
                    SysVarValue::String(text) => text,
                    other => other.to_display_string(),
                },
            });
        }
        Ok(rows)
    }

    /// Read a single variable as a SQL value (for `SELECT @@x`).
    pub fn read(
        &self,
        name: &str,
        scope: Scope,
        session: Option<&SessionContext>,
        db: Option<&Database>,
    ) -> Result<SysVarValue, QueryError> {
        self.read_with_explicit_session(name, scope, false, session, db)
            .map(|(_, value)| value)
    }

    pub(crate) fn select_type(&self, name: &str) -> Option<crate::engine::expr_type::ExprType> {
        if matches!(name, "warning_count" | "error_count") {
            return Some(super::meta::SelectType::UInt.descriptor());
        }
        Some(self.get_entry(name)?.def.select_type().descriptor())
    }

    pub(crate) fn read_value(
        &self,
        name: &str,
        scope: Scope,
        session: Option<&SessionContext>,
        db: Option<&Database>,
    ) -> Result<Value, QueryError> {
        self.read_with_explicit_session(name, scope, false, session, db)
            .and_then(|(var, value)| var.def.select_type().sql_value(var.def.name, value))
    }

    /// SQL distinguishes implicit @@x lookup from explicit @@session.x / @@local.x.
    pub fn read_sql(
        &self,
        name: &str,
        scope: crate::parser::SystemVariableScope,
        session: Option<&SessionContext>,
        db: Option<&Database>,
    ) -> Result<Value, QueryError> {
        use crate::parser::SystemVariableScope;
        self.read_with_explicit_session(
            name,
            if scope == SystemVariableScope::Global {
                Scope::Global
            } else {
                Scope::Session
            },
            matches!(
                scope,
                SystemVariableScope::Session | SystemVariableScope::Local
            ),
            session,
            db,
        )
        .and_then(|(var, value)| var.def.select_type().sql_value(var.def.name, value))
    }

    #[inline]
    fn read_with_explicit_session(
        &self,
        name: &str,
        scope: Scope,
        explicit_session: bool,
        session: Option<&SessionContext>,
        db: Option<&Database>,
    ) -> Result<(&SysVar, SysVarValue), QueryError> {
        let var = self
            .get_entry(name)
            .ok_or_else(|| unknown_system_variable(name))?;
        if scope == Scope::Global && var.scope() == Scope::Session {
            return Err(crate::error::catalog::ER_INCORRECT_GLOBAL_LOCAL_VAR
                .error(format!("Variable '{}' is a SESSION variable", var.def.name)));
        }
        if explicit_session && var.scope() == Scope::Global {
            return Err(crate::error::catalog::ER_INCORRECT_GLOBAL_LOCAL_VAR
                .error(format!("Variable '{}' is a GLOBAL variable", var.def.name)));
        }
        let effective_scope = match (scope, var.scope()) {
            (Scope::Session, Scope::Global) => Scope::Global,
            (Scope::Global, Scope::Session) => Scope::Global,
            _ => scope,
        };
        let ctx = ReadCtx::new(session, db, effective_scope);
        Ok((var, (var.read)(&ctx).map_err(unbox_read_error)?))
    }

    /// Shared scope/access gate. Both preflight and application recheck it;
    /// backend and persistence checks retain their entry-specific ordering.
    fn writable_scope(
        var: &SysVar,
        set_scope: SetScope,
        session: &SessionContext,
        db: Option<&Database>,
    ) -> Result<Scope, QueryError> {
        // MySQL diagnoses a statically read-only surface before diagnosing
        // that bare SET selected the wrong scope (for example `SET version`:
        // 1238, not 1229). Scope-specific access overrides still receive the
        // effective-scope check below.
        if !set_scope.is_persist_only()
            && matches!(
                var.def.access_for(set_scope.requested_scope()),
                Access::ReadOnly
            )
        {
            if set_scope.requested_scope() == Scope::Session
                && var.def.scope == Scope::Both
                && var.def.access_for(Scope::Global) == Access::ReadWrite
            {
                return Err(
                    crate::error::catalog::ER_VARIABLE_IS_READONLY.error(format!(
                        "SESSION variable '{}' is read-only. Use SET GLOBAL to assign the value",
                        var.def.name
                    )),
                );
            }
            return Err(super::errors::read_only_variable(var.def.name));
        }
        let effective_scope = set_scope.resolve_for(var.def.name, var.def.scope)?;
        if set_scope.is_persist_only()
            && (var.write.is_none()
                || matches!(var.def.access_for(effective_scope), Access::ReadOnly))
        {
            return Err(super::errors::read_only_variable(var.def.name));
        }
        if set_scope.is_persist() && !var.def.persistable {
            return Err(super::errors::read_only_variable(var.def.name));
        }
        // Persisting startup-only variables requires a startup application
        // backend. Reject unsupported entries above rather than silently
        // storing settings that cannot take effect on restart.
        if !matches!(set_scope, SetScope::PersistOnly) {
            var.def.check_writable(effective_scope)?;
        }
        // SuperReadWrite: the authoritative 1227 gating happens in the
        // dispatcher's `auth_required_privileges` (which produces a proper
        // MySQL error naming the privilege). This registry-level check is
        // defense-in-depth for direct-write paths — it consults the *actual*
        // SYSTEM_VARIABLES_ADMIN privilege bit (role closure + SUPER
        // implication), not a hard-coded username, so a granted non-root
        // admin passes here just as it does in the dispatcher.
        if var.def.name == "mandatory_roles" && !session.internal_system_session {
            let required = RequiredPrivilege {
                privilege: Privilege::Dynamic("ROLE_ADMIN".into()),
                scope: PrivilegeScope::Global,
            };
            let allowed = db.is_some_and(|db| {
                db.with_auth_catalog(|auth| {
                    auth.account_has_privilege(&session.authorization_context(), &required, false)
                })
                .unwrap_or(false)
            });
            if !allowed {
                return Err(crate::engine::auth::privilege_denied(
                    &required.privilege,
                    &required.scope,
                ));
            }
        }
        let access = var.def.access_for(effective_scope);
        if matches!(access, Access::SuperReadWrite | Access::SessionAdmin)
            && !account_has_sysvar_admin(session, db, effective_scope, access)
        {
            if access == Access::SessionAdmin {
                return Err(crate::error::catalog::ER_SPECIFIC_ACCESS_DENIED_ERROR.error(
                    "Access denied; you need (at least one of) the SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN privilege(s) for this operation",
                ));
            }
            return Err(access_denied(var.def.name));
        }
        Ok(effective_scope)
    }

    /// Apply a `SET` assignment. Validates scope, access, and value type,
    /// then dispatches into the backend. For PERSIST / PERSIST_ONLY also
    /// records the assignment in `mysqld-auto.cnf` (via the Database that
    /// owns the file).
    pub fn write(
        &self,
        name: &str,
        set_scope: SetScope,
        session: &mut SessionContext,
        db: Option<&Database>,
        value: SysVarValue,
    ) -> Result<(), QueryError> {
        let var = self
            .get(name)
            .ok_or_else(|| unknown_system_variable(name))?;
        let effective_scope = Self::writable_scope(&var, set_scope, session, db)?;
        if let Some(db) = db.filter(|_| {
            effective_scope == Scope::Global
                && (systems::is_setting(var.def.name) || var.def.name == "wb_repl_max_connections")
        }) {
            return self.write_policy_group(&[(var.def.name, set_scope, &value)], session, db);
        }
        if set_scope.is_persist() {
            db.ok_or_else(super::errors::persist_requires_database)?
                .persisted_variables()
                .check_writable()
                .map_err(|e| super::errors::persist_write_failed(var.def.name, e))?;
        }
        let coerced = var.def.data_type.coerce(var.def.name, value)?;
        if let Some(validate) = &var.validate {
            validate(&ReadCtx::new(Some(session), db, effective_scope), &coerced)?;
        }
        let recovery_change = if effective_scope == Scope::Global && !set_scope.is_persist_only() {
            crate::admin::context::before_change(db, var.def.name)?
        } else {
            None
        };
        let account = set_scope
            .is_persist()
            .then(|| session.authenticated_as.clone());
        let mut apply = || -> Result<(), QueryError> {
            if !set_scope.is_persist_only() {
                let write = var
                    .write
                    .as_ref()
                    .ok_or_else(|| super::errors::read_only_variable(var.def.name))?;
                write(
                    &mut WriteCtx::new(session, db, effective_scope),
                    coerced.clone(),
                )?;
                match effective_scope {
                    Scope::Session => {
                        if matches!(
                            var.def.name,
                            "transaction_isolation" | "max_delayed_threads"
                        ) {
                            session.mark_pfs_variables_dirty();
                        } else {
                            session.mark_pfs_variable_dirty(var.def.name);
                        }
                    }
                    Scope::Global => {
                        self.record_global_write(var.def.name, session);
                        super::bump_pfs_global_variable_epoch();
                    }
                    Scope::Both => unreachable!("resolved SET scope"),
                }
            }
            Ok(())
        };
        if let Some(account) = account {
            let db = db.ok_or_else(super::errors::persist_requires_database)?;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            db.persisted_variables().upsert_and_apply(
                var.def.name,
                &coerced,
                &account.user,
                &account.host,
                now_ms,
                db,
                apply,
            )?;
        } else {
            apply()?;
        }
        if let Some(change) = recovery_change {
            change.finish()?;
        }
        Ok(())
    }

    fn record_global_write(&self, name: &'static str, session: &SessionContext) {
        self.provenance.write().insert(
            name,
            VariableProvenance {
                source: "DYNAMIC",
                path: None,
                set_time: Some(
                    chrono::Local::now()
                        .format("%Y-%m-%d %H:%M:%S%.6f")
                        .to_string(),
                ),
                user: Some(session.authenticated_as.user.clone()),
                host: Some(session.authenticated_as.host.clone()),
            },
        );
    }

    /// Publish related execution and admission settings from a single SET together.
    /// Scope, privileges and type conversion are checked before any write.
    pub(crate) fn write_policy_group(
        &self,
        changes: &[(&str, SetScope, &SysVarValue)],
        session: &SessionContext,
        db: &Database,
    ) -> Result<(), QueryError> {
        let mut runtime = Vec::new();
        let mut persisted = Vec::new();
        for &(name, scope, value) in changes {
            let var = self
                .get(name)
                .ok_or_else(|| unknown_system_variable(name))?;
            let value = Self::validate_entry_value(&var, scope, session, Some(db), value.clone())?;
            if scope.is_persist() {
                persisted.push((var.def.name, value.clone()));
            }
            if !scope.is_persist_only() {
                runtime.push((var.def.name, value));
            }
        }
        systems::recovery::check_group(changes)?;
        let (limits, execution): (Vec<_>, Vec<_>) =
            runtime.iter().map(|(k, v)| (*k, v)).partition(|(name, _)| {
                admission::is_setting(name) || tuning::is_setting(name) || systems::is_setting(name)
            });
        if !execution.is_empty() {
            execution::candidate(&execution)?;
        }
        let recovery = if let Some((name, _)) = runtime
            .iter()
            .find(|(n, _)| *n == "wb_repl_mode" || systems::recovery::context(n))
        {
            crate::admin::context::before_change(Some(db), name)?
        } else {
            None
        };
        let apply = |save: &mut dyn FnMut() -> Result<(), QueryError>| {
            if limits
                .iter()
                .any(|(key, _)| systems::recovery::special(key))
            {
                systems::publish_prepared(&limits, Some(db), || {}, save)?;
            } else {
                save()?;
                if !runtime.is_empty() {
                    execution::apply_after(&execution, || publish_settings(&limits, db))?;
                }
            }
            if !runtime.is_empty() {
                for &(name, _) in &runtime {
                    self.record_global_write(name, session);
                }
                super::bump_pfs_global_variable_epoch();
            }
            Ok(())
        };
        let saved: Vec<_> = persisted.iter().map(|(k, v)| (*k, v)).collect();
        let result = if saved.is_empty() {
            apply(&mut || Ok(()))
        } else {
            db.persisted_variables().upsert_group_and_apply(
                &saved,
                &session.authenticated_as.user,
                &session.authenticated_as.host,
                crate::storage::naming::current_unix_ms(),
                db,
                apply,
            )
        };
        // Even a rejected candidate must restore the recovery context that
        // before_change marked pending. Always describe the actual mode.
        if let Some(change) = recovery {
            if runtime.iter().any(|(n, _)| *n == "wb_repl_mode") {
                change.finish_native(systems::current().configured(systems::Key::Mode) != 0)?;
            } else {
                change.finish()?;
            }
        }
        result
    }

    /// Validate an SQL value before the sysvar representation loses its
    /// exact numeric type (DECIMAL is otherwise represented as text).
    pub fn validate_sql_value(
        &self,
        name: &str,
        set_scope: SetScope,
        session: &SessionContext,
        db: Option<&Database>,
        value: &crate::types::Value,
    ) -> Result<SysVarValue, QueryError> {
        let var = self
            .get_entry(name)
            .ok_or_else(|| unknown_system_variable(name))?;
        if matches!(
            var.def.data_type,
            super::meta::DataType::StrictString { .. }
        ) && !matches!(
            value,
            crate::types::Value::String(_)
                | crate::types::Value::SmallString(_)
                | crate::types::Value::Bytes(_)
                | crate::types::Value::Date(_)
                | crate::types::Value::Time(_)
                | crate::types::Value::DateTime(_)
                | crate::types::Value::Timestamp(_)
                | crate::types::Value::Json(_)
                | crate::types::Value::Null
        ) {
            Self::writable_scope(var, set_scope, session, db)?;
            return Err(super::errors::wrong_type_for_var(var.def.name));
        }
        Self::validate_entry_value(
            var,
            set_scope,
            session,
            db,
            SysVarValue::from_sql_value(value),
        )
    }

    /// Validate a candidate value without touching any backend or session
    /// state. Used by `execute_set_statement`'s two-phase atomic
    /// multi-assignment: every assignment is validated first, and only if
    /// all pass do we apply them. Returns the coerced `SysVarValue` so the
    /// second pass doesn't repeat parsing.
    pub fn validate(
        &self,
        name: &str,
        set_scope: SetScope,
        session: &SessionContext,
        db: Option<&Database>,
        value: SysVarValue,
    ) -> Result<SysVarValue, QueryError> {
        let var = self
            .get_entry(name)
            .ok_or_else(|| unknown_system_variable(name))?;
        Self::validate_entry_value(var, set_scope, session, db, value)
    }

    fn validate_entry_value(
        var: &SysVar,
        set_scope: SetScope,
        session: &SessionContext,
        db: Option<&Database>,
        value: SysVarValue,
    ) -> Result<SysVarValue, QueryError> {
        let effective_scope = Self::writable_scope(var, set_scope, session, db)?;
        if !matches!(set_scope, SetScope::PersistOnly) && var.write.is_none() {
            return Err(super::errors::read_only_variable(var.def.name));
        }
        let coerced = var.def.data_type.coerce(var.def.name, value)?;
        if let Some(validate) = &var.validate {
            validate(&ReadCtx::new(Some(session), db, effective_scope), &coerced)?;
        }
        if set_scope.is_persist() {
            db.ok_or_else(super::errors::persist_requires_database)?
                .persisted_variables()
                .check_writable()
                .map_err(|e| super::errors::persist_write_failed(var.def.name, e))?;
        }
        Ok(coerced)
    }

    /// Check scope/access before rejecting state variables without SET DEFAULT.
    pub(crate) fn check_default(
        &self,
        name: &str,
        set_scope: SetScope,
        session: &SessionContext,
        db: Option<&Database>,
    ) -> Result<(), QueryError> {
        let var = self
            .get_entry(name)
            .ok_or_else(|| unknown_system_variable(name))?;
        Self::writable_scope(var, set_scope, session, db)?;
        if !var.def.has_default {
            return Err(crate::error::catalog::ER_NO_DEFAULT
                .error(format!("Variable '{name}' doesn't have a default value")));
        }
        Ok(())
    }

    /// Immutable registration default, never the live global value.
    pub fn compiled_default(&self, name: &str) -> Option<SysVarValue> {
        let var = self.get_entry(name)?;
        Some(match &var.default_provider {
            Some(provider) => provider(),
            None => var.compiled_default.clone(),
        })
    }

    pub(crate) fn inherit_session_defaults(&self, session: &mut SessionContext) {
        let mut ctx = WriteCtx::new(session, None, Scope::Session);
        for inherit in &self.session_initializers {
            inherit(&mut ctx, SysVarValue::Null)
                .expect("validated global default must initialize a session");
        }
        // Inherited defaults do not override per-index query options.
        ctx.session.sysvars.wb_hnsw_ef_search_explicit = false;
        ctx.session.sysvars.wb_hnsw_rerank_mult_explicit = false;
        ctx.session.sysvars.wb_ivf_nprobe_explicit = false;
        ctx.session.sysvars.wb_ivf_rerank_mult_explicit = false;
    }

    /// Distinct variable count (excludes aliases). Mostly for tests.
    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

fn publish_settings(changes: &[(&str, &SysVarValue)], db: &Database) -> Result<(), QueryError> {
    let mut service = Vec::new();
    let mut tuning = Vec::new();
    for &(name, value) in changes {
        if admission::is_setting(name) {
            service.push((name, value));
        }
        if tuning::is_setting(name) {
            tuning.push((name, value));
        }
    }
    systems::publish(changes, Some(db), || {
        if !service.is_empty() {
            admission::apply(&service);
        }
        if !tuning.is_empty() {
            tuning::apply(&tuning, Some(db));
        }
    })
}

/// Re-apply the contents of `mysqld-auto.cnf` to the live registry as
/// GLOBAL values. Called once during server startup, after the auth
/// catalog is loaded so SuperReadWrite gating still works (the system
/// session bypasses it anyway).
pub fn apply_persisted_on_startup(db: &Database) {
    let store: &std::sync::Arc<PersistedVariables> = db.persisted_variables();
    let mut entries = store.snapshot();
    if entries.is_empty() {
        return;
    }
    if let Some(index) = entries
        .iter()
        .position(super::builtin::limits::replay_max_first)
    {
        entries[..=index].rotate_right(1);
    }
    let mut sys = SessionContext::system_default();
    // A persisted pair may cross both startup thresholds in either direction.
    // Replay it as a single candidate, leaving both defaults on failure.
    let costs: Vec<_> = entries
        .iter()
        .filter(|e| execution::is_cost(&e.name))
        .map(|e| (e.name.as_str(), SysVarValue::String(e.value.clone())))
        .collect();
    if !costs.is_empty() {
        let changes: Vec<_> = costs
            .iter()
            .map(|(k, v)| (*k, SetScope::Global, v))
            .collect();
        if let Err(err) = registry().write_policy_group(&changes, &sys, db) {
            let message = format!(
                "failed to apply persisted workload thresholds: error {} ({})",
                err.code(),
                err.sql_state()
            );
            crate::engine::logging::record_error_log_line("ERROR", "Sysvar", &message);
            crate::util::logging::log_message(message);
        } else {
            for (name, _) in &costs {
                registry().startup_provenance(
                    name,
                    "PERSISTED",
                    Some(store.file_path().display().to_string()),
                );
            }
        }
    }
    // Service creation comes after this pass. Validate stale overrides
    // independently, then publish all valid admission settings together.
    let mut restored_admission = Vec::new();
    for entry in &entries {
        if execution::is_cost(&entry.name) || systems::recovery::replay_member(&entry.name) {
            continue;
        }
        let raw = SysVarValue::String(entry.value.clone());
        let result = if admission::is_setting(&entry.name)
            || tuning::is_setting(&entry.name)
            || systems::is_setting(&entry.name)
        {
            registry()
                .validate(&entry.name, SetScope::Global, &sys, Some(db), raw)
                .map(|value| restored_admission.push((entry.name.as_str(), value)))
        } else {
            registry().write(&entry.name, SetScope::Global, &mut sys, Some(db), raw)
        };
        if let Err(err) = result {
            // Values and coercion diagnostics may contain credentials. Keep
            // startup failures observable without copying them into logs.
            let message = format!(
                "failed to apply persisted variable '{}': error {} ({})",
                entry.name,
                err.code(),
                err.sql_state(),
            );
            crate::engine::logging::record_error_log_line("ERROR", "Sysvar", &message);
            crate::util::logging::log_message(message);
        } else {
            registry().startup_provenance(
                &entry.name,
                "PERSISTED",
                Some(store.file_path().display().to_string()),
            );
        }
    }
    if !restored_admission.is_empty() {
        let updates: Vec<_> = restored_admission.iter().map(|(k, v)| (*k, v)).collect();
        if let Err(error) = publish_settings(&updates, db) {
            // An infeasible native pair must not suppress unrelated settings.
            crate::util::logging::log_message(format!(
                "persisted system policy rejected: error {}",
                error.code()
            ));
            let (native, remaining): (Vec<_>, Vec<_>) = updates
                .into_iter()
                .partition(|(name, _)| systems::native_key(name));
            if !native.is_empty() && publish_settings(&native, db).is_err() {
                for (name, _) in native {
                    registry().provenance.write().remove(name);
                }
            }
            for setting in remaining {
                if publish_settings(&[setting], db).is_err() {
                    registry().provenance.write().remove(setting.0);
                }
            }
        }
        super::bump_pfs_global_variable_epoch();
    }
    systems::recovery::replay(db, &entries, &sys);
}

/// Apply validated option-file system variables before `mysqld-auto.cnf`.
/// The caller invokes this after the Database is open (some backends live on
/// Database) but before background workers or client sessions are created.
pub fn apply_option_file_on_startup(
    db: &Database,
    assignments: &[crate::startup_config::StartupSysVarAssignment],
) -> Result<(), QueryError> {
    let mut sys = SessionContext::system_default();
    for assignment in assignments {
        if assignment.apply {
            registry().write(
                &assignment.name,
                SetScope::Global,
                &mut sys,
                Some(db),
                assignment.value.clone(),
            )?;
        }
        registry().startup_provenance(
            &assignment.name,
            "GLOBAL",
            assignment
                .source_path
                .as_ref()
                .map(|path| path.display().to_string()),
        );
    }
    Ok(())
}

/// Real `SYSTEM_VARIABLES_ADMIN` gate. System/internal sessions bypass — they
/// run maintenance work like apply-on-startup and recovery where no user is
/// authenticated. Otherwise consult the auth catalog for the *actual*
/// privilege bit (honouring role closure and SUPER implication) rather than
/// matching a hard-coded username, so `GRANT SYSTEM_VARIABLES_ADMIN TO u`
/// takes effect and a renamed-away root loses its implicit power. When no
/// Database handle is available (rare internal call sites) grants can't be
/// consulted, so only system sessions pass.
fn account_has_sysvar_admin(
    session: &SessionContext,
    db: Option<&Database>,
    scope: Scope,
    access: Access,
) -> bool {
    if session.internal_system_session {
        return true;
    }
    let Some(db) = db else {
        return false;
    };
    let ctx = session.authorization_context();
    if access == Access::SessionAdmin {
        return db
            .with_auth_catalog(|auth| {
                auth.account_has_explicit_global_dynamic_privilege(
                    &ctx,
                    &["SYSTEM_VARIABLES_ADMIN", "SESSION_VARIABLES_ADMIN"],
                )
            })
            .unwrap_or(false);
    }
    let required = RequiredPrivilege {
        privilege: Privilege::Dynamic("SYSTEM_VARIABLES_ADMIN".to_string()),
        scope: PrivilegeScope::Global,
    };
    db.with_auth_catalog(|auth| {
        auth.account_has_privilege(&ctx, &required, false)
            || (scope == Scope::Session
                && auth.account_has_privilege(
                    &ctx,
                    &RequiredPrivilege {
                        privilege: Privilege::Dynamic("SESSION_VARIABLES_ADMIN".into()),
                        scope: PrivilegeScope::Global,
                    },
                    false,
                ))
    })
    .unwrap_or(false)
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

/// Process-global registry. `OnceLock` has no reset, so tests must rely
/// on side-effect-free reads rather than re-initializing the registry.
pub fn registry() -> &'static Registry {
    REGISTRY.get_or_init(Registry::new)
}
