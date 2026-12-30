use super::{QuotaCredits, QuotaWindow, SubscriptionError, parse_timestamp, timestamp};
use serde_json::Value;
use time::OffsetDateTime;

/// A custom endpoint's API whose billing Douane reads.
#[derive(Clone, Copy)]
pub(crate) enum BillingApi {
    OpenRouter,
    Refuseless,
    Mistral,
    Nexus,
}

impl BillingApi {
    pub(crate) fn for_base_url(base: Option<&str>) -> Option<Self> {
        let url = reqwest::Url::parse(base?).ok()?;
        if url.scheme() != "https"
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        match (url.host_str()?, url.path().trim_end_matches('/')) {
            ("openrouter.ai", "/api/v1") => Some(Self::OpenRouter),
            ("api.refuseless.com", "/v1") => Some(Self::Refuseless),
            ("api.mistral.ai", "/v1") => Some(Self::Mistral),
            ("api.fireworks.ai", "/inference/v1") => Some(Self::Nexus),
            _ => None,
        }
    }

    pub(super) fn url(self) -> &'static str {
        match self {
            Self::OpenRouter => "https://openrouter.ai/api/v1/key",
            Self::Refuseless => "https://api.refuseless.com/v1/credits",
            Self::Mistral => "https://api.mistral.ai/v1/billing/budget",
            // Names the key's owner, whose plan `nexus_plan_url` reads.
            Self::Nexus => "https://api.fireworks.ai/verifyApiKey",
        }
    }

    /// Readable provider name for a route's quota group.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::OpenRouter => "OpenRouter",
            Self::Refuseless => "Refuseless",
            Self::Mistral => "Mistral",
            Self::Nexus => "Nexus",
        }
    }

    /// `vibe` says the key's requests carry `metadata.call_type`, so Mistral
    /// bills them to the Vibe Code allowance rather than the API budget.
    pub(super) fn parse(
        self,
        response: &Value,
        observed: OffsetDateTime,
        vibe: bool,
    ) -> Result<Billing, SubscriptionError> {
        let credits = match self {
            Self::OpenRouter => openrouter(&response["data"], observed)?,
            Self::Refuseless => refuseless(response)?,
            Self::Mistral => mistral(response, vibe)?,
            Self::Nexus => {
                return Ok(Billing {
                    windows: nexus(response)?,
                    credits: vec![],
                });
            }
        };
        Ok(Billing::from(credits))
    }
}

/// One billing read: periodic allowances as windows, balances as credits.
#[derive(Debug, Default)]
pub(crate) struct Billing {
    pub windows: Vec<QuotaWindow>,
    pub credits: Vec<QuotaCredits>,
}

impl From<Vec<QuotaCredits>> for Billing {
    /// A credit with a known share of a positive limit and a reset date is
    /// also a window: its bar empties and refills like a subscription's. A
    /// percentage allowance (Mistral's Vibe Code quota) is only a window. A
    /// balance without a limit or a reset stays a credit. Window ids are the
    /// credit ids, none of which routing counts as an account-wide window:
    /// a spent allowance shows, the upstream's own refusal pauses routing.
    fn from(credits: Vec<QuotaCredits>) -> Self {
        let mut billing = Self::default();
        for credit in credits {
            if let Some(window) = window(&credit) {
                billing.windows.push(window);
                if credit.unit == "%" {
                    continue;
                }
            }
            billing.credits.push(credit);
        }
        billing
    }
}

fn window(credit: &QuotaCredits) -> Option<QuotaWindow> {
    let finite = |v: Option<f64>| v.filter(|v| v.is_finite());
    let limit = finite(credit.limit).filter(|limit| *limit > 0.0)?;
    let reset_at = credit.reset_at.clone()?;
    let used = finite(credit.used)
        .or_else(|| finite(credit.remaining).map(|remaining| limit - remaining))?
        .clamp(0.0, limit);
    Some(QuotaWindow {
        id: credit.id.clone(),
        label: credit.label.clone(),
        remaining_percent: Some(100.0 - used / limit * 100.0),
        reset_at: Some(reset_at),
        used: Some(used),
        limit: Some(limit),
    })
}

