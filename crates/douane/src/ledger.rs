//! One SQLite writer off the async runtime; bounded history reads and bounded queue.

mod history;
use anyhow::Result;
pub use history::History;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    /// The first attempt's locally generated id, shared by one request.
    #[serde(default)]
    pub request_id: String,
    /// This attempt was superseded by another attempt on the same request.
    #[serde(default)]
    pub is_retry: bool,
    pub started_at: String,
    pub provider: String,
    pub account_id: String,
    pub model: String,
    pub status: u16,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub error: Option<String>,
    /// The douane client that made the call; `None` for calls made before
    /// client keys were required.
    #[serde(default)]
    pub client_id: Option<String>,
}

/// What one client spent on one model of one provider over a period.
/// `client_id` is empty for calls made before keys were required.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ClientTotals {
    pub client_id: String,
    pub provider: String,
    pub model: String,
    pub calls: u64,
    pub errors: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub latency_ms: u64,
    pub last_at: String,
}

/// One client's calls and tokens in one UTC hour, `hour` as `YYYY-MM-DDTHH`.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ClientHour {
    pub client_id: String,
    pub hour: String,
    pub calls: u64,
    pub tokens: u64,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ClientStats {
    pub totals: Vec<ClientTotals>,
    pub hours: Vec<ClientHour>,
}

/// One reading of one quota window, kept for the dashboard's pool chart.
/// Times are Unix seconds.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QuotaSample {
    pub account_id: String,
    pub window_id: String,
    pub at: i64,
    pub remaining: f64,
    pub reset_at: Option<i64>,
}

/// A provider's refusal to renew an account's session. Never holds a token.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionRefusal {
    pub at: String,
    pub account_id: String,
    pub provider: String,
    pub status: u16,
    pub code: String,
    pub detail: String,
    /// Expiry of the access token the session still held, empty when unknown.
    pub token_expires_at: String,
}

enum Command {
    Record(Call),
    Refusal(SessionRefusal, oneshot::Sender<bool>),
    Alerted(SessionRefusal),
    Spend(String, i64, f64),
    Spent(String, i64, oneshot::Sender<f64>),
    Samples(Vec<QuotaSample>),
    History(i64, i64, oneshot::Sender<Vec<QuotaSample>>),
    Prune(i64),
    List(usize, oneshot::Sender<Vec<Call>>),
    Requests(History, oneshot::Sender<Option<history::Page>>),
    Stats(String, oneshot::Sender<ClientStats>),
    Flush(oneshot::Sender<()>),
}

