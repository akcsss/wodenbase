mod credentials;
use super::*;
use auth_scope::Rules;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use storage::Artifact;

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Account(pub String, pub String);
impl Account {
    pub fn parse(s: &str) -> Result<Self> {
        let (u, h) = s.rsplit_once('@').context("expected user@host")?;
        ensure!(!u.is_empty() && !h.is_empty(), "empty user or host");
        Ok(Self(u.into(), h.into()))
    }
    pub fn sql(&self) -> String {
        format!("{}@{}", ident(&self.0), ident(&self.1))
    }
    fn system(&self) -> bool {
        matches!(
            self.0.as_str(),
            "mysql.infoschema" | "mysql.session" | "mysql.sys" | "mysqlxsys"
        )
    }
}

#[derive(Serialize, Deserialize)]
pub struct Statement {
    pub account: Account,
    pub identity: bool,
    pub sql: Artifact,
}
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct GrantPolicy {
    related: bool,
    #[serde(flatten)]
    rules: Rules,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Auth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<GrantPolicy>,
    pub statements: Vec<Statement>,
}

pub fn accounts(c: &mut Conn) -> Result<BTreeSet<Account>> {
    Ok(
        c.query_map("SELECT User,Host FROM mysql.user", |(u, h)| Account(u, h))?
            .into_iter()
            .collect(),
    )
}

type Edge = (Account, Account, bool);

fn edges(c: &mut Conn) -> Result<Vec<Edge>> {
    Ok(c.query_map(
        "SELECT FROM_USER,FROM_HOST,TO_USER,TO_HOST,WITH_ADMIN_OPTION FROM mysql.role_edges",
        |(u, h, v, k, opt): (String, String, String, String, String)| {
            (Account(u, h), Account(v, k), opt == "Y")
        },
    )?)
}

fn expand(names: &mut BTreeSet<Account>, edges: &[Edge], down: bool) {
    loop {
        let before = names.len();
        for (role, user, _) in edges {
            let (a, b) = if down { (role, user) } else { (user, role) };
            if names.contains(a) && !b.system() {
                names.insert(b.clone());
            }
        }
        if before == names.len() {
            break;
        }
    }
}