fn credit(id: &str, label: &str, unit: &str, remaining: Option<f64>) -> QuotaCredits {
    QuotaCredits {
        id: id.into(),
        label: label.into(),
        used: None,
        limit: None,
        remaining,
        unit: unit.into(),
        reset_at: None,
        unlimited: None,
        enabled: None,
    }
}

fn openrouter(
    data: &Value,
    observed: OffsetDateTime,
) -> Result<Vec<QuotaCredits>, SubscriptionError> {
    if data["is_management_key"].as_bool() == Some(true)
        || data["is_provisioning_key"].as_bool() == Some(true)
    {
        return Err(SubscriptionError::Unsupported);
    }
    let budget = &data["effective_budget"];
    let mut credits = Vec::new();
    if let Some(remaining) = budget["remaining_usd"].as_f64() {
        let mut entry = credit(
            "openrouter-budget",
            "Effective budget",
            "USD",
            Some(remaining),
        );
        entry.limit = budget["limit_usd"].as_f64();
        entry.used = budget["spend_usd"].as_f64();
        entry.reset_at = budget["resets_at"]
            .as_str()
            .and_then(parse_timestamp)
            .map(timestamp);
        credits.push(entry);
    }
    let limit = data["limit"].as_f64();
    let uncapped = data.get("limit").is_some_and(Value::is_null)
        && data.get("limit_remaining").is_some_and(Value::is_null);
    let remaining = data["limit_remaining"].as_f64();
    // The effective budget may already be the key cap. Its exact reset is
    // more informative than the legacy key fields in that case.
    if (remaining.is_some() || uncapped)
        && (credits.is_empty() || budget["scope"].as_str() != Some("key_limit"))
    {
        let mut entry = credit("openrouter-key", "Key spending cap", "USD", remaining);
        entry.limit = limit;
        entry.unlimited = uncapped.then_some(true);
        let key_budget = data["budgets"].as_array().and_then(|budgets| {
            budgets
                .iter()
                .find(|budget| budget["scope"].as_str() == Some("key_limit"))
        });
        entry.used = key_budget
            .and_then(|budget| budget["spend_usd"].as_f64())
            .or_else(|| openrouter_key_spend(data));
        entry.reset_at = key_budget
            .and_then(|budget| budget["resets_at"].as_str())
            .and_then(parse_timestamp)
            .or_else(|| openrouter_key_reset(data["limit_reset"].as_str()?, observed))
            .map(timestamp);
        credits.push(entry);
    }
    let daily = &data["free_model_daily_requests"];
    if let Some(remaining) = daily["remaining"].as_u64() {
        let mut entry = credit(
            "openrouter-free-daily",
            "Free models daily",
            "requests",
            Some(remaining as f64),
        );
        entry.limit = daily["limit"].as_u64().map(|n| n as f64);
        entry.used = daily["used"].as_u64().map(|n| n as f64);
        entry.reset_at = observed
            .date()
            .next_day()
            .map(|date| timestamp(date.midnight().assume_utc()));
        credits.push(entry);
    }
    if credits.is_empty() {
        return Err(SubscriptionError::InvalidResponse);
    }
    Ok(credits)
}

