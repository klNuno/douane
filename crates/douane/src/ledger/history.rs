use super::{Call, Command, Ledger};
use rusqlite::{Connection, Result, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct History {
    pub limit: Option<usize>,
    pub before: Option<i64>,
    pub client: Option<String>,
    pub from: Option<String>,
    pub until: Option<String>,
    pub errors: bool,
}

#[derive(Serialize)]
pub struct Page {
    calls: Vec<Call>,
    next: Option<i64>,
}

impl Ledger {
    pub async fn requests(&self, query: History) -> Option<Page> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Command::Requests(query, tx)).await.ok()?;
        rx.await.ok().flatten()
    }
}

// Older databases have no request ID. Each such row is its own final result.
pub(super) fn call(row: &Row<'_>) -> Result<Call> {
    let id: String = row.get("id")?;
    Ok(Call {
        request_id: row
            .get::<_, Option<String>>("request_id")?
            .unwrap_or_else(|| id.clone()),
        id,
        is_retry: row.get("is_retry")?,
        started_at: row.get("started_at")?,
        provider: row.get("provider")?,
        account_id: row.get("account_id")?,
        model: row.get("model")?,
        status: row.get("status")?,
        latency_ms: row.get("latency_ms")?,
        input_tokens: row.get("input_tokens")?,
        output_tokens: row.get("output_tokens")?,
        error: row.get("error")?,
        cache_read_tokens: row.get("cache_read_tokens")?,
        cache_write_tokens: row.get("cache_write_tokens")?,
        client_id: row.get("client_id")?,
    })
}

// Stored timestamps are UTC with variable fractional precision. A trailing
// Z would sort a whole second after every fraction of that same second.
// Date-only bounds are already UTC prefixes.
fn boundary(value: String) -> String {
    use crate::subscriptions::{parse_timestamp, timestamp};
    parse_timestamp(&value)
        .map(|instant| timestamp(instant.to_offset(time::UtcOffset::UTC)))
        .unwrap_or(value)
        .trim_end_matches('Z')
        .to_owned()
}

/// Page completed requests in insertion order. A retry can precede the
/// selected period or have unrelated calls between it and the final row.
pub(super) fn page(db: &Connection, query: History) -> Result<Page> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let mut finals = db.prepare_cached(
        "SELECT rowid, * FROM subscription_calls
         WHERE rowid < ?1 AND NOT is_retry AND (?2 IS NULL OR client_id = ?2)
           AND (?3 IS NULL OR rtrim(started_at,'Z') >= ?3)
           AND (?4 IS NULL OR rtrim(started_at,'Z') < ?4)
           AND (NOT ?5 OR status >= 400 OR error IS NOT NULL)
         ORDER BY rowid DESC LIMIT ?6",
    )?;
    let mut rows = finals.query(params![
        query.before.unwrap_or(i64::MAX),
        query.client,
        query.from.map(boundary),
        query.until.map(boundary),
        query.errors,
        limit + 1,
    ])?;
    let mut retries = db.prepare_cached(
        "SELECT * FROM subscription_calls WHERE is_retry = 1 AND request_id = ?1 ORDER BY rowid DESC",
    )?;
    let mut calls = Vec::new();
    let mut cursor = None;
    for _ in 0..limit {
        let Some(row) = rows.next()? else {
            return Ok(Page { calls, next: None });
        };
        cursor = Some(row.get(0)?);
        let result = call(row)?;
        // The first attempt owns the request ID. In the common case of a
        // single attempt (and for old rows), there is nothing else to read.
        if result.id == result.request_id {
            calls.push(result);
            continue;
        }
        let attempts = retries.query_map([&result.request_id], call)?;
        calls.push(result);
        for attempt in attempts {
            calls.push(attempt?);
        }
    }
    Ok(Page {
        calls,
        next: rows.next()?.and(cursor),
    })
}