pub fn export(c: &mut Conn, cfg: &Config) -> Result<Auth> {
    let mut result = Auth::default();
    if cfg.users == "none" {
        return Ok(result);
    }
    let mut selected = BTreeSet::new();
    let edges = edges(c)
        .context("role metadata requires access to mysql.*; use --users none for data only")?;
    let related = cfg.users == "related";
    let rules = Rules::read(c)?;
    result.policy = Some(GrantPolicy { rules, related });
    if related {
        for row in c.query_iter("SELECT User,Host,Db FROM mysql.db")? {
            let (user, host, pattern): (String, String, String) = mysql::from_row_opt(row?)?;
            if rules.score(&pattern, &cfg.database).is_some() {
                selected.insert(Account(user, host));
            }
        }
        for table in ["tables_priv", "columns_priv", "procs_priv"] {
            // The privilege tables can preserve the submitted case even
            // when a lookup by the catalog spelling is case-sensitive.
            let mut sql = format!("SELECT User,Host,Db FROM mysql.{table}");
            if !rules.fold {
                sql.push_str(&format!(" WHERE Db={}", lit(&cfg.database)));
            }
            for row in c.query_iter(sql)? {
                let (user, host, db): (String, String, String) = mysql::from_row_opt(row?)?;
                if rules.eq(&db, &cfg.database) {
                    selected.insert(Account(user, host));
                }
            }
        }
        expand(&mut selected, &edges, true);
    } else if cfg.users == "all" {
        selected = accounts(c)?;
        // The bootstrap administrator is local to each server. In particular
        // its implicit PROXY grant cannot be replayed across engines.
        if selected.remove(&Account("root".into(), "localhost".into())) {
            eprintln!("retaining target bootstrap administrator root@localhost");
        }
    } else {
        for s in cfg.users.split(',') {
            selected.insert(Account::parse(s.trim())?);
        }
        let known = accounts(c)?;
        ensure!(selected.is_subset(&known), "unknown account in --users");
    }
    selected.retain(|a| !a.system());
    // Global-only definers have no schema grant to copy. Plan::check
    // supplies missing locked identities independently of this filter.
    expand(&mut selected, &edges, false);
    let mut statements = vec![];
    if rules.wb && !selected.is_empty() {
        let by_name: BTreeMap<_, _> = selected.iter().map(|a| (a.sql(), a)).collect();
        let sql = format!(
            "SHOW WB AUTH EXPORT FOR {}",
            by_name.keys().cloned().collect::<Vec<_>>().join(",")
        );
        for (phase, name, statement) in c.query::<(String, String, String), _>(sql)? {
            let account = *by_name
                .get(&name)
                .context("unexpected principal in authorization export")?;
            let stage = match phase.as_str() {
                "IDENTITY" => 0,
                "GRANT" => 1,
                "RESTRICTION" => 2,
                "MEMBERSHIP" => 3,
                "DEFAULT" => 4,
                _ => bail!("unrecognized authorization phase: {phase}"),
            };
            statements.push((stage, account.clone(), statement));
        }
    } else if !selected.is_empty() {
        for a in &selected {
            let name = a.sql();
            let create = if edges.iter().any(|(r, _, _)| r == a) {
                format!("CREATE ROLE {name}")
            } else {
                format!("CREATE USER {name} ACCOUNT LOCK")
            };
            statements.push((0, a.clone(), create));
            for g in c.query::<String, _>(format!("SHOW GRANTS FOR {name}"))? {
                // Membership is read from role_edges, not expanded into direct grants.
                if !definition::tokens(&g, true)?.contains(&"ON") || usage_only(&g) {
                    continue;
                }
                let phase = if g.starts_with("REVOKE ") { 2 } else { 1 };
                statements.push((phase, a.clone(), g));
            }
        }
        for (role, user, admin) in &edges {
            if selected.contains(role) && selected.contains(user) {
                let suffix = if *admin { " WITH ADMIN OPTION" } else { "" };
                statements.push((
                    3,
                    user.clone(),
                    format!("GRANT {} TO {}{suffix}", role.sql(), user.sql()),
                ));
            }
        }
        let mut defaults: BTreeMap<Account, Vec<String>> = BTreeMap::new();
        for (u, h, r, k) in c.query::<(String, String, String, String), _>(
            "SELECT USER,HOST,DEFAULT_ROLE_USER,DEFAULT_ROLE_HOST FROM mysql.default_roles",
        )? {
            let user = Account(u, h);
            let role = Account(r, k);
            if selected.contains(&user) && selected.contains(&role) {
                defaults.entry(user).or_default().push(role.sql());
            }
        }
        for (a, roles) in defaults {
            statements.push((
                4,
                a.clone(),
                format!("SET DEFAULT ROLE {} TO {}", roles.join(","), a.sql()),
            ));
        }
    }
    if related {
        let mut direct = BTreeMap::<Account, Vec<String>>::new();
        let mut retained = vec![];
        for (stage, a, sql) in statements {
            match stage {
                1 => direct.entry(a).or_default().push(sql),
                // A partial revoke restricts a global privilege, which
                // is itself outside a related-only dump.
                2 => (),
                _ => retained.push((stage, a, sql)),
            }
        }
        for (a, rows) in direct {
            let scoped = auth_scope::project(rows.iter().map(String::as_str), rules, &cfg.database)
                .with_context(|| format!("scoping grants for {}", a.sql()))?;
            retained.extend(scoped.into_iter().map(|sql| (1, a.clone(), sql)));
        }
        statements = retained;
    }
    if cfg.include_password_hashes {
        for (phase, account, sql) in &mut statements {
            if *phase == 0 && sql.starts_with("CREATE USER ") {
                *sql = credentials::identity(c, account)
                    .with_context(|| format!("exporting authentication for {}", account.sql()))?;
            }
        }
    }
    if !statements.is_empty() && matches!(cfg.command, config::Command::Dump) {
        // Create an exclusive directory before writing any account artifacts.
        let mut dir = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.create(cfg.dir.join("auth"))?;
        if cfg.include_password_hashes {
            eprintln!("Protect the dump directory: auth/*.sql may contain password hashes");
        }
    }
    statements.sort_by_key(|s| s.0);
    for (stage, account, stmt) in statements {
        let path = format!("auth/{:06}.sql", result.statements.len());
        let sql = Artifact::sql(cfg, path, &stmt)?;
        result.statements.push(Statement {
            account,
            identity: stage == 0,
            sql,
        });
    }
    Ok(result)
}

// MySQL groups memberships by ADMIN OPTION, Wodenbase emits one per
// grant. Preserve the grantee and option on every flattened membership.
// Direct grants keep their token boundaries, including quoted names.
type Grants = BTreeSet<Vec<String>>;

fn usage_only(sql: &str) -> bool {
    sql.starts_with("GRANT USAGE ON *.* TO ") && !sql.ends_with(" WITH GRANT OPTION")
}

