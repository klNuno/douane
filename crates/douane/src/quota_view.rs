//! Client quota overview served at `/v1/quotas` for Boite's native quota bars.
//!
//! Only sanitized fields leave this module: account names with masked emails,
//! provider-reported percentages, reset times, credit balances and the short
//! error categories already stored in snapshots and account summaries.

use crate::{
    quota_logo,
    settings::{QuotaDisplay, QuotaLogo, QuotaWindows, Settings},
    subscriptions::{AccountSummary, QuotaCredits, QuotaSnapshot, QuotaWindow},
    subscriptions::{BillingApi, SubscriptionProvider, parse_timestamp, valid_route},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Display name shared by `/admin/api/providers` and `/v1/quotas`.
pub fn provider_name(provider: SubscriptionProvider) -> &'static str {
    match provider {
        SubscriptionProvider::Claude => "Claude",
        SubscriptionProvider::Codex => "Codex",
        SubscriptionProvider::Gemini => "Gemini",
        SubscriptionProvider::Antigravity => "Antigravity",
        SubscriptionProvider::Qwen => "Qwen",
        SubscriptionProvider::Kimi => "Kimi",
        SubscriptionProvider::Xai => "Grok",
        SubscriptionProvider::OpencodeGo => "OpenCode Go",
        SubscriptionProvider::Copilot => "GitHub Copilot",
        SubscriptionProvider::Meta => "Muse Code",
        SubscriptionProvider::OpenaiCompatible => "Compatible OpenAI",
    }
}

/// Where an account's quota shows: under its subscription, or for a custom
/// endpoint whose billing Douane reads, under its route.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Provider(SubscriptionProvider),
    Route(String),
}

impl Group {
    fn of(account: &AccountSummary) -> Option<Self> {
        if account.provider.reports_quota() {
            return Some(Self::Provider(account.provider));
        }
        let route = account.route.as_deref()?;
        (account.provider == SubscriptionProvider::OpenaiCompatible
            && valid_route(route)
            && BillingApi::for_base_url(account.base_url.as_deref()).is_some())
        .then(|| Self::Route(route.to_owned()))
    }

    fn id(&self) -> &str {
        match self {
            Self::Provider(provider) => provider.as_str(),
            Self::Route(route) => route,
        }
    }

    /// A route reads as its provider's name, with the route itself when it
    /// is not just that name (`Mistral (mistral-team)`).
    fn name(&self, members: &[Member]) -> String {
        match self {
            Self::Provider(provider) => provider_name(*provider).to_owned(),
            Self::Route(route) => {
                let name = Self::api(members).map_or("API", BillingApi::name);
                if name.eq_ignore_ascii_case(route) {
                    name.to_owned()
                } else {
                    format!("{name} ({route})")
                }
            }
        }
    }

    fn logo(&self, members: &[Member]) -> Option<QuotaLogo> {
        match self {
            Self::Provider(provider) => quota_logo::of_provider(*provider),
            Self::Route(_) => Self::api(members).and_then(quota_logo::of_api),
        }
    }

    /// The API a route's accounts are served by.
    fn api(members: &[Member]) -> Option<BillingApi> {
        members
            .iter()
            .find_map(|(account, _)| BillingApi::for_base_url(account.base_url.as_deref()))
    }

    fn rank(&self) -> (usize, String) {
        let first = [
            SubscriptionProvider::Claude,
            SubscriptionProvider::Codex,
            SubscriptionProvider::Antigravity,
        ];
        match self {
            Self::Provider(provider) => (
                first
                    .iter()
                    .position(|p| p == provider)
                    .unwrap_or(first.len()),
                provider_name(*provider).to_owned(),
            ),
            Self::Route(route) => (first.len() + 1, route.clone()),
        }
    }
}

type Member<'a> = (&'a AccountSummary, Option<&'a QuotaSnapshot>);

pub fn overview(
    accounts: Vec<AccountSummary>,
    snapshots: Vec<QuotaSnapshot>,
    settings: &Settings,
    updated_at: String,
) -> Value {
    let snapshots: BTreeMap<_, _> = snapshots
        .iter()
        .map(|snapshot| (snapshot.account_id.as_str(), snapshot))
        .collect();
    let mut groups: BTreeMap<Group, Vec<Member>> = BTreeMap::new();
    // A disabled account serves no request, so it takes no bar and no part
    // in an average; the admin dashboard still shows it.
    for account in accounts.iter().filter(|a| a.enabled) {
        let Some(group) = Group::of(account) else {
            continue;
        };
        groups
            .entry(group)
            .or_default()
            .push((account, snapshots.get(account.id.as_str()).copied()));
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(group, _)| group.rank());
    let providers: Vec<Value> = groups
        .into_iter()
        .map(|(group, mut members)| {
            members.sort_by_cached_key(|(account, _)| {
                (label(&account.name).to_lowercase(), account.id.clone())
            });
            let own = settings.quota_identity(group.id());
            let name = own
                .and_then(|own| own.name.clone())
                .unwrap_or_else(|| group.name(&members));
            let logo = own
                .and_then(|own| own.logo.clone())
                .or_else(|| group.logo(&members));
            // Averages are kept per subscription; a route shows its accounts
            // one by one.
            let provider = match &group {
                Group::Provider(provider) => Some(*provider),
                Group::Route(_) => None,
            };
            let display = provider
                .map(|p| settings.quota_display(p))
                .unwrap_or_default();
            let mut entries: Vec<Value> = match (display, provider) {
                (QuotaDisplay::Average, Some(provider)) => {
                    vec![average_entry(provider, &name, &members, settings)]
                }
                _ => members
                    .iter()
                    .map(|(account, snapshot)| account_entry(account, *snapshot))
                    .collect(),
            };
            let choice = settings.quota_windows(group.id());
            entries.retain_mut(|entry| {
                let failed = !has_lines(entry) && !entry["error"].is_null();
                if let Some(choice) = choice {
                    arrange(entry, choice);
                }
                // An endpoint with every line hidden, or without a plan, says
                // nothing. Its route stays, empty: without it Boite would
                // judge the route's models by a subscription.
                provider.is_some() || failed || has_lines(entry)
            });
            json!({"provider":group.id(),"name":name,"logo":logo,"display":display,"entries":entries})
        })
        .collect();
    json!({"object":"quotas","updated_at":timestamp(Some(&updated_at)),"providers":providers})
}

