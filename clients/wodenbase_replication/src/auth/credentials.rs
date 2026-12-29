//! Keep credentials in the existing CREATE USER artifact. Never attach SQL,
//! conversion errors containing a result row, or server excerpts to diagnostics.
use super::*;

fn required(row: &mysql::Row, column: &str) -> Result<String> {
    row.get_opt::<String, _>(column)
        .and_then(Result::ok)
        .with_context(|| format!("missing or invalid account field {column}"))
}

fn ssl(row: &mysql::Row) -> Result<String> {
    Ok(match required(row, "ssl_type")?.as_str() {
        "" => String::new(),
        "ANY" => " REQUIRE SSL".into(),
        "X509" => " REQUIRE X509".into(),
        "SPECIFIED" => {
            let mut parts = Vec::new();
            for (field, keyword) in [
                ("ssl_cipher", "CIPHER"),
                ("x509_issuer", "ISSUER"),
                ("x509_subject", "SUBJECT"),
            ] {
                let value = required(row, field)?;
                if !value.is_empty() {
                    parts.push(format!("{keyword} {}", lit(&value)));
                }
            }
            ensure!(!parts.is_empty(), "empty certificate restrictions");
            format!(" REQUIRE {}", parts.join(" AND "))
        }
        _ => bail!("unknown TLS requirement"),
    })
}

pub(super) fn identity(c: &mut Conn, a: &Account) -> Result<String> {
    let sql = format!(
        "SELECT User,Host,plugin,authentication_string,account_locked,password_expired,
         ssl_type,ssl_cipher,x509_issuer,x509_subject,password_lifetime,
         COALESCE(password_lifetime,@@GLOBAL.default_password_lifetime) AS lifetime,
         TIMESTAMPDIFF(DAY,password_last_changed,CURRENT_TIMESTAMP) AS age_days,
         JSON_KEYS(User_attributes) AS attribute_keys
         FROM mysql.user WHERE User={} AND Host={}",
        lit(&a.0),
        lit(&a.1)
    );
    let mut result = c
        .query_iter(sql)
        .context("reading mysql.user requires SELECT on account metadata")?;
    let row = result
        .next()
        .transpose()?
        .context("missing account metadata")?;
    ensure!(
        result.next().is_none() && required(&row, "User")? == a.0 && required(&row, "Host")? == a.1,
        "ambiguous account metadata"
    );
    let plugin = required(&row, "plugin")?;
    ensure!(matches!(plugin.as_str(), "mysql_native_password" | "caching_sha2_password" | "sha256_password"),
        "unsupported authentication plugin {plugin}; use --skip-password-hashes for locked accounts");
    if let Some(keys) = row
        .get_opt::<Option<String>, _>("attribute_keys")
        .and_then(Result::ok)
        .context("invalid account attributes")?
    {
        let names: Vec<String> = serde_json::from_str(&keys)?;
        ensure!(!names.iter().any(|k| matches!(k.as_str(), "multi_factor_authentication" | "additional_password")),
            "multi-factor or dual-password authentication cannot be transferred; use --skip-password-hashes");
    }
    let name = a.sql();
    let hash = required(&row, "authentication_string")?;
    let locked = match required(&row, "account_locked")?.as_str() {
        "Y" => true,
        "N" => false,
        _ => bail!("unknown lock state"),
    };
    if hash.is_empty() && !locked {
        eprintln!("No password hash for {name}; creating a locked account");
    }
    let mut stmt = format!(
        "CREATE USER {name} IDENTIFIED WITH {plugin} AS {}{}",
        lit(&hash),
        ssl(&row)?
    );
    let lifetime = required(&row, "lifetime")?.parse::<u16>()?;
    let expired = match required(&row, "password_expired")?.as_str() {
        "Y" => true,
        "N" => lifetime != 0 && required(&row, "age_days")?.parse::<i64>()? >= i64::from(lifetime),
        _ => bail!("unknown password expiration state"),
    };
    if expired {
        stmt.push_str(" PASSWORD EXPIRE");
    } else if let Some(days) = row
        .get_opt::<Option<u16>, _>("password_lifetime")
        .and_then(Result::ok)
        .context("invalid password lifetime")?
    {
        if days == 0 {
            stmt.push_str(" PASSWORD EXPIRE NEVER");
        } else {
            stmt.push_str(&format!(" PASSWORD EXPIRE INTERVAL {days} DAY"));
        }
    }
    stmt.push_str(if locked || hash.is_empty() {
        " ACCOUNT LOCK"
    } else {
        " ACCOUNT UNLOCK"
    });
    Ok(stmt)
}

pub(super) fn has_login(a: &Account, sql: &str) -> bool {
    sql.starts_with(&format!("CREATE USER {} IDENTIFIED WITH ", a.sql()))
}

// Keep new accounts locked until grants, objects and credentials have been checked.
pub(super) fn staged(sql: &str) -> String {
    match sql.strip_suffix(" ACCOUNT UNLOCK") {
        Some(prefix) => format!("{prefix} ACCOUNT LOCK"),
        None => sql.to_owned(),
    }
}

pub(super) fn create(c: &mut Conn, a: &Account, sql: &str) -> Result<()> {
    let name = a.sql();
    if !has_login(a, sql) {
        checked(c, sql).with_context(|| format!("creating identity {name}"))?;
        return Ok(());
    }
    let locked = staged(sql);
    if let Err(err) = checked(c, &locked) {
        if let Some(mysql::Error::MySqlError(e)) = err.downcast_ref::<mysql::Error>() {
            bail!("creating account {name} failed (server error {})", e.code);
        }
        bail!("creating account {name} failed (credential diagnostics suppressed)");
    }
    Ok(())
}
