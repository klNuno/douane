//! What is left of the prepaid credits behind a Claude API key.
//!
//! Anthropic gives a key no way to read its balance. The owner records one in
//! `settings.api_credits`, and Douane takes off what its own calls cost since.
//! The result ranks and describes the account, it never empties it: only
//! Anthropic's refusal does.

use crate::{
    settings::ApiCredit,
    state::AppState,
    subscriptions::{
        AccountCredential, QuotaCredits, QuotaSnapshot, QuotaWindow, SubscriptionProvider, now,
        parse_timestamp, timestamp,
    },
};
use time::OffsetDateTime;

/// The window id of a key's credits, granted again every month.
const WINDOW: &str = "monthly";
const LABEL: &str = "API credit";

/// A balance is an estimate, so it stops here instead of closing the account.
const FLOOR_PERCENT: f64 = 1.0;

/// How long before its credits expire a key serves ahead of every other
/// account. A subscription spreads its use over five-hour windows; credits
/// have none, and what is left on the last day is lost.
pub(crate) const LAST_STRETCH: i64 = 24 * 3600;

/// The running credit cycle of a reading.
#[derive(Debug, PartialEq)]
struct Cycle {
    /// Calls count from here.
    since: OffsetDateTime,
    balance: Option<f64>,
    expires_at: Option<OffsetDateTime>,
}

/// Credits come back in full each month, on the day the last ones expired.
fn cycle(credit: &ApiCredit, now: OffsetDateTime) -> Option<Cycle> {
    let observed = parse_timestamp(&credit.observed_at)?;
    let first = credit.expires_at.as_deref().and_then(parse_timestamp);
    let mut cycle = Cycle {
        since: observed,
        balance: credit.remaining_usd,
        expires_at: first,
    };
    let mut months = 0;
    while let (Some(first), Some(end)) = (first, cycle.expires_at)
        && end <= now
    {
        months += 1;
        cycle = Cycle {
            since: end,
            balance: credit.limit_usd,
            expires_at: Some(months_after(first, months)?),
        };
    }
    Some(cycle)
}

/// The same day `months` later, or the last day of a shorter month.
fn months_after(from: OffsetDateTime, months: i32) -> Option<OffsetDateTime> {
    let index = from.year() * 12 + i32::from(u8::from(from.month())) - 1 + months;
    let month = time::Month::try_from(u8::try_from(index.rem_euclid(12)).ok()? + 1).ok()?;
    let year = index.div_euclid(12);
    let day = from.day().min(month.length(year));
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    Some(from.replace_date(date))
}

fn snapshot(
    account: &AccountCredential,
    credit: Option<&ApiCredit>,
    cycle: Option<&Cycle>,
    spent: f64,
) -> QuotaSnapshot {
    let limit = credit.and_then(|credit| credit.limit_usd);
    let expires_at = cycle.and_then(|cycle| cycle.expires_at).map(timestamp);
    let remaining = cycle
        .and_then(|cycle| cycle.balance)
        .map(|balance| (balance - spent).max(0.0));
    let percent = remaining
        .zip(limit)
        .map(|(left, limit)| (100.0 * left / limit).clamp(FLOOR_PERCENT, 100.0));
    let used = remaining
        .zip(limit)
        .map(|(left, limit)| (limit - left).max(0.0));
    let known = expires_at.is_some() || percent.is_some();
    QuotaSnapshot {
        account_id: account.id.clone(),
        provider: account.provider,
        windows: known
            .then(|| QuotaWindow {
                id: WINDOW.into(),
                label: LABEL.into(),
                remaining_percent: percent,
                reset_at: expires_at.clone(),
                used: percent.map(|left| 100.0 - left),
                limit: percent.map(|_| 100.0),
            })
            .into_iter()
            .collect(),
        updated_at: now(),
        error: None,
        subscription: account.subscription.clone(),
        // `enabled` stays unknown: this is not a paid balance that takes over
        // once a subscription is used up.
        credits: remaining
            .map(|left| QuotaCredits {
                id: "api-credit".into(),
                label: LABEL.into(),
                used,
                limit,
                remaining: Some(left),
                unit: "USD".into(),
                reset_at: expires_at,
                unlimited: None,
                enabled: None,
            })
            .into_iter()
            .collect(),
        verification_required: false,
        verification_available: false,
    }
}