/// When a key cap with `limit_reset` rolls over: OpenRouter's spend windows
/// are UTC, a day at 00:00, a week on Monday and a month on the first
/// (https://openrouter.ai/docs/api/reference/limits).
fn openrouter_key_reset(reset: &str, observed: OffsetDateTime) -> Option<OffsetDateTime> {
    let today = observed.to_offset(time::UtcOffset::UTC).date();
    let date = match reset {
        "daily" => today.next_day()?,
        "weekly" => today.checked_add(time::Duration::days(
            7 - i64::from(today.weekday().number_days_from_monday()),
        ))?,
        "monthly" => match today.month() {
            time::Month::December => {
                time::Date::from_calendar_date(today.year() + 1, time::Month::January, 1).ok()?
            }
            month => time::Date::from_calendar_date(today.year(), month.next(), 1).ok()?,
        },
        _ => return None,
    };
    Some(date.midnight().assume_utc())
}

fn openrouter_key_spend(data: &Value) -> Option<f64> {
    let (usage, byok_usage) = match data["limit_reset"].as_str() {
        Some("daily") => ("usage_daily", "byok_usage_daily"),
        Some("weekly") => ("usage_weekly", "byok_usage_weekly"),
        Some("monthly") => ("usage_monthly", "byok_usage_monthly"),
        None => ("usage", "byok_usage"),
        _ => return None,
    };
    let spend = data[usage].as_f64()?;
    if data["include_byok_in_limit"].as_bool() == Some(true) {
        Some(spend + data[byok_usage].as_f64()?)
    } else {
        Some(spend)
    }
}

fn refuseless(response: &Value) -> Result<Vec<QuotaCredits>, SubscriptionError> {
    let available = response["available"]
        .as_f64()
        .ok_or(SubscriptionError::InvalidResponse)?;
    if response["unit"].as_str() != Some("usd") {
        return Err(SubscriptionError::InvalidResponse);
    }
    let mut credits = vec![credit(
        "refuseless-available",
        "Available paid credits",
        "USD",
        Some(available),
    )];
    let budget = response["key_limit"].as_f64();
    let spent = response["key_spent"].as_f64();
    if budget.is_some() || spent.is_some() {
        let mut entry = credit(
            "refuseless-key",
            "Applicable spending budget",
            "USD",
            budget,
        );
        entry.unlimited = response
            .get("key_limit")
            .is_some_and(Value::is_null)
            .then_some(true);
        // The remaining budget may come from the workspace and the spend is
        // lifetime usage for this key. They do not form a percentage.
        entry.used = spent;
        credits.push(entry);
    }
    Ok(credits)
}

/// Mistral answers the workspace's Vibe Code allowance and API budget to
/// every key; a key shows the one its requests spend.
fn mistral(response: &Value, vibe: bool) -> Result<Vec<QuotaCredits>, SubscriptionError> {
    let response = response
        .as_object()
        .ok_or(SubscriptionError::InvalidResponse)?;
    let field = if vibe { "vibe_budget" } else { "api_budget" };
    let Some(budget) = response.get(field).filter(|budget| !budget.is_null()) else {
        return Ok(vec![]);
    };
    let initial = budget["initial_budget"]
        .as_f64()
        .ok_or(SubscriptionError::InvalidResponse)?;
    if initial <= 0.0 {
        return Ok(vec![]);
    }
    let used = budget["usage_percentage"]
        .as_f64()
        .ok_or(SubscriptionError::InvalidResponse)?
        .clamp(0.0, 100.0);
    let reset_at = budget["reset_at"]
        .as_str()
        .and_then(parse_timestamp)
        .map(timestamp);
    // The Vibe allowance is a share of a plan; the API budget is money.
    let mut entry = if vibe {
        let mut entry = credit(
            "mistral-vibe-monthly",
            "Vibe Code monthly quota",
            "%",
            Some(100.0 - used),
        );
        entry.used = Some(used);
        entry.limit = Some(100.0);
        entry
    } else {
        let unit = budget["currency"].as_str().unwrap_or("EUR").to_uppercase();
        let spent = initial * used / 100.0;
        let mut entry = credit(
            "mistral-api-monthly",
            "API monthly budget",
            &unit,
            Some(initial - spent),
        );
        entry.used = Some(spent);
        entry.limit = Some(initial);
        entry
    };
    entry.reset_at = reset_at;
    Ok(vec![entry])
}