fn grant_rows(stmt: &str) -> Result<Grants> {
    let t = definition::tokens(stmt, true)?;
    let default = t.starts_with(&["SET", "DEFAULT", "ROLE"]);
    if default || t.first() == Some(&"GRANT") && !t.contains(&"ON") {
        let start = if default { 3 } else { 1 };
        let end = t
            .iter()
            .position(|s| *s == "TO")
            .context("missing role grantee")?;
        ensure!(end > start, "empty role list");
        let mut roles = Grants::new();
        for role in t[start..end].split(|s| *s == ",") {
            ensure!(matches!(role, [_, "@", _]), "unexpected role syntax");
            roles.insert(
                t[..start]
                    .iter()
                    .chain(role)
                    .chain(&t[end..])
                    .map(|s| s.to_string())
                    .collect(),
            );
        }
        Ok(roles)
    } else {
        let mut row = Vec::new();
        let mut i = 0;
        // Column names are case insensitive and the order of columns
        // within one privilege is immaterial. Leave grantees, schema and
        // table names untouched, including quoted punctuation.
        while i < t.len() && t[i] != "ON" {
            if t[i] == "(" {
                let end = i + definition::parens_end(&t[i..])?;
                let mut columns = vec![];
                for cell in t[i + 1..end - 1].split(|&s| s == ",") {
                    let [name] = cell else {
                        bail!("invalid grant column list")
                    };
                    columns.push(ident(&definition::identifier(name)?.to_ascii_lowercase()));
                }
                columns.sort();
                row.push("(".into());
                row.extend(columns);
                row.push(")".into());
                i = end;
            } else {
                row.push(t[i].to_owned());
                i += 1;
            }
        }
        ensure!(i < t.len() && row.len() >= 2, "missing direct grant scope");
        // Servers can regroup several database privileges into one row.
        // Every normalized item carries its scope, account and grant option.
        let mut grants = Grants::new();
        for privilege in row[1..].split(|word| word == ",") {
            ensure!(!privilege.is_empty(), "empty privilege in grant");
            let mut item = vec![row[0].clone()];
            item.extend_from_slice(privilege);
            item.extend(t[i..].iter().map(|s| s.to_string()));
            grants.insert(item);
        }
        Ok(grants)
    }
}

fn comparable_grants(sql: &str, rules: Rules) -> Result<Grants> {
    if rules.fold {
        grant_rows(&auth_scope::folded_scope(sql)?)
    } else {
        grant_rows(sql)
    }
}

fn live_grants(
    c: &mut Conn,
    a: &Account,
    related: Option<&BTreeSet<String>>,
    rules: Rules,
) -> Result<Grants> {
    let mut rows = Grants::new();
    for sql in c.query::<String, _>(format!("SHOW GRANTS FOR {}", a.sql()))? {
        if usage_only(&sql) {
            continue;
        }
        if let Some(databases) = related {
            if definition::tokens(&sql, true)?.contains(&"ON") {
                let mut include = false;
                for db in databases {
                    include |= auth_scope::relevant(&sql, rules, db)?;
                }
                if !include {
                    continue;
                }
            }
        }
        rows.extend(comparable_grants(&sql, rules)?);
    }
    // Absence of a default role is also a required state.
    let roles: Vec<String> = c.query_map(
        format!(
            "SELECT DEFAULT_ROLE_USER,DEFAULT_ROLE_HOST FROM mysql.default_roles
                 WHERE USER={} AND HOST={}",
            lit(&a.0),
            lit(&a.1)
        ),
        |(u, h)| Account(u, h).sql(),
    )?;
    if !roles.is_empty() {
        rows.extend(grant_rows(&format!(
            "SET DEFAULT ROLE {} TO {}",
            roles.join(","),
            a.sql()
        ))?);
    }
    Ok(rows)
}