/// When the credits behind an API key expire, as its snapshot tells it.
pub(crate) fn expiry(account: &AccountCredential, quota: Option<&QuotaSnapshot>) -> Option<i64> {
    if !account.api_key {
        return None;
    }
    quota?
        .windows
        .iter()
        .find(|window| window.id == WINDOW)?
        .reset_at
        .as_deref()
        .and_then(parse_timestamp)
        .map(|at| at.unix_timestamp())
}

impl AppState {
    /// The recorded credit of an account and its running cycle. A balance
    /// known to be back opens the account again.
    async fn credit(&self, id: &str) -> (Option<ApiCredit>, Option<Cycle>) {
        let credit = self
            .config
            .read()
            .await
            .settings
            .api_credits
            .get(id)
            .cloned();
        let cycle = credit
            .as_ref()
            .and_then(|credit| cycle(credit, OffsetDateTime::now_utc()));
        if let Some(cycle) = &cycle
            && cycle.balance.is_some_and(|balance| balance > 0.0)
        {
            self.accounts.reopen_credit(id, cycle.since).await;
        }
        (credit, cycle)
    }

    /// Estimates again what an API key has left. No request goes out.
    pub(crate) async fn refresh_credit(&self, account: &AccountCredential) {
        let _one = self.credit_refresh.lock().await;
        let (credit, cycle) = self.credit(&account.id).await;
        let spent = match &cycle {
            Some(cycle) => self.ledger.spent_usd(&account.id, cycle.since).await,
            None => 0.0,
        };
        self.quotas
            .publish_credit(snapshot(account, credit.as_ref(), cycle.as_ref(), spent))
            .await;
    }