/// The account and email behind a Fireworks key, from the headers of
/// `verifyApiKey`. A service account's key has no email, hence no plan.
pub(super) fn nexus_owner(headers: &reqwest::header::HeaderMap) -> Option<(String, String)> {
    let read = |name| {
        let value = headers.get(name)?.to_str().ok()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let account = read("x-fireworks-account-id")?;
    let account = account.strip_prefix("accounts/").unwrap_or(&account);
    let email = read("x-fireworks-developer-email")?;
    // The email goes between quotes in the users filter.
    (!email.contains(['"', '\\'])).then(|| (account.to_owned(), email))
}

/// The account's users with that email: `nexus_plan_url` wants exactly one.
pub(super) fn nexus_users_url(
    verify: &reqwest::Url,
    account: &str,
    email: &str,
) -> Option<reqwest::Url> {
    let mut url = nexus_url(verify, &["v1", "accounts", account, "users"])?;
    url.query_pairs_mut()
        .append_pair("filter", &format!("email=\"{email}\""))
        .append_pair("pageSize", "2");
    Some(url)
}

pub(super) fn nexus_plan_url(
    verify: &reqwest::Url,
    account: &str,
    users: &Value,
) -> Option<reqwest::Url> {
    let [user] = users["users"].as_array()?.as_slice() else {
        return None;
    };
    let user = user["name"]
        .as_str()?
        .strip_prefix("accounts/")?
        .strip_prefix(account)?
        .strip_prefix("/users/")?;
    nexus_url(
        verify,
        &["v1", "accounts", account, "users", user, "nexusPlanUsage"],
    )
}

/// Each part is one path segment, whatever characters Fireworks put in it.
fn nexus_url(verify: &reqwest::Url, path: &[&str]) -> Option<reqwest::Url> {
    if path.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return None;
    }
    let mut url = verify.clone();
    url.path_segments_mut().ok()?.clear().extend(path);
    Some(url)
}

