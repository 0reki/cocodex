//! API keys for the OpenAI-compatible `/v1` API (`gateway_api_keys`).
//!
//! A key stands for its owner exactly as the owner's Codex login does: the
//! same admission, upstream account, quota and Credit. Only its SHA-256 is
//! stored; the key itself is returned once, when it is created.

use chrono::{DateTime, Utc};
use rand::Rng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

/// Every key starts with this, which tells it apart from a Codex token.
pub const KEY_PREFIX: &str = "sk-cocodex-";
const SECRET_LEN: usize = 40;
/// Live keys one user may hold.
pub const MAX_KEYS_PER_USER: i64 = 20;

pub fn is_api_key(token: &str) -> bool {
    token.starts_with(KEY_PREFIX)
}

pub fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.trim().as_bytes()))
}

fn generate() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rngs::OsRng;
    let secret: String = (0..SECRET_LEN)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect();
    format!("{KEY_PREFIX}{secret}")
}

/// What the console shows of a key: its prefix and last four characters.
fn hint(key: &str) -> String {
    let tail = &key[key.len() - 4..];
    format!(
        "{}{}…{tail}",
        KEY_PREFIX,
        &key[KEY_PREFIX.len()..KEY_PREFIX.len() + 4]
    )
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub key_hint: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

impl ApiKey {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "hint": self.key_hint,
            "createdAt": super::iso(self.created_at),
            "lastUsedAt": self.last_used_at.map(super::iso),
        })
    }
}

/// The owner a presented key stands for.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KeyOwner {
    pub key_id: String,
    pub owner_user_id: String,
    pub username: String,
}

pub enum CreateError {
    TooMany,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// Creates a key for `owner`; returns it with the key itself.
pub async fn create(
    pool: &PgPool,
    owner: &str,
    name: &str,
) -> Result<(ApiKey, String), CreateError> {
    let mut tx = pool.begin().await?;
    // Serializes concurrent creates of one user against the cap.
    sqlx::query("SELECT 1 FROM portal_users WHERE id = $1::uuid FOR UPDATE")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM gateway_api_keys WHERE owner_user_id = $1::uuid AND revoked_at IS NULL",
    )
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    if live >= MAX_KEYS_PER_USER {
        return Err(CreateError::TooMany);
    }
    let key = generate();
    let row: ApiKey = sqlx::query_as(
        r#"
        INSERT INTO gateway_api_keys (owner_user_id, name, key_hash, key_hint)
        VALUES ($1::uuid, $2, $3, $4)
        RETURNING id::text, name, key_hint, created_at, last_used_at
        "#,
    )
    .bind(owner)
    .bind(name)
    .bind(hash(&key))
    .bind(hint(&key))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((row, key))
}

/// `owner`'s live keys, newest first.
pub async fn list(pool: &PgPool, owner: &str) -> Result<Vec<ApiKey>, sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT id::text, name, key_hint, created_at, last_used_at
        FROM gateway_api_keys
        WHERE owner_user_id = $1::uuid AND revoked_at IS NULL
        ORDER BY created_at DESC
        "#,
    )
    .bind(owner)
    .fetch_all(pool)
    .await
}

/// Revokes one of `owner`'s keys; `false` when there is no such live key.
pub async fn revoke(pool: &PgPool, owner: &str, id: &str) -> Result<bool, sqlx::Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Ok(false);
    }
    let done = sqlx::query(
        r#"
        UPDATE gateway_api_keys SET revoked_at = now()
        WHERE id = $1::uuid AND owner_user_id = $2::uuid AND revoked_at IS NULL
        "#,
    )
    .bind(id)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// The owner of a live key, and marks it used (at most once a minute).
pub async fn authenticate(pool: &PgPool, key: &str) -> Result<Option<KeyOwner>, sqlx::Error> {
    let owner: Option<KeyOwner> = sqlx::query_as(
        r#"
        SELECT k.id::text AS key_id, k.owner_user_id::text, u.username
        FROM gateway_api_keys k
        JOIN portal_users u ON u.id = k.owner_user_id
        WHERE k.key_hash = $1 AND k.revoked_at IS NULL
        "#,
    )
    .bind(hash(key))
    .fetch_optional(pool)
    .await?;
    if let Some(owner) = &owner {
        sqlx::query(
            r#"
            UPDATE gateway_api_keys SET last_used_at = now()
            WHERE id = $1::uuid
              AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')
            "#,
        )
        .bind(&owner.key_id)
        .execute(pool)
        .await?;
    }
    Ok(owner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_long_random_and_shown_only_by_hint() {
        let a = generate();
        let b = generate();
        assert_ne!(a, b);
        assert!(is_api_key(&a));
        assert_eq!(a.len(), KEY_PREFIX.len() + SECRET_LEN);
        let shown = hint(&a);
        assert!(shown.starts_with(KEY_PREFIX));
        assert!(shown.ends_with(&a[a.len() - 4..]));
        assert!(shown.chars().count() < 25);
        assert_eq!(hash(&a).len(), 64);
        assert_eq!(hash(&format!(" {a} ")), hash(&a));
    }
}