    /// Every account with API credits, after the recorded balances changed.
    /// A key on a custom endpoint is only opened again: nothing prices its
    /// calls.
    pub(crate) async fn refresh_credits(&self) {
        for summary in self.accounts.list().await {
            if summary.provider == SubscriptionProvider::OpenaiCompatible {
                self.credit(&summary.id).await;
            } else if summary.api_key
                && let Some(account) = self.accounts.get(&summary.id).await
            {
                self.refresh_credit(&account).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> OffsetDateTime {
        parse_timestamp(text).unwrap()
    }

    fn credit() -> ApiCredit {
        ApiCredit {
            observed_at: "2027-01-01T18:00:00Z".into(),
            expires_at: Some("2027-01-31T19:16:00Z".into()),
            remaining_usd: Some(150.0),
            limit_usd: Some(200.0),
        }
    }

    #[test]
    fn credits_come_back_in_full_each_month() {
        let running = cycle(&credit(), at("2027-01-20T00:00:00Z")).unwrap();
        assert_eq!(running.since, at("2027-01-01T18:00:00Z"));
        assert_eq!(running.balance, Some(150.0));
        // The day a shorter month lacks falls on its last one, and comes back.
        let next = cycle(&credit(), at("2027-02-01T00:00:00Z")).unwrap();
        assert_eq!(next.since, at("2027-01-31T19:16:00Z"));
        assert_eq!(next.balance, Some(200.0));
        assert_eq!(next.expires_at, Some(at("2027-02-28T19:16:00Z")));
        let later = cycle(&credit(), at("2027-03-01T00:00:00Z")).unwrap();
        assert_eq!(later.expires_at, Some(at("2027-03-31T19:16:00Z")));
        // A reading without an expiry never turns into another grant.
        let open = ApiCredit {
            expires_at: None,
            ..credit()
        };
        let open = cycle(&open, at("2029-01-01T00:00:00Z")).unwrap();
        assert_eq!((open.balance, open.expires_at), (Some(150.0), None));
    }

    #[test]
    fn an_estimate_never_empties_the_account() {
        let account: AccountCredential = serde_json::from_value(serde_json::json!({
            "id":"key","name":"Key","provider":"claude","access_token":"fixture","api_key":true,
            "enabled":true,"created_at":"2027-01-01T00:00:00Z","updated_at":"2027-01-01T00:00:00Z"
        }))
        .unwrap();
        let credit = credit();
        let now = at("2027-01-20T00:00:00Z");
        let running = cycle(&credit, now);
        let read = |spent| snapshot(&account, Some(&credit), running.as_ref(), spent);
        let half = read(50.0);
        assert_eq!(half.windows[0].remaining_percent, Some(50.0));
        assert_eq!(half.credits[0].remaining, Some(100.0));
        assert_eq!(half.credits[0].used, Some(100.0));
        assert!(!half.usable_credits());
        assert_eq!(
            expiry(&account, Some(&half)),
            Some(at("2027-01-31T19:16:00Z").unix_timestamp())
        );
        let over = read(900.0);
        assert_eq!(over.credits[0].remaining, Some(0.0));
        assert!(!over.window_exhausted(now));
        // Without a reading nothing is invented.
        let unknown = snapshot(&account, None, None, 0.0);
        assert!(unknown.windows.is_empty() && unknown.credits.is_empty());
    }

    #[tokio::test]
    async fn a_key_waits_its_turn_then_leads_on_its_last_day() {
        use crate::{scheduler::Strategy, settings::Config};
        use serde_json::json;
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("auth");
        config.server.database = directory.path().join("requests.sqlite");
        config.settings.strategy = Strategy::ResetFirst;
        config.settings.count_five_hour = ["claude".to_owned()].into();
        let state = AppState::new(config, None).unwrap();
        let import = |value| {
            let state = state.clone();
            async move { state.accounts.import(value, None).await.unwrap().id }
        };
        let hours = import(json!({"type":"claude","access_token":"a","name":"hours"})).await;
        let week = import(json!({"type":"claude","access_token":"b","name":"week"})).await;
        let key = import(json!({"type":"claude","api_key":"c","name":"key"})).await;
        let now = OffsetDateTime::now_utc();
        let soon = |hours| timestamp(now + time::Duration::hours(hours));
        let window = |id: &str, hours| QuotaWindow {
            id: id.into(),
            label: id.into(),
            remaining_percent: Some(50.0),
            reset_at: Some(soon(hours)),
            used: None,
            limit: None,
        };
        for (id, windows) in [
            (
                &hours,
                vec![window("five-hour", 1), window("seven-day", 100)],
            ),
            (&week, vec![window("seven-day", 50)]),
        ] {
            let account = state.accounts.get(id).await.unwrap();
            state
                .quotas
                .publish_credit(QuotaSnapshot {
                    windows,
                    ..snapshot(&account, None, None, 0.0)
                })
                .await;
        }
        let order = |left| {
            let (state, key) = (state.clone(), key.clone());
            async move {
                let credit = ApiCredit {
                    observed_at: soon(-1),
                    expires_at: Some(soon(left)),
                    remaining_usd: Some(200.0),
                    limit_usd: Some(200.0),
                };
                let mut config = state.config.write().await;
                config.settings.api_credits = [(key, credit)].into();
                drop(config);
                state.refresh_credits().await;
                let (_, accounts) = state
                    .candidates("claude-opus-5-6", Some("claude"), None)
                    .await
                    .unwrap();
                accounts.into_iter().map(|a| a.id).collect::<Vec<_>>()
            }
        };
        assert_eq!(order(480).await, [&hours, &week, &key].map(Clone::clone));
        assert_eq!(order(40).await, [&hours, &key, &week].map(Clone::clone));
        assert_eq!(order(20).await, [&key, &hours, &week].map(Clone::clone));
    }
}