fn account_entry(account: &AccountSummary, snapshot: Option<&QuotaSnapshot>) -> Value {
    let status = status(account);
    json!({
        "id": account.id,
        "label": label(&account.name),
        "plan": plan(account, snapshot),
        "accounts": 1,
        "status": status,
        "error": error(account, snapshot, status),
        "read_error": snapshot.and_then(|s| s.error.as_deref()),
        "status_reason": account.status_reason,
        "retry_at": account.retry_at,
        "updated_at": timestamp(snapshot.map(|s| s.updated_at.as_str())),
        "windows": snapshot.map(|s| s.windows.iter().map(window).collect::<Vec<_>>()).unwrap_or_default(),
        "credits": snapshot.map(|s| s.credits.iter().map(credit).collect::<Vec<_>>()).unwrap_or_default(),
    })
}

fn average_entry(
    provider: SubscriptionProvider,
    name: &str,
    members: &[Member],
    settings: &Settings,
) -> Value {
    let count = members.len();
    let statuses: Vec<_> = members.iter().map(|(account, _)| status(account)).collect();
    let overall = if statuses.contains(&"ready") {
        "ready"
    } else {
        statuses
            .iter()
            .copied()
            .max_by_key(|status| severity(status))
            .unwrap_or("error")
    };
    let produced = members.iter().any(|(_, snapshot)| {
        snapshot
            .is_some_and(|s| s.error.is_none() || !s.windows.is_empty() || !s.credits.is_empty())
    });
    let read_error = members
        .iter()
        .find_map(|(_, snapshot)| snapshot.and_then(|s| s.error.as_deref()));
    let error = if produced {
        None
    } else {
        members
            .iter()
            .find_map(|(account, snapshot)| error(account, *snapshot, status(account)))
    };
    let plans: Vec<_> = members
        .iter()
        .map(|(account, snapshot)| plan(account, *snapshot))
        .collect();
    let plan = plans.first().cloned().flatten().filter(|first| {
        plans
            .iter()
            .all(|plan| plan.as_deref() == Some(first.as_str()))
    });
    // Each account counts by its plan, so a Plus beside a Pro moves the
    // average by its own size, not as much as the Pro.
    let snapshots: Vec<_> = members
        .iter()
        .filter_map(|(account, snapshot)| {
            snapshot.map(|s| {
                let tier = s.subscription.as_ref().or(account.subscription.as_ref());
                (s, settings.plan_weight(provider, tier))
            })
        })
        .collect();
    let updated_at = snapshots
        .iter()
        .filter_map(|(s, _)| {
            parse_timestamp(&s.updated_at).map(|time| (time, s.updated_at.as_str()))
        })
        .min()
        .map(|(_, value)| value);
    json!({
        "id": provider.as_str(),
        "label": format!("{name} · {count} {}", if count == 1 { "compte" } else { "comptes" }),
        "plan": plan,
        "accounts": count,
        "status": overall,
        "error": error,
        "read_error": read_error,
        "status_reason": members.iter().find_map(|(account, _)| {
            (status(account) == overall).then_some(account.status_reason.as_ref()).flatten()
        }),
        "retry_at": members.iter().filter(|(account, _)| status(account) == overall)
            .filter_map(|(account, _)| account.retry_at.as_deref())
            .filter_map(|at| parse_timestamp(at).map(|key| (key, at))).min().map(|(_, at)| at),
        "updated_at": timestamp(updated_at),
        "windows": merge_windows(&snapshots),
        "credits": merge_credits(&snapshots.iter().map(|(s, _)| *s).collect::<Vec<_>>()),
    })
}

/// Windows merge by id. Accounts with a known percentage contribute to the
/// mean, weighted by plan, and the earliest reset; the label comes from the
/// first account.
fn merge_windows(snapshots: &[(&QuotaSnapshot, f64)]) -> Vec<Value> {
    struct Merge<'a> {
        first: &'a QuotaWindow,
        remaining: Vec<(f64, f64)>,
        resets: Vec<&'a str>,
        other_resets: Vec<&'a str>,
    }
    let mut merged: Vec<Merge> = vec![];
    for (window, weight) in snapshots
        .iter()
        .flat_map(|(s, weight)| s.windows.iter().map(move |w| (w, *weight)))
    {
        let index = match merged.iter().position(|m| m.first.id == window.id) {
            Some(index) => index,
            None => {
                merged.push(Merge {
                    first: window,
                    remaining: vec![],
                    resets: vec![],
                    other_resets: vec![],
                });
                merged.len() - 1
            }
        };
        let entry = &mut merged[index];
        let reset = window.reset_at.as_deref();
        if let Some(remaining) = percent(window.remaining_percent) {
            entry.remaining.push((remaining, weight));
            entry.resets.extend(reset);
        } else {
            entry.other_resets.extend(reset);
        }
    }
    merged
        .into_iter()
        .map(|m| {
            let total: f64 = m.remaining.iter().map(|(_, weight)| weight).sum();
            let remaining = (!m.remaining.is_empty() && total > 0.0).then(|| {
                m.remaining
                    .iter()
                    .map(|(v, weight)| v * weight)
                    .sum::<f64>()
                    / total
            });
            let resets = if m.remaining.is_empty() {
                m.other_resets
            } else {
                m.resets
            };
            let reset = resets
                .into_iter()
                .filter_map(|r| parse_timestamp(r).map(|time| (time, r)))
                .min()
                .map(|(_, r)| r);
            window_value(&m.first.id, &m.first.label, remaining, reset)
        })
        .collect()
}