pub struct Ledger {
    tx: mpsc::Sender<Command>,
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub input_tokens: AtomicU64,
    pub output_tokens: AtomicU64,
    pub cache_read_tokens: AtomicU64,
    pub cache_write_tokens: AtomicU64,
    pub in_flight: AtomicU64,
    pub dropped_logs: AtomicU64,
    pub started: Instant,
    /// Set once a stopping douane ends what outlasted its grace period, so
    /// each call it cuts short says why.
    pub stopping: std::sync::atomic::AtomicBool,
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Arc<Self>> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let db = Connection::open(path)?;
        anyhow::ensure!(
            !db.is_readonly("main")?,
            "request database must be writable by the service user"
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; CREATE TABLE IF NOT EXISTS subscription_calls(id TEXT PRIMARY KEY,started_at TEXT NOT NULL,provider TEXT NOT NULL,account_id TEXT NOT NULL,model TEXT NOT NULL,status INTEGER NOT NULL,latency_ms INTEGER NOT NULL,input_tokens INTEGER NOT NULL,output_tokens INTEGER NOT NULL,error TEXT,cache_read_tokens INTEGER NOT NULL DEFAULT 0,cache_write_tokens INTEGER NOT NULL DEFAULT 0); CREATE INDEX IF NOT EXISTS subscription_calls_time ON subscription_calls(started_at DESC); CREATE TABLE IF NOT EXISTS quota_samples(at INTEGER NOT NULL,account_id TEXT NOT NULL,window_id TEXT NOT NULL,remaining REAL NOT NULL,reset_at INTEGER); CREATE INDEX IF NOT EXISTS quota_samples_series ON quota_samples(account_id,window_id,at); CREATE INDEX IF NOT EXISTS quota_samples_time ON quota_samples(at); CREATE TABLE IF NOT EXISTS api_spend(account_id TEXT NOT NULL,at INTEGER NOT NULL,usd REAL NOT NULL); CREATE INDEX IF NOT EXISTS api_spend_account ON api_spend(account_id,at); CREATE TABLE IF NOT EXISTS session_refusals(at TEXT NOT NULL,account_id TEXT NOT NULL,provider TEXT NOT NULL,status INTEGER NOT NULL,code TEXT NOT NULL,detail TEXT NOT NULL,token_expires_at TEXT NOT NULL,alerted INTEGER NOT NULL DEFAULT 0,UNIQUE(account_id,token_expires_at,status,code));")?;
        for (name, definition) in [
            ("client_id", "TEXT"),
            ("request_id", "TEXT"),
            ("is_retry", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if !db
                .prepare("SELECT 1 FROM pragma_table_info('subscription_calls') WHERE name=?1")?
                .exists([name])?
            {
                db.execute_batch(&format!(
                    "ALTER TABLE subscription_calls ADD COLUMN {name} {definition}"
                ))?;
            }
        }
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS subscription_retries ON subscription_calls(request_id) WHERE is_retry = 1",
        )?;
        let (requests, errors, input, output, cache_read, cache_write) = db.query_row(
            "SELECT count(*) FILTER (WHERE NOT is_retry),
                    count(*) FILTER (WHERE NOT is_retry AND (status>=400 OR error IS NOT NULL)),
                    coalesce(sum(input_tokens),0),coalesce(sum(output_tokens),0),
                    coalesce(sum(cache_read_tokens),0),coalesce(sum(cache_write_tokens),0)
             FROM subscription_calls",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;
        let mut db = db;
        create_client_hours(&mut db)?;
        let (tx, mut rx) = mpsc::channel(1024);
        std::thread::Builder::new().name("douane-ledger".into()).spawn(move || {
            while let Some(command)=rx.blocking_recv() {
                match command {
                    Command::Record(c) => {
                        if let Err(e)=db.execute("INSERT INTO subscription_calls(id,started_at,provider,account_id,model,status,latency_ms,input_tokens,output_tokens,error,cache_read_tokens,cache_write_tokens,client_id,request_id,is_retry) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",params![c.id,c.started_at,c.provider,c.account_id,c.model,c.status,c.latency_ms,c.input_tokens,c.output_tokens,c.error,c.cache_read_tokens,c.cache_write_tokens,c.client_id,c.request_id,c.is_retry]) { tracing::warn!(error=%e,"could not persist request metadata"); }
                    },
                    Command::Refusal(refusal,reply) => {
                        let alerted=insert_refusal(&db,&refusal).unwrap_or_else(|e| { tracing::warn!(error=%e,"could not persist a session refusal"); false });
                        let _=reply.send(alerted);
                    },
                    Command::Alerted(r) => {
                        if let Err(e)=db.execute("UPDATE session_refusals SET alerted=1 WHERE account_id=?1 AND token_expires_at=?2",[&r.account_id,&r.token_expires_at]) { tracing::warn!(error=%e,"could not persist a session alert"); }
                    },
                    Command::Spend(account,at,usd) => {
                        if let Err(e)=db.execute("INSERT INTO api_spend(account_id,at,usd) VALUES (?1,?2,?3)",params![account,at,usd]) { tracing::warn!(error=%e,"could not persist an API cost"); }
                    },
                    Command::Spent(account,since,reply) => {
                        let _=reply.send(db.query_row("SELECT coalesce(sum(usd),0.0) FROM api_spend WHERE account_id=?1 AND at>=?2",params![account,since],|r| r.get(0)).unwrap_or_default());
                    },
                    Command::Samples(samples) => {
                        if let Err(e)=insert_samples(&mut db,&samples) { tracing::warn!(error=%e,"could not persist quota samples"); }
                    },
                    Command::History(from,to,reply) => {
                        let _=reply.send(quota_history(&db,from,to).unwrap_or_default());
                    },
                    Command::Prune(before) => {
                        if let Err(e)=db.execute("DELETE FROM quota_samples WHERE at < ?1",[before]) { tracing::warn!(error=%e,"could not prune quota samples"); }
                    },
                    Command::List(limit,reply) => {
                        let rows=(|| -> rusqlite::Result<Vec<Call>> {
                            let mut stmt=db.prepare("SELECT * FROM subscription_calls ORDER BY started_at DESC,rowid DESC LIMIT ?1")?;
                            stmt.query_map([limit as u64],history::call)?.collect()
                        })().unwrap_or_default();
                        let _=reply.send(rows);
                    },
                    Command::Requests(query,reply) => {
                        let _=reply.send(history::page(&db, query).ok());
                    },
                    Command::Stats(since,reply) => {
                        let _=reply.send(client_stats(&db,&since).unwrap_or_default());
                    },
                    Command::Flush(reply) => { let _=db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)"); let _=reply.send(()); },
                }
            }
        })?;
        Ok(Arc::new(Self {
            tx,
            requests: AtomicU64::new(requests),
            errors: AtomicU64::new(errors),
            input_tokens: AtomicU64::new(input),
            output_tokens: AtomicU64::new(output),
            cache_read_tokens: AtomicU64::new(cache_read),
            cache_write_tokens: AtomicU64::new(cache_write),
            in_flight: AtomicU64::new(0),
            dropped_logs: AtomicU64::new(0),
            started: Instant::now(),
            stopping: std::sync::atomic::AtomicBool::new(false),
        }))
    }
    pub fn record(&self, mut c: Call) {
        if c.request_id.is_empty() {
            c.request_id.clone_from(&c.id);
        }
        if !c.is_retry {
            self.requests.fetch_add(1, Ordering::Relaxed);
            if c.status >= 400 || c.error.is_some() {
                self.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.input_tokens
            .fetch_add(c.input_tokens, Ordering::Relaxed);
        self.output_tokens
            .fetch_add(c.output_tokens, Ordering::Relaxed);
        self.cache_read_tokens
            .fetch_add(c.cache_read_tokens, Ordering::Relaxed);
        self.cache_write_tokens
            .fetch_add(c.cache_write_tokens, Ordering::Relaxed);
        if self.tx.try_send(Command::Record(c)).is_err() {
            self.dropped_logs.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub async fn calls(&self, limit: usize) -> Vec<Call> {
        let (tx, rx) = oneshot::channel();
        if self
            .tx
            .send(Command::List(limit.clamp(1, 500), tx))
            .await
            .is_err()
        {
            return vec![];
        }
        rx.await.unwrap_or_default()
    }
    /// Keeps a refused session renewal, once per session and answer. True when
    /// an alert about this session already went out: a restarted douane asks
    /// the provider once more.
    pub async fn record_refusal(&self, refusal: SessionRefusal) -> bool {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Refusal(refusal, tx)).await.is_err() {
            return false;
        }
        rx.await.unwrap_or(false)
    }
    /// Remembers that the alert about this session arrived.
    pub fn refusal_alerted(&self, refusal: SessionRefusal) {
        let _ = self.tx.try_send(Command::Alerted(refusal));
    }
    /// Totals by client, provider and model, and by client and hour, of the
    /// calls recorded since the start of the hour of `since` (RFC 3339, UTC).
    pub async fn client_stats(&self, since: String) -> ClientStats {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Stats(since, tx)).await.is_err() {
            return ClientStats::default();
        }
        rx.await.unwrap_or_default()
    }
    /// Keeps what a call on an API key cost, at Anthropic's list price.
    pub fn record_spend(&self, account_id: &str, usd: f64) {
        let at = time::OffsetDateTime::now_utc().unix_timestamp();
        if usd > 0.0
            && self
                .tx
                .try_send(Command::Spend(account_id.to_owned(), at, usd))
                .is_err()
        {
            self.dropped_logs.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// What the calls of an API key cost since a moment, in dollars.
    pub async fn spent_usd(&self, account_id: &str, since: time::OffsetDateTime) -> f64 {
        let (tx, rx) = oneshot::channel();
        let query = Command::Spent(account_id.to_owned(), since.unix_timestamp(), tx);
        if self.tx.send(query).await.is_err() {
            return 0.0;
        }
        rx.await.unwrap_or_default()
    }
    /// Stores quota readings; dropped like call logs when the queue is full.
    pub fn record_samples(&self, samples: Vec<QuotaSample>) {
        if !samples.is_empty() && self.tx.try_send(Command::Samples(samples)).is_err() {
            self.dropped_logs.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Readings between `from` and `to` (Unix seconds), ordered by series
    /// then time, each series led by its last reading before `from` so a
    /// chart line starts at the range edge.
    pub async fn quota_history(&self, from: i64, to: i64) -> Vec<QuotaSample> {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::History(from, to, tx)).await.is_err() {
            return vec![];
        }
        rx.await.unwrap_or_default()
    }
    /// Forgets readings older than `before` (Unix seconds).
    pub fn prune_samples(&self, before: i64) {
        let _ = self.tx.try_send(Command::Prune(before));
    }
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

fn insert_samples(db: &mut Connection, samples: &[QuotaSample]) -> rusqlite::Result<()> {
    let transaction = db.transaction()?;
    {
        let mut insert = transaction.prepare_cached(
            "INSERT INTO quota_samples(at,account_id,window_id,remaining,reset_at) VALUES (?1,?2,?3,?4,?5)",
        )?;
        for s in samples {
            insert.execute(params![
                s.at,
                s.account_id,
                s.window_id,
                s.remaining,
                s.reset_at
            ])?;
        }
    }
    transaction.commit()
}

/// How far back a series may reach for the reading that opens a range.
const HISTORY_LEAD: i64 = 45 * 86400;

fn quota_history(db: &Connection, from: i64, to: i64) -> rusqlite::Result<Vec<QuotaSample>> {
    // SQLite returns the other columns of the row holding max(at).
    let mut statement = db.prepare(
        "SELECT account_id,window_id,at,remaining,reset_at FROM (
            SELECT account_id,window_id,max(at) AS at,remaining,reset_at FROM quota_samples
             WHERE at < ?1 AND at >= ?1 - ?3 GROUP BY account_id,window_id
            UNION ALL
            SELECT account_id,window_id,at,remaining,reset_at FROM quota_samples WHERE at >= ?1 AND at <= ?2
         ) ORDER BY account_id,window_id,at",
    )?;
    statement
        .query_map(params![from, to, HISTORY_LEAD], |r| {
            Ok(QuotaSample {
                account_id: r.get(0)?,
                window_id: r.get(1)?,
                at: r.get(2)?,
                remaining: r.get(3)?,
                reset_at: r.get(4)?,
            })
        })?
        .collect()
}

fn insert_refusal(db: &Connection, r: &SessionRefusal) -> rusqlite::Result<bool> {
    db.execute(
        "INSERT OR IGNORE INTO session_refusals(at,account_id,provider,status,code,detail,token_expires_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![r.at, r.account_id, r.provider, r.status, r.code, r.detail, r.token_expires_at],
    )?;
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_refusals WHERE account_id=?1 AND token_expires_at=?2 AND token_expires_at<>'' AND alerted)",
        [&r.account_id, &r.token_expires_at],
        |row| row.get(0),
    )
}

/// The calls summed by hour, client, provider and model, which a trigger keeps
/// up to date: the client statistics read a month in milliseconds, where the
/// calls themselves take seconds of the only ledger thread. Filled once from
/// the calls already recorded. Rows of `subscription_calls` edited by hand are
/// not followed: stop douane, `DROP TRIGGER client_hours_add; DROP TABLE
/// client_hours;`, and the next start fills it again.
fn create_client_hours(db: &mut Connection) -> rusqlite::Result<()> {
    if db
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='client_hours'")?
        .exists([])?
    {
        return Ok(());
    }
    let transaction = db.transaction()?;
    transaction.execute_batch(
        "CREATE TABLE client_hours(
            hour TEXT NOT NULL,client_id TEXT NOT NULL,provider TEXT NOT NULL,model TEXT NOT NULL,
            calls INTEGER NOT NULL,errors INTEGER NOT NULL,
            input_tokens INTEGER NOT NULL,output_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,cache_write_tokens INTEGER NOT NULL,
            latency_ms INTEGER NOT NULL,last_at TEXT NOT NULL,
            PRIMARY KEY(hour,client_id,provider,model)) WITHOUT ROWID;
         INSERT INTO client_hours
            SELECT substr(started_at,1,13),coalesce(client_id,''),provider,model,
                   count(*) FILTER (WHERE NOT is_retry),
                   count(*) FILTER (WHERE NOT is_retry AND (status>=400 OR error IS NOT NULL)),
                   sum(input_tokens),sum(output_tokens),sum(cache_read_tokens),
                   sum(cache_write_tokens),sum(latency_ms),max(started_at)
              FROM subscription_calls GROUP BY 1,2,3,4;
         DROP TRIGGER IF EXISTS client_hours_add;
         CREATE TRIGGER client_hours_add AFTER INSERT ON subscription_calls BEGIN
            INSERT INTO client_hours VALUES(
                substr(new.started_at,1,13),coalesce(new.client_id,''),new.provider,new.model,
                NOT new.is_retry,
                NOT new.is_retry AND (new.status>=400 OR new.error IS NOT NULL),
                new.input_tokens,new.output_tokens,new.cache_read_tokens,
                new.cache_write_tokens,new.latency_ms,new.started_at)
            ON CONFLICT(hour,client_id,provider,model) DO UPDATE SET
                calls=calls+excluded.calls,errors=errors+excluded.errors,
                input_tokens=input_tokens+excluded.input_tokens,
                output_tokens=output_tokens+excluded.output_tokens,
                cache_read_tokens=cache_read_tokens+excluded.cache_read_tokens,
                cache_write_tokens=cache_write_tokens+excluded.cache_write_tokens,
                latency_ms=latency_ms+excluded.latency_ms,
                last_at=max(last_at,excluded.last_at);
         END;",
    )?;
    transaction.commit()
}

fn client_stats(db: &Connection, since: &str) -> rusqlite::Result<ClientStats> {
    let since = since.get(..13).unwrap_or(since);
    let mut totals = db.prepare(
        "SELECT client_id,provider,model,sum(calls),sum(errors),
                sum(input_tokens),sum(output_tokens),sum(cache_read_tokens),
                sum(cache_write_tokens),sum(latency_ms),max(last_at)
         FROM client_hours WHERE hour>=?1 GROUP BY 1,2,3 ORDER BY 1,2,3",
    )?;
    let totals = totals
        .query_map([since], |r| {
            Ok(ClientTotals {
                client_id: r.get(0)?,
                provider: r.get(1)?,
                model: r.get(2)?,
                calls: r.get(3)?,
                errors: r.get(4)?,
                input_tokens: r.get(5)?,
                output_tokens: r.get(6)?,
                cache_read_tokens: r.get(7)?,
                cache_write_tokens: r.get(8)?,
                latency_ms: r.get(9)?,
                last_at: r.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut hours = db.prepare(
        "SELECT client_id,hour,sum(calls),sum(input_tokens+output_tokens)
         FROM client_hours WHERE hour>=?1 GROUP BY 1,2 ORDER BY 2,1",
    )?;
    let hours = hours
        .query_map([since], |r| {
            Ok(ClientHour {
                client_id: r.get(0)?,
                hour: r.get(1)?,
                calls: r.get(2)?,
                tokens: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ClientStats { totals, hours })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, at: &str, client: Option<&str>, model: &str, status: u16) -> Call {
        Call {
            id: id.into(),
            started_at: at.into(),
            provider: "claude".into(),
            account_id: "a".into(),
            model: model.into(),
            status,
            latency_ms: 100,
            input_tokens: 1000,
            output_tokens: 50,
            cache_read_tokens: 800,
            client_id: client.map(Into::into),
            ..Call::default()
        }
    }

    #[tokio::test]
    async fn existing_calls_remain_independent_final_requests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE subscription_calls(id TEXT PRIMARY KEY,started_at TEXT,provider TEXT,
             account_id TEXT,model TEXT,status INTEGER,latency_ms INTEGER,input_tokens INTEGER,
             output_tokens INTEGER,error TEXT,cache_read_tokens INTEGER,cache_write_tokens INTEGER);
             INSERT INTO subscription_calls VALUES ('old','2026-10-21T08:10:00Z','claude','a',
             'opus',429,10,0,0,'quota',0,0);",
            )
            .unwrap();
        let ledger = Ledger::open(&path).unwrap();
        let old = &ledger.calls(1).await[0];
        assert_eq!(old.request_id, old.id);
        assert!(!old.is_retry);
        assert_eq!(ledger.requests.load(Ordering::Relaxed), 1);
        assert_eq!(ledger.errors.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn retries_keep_usage_but_only_final_outcomes_count_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.sqlite");
        let ledger = Ledger::open(&path).unwrap();
        let row = |id, status| call(id, "2026-10-21T08:10:00Z", Some("test"), "opus", status);
        ledger.record(Call {
            is_retry: true,
            ..row("1", 429)
        });
        ledger.record(Call {
            request_id: "1".into(),
            ..row("2", 200)
        });
        ledger.record(row("3", 503));
        ledger.flush().await;
        for ledger in [ledger, Ledger::open(&path).unwrap()] {
            assert_eq!(ledger.requests.load(Ordering::Relaxed), 2);
            assert_eq!(ledger.errors.load(Ordering::Relaxed), 1);
            assert_eq!(ledger.input_tokens.load(Ordering::Relaxed), 3000);
            let stats = ledger.client_stats(String::new()).await;
            let total = &stats.totals[0];
            assert_eq!(
                (total.calls, total.errors, total.cache_read_tokens),
                (2, 1, 2400)
            );
            assert_eq!((stats.hours[0].calls, stats.hours[0].tokens), (2, 3150));
        }
    }

    #[tokio::test]
    async fn client_stats_sum_each_client_by_model_and_by_hour_since_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("calls.sqlite")).unwrap();
        ledger.record(call("1", "2026-10-20T08:00:00Z", Some("nuno"), "opus", 200));
        ledger.record(call("2", "2026-10-21T08:10:00Z", Some("nuno"), "opus", 200));
        ledger.record(call("3", "2026-10-21T08:50:00Z", Some("nuno"), "opus", 429));
        ledger.record(call(
            "4",
            "2026-10-21T09:05:00Z",
            Some("nuno"),
            "sonnet",
            200,
        ));
        ledger.record(call(
            "5",
            "2026-10-21T09:06:00Z",
            Some("famille"),
            "opus",
            200,
        ));
        ledger.record(call("6", "2026-10-21T09:07:00Z", None, "opus", 200));
        ledger.flush().await;
        let stats = ledger.client_stats("2026-10-21T00:00:00Z".into()).await;
        let opus = stats
            .totals
            .iter()
            .find(|t| t.client_id == "nuno" && t.model == "opus")
            .unwrap();
        assert_eq!(
            (
                opus.calls,
                opus.errors,
                opus.input_tokens,
                opus.output_tokens
            ),
            (2, 1, 2000, 100)
        );
        assert_eq!(opus.cache_read_tokens, 1600);
        assert_eq!(opus.last_at, "2026-10-21T08:50:00Z");
        assert_eq!(stats.totals.len(), 4);
        assert!(stats.totals.iter().any(|t| t.client_id.is_empty()));
        let nuno: Vec<_> = stats
            .hours
            .iter()
            .filter(|h| h.client_id == "nuno")
            .map(|h| (h.hour.as_str(), h.calls, h.tokens))
            .collect();
        assert_eq!(
            nuno,
            [("2026-10-21T08", 2, 2100), ("2026-10-21T09", 1, 1050)]
        );
    }

    #[tokio::test]
    async fn client_stats_count_the_calls_kept_before_the_hourly_sums_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.sqlite");
        let ledger = Ledger::open(&path).unwrap();
        ledger.record(call("1", "2026-10-21T08:10:00Z", Some("nuno"), "opus", 200));
        ledger.record(call("2", "2026-10-21T08:20:00Z", None, "opus", 503));
        ledger.flush().await;
        let before = ledger.client_stats(String::new()).await;
        drop(ledger);
        // A database from before the sums, then one that already has them.
        Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TRIGGER client_hours_add; DROP TABLE client_hours;")
            .unwrap();
        for _ in 0..2 {
            let ledger = Ledger::open(&path).unwrap();
            assert_eq!(ledger.client_stats(String::new()).await, before);
        }
        let ledger = Ledger::open(&path).unwrap();
        ledger.record(call("3", "2026-10-21T08:30:00Z", Some("nuno"), "opus", 200));
        // The same id again is refused, so it counts nowhere.
        ledger.record(call("3", "2026-10-21T08:30:00Z", Some("nuno"), "opus", 200));
        let stats = ledger.client_stats("2026-10-21T08:59:00Z".into()).await;
        let nuno = &stats.totals[1];
        assert_eq!((nuno.calls, nuno.input_tokens), (2, 2000));
        assert_eq!(nuno.last_at, "2026-10-21T08:30:00Z");
        assert_eq!((stats.hours[1].calls, stats.hours[1].tokens), (2, 2100));
    }

    #[tokio::test]
    async fn a_session_is_known_as_alerted_only_once_its_alert_arrived() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.sqlite");
        let refusal = SessionRefusal {
            at: "2026-10-21T08:10:00Z".into(),
            account_id: "a".into(),
            provider: "claude".into(),
            status: 400,
            code: "invalid_grant".into(),
            detail: "Refresh token not found".into(),
            token_expires_at: "2026-10-21T08:15:00Z".into(),
        };
        let ledger = Ledger::open(&path).unwrap();
        assert!(!ledger.record_refusal(refusal.clone()).await);
        drop(ledger);
        let ledger = Ledger::open(&path).unwrap();
        assert!(!ledger.record_refusal(refusal.clone()).await);
        ledger.refusal_alerted(refusal.clone());
        ledger.flush().await;
        drop(ledger);
        let ledger = Ledger::open(&path).unwrap();
        let reworded = SessionRefusal {
            code: "refresh_token_reused".into(),
            ..refusal.clone()
        };
        assert!(ledger.record_refusal(reworded).await);
        let next = SessionRefusal {
            token_expires_at: "2026-10-22T08:15:00Z".into(),
            ..refusal
        };
        assert!(!ledger.record_refusal(next).await);
    }

    fn sample(account: &str, window: &str, at: i64, remaining: f64) -> QuotaSample {
        QuotaSample {
            account_id: account.into(),
            window_id: window.into(),
            at,
            remaining,
            reset_at: Some(10_000),
        }
    }

    #[tokio::test]
    async fn quota_history_returns_each_series_led_by_its_last_reading_before_the_range() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&directory.path().join("calls.sqlite")).unwrap();
        ledger.record_samples(vec![
            sample("a", "weekly", 100, 90.0),
            sample("a", "weekly", 200, 80.0),
            sample("a", "weekly", 300, 70.0),
            sample("a", "weekly", 900, 10.0),
            sample("b", "weekly", 50, 60.0),
            sample("b", "five-hour", 250, 40.0),
        ]);
        let history = ledger.quota_history(250, 500).await;
        let rows: Vec<_> = history
            .iter()
            .map(|s| {
                (
                    s.account_id.as_str(),
                    s.window_id.as_str(),
                    s.at,
                    s.remaining,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("a", "weekly", 200, 80.0),
                ("a", "weekly", 300, 70.0),
                ("b", "five-hour", 250, 40.0),
                ("b", "weekly", 50, 60.0),
            ]
        );
        assert_eq!(history[0].reset_at, Some(10_000));
        ledger.prune_samples(250);
        let rows = ledger.quota_history(0, 1000).await;
        assert_eq!(
            rows.iter().map(|s| s.at).collect::<Vec<_>>(),
            [300, 900, 250]
        );
    }
}
