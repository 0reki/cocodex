//! Expiring USD grants and idempotent credit charges. All wallet mutations
//! lock the user row, including grants, so concurrent settlements serialize.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::billing::usd::Usd;

#[derive(Debug, sqlx::FromRow)]
pub struct Balance {
    pub owner_user_id: String,
    pub available: String,
    pub debt: String,
    pub granted: String,
    pub spent: String,
    pub next_expires_at: Option<DateTime<Utc>>,
}

impl Balance {
    pub fn available(&self) -> Usd {
        Usd::parse(&self.available).unwrap_or_default()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "currency": "USD", "available": self.available,
            "debt": self.debt, "granted": self.granted, "spent": self.spent,
            "nextExpiresAt": self.next_expires_at.map(super::iso),
        })
    }
}

pub async fn balances(pool: &PgPool) -> Result<Vec<Balance>, sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT u.id::text AS owner_user_id,
          GREATEST(0, COALESCE(g.available, 0) - COALESCE(w.debt, 0))::text AS available,
          COALESCE(w.debt, 0)::text AS debt,
          COALESCE(g.granted, 0)::text AS granted,
          COALESCE(c.spent, 0)::text AS spent, g.next_expires_at
        FROM portal_users u
        LEFT JOIN portal_user_credit_wallets w ON w.owner_user_id = u.id
        LEFT JOIN LATERAL (
          SELECT SUM(amount) AS granted,
            SUM(remaining) FILTER (WHERE expires_at > now()) AS available,
            MIN(expires_at) FILTER (WHERE expires_at > now() AND remaining > 0) AS next_expires_at
          FROM portal_user_credit_grants WHERE owner_user_id = u.id
        ) g ON true
        LEFT JOIN LATERAL (
          SELECT SUM(amount) AS spent FROM portal_user_credit_charges WHERE owner_user_id = u.id
        ) c ON true
        "#,
    )
    .fetch_all(pool)
    .await
}

pub async fn balance(pool: &PgPool, owner: &str) -> Result<Option<Balance>, sqlx::Error> {
    // There are at most four portal users; share the console's aggregate.
    Ok(balances(pool)
        .await?
        .into_iter()
        .find(|b| b.owner_user_id == owner))
}

/// Use one database timestamp for eligibility and the durable admission time,
/// avoiding application clock skew and a grant expiring between two reads.
pub async fn admit(pool: &PgPool, owner: &str) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT now() FROM portal_users u
         LEFT JOIN portal_user_credit_wallets w ON w.owner_user_id = u.id
         WHERE u.id = $1::uuid AND COALESCE((
           SELECT SUM(remaining) FROM portal_user_credit_grants
           WHERE owner_user_id = u.id AND expires_at > now() AND created_at <= now()
         ), 0) > COALESCE(w.debt, 0)",
    )
    .bind(owner)
    .fetch_optional(pool)
    .await
}

#[derive(sqlx::FromRow)]
pub struct Grant {
    pub id: Uuid,
    pub amount: String,
    pub remaining: String,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl Grant {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id.to_string(), "amount": self.amount, "remaining": self.remaining,
            "expiresAt": super::iso(self.expires_at), "createdAt": super::iso(self.created_at),
            "expired": self.expires_at <= Utc::now(),
        })
    }
}

pub async fn grants(pool: &PgPool, owner: &str) -> Result<Vec<Grant>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, amount::text, remaining::text, expires_at, created_at
         FROM portal_user_credit_grants WHERE owner_user_id = $1::uuid
         ORDER BY expires_at, created_at, id",
    )
    .bind(owner)
    .fetch_all(pool)
    .await
}

pub async fn grant(
    pool: &PgPool,
    owner: &str,
    admin: &str,
    amount: Usd,
    expires_at: DateTime<Utc>,
) -> Result<Grant, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_user(&mut tx, owner).await?;
    let grant = sqlx::query_as(
        "INSERT INTO portal_user_credit_grants (owner_user_id, granted_by, amount, remaining, expires_at)
         VALUES ($1::uuid, $2::uuid, $3::numeric, $3::numeric, $4)
         RETURNING id, amount::text, remaining::text, expires_at, created_at",
    )
    .bind(owner)
    .bind(admin)
    .bind(amount.to_string())
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(grant)
}

async fn lock_user(conn: &mut PgConnection, owner: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT id FROM portal_users WHERE id = $1::uuid FOR UPDATE")
        .bind(owner)
        .fetch_one(conn)
        .await?;
    Ok(())
}

/// Runs in the same transaction as the response log. WAL replay therefore
/// cannot charge twice or commit a log without its debit. Expiry is evaluated
/// at admission, so a grant remains usable for a turn already in progress.
pub async fn charge(
    conn: &mut PgConnection,
    settlement_id: &str,
    owner: &str,
    amount: Usd,
    admitted_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if amount <= Usd::ZERO {
        return Ok(());
    }
    lock_user(conn, owner).await?;
    let inserted = sqlx::query(
        "INSERT INTO portal_user_credit_charges (settlement_id, owner_user_id, amount, request_time)
         VALUES ($1, $2::uuid, $3::numeric, $4) ON CONFLICT DO NOTHING",
    )
    .bind(settlement_id)
    .bind(owner)
    .bind(amount.to_string())
    .bind(admitted_at)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(());
    }
    let debt: String = sqlx::query_scalar(
        "INSERT INTO portal_user_credit_wallets (owner_user_id) VALUES ($1::uuid)
         ON CONFLICT (owner_user_id) DO UPDATE SET debt = portal_user_credit_wallets.debt
         RETURNING debt::text",
    )
    .bind(owner)
    .fetch_one(&mut *conn)
    .await?;
    let mut due = amount.0 + Usd::parse(&debt).unwrap_or_default().0;
    let grants: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, remaining::text FROM portal_user_credit_grants
         WHERE owner_user_id = $1::uuid AND remaining > 0 AND expires_at > $2 AND created_at <= $2
         ORDER BY expires_at, created_at, id FOR UPDATE",
    )
    .bind(owner)
    .bind(admitted_at)
    .fetch_all(&mut *conn)
    .await?;
    for (grant_id, remaining) in grants {
        let debit = due.min(Usd::parse(&remaining).unwrap_or_default().0);
        if debit == 0 {
            break;
        }
        sqlx::query("UPDATE portal_user_credit_grants SET remaining = remaining - $2::numeric WHERE id = $1")
            .bind(grant_id)
            .bind(Usd(debit).to_string())
            .execute(&mut *conn)
            .await?;
        sqlx::query("INSERT INTO portal_user_credit_allocations (settlement_id, grant_id, amount) VALUES ($1, $2, $3::numeric)")
            .bind(settlement_id)
            .bind(grant_id)
            .bind(Usd(debit).to_string())
            .execute(&mut *conn)
            .await?;
        due -= debit;
    }
    sqlx::query(
        "UPDATE portal_user_credit_wallets SET debt = $2::numeric WHERE owner_user_id = $1::uuid",
    )
    .bind(owner)
    .bind(Usd(due).to_string())
    .execute(conn)
    .await?;
    Ok(())
}