// A principal may occur in several per-database dumps. Check the union of
// its selected grants before changing any schema, then apply each statement
// once. Conflicting identities or default roles cannot be reconciled safely.
#[derive(Default)]
pub struct Plan {
    known: BTreeSet<Account>,
    missing: BTreeSet<Account>,
    identities: BTreeMap<Account, String>,
    grants: BTreeMap<Account, Grants>,
    statements: BTreeSet<(u8, Account, String)>,
    related: BTreeMap<Account, BTreeSet<String>>,
    rules: Rules,
}
impl Plan {
    pub fn collect(
        c: &mut Conn,
        configs: &[Config],
        manifests: &[storage::Manifest],
    ) -> Result<Self> {
        let mut plan = Self::default();
        if manifests.iter().any(|m| !m.auth.statements.is_empty()) {
            plan.rules = Rules::read(c)?;
        }
        let mut schemas = None;
        let mut full = BTreeSet::new();
        let mut check_patterns = BTreeSet::new();
        let mut defaults = BTreeMap::new();
        for (m, cfg) in manifests.iter().zip(configs) {
            for o in m.objects.iter().filter(|o| o.kind != sequence::KIND) {
                plan.missing.insert(Account::parse(&o.definer)?);
            }
            let mut member_defaults = BTreeMap::<Account, Grants>::new();
            for s in &m.auth.statements {
                let policy = m
                    .auth
                    .policy
                    .context("missing grant policy; re-export from the original database")?;
                let sql = auth_scope::for_target(
                    &s.sql.statement(&cfg.dir)?,
                    m.source_database.as_deref().unwrap_or(&m.database),
                    policy.related,
                    policy.rules,
                    plan.rules,
                )?;
                let a = &s.account;
                if !policy.related && policy.rules != plan.rules {
                    if schemas.is_none() {
                        let mut names: BTreeSet<String> = c
                            .query::<String, _>(
                                "SELECT SCHEMA_NAME FROM information_schema.schemata",
                            )?
                            .into_iter()
                            .collect();
                        names.extend(manifests.iter().map(|m| m.database.clone()));
                        schemas = Some(names);
                    }
                    if let Some(names) = &schemas {
                        auth_scope::compatible_names(&sql, policy.rules, plan.rules, names)?;
                    }
                    if !policy.rules.partial && policy.rules.wb != plan.rules.wb {
                        check_patterns.insert(a.clone());
                    }
                }
                if s.identity {
                    if let Some(old) = plan.identities.insert(a.clone(), sql.clone()) {
                        ensure!(
                            old == sql,
                            "conflicting identity definitions for {}",
                            a.sql()
                        );
                    }
                    plan.grants.entry(a.clone()).or_default();
                    member_defaults.entry(a.clone()).or_default();
                    if policy.related && !sql.starts_with("CREATE ROLE ") {
                        plan.related
                            .entry(a.clone())
                            .or_default()
                            .insert(m.database.clone());
                    } else {
                        full.insert(a.clone());
                    }
                    continue;
                }
                let rows = comparable_grants(&sql, plan.rules)?;
                let phase = if sql.starts_with("SET DEFAULT ROLE ") {
                    member_defaults
                        .entry(a.clone())
                        .or_default()
                        .extend(rows.clone());
                    3
                } else if sql.starts_with("REVOKE ") {
                    1
                } else if definition::tokens(&sql, true)?.contains(&"ON") {
                    0
                } else {
                    2
                };
                plan.grants.entry(a.clone()).or_default().extend(rows);
                plan.statements.insert((phase, a.clone(), sql));
            }
            for (a, roles) in member_defaults {
                if let Some(old) = defaults.insert(a.clone(), roles.clone()) {
                    ensure!(old == roles, "conflicting default roles for {}", a.sql());
                }
            }
        }
        plan.related.retain(|a, _| !full.contains(a));
        let mut by_account = BTreeMap::<&Account, Vec<&str>>::new();
        for (phase, account, sql) in &plan.statements {
            if *phase == 0 && check_patterns.contains(account) {
                by_account.entry(account).or_default().push(sql);
            }
        }
        for (account, statements) in by_account {
            auth_scope::check_overlap(statements.into_iter())
                .with_context(|| format!("checking full grants for {}", account.sql()))?;
        }
        for a in plan.grants.keys() {
            ensure!(
                plan.identities.contains_key(a),
                "missing identity for grant: {}",
                a.sql()
            );
        }
        Ok(plan)
    }

    fn check_grants(&self, c: &mut Conn, known: &BTreeSet<Account>) -> Result<()> {
        for (a, expected) in self.grants.iter().filter(|(a, _)| known.contains(*a)) {
            let actual = live_grants(c, a, self.related.get(a), self.rules)?;
            // Never give new members extra privileges through an existing role.
            ensure!(
                !self.identities[a].starts_with("CREATE ROLE ") || actual.is_subset(expected),
                "target role {} has additional grants",
                a.sql()
            );
            ensure!(
                *expected == actual,
                "authorization mismatch: refusing to change an existing account or role: {}",
                a.sql()
            );
        }
        Ok(())
    }

