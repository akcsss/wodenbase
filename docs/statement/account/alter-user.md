# `ALTER USER`

## Description

Modifies the authentication, password policy, SSL, resource, lock status, or default authentication attributes of one or more accounts.

## Syntax

```ebnf
<alter-user> ::= 'ALTER USER' [ 'IF EXISTS' ]
                 <user-change> { ',' <user-change> }
                 [ <tls-option> ] [ <resource-options> ]
                 [ <password-options> ] [ 'ACCOUNT' ( 'LOCK' | 'UNLOCK' ) ]
                 [ ( 'COMMENT' | 'ATTRIBUTE' ) <string-literal> ]
<user-change> ::= <account>
                  [ 'IDENTIFIED' <authentication-clause> ]
<alter-default-role> ::= 'ALTER USER' [ 'IF EXISTS' ]
                         ( <account> | 'CURRENT_USER' [ '()' ] )
                         'DEFAULT ROLE' ( 'ALL' | 'NONE' | <role-list> )
```

## Behavior and Limitations

- Shared options such as ACCOUNT LOCK follow the last account. Use at most one COMMENT or ATTRIBUTE clause per statement. Repeated or combined metadata clauses fail with error 1064.
- Multi-account changes are validated first and committed atomically. ATTRIBUTE applies a JSON merge patch recursively. A null member removes that key even under a newly created object. Arrays replace the previous value as a whole. COMMENT requires metadata to be an object and fails with error 3982 if an existing scalar or array would prevent the update. `IF EXISTS` produces a 3162 Note for each missing account, including the default-role form.
- `DEFAULT ROLE` follows the [SET DEFAULT ROLE](set-default-role.md) privilege rules. `CURRENT_USER` and `CURRENT_USER()` resolve to the matched account including its host. The change applies on the next login or after `SET ROLE DEFAULT`.
- Supports the current account-model fields such as PASSWORD REQUIRE CURRENT, FAILED_LOGIN_ATTEMPTS, PASSWORD_LOCK_TIME, and RETAIN CURRENT PASSWORD.
- With `RETAIN CURRENT PASSWORD`, each credential can use fast authentication once cached. A cache miss for one credential can still request full authentication.
- An explicit resource assignment starts a new shared hourly accounting window on commit, even when the assigned value stays the same. Sessions that logged in with account limits use the updated quota for text and prepared statements. Sessions that logged in with all account limits set to zero remain unmetered until reauthentication. Resetting a connection preserves its accounting status. The number of live connections is preserved across quota changes.

## Privileges and Result Details

Global CREATE USER is required for changing other accounts or account policy. A self-service password change can proceed without it, but accompanying plugin/TLS/quota/lock/policy changes are still privileged. RETAIN/DISCARD secondary passwords additionally check APPLICATION_PASSWORD_ADMIN. SYSTEM_USER protects system accounts. This statement implicitly commits previous DML and atomically applies a multi-account change.

CURRENT_USER() selects the matched account. REPLACE supplies the old plaintext for PASSWORD REQUIRE CURRENT validation. RETAIN CURRENT PASSWORD preserves the previous hash; DISCARD OLD PASSWORD removes it. Password-policy DEFAULT clears a per-account override; omission leaves it unchanged. ACCOUNT UNLOCK clears failed-login locking; rotating a password alone does not promise to clear that temporary lock. API keys are independent credentials.

```sql
ALTER USER CURRENT_USER() IDENTIFIED BY 'new-secret' REPLACE 'old-secret';
ALTER USER 'app'@'10.%' DISCARD OLD PASSWORD;
```

## Examples

```sql
ALTER USER 'app'@'10.%' IDENTIFIED BY 'new-secret'
RETAIN CURRENT PASSWORD;

ALTER USER IF EXISTS 'report'@'%' ACCOUNT UNLOCK;
```

## See Also

- [Account and privilege index](README.md)
- [Syntax notation](../syntax-conventions.md)
