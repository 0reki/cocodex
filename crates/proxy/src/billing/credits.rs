//! Admission of a metered turn after the included allowance is exhausted.

use chrono::{DateTime, Utc};

use crate::{db, runtime::Ready};

#[derive(Debug)]
pub enum AdmissionError {
    Unavailable(sqlx::Error),
    Exhausted,
    SettlementUnavailable,
}

pub async fn admit(
    ready: &Ready,
    account: &str,
    owner: &str,
    limit: f64,
) -> Result<Option<DateTime<Utc>>, AdmissionError> {
    let decision = ready
        .quota
        .check(account, owner, limit)
        .await
        .map_err(AdmissionError::Unavailable)?;
    if decision.allowed {
        return Ok(None);
    }
    // Settle completed turns before reading spendable credit, including WAL
    // records replayed on startup. On failure never grant unaccounted usage.
    ready
        .settlements
        .flush_now()
        .await
        .map_err(AdmissionError::Unavailable)?;
    if ready.settlements.health().await["acceptingRequests"] != true {
        return Err(AdmissionError::SettlementUnavailable);
    }
    let at = db::credits::admit(&ready.db, owner)
        .await
        .map_err(AdmissionError::Unavailable)?;
    at.map(Some).ok_or(AdmissionError::Exhausted)
}