    pub fn check(&mut self, c: &mut Conn) -> Result<()> {
        if !self.missing.is_empty() || !self.identities.is_empty() {
            self.known = accounts(c)?;
        }
        self.missing
            .retain(|a| !self.known.contains(a) && !self.identities.contains_key(a));
        self.check_grants(c, &self.known)
    }
    pub fn verify(&self, c: &mut Conn) -> Result<()> {
        if self.identities.is_empty() {
            return Ok(());
        }
        let known = accounts(c)?;
        for a in self.identities.keys() {
            ensure!(known.contains(a), "missing account or role: {}", a.sql());
        }
        self.check_grants(c, &known)
    }
    pub fn create(&self, c: &mut Conn) -> Result<()> {
        for (a, sql) in &self.identities {
            if !self.known.contains(a) {
                credentials::create(c, a, sql)?;
            } else if credentials::has_login(a, sql) {
                eprintln!("Retaining existing login settings for {}", a.sql());
            }
        }
        for a in &self.missing {
            checked(c, &format!("CREATE USER {} ACCOUNT LOCK", a.sql()))?;
            eprintln!("created locked definer {}", a.sql());
        }
        Ok(())
    }
    pub fn activate(&self, c: &mut Conn) -> Result<()> {
        let mut unlock = vec![];
        for (a, sql) in &self.identities {
            if self.known.contains(a) || !credentials::has_login(a, sql) {
                continue;
            }
            let actual = credentials::identity(c, a)
                .with_context(|| format!("checking login settings for {}", a.sql()))?;
            ensure!(
                actual == credentials::staged(sql),
                "restored credentials or login restrictions differ for {}",
                a.sql()
            );
            if sql.ends_with(" ACCOUNT UNLOCK") {
                unlock.push(a);
            }
        }
        for a in unlock {
            checked(c, &format!("ALTER USER {} ACCOUNT UNLOCK", a.sql()))
                .with_context(|| format!("unlocking {}", a.sql()))?;
        }
        Ok(())
    }

    pub fn grant(&self, c: &mut Conn) -> Result<()> {
        for (_, a, sql) in &self.statements {
            if !self.known.contains(a) {
                checked(c, sql).with_context(|| format!("restoring grants for {}", a.sql()))?;
            }
        }
        Ok(())
    }
}
#[test]
fn grant_scope() -> Result<()> {
    let in_schema = |sql: &str, db: &str| auth_scope::relevant(sql, Rules::default(), db);
    assert!(in_schema("GRANT SELECT ON `app`.* TO x", "app")?);
    assert!(!in_schema("GRANT SELECT ON `app2`.* TO x", "app")?);
    assert!(!in_schema("GRANT SELECT ON *.* TO x", "app")?);
    let a = "GRANT SELECT (\x60tag ON x\x60,\x60id\x60) ON \x60app\x60.\x60t\x60 TO u";
    let b = "GRANT SELECT (\x60id\x60,\x60tag on x\x60) ON \x60app\x60.\x60t\x60 TO u";
    assert!(in_schema(a, "app")?);
    assert!(!in_schema(a, "other")?);
    assert_eq!(grant_rows(a)?, grant_rows(b)?);
    assert_ne!(grant_rows(a)?, grant_rows(&b.replace("id", "other"))?);
    Ok(())
}

#[test]
fn membership_comparison_preserves_admin_and_quoted_names() -> Result<()> {
    let grouped = grant_rows("GRANT `a,b`@`%`,`ro TO le`@`%` TO `u`@`%` WITH ADMIN OPTION")?;
    let mut separate = grant_rows("GRANT `ro TO le`@`%` TO `u`@`%` WITH ADMIN OPTION")?;
    separate.extend(grant_rows("GRANT `a,b`@`%` TO `u`@`%` WITH ADMIN OPTION")?);
    assert_eq!(grouped, separate);
    assert!(!grant_rows("GRANT `a,b`@`%` TO `u`@`%`")?.is_subset(&grouped));
    Ok(())
}

#[test]
fn direct_grants_keep_privilege_scope_and_delegation() -> Result<()> {
    let merged = grant_rows("GRANT SELECT, INSERT ON `a`.* TO `u`@`%`")?;
    let mut split = grant_rows("GRANT INSERT ON `a`.* TO `u`@`%`")?;
    split.extend(grant_rows("GRANT SELECT ON `a`.* TO `u`@`%`")?);
    assert_eq!(merged, split);
    assert_ne!(
        merged,
        grant_rows("GRANT SELECT, INSERT ON `a`.* TO `u`@`%` WITH GRANT OPTION")?
    );
    assert_ne!(
        merged,
        grant_rows("GRANT SELECT, INSERT ON `b`.* TO `u`@`%`")?
    );
    assert!(!usage_only(
        "GRANT USAGE ON *.* TO `u`@`%` WITH GRANT OPTION"
    ));
    Ok(())
}