/// Credits merge by id. A total is known only when every contributor knows
/// it; the reset is the earliest one.
fn merge_credits(snapshots: &[&QuotaSnapshot]) -> Vec<Value> {
    struct Merge<'a> {
        first: &'a QuotaCredits,
        remaining: Option<f64>,
        limit: Option<f64>,
        used: Option<f64>,
        resets: Vec<&'a str>,
    }
    let mut merged: Vec<Merge> = vec![];
    for credit in snapshots.iter().flat_map(|s| &s.credits) {
        let add =
            |total: Option<f64>, value: Option<f64>| total.zip(number(value)).map(|(a, b)| a + b);
        let reset = credit.reset_at.as_deref();
        match merged.iter_mut().find(|m| m.first.id == credit.id) {
            Some(m) => {
                m.remaining = add(m.remaining, credit.remaining);
                m.limit = add(m.limit, credit.limit);
                m.used = add(m.used, credit.used);
                m.resets.extend(reset);
            }
            None => merged.push(Merge {
                first: credit,
                remaining: number(credit.remaining),
                limit: number(credit.limit),
                used: number(credit.used),
                resets: reset.into_iter().collect(),
            }),
        }
    }
    merged
        .into_iter()
        .map(|m| {
            let reset = m
                .resets
                .into_iter()
                .filter_map(|r| parse_timestamp(r).map(|time| (time, r)))
                .min()
                .map(|(_, r)| r);
            json!({"id":m.first.id,"label":m.first.label,"unit":m.first.unit,"remaining":m.remaining,"limit":m.limit,"used":m.used,"reset_at":reset})
        })
        .collect()
}

fn has_lines(entry: &Value) -> bool {
    ["windows", "credits"]
        .iter()
        .any(|lines| entry[lines].as_array().is_some_and(|l| !l.is_empty()))
}

/// Drops an entry's hidden windows and credits and lists its primary window
/// first, flagged `primary`. The primary stays even when it is also hidden.
fn arrange(entry: &mut Value, choice: &QuotaWindows) {
    let primary = choice.primary.as_deref();
    let shown = |line: &Value| {
        let id = line["id"].as_str().unwrap_or_default();
        Some(id) == primary || !choice.hidden.contains(id)
    };
    if let Some(credits) = entry["credits"].as_array_mut() {
        credits.retain(shown);
    }
    let Some(list) = entry["windows"].as_array_mut() else {
        return;
    };
    list.retain(shown);
    if let Some(index) = list
        .iter()
        .position(|window| primary.is_some() && window["id"].as_str() == primary)
    {
        let mut first = list.remove(index);
        first["primary"] = json!(true);
        list.insert(0, first);
    }
}

fn window(window: &QuotaWindow) -> Value {
    window_value(
        &window.id,
        &window.label,
        percent(window.remaining_percent),
        window.reset_at.as_deref(),
    )
}

/// Percents go out whole: averages and client views would otherwise show
/// decimals that readings never had.
fn window_value(id: &str, label: &str, remaining: Option<f64>, reset_at: Option<&str>) -> Value {
    let remaining = remaining.map(f64::round);
    json!({"id":id,"label":label,"used_percent":remaining.map(|r| 100.0 - r),"remaining_percent":remaining,"reset_at":timestamp(reset_at)})
}

fn credit(credit: &QuotaCredits) -> Value {
    json!({"id":credit.id,"label":credit.label,"unit":credit.unit,"remaining":number(credit.remaining),"limit":number(credit.limit),"used":number(credit.used),"reset_at":timestamp(credit.reset_at.as_deref())})
}

fn status(account: &AccountSummary) -> &'static str {
    match account.status.as_str() {
        "ready" => "ready",
        "cooldown" | "exhausted" => "cooldown",
        "disabled" => "disabled",
        _ => "error",
    }
}

fn severity(status: &str) -> u8 {
    match status {
        "ready" => 0,
        "disabled" => 1,
        "cooldown" => 2,
        _ => 3,
    }
}

fn error(
    account: &AccountSummary,
    snapshot: Option<&QuotaSnapshot>,
    status: &str,
) -> Option<String> {
    snapshot.and_then(|s| s.error.clone()).or_else(|| {
        (status == "error")
            .then(|| account.last_error.clone())
            .flatten()
    })
}

fn plan(account: &AccountSummary, snapshot: Option<&QuotaSnapshot>) -> Option<String> {
    snapshot
        .and_then(|s| s.subscription.as_ref())
        .or(account.subscription.as_ref())
        .map(|s| s.label.clone())
        .or_else(|| account.plan.clone())
}

fn percent(value: Option<f64>) -> Option<f64> {
    number(value).map(|v| v.clamp(0.0, 100.0))
}