/// The two limits of a Fireworks Nexus plan, each until the end of its period.
/// Their ids are not those of account-wide windows: a spent limit shows,
/// Fireworks' own refusal pauses routing.
fn nexus(response: &Value) -> Result<Vec<QuotaWindow>, SubscriptionError> {
    if !response.is_object() {
        return Err(SubscriptionError::InvalidResponse);
    }
    let limits = [
        ("nexus-five-hour", "5 hours", "rollingWindow"),
        ("nexus-monthly", "Monthly", "monthly"),
    ];
    Ok(limits
        .into_iter()
        .filter_map(|(id, label, field)| {
            let used = response[field]["usedPercent"].as_f64()?.clamp(0.0, 100.0);
            Some(QuotaWindow {
                id: id.into(),
                label: label.into(),
                remaining_percent: Some(100.0 - used),
                reset_at: response[field]["endTime"]
                    .as_str()
                    .and_then(parse_timestamp)
                    .map(timestamp),
                used: Some(used),
                limit: Some(100.0),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn openrouter_key_spend_includes_byok_when_the_budget_does() {
        let mut data = json!({
            "effective_budget": {"scope": "workspace", "remaining_usd": 3},
            "budgets": [{"scope": "workspace", "spend_usd": 97}, {"scope": "key_limit", "spend_usd": 13}],
            "limit": 20, "limit_remaining": 7, "limit_reset": "daily",
            "usage_daily": 8, "byok_usage_daily": 4, "byok_usage": 200,
            "include_byok_in_limit": true
        });
        let observed = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(openrouter(&data, observed).unwrap()[1].used, Some(13.0));
        data["budgets"] = Value::Null;
        assert_eq!(openrouter(&data, observed).unwrap()[1].used, Some(12.0));
        data["include_byok_in_limit"] = Value::Bool(false);
        assert_eq!(openrouter(&data, observed).unwrap()[1].used, Some(8.0));
    }

    #[test]
    fn a_resetting_budget_with_a_known_share_is_also_a_window() {
        let observed = OffsetDateTime::UNIX_EPOCH;
        let data = json!({
            "effective_budget": {"scope": "key_limit", "remaining_usd": 15, "limit_usd": 20,
                "spend_usd": 5, "resets_at": "2027-01-01T00:00:00Z"},
            "limit": 20, "limit_remaining": 15,
            "free_model_daily_requests": {"limit": 1000, "used": 250, "remaining": 750}
        });
        let billing = Billing::from(openrouter(&data, observed).unwrap());
        let ids: Vec<_> = billing.credits.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["openrouter-budget", "openrouter-free-daily"]);
        assert_eq!(billing.windows.len(), 2);
        assert_eq!(billing.windows[0].id, "openrouter-budget");
        assert_eq!(billing.windows[0].remaining_percent, Some(75.0));
        assert_eq!(
            billing.windows[0].reset_at.as_deref(),
            Some("2027-01-01T00:00:00Z")
        );
        assert_eq!(billing.windows[1].remaining_percent, Some(75.0));
        assert_eq!(
            billing.windows[1].reset_at.as_deref(),
            Some("1970-01-02T00:00:00Z")
        );

        // A budget without a reset, or a balance without a limit, stays a
        // credit only.
        let data =
            json!({"effective_budget": {"remaining_usd": 15, "limit_usd": 20, "spend_usd": 5}});
        let billing = Billing::from(openrouter(&data, observed).unwrap());
        assert!(billing.windows.is_empty());
        assert_eq!(billing.credits.len(), 1);
        let billing = Billing::from(refuseless(&json!({"available": 7, "unit": "usd"})).unwrap());
        assert!(billing.windows.is_empty());
        assert_eq!(billing.credits.len(), 1);
    }

    #[test]
    fn a_key_cap_resets_on_its_documented_utc_boundary() {
        // Thursday 2026-12-17 13:45 UTC. OpenRouter's spend windows are UTC:
        // a day at 00:00, a week on Monday, a month on the first.
        let observed = time::macros::datetime!(2026-12-17 13:45 UTC);
        let cap = |reset: Value, extra: Value| {
            let mut data = json!({"limit": 10, "limit_remaining": 4, "limit_reset": reset,
                "usage_daily": 6, "usage_weekly": 6, "usage_monthly": 6});
            for (key, value) in extra.as_object().unwrap() {
                data[key] = value.clone();
            }
            let billing = Billing::from(openrouter(&data, observed).unwrap());
            (billing.credits[0].reset_at.clone(), billing.windows)
        };
        for (reset, at) in [
            ("daily", "2026-12-18T00:00:00Z"),
            ("weekly", "2026-12-21T00:00:00Z"),
            ("monthly", "2027-01-01T00:00:00Z"),
        ] {
            let (credit, windows) = cap(json!(reset), json!({}));
            assert_eq!(credit.as_deref(), Some(at), "{reset}");
            assert_eq!(windows.len(), 1, "{reset}");
            assert_eq!(windows[0].id, "openrouter-key");
            assert_eq!(windows[0].remaining_percent, Some(40.0));
            assert_eq!(windows[0].reset_at.as_deref(), Some(at));
        }
        // The key budget's own instant wins; a cap that never resets stays
        // a credit.
        let (credit, _) = cap(
            json!("monthly"),
            json!({"budgets": [{"scope": "key_limit", "spend_usd": 6,
                "resets_at": "2027-01-01T00:00:00.000Z"}]}),
        );
        assert_eq!(credit.as_deref(), Some("2027-01-01T00:00:00Z"));
        let (credit, windows) = cap(Value::Null, json!({"usage": 6}));
        assert_eq!(credit, None);
        assert!(windows.is_empty());
    }

    #[test]
    fn a_nexus_plan_shows_the_limits_it_reports() {
        let read = |response: Value| {
            BillingApi::Nexus
                .parse(&response, OffsetDateTime::UNIX_EPOCH, false)
                .unwrap()
                .windows
                .into_iter()
                .map(|window| (window.id, window.remaining_percent, window.reset_at))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            read(json!({
                "name": "accounts/a/users/u/nexusPlanUsage",
                "monthly": {
                    "startTime": "2026-12-28T00:00:00Z", "endTime": "2027-01-28T00:00:00Z",
                    "usedPercent": 100.4
                },
                "rollingWindow": {
                    "startTime": "2026-12-29T21:54:47Z", "endTime": "2026-12-30T02:54:47Z",
                    "usedPercent": 45.5
                },
                "overageStatus": "OVERAGE_STATUS_ACTIVE"
            })),
            [
                (
                    "nexus-five-hour".to_owned(),
                    Some(54.5),
                    Some("2026-12-30T02:54:47Z".to_owned())
                ),
                (
                    "nexus-monthly".to_owned(),
                    Some(0.0),
                    Some("2027-01-28T00:00:00Z".to_owned())
                ),
            ]
        );
        // No session limit is running, or no plan at all. A limit without a
        // readable end date still shows.
        for end in [Value::Null, json!("soon")] {
            assert_eq!(
                read(json!({
                    "monthly": {"usedPercent": 10, "endTime": end}, "rollingWindow": null
                })),
                [("nexus-monthly".to_owned(), Some(90.0), None)]
            );
        }
        assert!(read(json!({"monthly": null})).is_empty());
        assert!(nexus(&json!([])).is_err());
    }

    #[test]
    fn a_nexus_plan_is_read_only_for_the_keys_one_owner() {
        let verify = reqwest::Url::parse(BillingApi::Nexus.url()).unwrap();
        let headers = |account: &str, email: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert("x-fireworks-account-id", account.parse().unwrap());
            headers.insert("x-fireworks-developer-email", email.parse().unwrap());
            headers
        };
        let owner = Some(("house".to_owned(), "me@example.com".to_owned()));
        assert_eq!(nexus_owner(&headers("house", "me@example.com")), owner);
        assert_eq!(
            nexus_owner(&headers("accounts/house", "me@example.com")),
            owner
        );
        assert_eq!(nexus_owner(&headers("house", "")), None);
        assert_eq!(nexus_owner(&headers("house", "a\" OR email!=\"")), None);

        let plan = |users: Value| {
            nexus_plan_url(&verify, "house", &json!({ "users": users })).map(String::from)
        };
        assert_eq!(
            plan(json!([{"name": "accounts/house/users/me"}])).as_deref(),
            Some("https://api.fireworks.ai/v1/accounts/house/users/me/nexusPlanUsage")
        );
        // A name never leaves its own path segment.
        assert_eq!(
            plan(json!([{"name": "accounts/house/users/me/../you?x"}])).as_deref(),
            Some(
                "https://api.fireworks.ai/v1/accounts/house/users/me%2F..%2Fyou%3Fx/nexusPlanUsage"
            )
        );
        for refused in [
            json!([]),
            json!([{"name": "accounts/other/users/me"}]),
            json!([{"name": "accounts/house/users/.."}]),
            json!([{"name": "accounts/house/users/a"}, {"name": "accounts/house/users/b"}]),
        ] {
            assert_eq!(plan(refused.clone()), None, "{refused}");
        }
    }

    #[test]
    fn openrouter_ignores_management_and_legacy_provisioning_keys() {
        for flag in ["is_management_key", "is_provisioning_key"] {
            let mut data = json!({"limit": null, "limit_remaining": null});
            data[flag] = Value::Bool(true);
            assert!(matches!(
                openrouter(&data, OffsetDateTime::UNIX_EPOCH),
                Err(SubscriptionError::Unsupported)
            ));
        }
    }
}