fn number(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

fn timestamp(value: Option<&str>) -> Option<&str> {
    value.filter(|v| parse_timestamp(v).is_some())
}

/// The dashboard's account name, with each email reduced to `local@…`.
fn label(name: &str) -> String {
    let local = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let domain = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    let chars: Vec<char> = name.chars().collect();
    let mut output = String::with_capacity(name.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '@' && index > 0 && local(chars[index - 1]) {
            let end = (index + 1..chars.len())
                .find(|&next| !domain(chars[next]))
                .unwrap_or(chars.len());
            let host: String = chars[index + 1..end].iter().collect();
            if host.trim_matches('.').contains('.') {
                output.push_str("@…");
                index = end;
                continue;
            }
        }
        output.push(chars[index]);
        index += 1;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        settings::{Config, QuotaIdentity},
        state::AppState,
    };
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn summary(id: &str, provider: SubscriptionProvider, status: &str) -> AccountSummary {
        AccountSummary {
            id: id.into(),
            endpoint_revision: 0,
            name: format!("{id}@example.com"),
            provider,
            email: Some(format!("{id}@example.com")),
            plan: None,
            subscription: None,
            enabled: status != "disabled",
            status: status.into(),
            last_error: (status == "error").then(|| "provider request failed".into()),
            refusals: vec![],
            status_reason: None,
            retry_at: None,
            reserve_percent: None,
            reserve_windows: vec![],
            route: None,
            api_key: false,
            base_url: None,
            dialect: None,
            image_limit: None,
            metadata: Default::default(),
            models: vec![],
            created_at: "2026-10-01T00:00:00Z".into(),
            updated_at: "2026-10-01T00:00:00Z".into(),
        }
    }

    fn snapshot(id: &str, windows: Vec<QuotaWindow>, credits: Vec<QuotaCredits>) -> QuotaSnapshot {
        QuotaSnapshot {
            account_id: id.into(),
            provider: SubscriptionProvider::Claude,
            windows,
            updated_at: "2026-10-04T11:59:00Z".into(),
            error: None,
            subscription: None,
            credits,
            verification_required: false,
            verification_available: false,
        }
    }

    #[test]
    fn active_quota_refusal_is_a_status_reason_not_a_read_error() {
        let mut account = summary("a", SubscriptionProvider::Claude, "cooldown");
        account.last_error = Some("upstream quota exceeded".into());
        account.status_reason = account.last_error.clone();
        let mut snapshot = snapshot("a", vec![], vec![]);
        let entry = account_entry(&account, Some(&snapshot));
        assert!(entry["error"].is_null());
        assert_eq!(entry["status_reason"], "upstream quota exceeded");
        assert_eq!(entry.get("read_error"), Some(&Value::Null));
        assert_eq!(entry.get("retry_at"), Some(&Value::Null));
        snapshot.error = Some("quota read failed".into());
        let entry = account_entry(&account, Some(&snapshot));
        assert_eq!(entry["error"], "quota read failed");
        assert_eq!(entry["read_error"], "quota read failed");
    }

    #[test]
    fn inference_errors_do_not_report_a_failed_quota_read() {
        let provider = SubscriptionProvider::Claude;
        let account = summary("fixture", provider, "error");
        let snapshot = snapshot("fixture", vec![], vec![]);
        let entry = account_entry(&account, Some(&snapshot));
        assert_eq!(entry["error"], "provider request failed");
        assert_eq!(entry["read_error"], Value::Null);
        let entry = average_entry(
            provider,
            "Claude",
            &[(&account, Some(&snapshot))],
            &Settings::default(),
        );
        assert_eq!(entry["read_error"], Value::Null);
        let entry = average_entry(
            provider,
            "Claude",
            &[(&account, None)],
            &Settings::default(),
        );
        assert_eq!(entry["error"], "provider request failed");
        assert_eq!(entry["read_error"], Value::Null);
        let failed = QuotaSnapshot {
            error: Some("quota read failed".into()),
            ..snapshot.clone()
        };
        let second = summary("second", provider, "ready");
        let entry = average_entry(
            provider,
            "Claude",
            &[(&account, Some(&snapshot)), (&second, Some(&failed))],
            &Settings::default(),
        );
        assert_eq!(entry["read_error"], "quota read failed");
    }
    fn quota_window(id: &str, remaining: Option<f64>, reset: Option<&str>) -> QuotaWindow {
        QuotaWindow {
            id: id.into(),
            label: format!("{id} label"),
            remaining_percent: remaining,
            reset_at: reset.map(Into::into),
            used: None,
            limit: None,
        }
    }

    fn quota_credit(id: &str, remaining: Option<f64>, limit: Option<f64>) -> QuotaCredits {
        QuotaCredits {
            id: id.into(),
            label: "Credits".into(),
            used: None,
            limit,
            remaining,
            unit: "credits".into(),
            reset_at: None,
            unlimited: None,
            enabled: None,
        }
    }

    fn average(provider: SubscriptionProvider) -> Settings {
        let mut settings = Settings::default();
        settings
            .quota_display
            .insert(provider.as_str().into(), QuotaDisplay::Average);
        settings
    }

    #[test]
    fn percents_go_out_whole() {
        let value = window_value("weekly", "Weekly", Some(70.4), None);
        assert_eq!(value["remaining_percent"], 70.0);
        assert_eq!(value["used_percent"], 30.0);
        assert_eq!(
            window_value("weekly", "Weekly", Some(99.6), None)["remaining_percent"],
            100.0
        );
    }

    #[test]
    fn providers_without_a_quota_reader_stay_out() {
        let accounts = vec![
            summary("claude", SubscriptionProvider::Claude, "ready"),
            summary(
                "openrouter",
                SubscriptionProvider::OpenaiCompatible,
                "ready",
            ),
            summary("qwen", SubscriptionProvider::Qwen, "ready"),
        ];
        let mut unsupported = snapshot("openrouter", vec![], vec![]);
        unsupported.provider = SubscriptionProvider::OpenaiCompatible;
        unsupported.error = Some("provider does not support this operation".into());
        let value = overview(
            accounts,
            vec![unsupported],
            &Settings::default(),
            "2026-10-04T12:00:00Z".into(),
        );
        let providers: Vec<&str> = value["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["provider"].as_str().unwrap())
            .collect();
        assert_eq!(providers, ["claude"]);
    }

    #[test]
    fn api_key_routes_with_a_billing_reader_show_under_their_route() {
        let compatible = |id: &str, route: &str, base: &str| {
            let mut account = summary(id, SubscriptionProvider::OpenaiCompatible, "ready");
            account.route = Some(route.into());
            account.base_url = Some(base.into());
            account
        };
        let mut parked = compatible("parked", "openrouter", "https://openrouter.ai/api/v1");
        parked.enabled = false;
        let accounts = vec![
            compatible("vibe", "mistral", "https://api.mistral.ai/v1"),
            compatible("team", "mistral-team", "https://api.mistral.ai/v1"),
            compatible("router", "openrouter", "https://openrouter.ai/api/v1"),
            parked,
            compatible("house", "house", "https://llm.example/v1"),
            summary("claude", SubscriptionProvider::Claude, "ready"),
        ];
        let mut vibe = snapshot(
            "vibe",
            vec![quota_window(
                "mistral-vibe-monthly",
                Some(62.5),
                Some("2027-01-01T00:00:00Z"),
            )],
            vec![],
        );
        vibe.provider = SubscriptionProvider::OpenaiCompatible;
        let mut budget = quota_credit("openrouter-budget", Some(15.0), Some(20.0));
        budget.reset_at = Some("2027-01-01T00:00:00Z".into());
        let mut router = snapshot(
            "router",
            vec![quota_window(
                "openrouter-budget",
                Some(75.0),
                Some("2027-01-01T00:00:00Z"),
            )],
            vec![budget],
        );
        router.provider = SubscriptionProvider::OpenaiCompatible;
        let value = overview(
            accounts,
            vec![vibe, router],
            &Settings::default(),
            "2026-12-14T12:00:00Z".into(),
        );
        let groups: Vec<(&str, &str)> = value["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["provider"].as_str().unwrap(), p["name"].as_str().unwrap()))
            .collect();
        assert_eq!(
            groups,
            [
                ("claude", "Claude"),
                ("mistral", "Mistral"),
                ("mistral-team", "Mistral (mistral-team)"),
                ("openrouter", "OpenRouter"),
            ]
        );
        let mistral = &value["providers"][1]["entries"][0];
        assert_eq!(
            mistral["windows"][0],
            json!({"id":"mistral-vibe-monthly","label":"mistral-vibe-monthly label",
                "used_percent":37.0,"remaining_percent":63.0,"reset_at":"2027-01-01T00:00:00Z"})
        );
        let openrouter = &value["providers"][3];
        assert_eq!(openrouter["entries"].as_array().unwrap().len(), 1);
        let entry = &openrouter["entries"][0];
        assert_eq!(entry["windows"][0]["remaining_percent"], 75.0);
        assert_eq!(entry["credits"][0]["reset_at"], "2027-01-01T00:00:00Z");
        assert_eq!(entry["credits"][0]["limit"], 20.0);
    }

    #[test]
    fn each_group_carries_its_name_and_logo_and_its_owner_can_change_both() {
        let route = |route: &str, base: &str| {
            let mut account = summary(route, SubscriptionProvider::OpenaiCompatible, "ready");
            account.route = Some(route.into());
            account.base_url = Some(base.into());
            account
        };
        let accounts = [
            summary("claude", SubscriptionProvider::Claude, "ready"),
            summary("codex", SubscriptionProvider::Codex, "ready"),
            route("lab", "https://api.mistral.ai/v1"),
            route("refuseless", "https://api.refuseless.com/v1"),
        ];
        let view = |settings: &Settings| {
            overview(
                accounts.to_vec(),
                vec![],
                settings,
                "2026-12-28T12:00:00Z".into(),
            )
        };
        let mut settings = average(SubscriptionProvider::Claude);
        let value = view(&settings);
        let groups = value["providers"].as_array().unwrap();
        let names: Vec<_> = groups.iter().map(|g| g["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Claude", "Codex", "Mistral (lab)", "Refuseless"]);
        let svg = |value: &Value| {
            value
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/svg+xml;base64,"))
        };
        assert!(groups[..3].iter().all(|group| svg(&group["logo"]["dark"])));
        // One color shows on both backgrounds, white does not.
        assert_eq!(groups[0]["logo"].get("light"), None);
        assert!(svg(&groups[1]["logo"]["light"]));
        // A client draws the first letter of a group without a logo.
        assert_eq!(groups[3].get("logo"), Some(&Value::Null));

        let logo = QuotaLogo {
            dark: "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=".into(),
            light: None,
        };
        let own = |name: Option<&str>, logo: Option<&QuotaLogo>| QuotaIdentity {
            name: name.map(Into::into),
            logo: logo.cloned(),
        };
        settings.quota_identity = [
            ("claude".into(), own(Some("Claude studio"), None)),
            ("lab".into(), own(Some("Lab"), Some(&logo))),
        ]
        .into();
        settings.validate().unwrap();
        let changed = view(&settings);
        let changed = changed["providers"].as_array().unwrap();
        assert_eq!(changed[0]["provider"], "claude");
        assert_eq!(changed[0]["name"], "Claude studio");
        assert_eq!(
            changed[0]["entries"][0]["label"],
            "Claude studio · 1 compte"
        );
        assert_eq!(changed[0]["logo"], groups[0]["logo"]);
        assert_eq!(changed[1], groups[1]);
        assert_eq!(changed[2]["provider"], "lab");
        assert_eq!(changed[2]["name"], "Lab");
        assert_eq!(changed[2]["logo"], json!({"dark":logo.dark}));
    }

    #[test]
    fn a_route_hides_its_windows_and_credits() {
        let router = |id: &str| {
            let mut account = summary(id, SubscriptionProvider::OpenaiCompatible, "ready");
            account.route = Some("openrouter".into());
            account.base_url = Some("https://openrouter.ai/api/v1".into());
            account
        };
        let reading = |id: &str| {
            // The daily allowance goes out as a window and as a credit.
            snapshot(
                id,
                vec![quota_window("openrouter-free-daily", Some(100.0), None)],
                vec![
                    quota_credit("openrouter-key", None, None),
                    quota_credit("openrouter-free-daily", Some(1000.0), Some(1000.0)),
                ],
            )
        };
        let accounts = vec![
            summary("claude", SubscriptionProvider::Claude, "ready"),
            router("router"),
        ];
        let snapshots = vec![
            snapshot(
                "claude",
                vec![quota_window("seven-day", Some(70.0), None)],
                vec![quota_credit("claude-extra-usage", Some(5.0), None)],
            ),
            reading("router"),
        ];
        let view_of = |choices: &[(&str, &[&str])], snapshots: Vec<QuotaSnapshot>| {
            let mut settings = Settings::default();
            for (pool, hidden) in choices {
                settings.quota_windows.insert(
                    (*pool).into(),
                    QuotaWindows {
                        hidden: hidden.iter().map(|id| (*id).into()).collect(),
                        primary: None,
                    },
                );
            }
            assert!(settings.validate().is_ok());
            overview(
                accounts.clone(),
                snapshots,
                &settings,
                "2026-12-28T12:00:00Z".into(),
            )
        };
        let view = |choices: &[(&str, &[&str])]| view_of(choices, snapshots.clone());

        let value = view(&[("openrouter", &["openrouter-free-daily"])]);
        let entry = &value["providers"][1]["entries"][0];
        assert_eq!(entry["windows"], json!([]));
        assert_eq!(entry["credits"].as_array().unwrap().len(), 1);
        assert_eq!(entry["credits"][0]["id"], "openrouter-key");

        // An endpoint with every line hidden leaves its route, which stays.
        let value = view(&[("openrouter", &["openrouter-free-daily", "openrouter-key"])]);
        assert_eq!(value["providers"][1]["provider"], "openrouter");
        assert_eq!(value["providers"][1]["entries"], json!([]));

        // One that could not be read says so, whatever is hidden; one whose
        // reading found no line does not.
        let mut unread = snapshot("router", vec![], vec![]);
        let hidden = [("openrouter", &["openrouter-free-daily"][..])];
        for (error, choices) in [(true, &hidden[..]), (false, &hidden), (false, &[])] {
            unread.error = error.then(|| "upstream unavailable".into());
            let value = view_of(choices, vec![unread.clone()]);
            let entries = value["providers"][1]["entries"].as_array().unwrap();
            assert_eq!(entries.len(), usize::from(error));
        }

        // A subscription hides its credits too, and stays listed when empty:
        // Boite reads from its presence that the pool is served.
        let value = view(&[("claude", &["seven-day", "claude-extra-usage"])]);
        let claude = &value["providers"][0];
        assert_eq!(claude["provider"], "claude");
        assert_eq!(claude["entries"][0]["windows"], json!([]));
        assert_eq!(claude["entries"][0]["credits"], json!([]));
    }

    #[test]
    fn disabled_accounts_take_no_bar() {
        let accounts = vec![
            summary("kept", SubscriptionProvider::Claude, "ready"),
            summary("parked", SubscriptionProvider::Claude, "disabled"),
            summary("refunded", SubscriptionProvider::Codex, "disabled"),
        ];
        let mut failed = snapshot("parked", vec![], vec![]);
        failed.error = Some("provider is rate-limiting quota reads (HTTP 429)".into());
        let value = overview(
            accounts,
            vec![snapshot("kept", vec![], vec![]), failed],
            &Settings::default(),
            "2026-10-04T12:00:00Z".into(),
        );
        // A provider whose accounts are all disabled leaves the list.
        let providers = value["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 1);
        let entries = providers[0]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "kept");
        assert!(!value.to_string().contains("HTTP 429"));
    }

    #[test]
    fn provider_windows_hide_and_lead_with_the_primary() {
        let accounts = vec![
            summary("a", SubscriptionProvider::Claude, "ready"),
            summary("b", SubscriptionProvider::Claude, "ready"),
            summary("codex", SubscriptionProvider::Codex, "ready"),
        ];
        let windows = || {
            vec![
                quota_window("five-hour", Some(60.0), None),
                quota_window("seven-day", Some(70.0), None),
                quota_window("seven-day-opus", Some(90.0), None),
            ]
        };
        let snapshots = vec![
            snapshot("a", windows(), vec![]),
            snapshot("b", windows(), vec![]),
            snapshot("codex", windows(), vec![]),
        ];
        let ids = |entry: &Value| -> Vec<String> {
            entry["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let mut settings = Settings::default();
        settings.quota_windows.insert(
            "claude".into(),
            QuotaWindows {
                hidden: ["seven-day-opus".into(), "five-hour".into()].into(),
                primary: Some("five-hour".into()),
            },
        );
        let value = overview(
            accounts.clone(),
            snapshots.clone(),
            &settings,
            "2026-10-04T12:00:00Z".into(),
        );
        let claude = &value["providers"][0]["entries"][0];
        // The primary stays although hidden, and leads.
        assert_eq!(ids(claude), ["five-hour", "seven-day"]);
        assert_eq!(claude["windows"][0]["primary"], true);
        assert_eq!(claude["windows"][1].get("primary"), None);
        // Another provider keeps every window, none flagged.
        let codex = &value["providers"][1]["entries"][0];
        assert_eq!(ids(codex), ["five-hour", "seven-day", "seven-day-opus"]);
        assert!(!value["providers"][1].to_string().contains("primary"));

        // The same choice applies to the averaged entry.
        settings
            .quota_display
            .insert("claude".into(), QuotaDisplay::Average);
        settings.quota_windows.insert(
            "claude".into(),
            QuotaWindows {
                hidden: ["five-hour".into()].into(),
                primary: Some("seven-day".into()),
            },
        );
        let value = overview(
            accounts,
            snapshots,
            &settings,
            "2026-10-04T12:00:00Z".into(),
        );
        let average = &value["providers"][0]["entries"][0];
        assert_eq!(ids(average), ["seven-day", "seven-day-opus"]);
        assert_eq!(average["windows"][0]["primary"], true);
    }

    #[test]
    fn a_primary_the_reading_lacks_flags_nothing() {
        let mut settings = Settings::default();
        settings.quota_windows.insert(
            "claude".into(),
            QuotaWindows {
                hidden: Default::default(),
                primary: Some("monthly".into()),
            },
        );
        let value = overview(
            vec![summary("a", SubscriptionProvider::Claude, "ready")],
            vec![snapshot(
                "a",
                vec![
                    quota_window("five-hour", Some(60.0), None),
                    quota_window("seven-day", Some(70.0), None),
                ],
                vec![],
            )],
            &settings,
            "2026-10-04T12:00:00Z".into(),
        );
        let entry = &value["providers"][0]["entries"][0];
        assert_eq!(entry["windows"].as_array().unwrap().len(), 2);
        assert!(!entry.to_string().contains("primary"));
    }

    #[test]
    fn labels_keep_names_and_mask_email_domains() {
        assert_eq!(label("chris@example.com"), "chris@…");
        assert_eq!(
            label("Travail (a.b+c@mail.example.org)"),
            "Travail (a.b+c@…)"
        );
        assert_eq!(label("Max @ home"), "Max @ home");
        assert_eq!(label("Équipe"), "Équipe");
    }

    #[test]
    fn providers_are_ordered_and_default_to_one_entry_per_account() {
        let accounts = vec![
            summary("kimi", SubscriptionProvider::Kimi, "ready"),
            summary("zeta", SubscriptionProvider::Claude, "ready"),
            summary("google", SubscriptionProvider::Antigravity, "ready"),
            summary("codex", SubscriptionProvider::Codex, "cooldown"),
            summary("alpha", SubscriptionProvider::Claude, "exhausted"),
            summary("grok", SubscriptionProvider::Xai, "expired"),
        ];
        let value = overview(
            accounts,
            vec![],
            &Settings::default(),
            "2026-10-04T12:00:00Z".into(),
        );
        let ids: Vec<_> = value["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["provider"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["claude", "codex", "antigravity", "xai", "kimi"]);
        let claude = &value["providers"][0];
        assert_eq!(claude["name"], "Claude");
        assert_eq!(claude["display"], "accounts");
        assert_eq!(claude["entries"][0]["id"], "alpha");
        assert_eq!(claude["entries"][0]["label"], "alpha@…");
        assert_eq!(claude["entries"][0]["status"], "cooldown");
        assert_eq!(claude["entries"][0]["accounts"], 1);
        assert_eq!(claude["entries"][0]["updated_at"], Value::Null);
        assert_eq!(claude["entries"][0]["plan"], Value::Null);
        assert_eq!(claude["entries"][0]["windows"], json!([]));
        assert_eq!(value["providers"][3]["name"], "Grok");
        assert_eq!(value["providers"][3]["entries"][0]["status"], "error");
        assert!(!value.to_string().contains("example.com"));
    }

    #[test]
    fn average_merges_windows_and_credits_across_accounts() {
        let accounts = vec![
            summary("a", SubscriptionProvider::Claude, "ready"),
            summary("b", SubscriptionProvider::Claude, "cooldown"),
            summary("c", SubscriptionProvider::Claude, "error"),
            summary("d", SubscriptionProvider::Claude, "disabled"),
        ];
        let snapshots = vec![
            snapshot(
                "a",
                vec![
                    quota_window("five-hour", Some(80.0), Some("2026-10-04T15:00:00Z")),
                    quota_window("weekly", None, Some("2026-10-05T00:00:00Z")),
                ],
                vec![quota_credit("codex-credits", Some(10.0), None)],
            ),
            snapshot(
                "b",
                vec![quota_window(
                    "five-hour",
                    Some(40.0),
                    Some("2026-10-04T13:00:00Z"),
                )],
                vec![quota_credit("codex-credits", Some(5.5), Some(100.0))],
            ),
            snapshot(
                "c",
                vec![
                    quota_window("five-hour", None, Some("2026-10-04T12:30:00Z")),
                    quota_window("weekly", None, Some("2026-10-06T00:00:00Z")),
                ],
                vec![],
            ),
            // A disabled account counts nowhere: not in the mean, the
            // earliest reset, the credits nor the account count.
            snapshot(
                "d",
                vec![quota_window(
                    "five-hour",
                    Some(0.0),
                    Some("2026-10-04T12:10:00Z"),
                )],
                vec![quota_credit("codex-credits", Some(100.0), None)],
            ),
        ];
        let value = overview(
            accounts,
            snapshots,
            &average(SubscriptionProvider::Claude),
            "2026-10-04T12:00:00Z".into(),
        );
        let provider = &value["providers"][0];
        assert_eq!(provider["display"], "average");
        assert_eq!(provider["entries"].as_array().unwrap().len(), 1);
        let entry = &provider["entries"][0];
        assert_eq!(entry["id"], "claude");
        assert_eq!(entry["label"], "Claude · 3 comptes");
        assert_eq!(entry["accounts"], 3);
        assert_eq!(entry["status"], "ready");
        assert_eq!(entry["error"], Value::Null);
        assert_eq!(
            entry["windows"],
            json!([
                {"id":"five-hour","label":"five-hour label","used_percent":40.0,"remaining_percent":60.0,"reset_at":"2026-10-04T13:00:00Z"},
                {"id":"weekly","label":"weekly label","used_percent":null,"remaining_percent":null,"reset_at":"2026-10-05T00:00:00Z"}
            ])
        );
        assert_eq!(
            entry["credits"],
            json!([{"id":"codex-credits","label":"Credits","unit":"credits","remaining":15.5,"limit":null,"used":null,"reset_at":null}])
        );
    }

    #[test]
    fn average_weighs_each_account_by_its_plan() {
        // A Codex Pro counts 20 Plus: Pro at 40% and Plus at 100% average
        // to (20 * 40 + 100) / 21, not to the plain mean of 70.
        let accounts = vec![
            summary("pro", SubscriptionProvider::Codex, "ready"),
            summary("plus", SubscriptionProvider::Codex, "ready"),
        ];
        let tier = |plan| {
            crate::subscriptions::SubscriptionTier::detect(
                SubscriptionProvider::Codex,
                Some(plan),
                None,
                "provider_usage",
            )
        };
        let mut pro = snapshot(
            "pro",
            vec![quota_window("weekly", Some(40.0), None)],
            vec![],
        );
        pro.subscription = tier("pro");
        let mut plus = snapshot(
            "plus",
            vec![quota_window("weekly", Some(100.0), None)],
            vec![],
        );
        plus.subscription = tier("plus");
        let mut settings = average(SubscriptionProvider::Codex);
        let read = |settings: &Settings| {
            overview(
                accounts.clone(),
                vec![pro.clone(), plus.clone()],
                settings,
                "2026-10-04T12:00:00Z".into(),
            )["providers"][0]["entries"][0]["windows"][0]["remaining_percent"]
                .clone()
        };
        assert_eq!(read(&settings), 43.0);
        // A weight the user sets wins over the published ratio.
        settings
            .plan_weights
            .insert("codex".into(), BTreeMap::from([("pro".into(), 1.0)]));
        assert_eq!(read(&settings), 70.0);
    }

    #[test]
    fn average_status_and_error_follow_the_worst_account_without_snapshots() {
        let accounts = vec![
            summary("a", SubscriptionProvider::Codex, "cooldown"),
            summary("b", SubscriptionProvider::Codex, "error"),
            summary("c", SubscriptionProvider::Codex, "disabled"),
        ];
        let value = overview(
            accounts.clone(),
            vec![],
            &average(SubscriptionProvider::Codex),
            "2026-10-04T12:00:00Z".into(),
        );
        let entry = &value["providers"][0]["entries"][0];
        assert_eq!(entry["status"], "error");
        assert_eq!(entry["error"], "provider request failed");
        assert_eq!(entry["label"], "Codex · 2 comptes");
        assert_eq!(entry["updated_at"], Value::Null);

        let mut failed = snapshot("a", vec![], vec![]);
        failed.error = Some("upstream authentication or quota request failed (HTTP 401)".into());
        let value = overview(
            accounts[..1].to_vec(),
            vec![failed.clone()],
            &average(SubscriptionProvider::Codex),
            "2026-10-04T12:00:00Z".into(),
        );
        let entry = &value["providers"][0]["entries"][0];
        assert_eq!(entry["label"], "Codex · 1 compte");
        assert_eq!(entry["status"], "cooldown");
        assert_eq!(
            entry["error"],
            "upstream authentication or quota request failed (HTTP 401)"
        );

        let mut observed = snapshot("b", vec![], vec![]);
        observed.updated_at = "2026-10-04T11:58:00Z".into();
        let value = overview(
            accounts[..2].to_vec(),
            vec![failed, observed],
            &average(SubscriptionProvider::Codex),
            "2026-10-04T12:00:00Z".into(),
        );
        let entry = &value["providers"][0]["entries"][0];
        assert_eq!(entry["error"], Value::Null);
        assert_eq!(
            entry["read_error"],
            "upstream authentication or quota request failed (HTTP 401)"
        );
        assert_eq!(entry["updated_at"], "2026-10-04T11:58:00Z");
    }

    #[tokio::test]
    async fn a_successful_poll_at_zero_has_a_status_reason_and_no_read_error() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("auth");
        config.server.database = directory.path().join("requests.sqlite");
        let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 18_000;
        let upstream = axum::Router::new().route(
            "/usage",
            axum::routing::get(move || async move {
                axum::Json(json!({"rate_limit":{"primary_window":{
                    "used_percent":100, "limit_window_seconds":18000, "reset_at":reset
                }}}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let usage_url = format!("http://{}/usage", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let mut state = AppState::new(config, None).unwrap();
        let service = &mut std::sync::Arc::get_mut(&mut state).unwrap().quotas;
        std::sync::Arc::get_mut(service).unwrap().codex_usage_url = usage_url;
        let account = state
            .accounts
            .import(json!({"type":"codex","access_token":"fixture"}), None)
            .await
            .unwrap();
        state.quotas.refresh(&account.id).await.unwrap();
        let (_, key) = state
            .clients
            .create(crate::clients::ClientPatch {
                name: Some("quota test".into()),
                ..Default::default()
            })
            .unwrap();
        let response = crate::router(state)
            .oneshot(
                Request::builder()
                    .uri("/v1/quotas")
                    .header("authorization", format!("Bearer {key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let entry = &value["providers"][0]["entries"][0];
        assert_eq!(entry["status"], "cooldown");
        assert_eq!(entry["windows"][0]["remaining_percent"], 0.0);
        assert_eq!(entry["status_reason"], "subscription quota exhausted");
        assert_eq!(entry["retry_at"], entry["windows"][0]["reset_at"]);
        assert_eq!(entry.get("error"), Some(&Value::Null));
        assert_eq!(entry.get("read_error"), Some(&Value::Null));
        server.abort();
    }

    #[tokio::test]
    async fn route_serves_snapshots_per_account_and_averaged_without_secrets() {
        let directory = tempfile::TempDir::new().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("auth");
        config.server.database = directory.path().join("requests.sqlite");
        let state = AppState::new(config, None).unwrap();
        let mut ids = vec![];
        for (name, provider) in [
            ("first@example.com", "claude"),
            ("Second", "claude"),
            ("Codex", "codex"),
        ] {
            let account = state
                .accounts
                .import(
                    json!({"type":provider,"access_token":"fixture-access","refresh_token":"fixture-refresh","name":name}),
                    None,
                )
                .await
                .unwrap();
            ids.push(account.id);
        }
        state
            .quotas
            .insert_for_test(snapshot(
                &ids[0],
                vec![quota_window(
                    "five-hour",
                    Some(89.0),
                    Some("2026-10-04T13:49:59Z"),
                )],
                vec![quota_credit("extra", None, Some(50.0))],
            ))
            .await;
        state
            .quotas
            .insert_for_test(snapshot(
                &ids[1],
                vec![quota_window(
                    "five-hour",
                    Some(51.0),
                    Some("2026-10-04T13:00:00Z"),
                )],
                vec![quota_credit("extra", Some(2.0), Some(25.0))],
            ))
            .await;
        let (_, key) = state
            .clients
            .create(crate::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        // Copied into each request the closure below builds.
        let bearer: &'static str = Box::leak(format!("Bearer {key}").into_boxed_str());
        let get = |state: std::sync::Arc<AppState>| async move {
            let response = crate::router(state)
                .oneshot(
                    Request::builder()
                        .uri("/v1/quotas")
                        .header("authorization", bearer)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(!text.contains("fixture-"));
            assert!(!text.contains("example.com"));
            serde_json::from_str::<Value>(&text).unwrap()
        };

        let value = get(state.clone()).await;
        assert_eq!(value["object"], "quotas");
        assert!(parse_timestamp(value["updated_at"].as_str().unwrap()).is_some());
        let claude = &value["providers"][0];
        assert_eq!(claude["display"], "accounts");
        assert_eq!(claude["entries"][0]["id"], ids[0].as_str());
        assert_eq!(claude["entries"][0]["label"], "first@…");
        assert_eq!(claude["entries"][0]["status"], "ready");
        assert_eq!(
            claude["entries"][0]["windows"][0],
            json!({"id":"five-hour","label":"five-hour label","used_percent":11.0,"remaining_percent":89.0,"reset_at":"2026-10-04T13:49:59Z"})
        );
        assert_eq!(claude["entries"][1]["label"], "Second");
        assert_eq!(value["providers"][1]["entries"][0]["windows"], json!([]));

        state.config.write().await.settings = average(SubscriptionProvider::Claude);
        let value = get(state.clone()).await;
        let claude = &value["providers"][0];
        assert_eq!(claude["display"], "average");
        assert_eq!(claude["entries"][0]["label"], "Claude · 2 comptes");
        assert_eq!(
            claude["entries"][0]["windows"][0]["remaining_percent"],
            70.0
        );
        assert_eq!(claude["entries"][0]["windows"][0]["used_percent"], 30.0);
        assert_eq!(
            claude["entries"][0]["windows"][0]["reset_at"],
            "2026-10-04T13:00:00Z"
        );
        assert_eq!(claude["entries"][0]["credits"][0]["remaining"], Value::Null);
        assert_eq!(claude["entries"][0]["credits"][0]["limit"], 75.0);
        assert_eq!(value["providers"][1]["display"], "accounts");
    }
}
