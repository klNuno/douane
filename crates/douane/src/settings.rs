//! Runtime configuration. Subscription credentials live in the auth directory.

use crate::subscriptions::SubscriptionProvider;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub settings: Settings,
    pub disabled_models: BTreeSet<String>,
    /// Models served as `auto/<name>`: each request goes to the first of its
    /// sources that still has quota.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub auto_models: BTreeMap<String, AutoModel>,
}

/// The model prefix of [`Config::auto_models`]. No custom endpoint may take it.
pub const AUTO_ROUTE: &str = "auto";

/// One model served from several sources.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoModel {
    /// The name clients show; the first listed source's name without one.
    pub name: Option<String>,
    /// Full model ids (`<provider or route>/<model>`), first choice first.
    pub models: Vec<String>,
}

const MAX_AUTO_SOURCES: usize = 16;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub listen: String,
    /// Public client API address when the dashboard uses a different origin.
    pub client_api_base_url: Option<String>,
    pub auth_dir: PathBuf,
    pub database: PathBuf,
    /// Optional management token, loaded from this environment variable.
    pub management_token_env: Option<String>,
    /// Seconds a stopping douane (SIGTERM, Ctrl-C) keeps serving the
    /// requests and streams already running before it ends them. Keep it
    /// below the supervisor's kill delay: Docker kills after 10 s unless
    /// told otherwise (`compose.yaml` allows 35 s), systemd after 90 s.
    pub shutdown_grace_seconds: u64,
    /// Tests point Codex token renewal at a loopback; never read from a file.
    #[doc(hidden)]
    #[serde(skip)]
    pub codex_token_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Balances read on Anthropic's or OpenAI's site, by account id. They show
    /// on the dashboard; for a Claude API key Douane also takes off what its
    /// calls cost since, and spends the key before its credits expire.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub api_credits: BTreeMap<String, ApiCredit>,
    pub strategy: crate::scheduler::Strategy,
    pub provider_strategies: BTreeMap<String, crate::scheduler::Strategy>,
    /// Providers and custom endpoint routes where `reset-first` and `smart`
    /// also look at the five-hour reset, so the five-hour quota about to be
    /// lost is spent first. Elsewhere only the weekly reset counts.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub count_five_hour: BTreeSet<String>,
    pub quota_refresh_seconds: u64,
    pub request_timeout_seconds: u64,
    pub default_provider: Option<String>,
    /// Account ids of a provider or route in the order the `manual` strategy
    /// spends them. Accounts left out follow, by id.
    pub account_order: BTreeMap<String, Vec<String>>,
    /// Other Claude models go first to the accounts whose Fable week is used
    /// up, so the accounts that still have Fable keep their week for it.
    pub keep_fable: bool,
    /// How `/v1/quotas` presents each provider's accounts. Absent means per account.
    pub quota_display: BTreeMap<String, QuotaDisplay>,
    /// Which windows and credits `/v1/quotas` shows for each provider or
    /// custom endpoint route, and the window shown first.
    pub quota_windows: BTreeMap<String, QuotaWindows>,
    /// The name and logo `/v1/quotas` gives each provider or custom endpoint
    /// route instead of Douane's own.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub quota_identity: BTreeMap<String, QuotaIdentity>,
    /// Show the optional provider consumption pace on the dashboard.
    pub show_provider_pace: bool,
    /// How much each plan counts in the dashboard's pool and pace, by
    /// provider then subscription id (`claude.ultra = 10`). A plan left out
    /// counts its provider-reported multiplier, else its published ratio
    /// (Codex Pro 20, Plus 1), else 1. The highest plan of a provider is 100%.
    pub plan_weights: BTreeMap<String, BTreeMap<String, f64>>,
    /// Hours before an account's weekly reset (monthly when its longest
    /// window is a month) when its reserve and client shares stop applying,
    /// so what is left gets used. 0 keeps them to the end.
    pub free_before_reset_hours: u32,
    /// When the unused part of client shares becomes common on day, week and
    /// month windows. Five-hour shares always keep their reservations.
    pub share_release: ShareRelease,
    /// Retired with the Antigravity replay cache: a saved file holding them
    /// still loads, and the next save drops them.
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub antigravity_replay_mib: Option<serde::de::IgnoredAny>,
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub antigravity_replay_idle_minutes: Option<serde::de::IgnoredAny>,
}

/// When a share nobody uses stops being reserved for its holder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShareRelease {
    /// From the last seventh of each longer window (the last day of a week).
    #[default]
    LastSeventh,
    /// Only within `free_before_reset_hours` of the account's weekly reset.
    BeforeReset,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaDisplay {
    #[default]
    Accounts,
    Average,
}

/// A provider's window choices for `/v1/quotas`, by window id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaWindows {
    /// Window ids left out of `/v1/quotas`.
    pub hidden: BTreeSet<String>,
    /// The window listed first and flagged `primary`, shown even when hidden.
    pub primary: Option<String>,
}

/// How a group of `/v1/quotas` presents itself, where its owner chose it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuotaIdentity {
    pub name: Option<String>,
    pub logo: Option<QuotaLogo>,
}

/// A logo as `data:` URLs (SVG, PNG or WebP).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaLogo {
    /// The image for a dark background, and for every one without `light`.
    pub dark: String,
    /// The image for a light background, when the other would not show there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<String>,
}

const MAX_WINDOW_ID: usize = 80;
const MAX_HIDDEN_WINDOWS: usize = 64;
const MAX_IDENTITY_NAME: usize = 80;
/// All custom images together: a client refuses an answer over 1 MiB.
const MAX_LOGOS: usize = 512 * 1024;

fn window_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= MAX_WINDOW_ID
        && !id.chars().any(|character| character.is_control())
}

impl Default for Server {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".into(),
            client_api_base_url: None,
            auth_dir: "auth".into(),
            database: "douane.sqlite".into(),
            management_token_env: None,
            shutdown_grace_seconds: 25,
            codex_token_url: None,
        }
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            strategy: crate::scheduler::Strategy::Smart,
            provider_strategies: BTreeMap::new(),
            count_five_hour: BTreeSet::new(),
            account_order: BTreeMap::new(),
            keep_fable: false,
            quota_refresh_seconds: 300,
            request_timeout_seconds: 180,
            default_provider: None,
            quota_display: BTreeMap::new(),
            quota_windows: BTreeMap::new(),
            quota_identity: BTreeMap::new(),
            api_credits: BTreeMap::new(),
            show_provider_pace: false,
            plan_weights: BTreeMap::new(),
            free_before_reset_hours: 6,
            share_release: ShareRelease::default(),
            antigravity_replay_mib: None,
            antigravity_replay_idle_minutes: None,
        }
    }
}
impl Server {
    pub fn normalize(&mut self) -> Result<()> {
        if let Some(base) = &self.client_api_base_url {
            self.client_api_base_url = Some(normalize_client_api_base_url(base)?);
        }
        Ok(())
    }
}

fn normalize_client_api_base_url(value: &str) -> Result<String> {
    let invalid = || {
        anyhow::anyhow!(
            "client_api_base_url must be an absolute HTTP(S) URL without credentials, query, fragment, whitespace or control characters"
        )
    };
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(invalid());
    }
    let (scheme, authority) = value.split_once("://").ok_or_else(invalid)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    if authority
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|authority| authority.contains('@'))
    {
        return Err(invalid());
    }
    let mut url = reqwest::Url::parse(value).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with("/v1") {
        path.to_owned()
    } else {
        format!("{path}/v1")
    };
    url.set_path(&path);
    Ok(url.into())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiCredit {
    pub observed_at: String,
    pub expires_at: Option<String>,
    pub remaining_usd: Option<f64>,
    pub limit_usd: Option<f64>,
}

impl Settings {
    /// Whether a credit balance is dated more than a minute from now. Checked
    /// on a change only: a clock set back must not refuse the saved file.
    pub(crate) fn credit_read_ahead(&self) -> bool {
        let limit = time::OffsetDateTime::now_utc() + time::Duration::minutes(1);
        self.api_credits.values().any(|credit| {
            crate::subscriptions::parse_timestamp(&credit.observed_at).is_some_and(|at| at > limit)
        })
    }

    pub fn validate(&self) -> Result<()> {
        for (id, credit) in &self.api_credits {
            use crate::subscriptions::parse_timestamp;
            let observed =
                parse_timestamp(&credit.observed_at).context("invalid credit observation date")?;
            if !window_id(id)
                || credit
                    .expires_at
                    .as_deref()
                    .is_some_and(|date| parse_timestamp(date).is_none_or(|end| end <= observed))
                || credit
                    .limit_usd
                    .is_some_and(|limit| !limit.is_finite() || limit <= 0.0)
                || credit.remaining_usd.is_some_and(|balance| {
                    !balance.is_finite()
                        || balance < 0.0
                        || credit.limit_usd.is_some_and(|limit| balance > limit)
                })
            {
                bail!("invalid API credit balance, limit or expiry");
            }
        }
        if !(30..=86400).contains(&self.quota_refresh_seconds) {
            bail!("quota_refresh_seconds must be between 30 and 86400");
        }
        if !(10..=1800).contains(&self.request_timeout_seconds) {
            bail!("request_timeout_seconds must be between 10 and 1800");
        }
        if self.free_before_reset_hours > 168 {
            bail!("free_before_reset_hours must be between 0 and 168");
        }
        if let Some(p) = &self.default_provider {
            if crate::subscriptions::SubscriptionProvider::parse(p).is_none() {
                bail!("unknown default provider");
            }
        }
        if self.quota_display.keys().any(|p| {
            crate::subscriptions::SubscriptionProvider::parse(p).map(|p| p.as_str()) != Some(p)
        }) {
            bail!("unknown quota display provider");
        }
        let unknown_pool = |p: &String| {
            crate::subscriptions::SubscriptionProvider::parse(p).map(|p| p.as_str()) != Some(p)
                && !crate::subscriptions::valid_route(p)
        };
        if self.count_five_hour.iter().any(unknown_pool) {
            bail!("unknown five-hour provider or route");
        }
        if self.quota_windows.keys().any(unknown_pool) {
            bail!("unknown quota windows provider or route");
        }
        self.validate_quota_identity(unknown_pool)?;
        if self.plan_weights.keys().any(|p| {
            crate::subscriptions::SubscriptionProvider::parse(p).map(|p| p.as_str()) != Some(p)
        }) {
            bail!("unknown plan weights provider");
        }
        if self.plan_weights.values().any(|plans| {
            plans.len() > MAX_HIDDEN_WINDOWS
                || plans.iter().any(|(plan, weight)| {
                    !window_id(plan) || !weight.is_finite() || *weight <= 0.0 || *weight > 1000.0
                })
        }) {
            bail!(
                "plan weights take plan ids of 1 to {MAX_WINDOW_ID} characters and weights above 0, up to 1000"
            );
        }
        if self.quota_windows.values().any(|choice| {
            choice.hidden.len() > MAX_HIDDEN_WINDOWS
                || !choice.hidden.iter().all(|id| window_id(id))
                || choice.primary.as_deref().is_some_and(|id| !window_id(id))
        }) {
            bail!(
                "quota windows take at most {MAX_HIDDEN_WINDOWS} hidden ids of 1 to {MAX_WINDOW_ID} characters"
            );
        }
        Ok(())
    }

    fn validate_quota_identity(&self, unknown_pool: impl Fn(&String) -> bool) -> Result<()> {
        let mut size = 0;
        for (pool, identity) in &self.quota_identity {
            if unknown_pool(pool) {
                bail!("unknown quota identity provider or route");
            }
            if identity.name.as_deref().is_some_and(|name| {
                name.trim() != name
                    || name.is_empty()
                    || name.chars().count() > MAX_IDENTITY_NAME
                    || name.chars().any(char::is_control)
            }) {
                bail!("quota name of {pool}: write 1 to {MAX_IDENTITY_NAME} characters");
            }
            let logo = identity.logo.iter();
            for image in logo.flat_map(|logo| [Some(&logo.dark), logo.light.as_ref()]) {
                let Some(image) = image else { continue };
                if !crate::quota_logo::is_image(image) {
                    bail!(
                        "quota logo of {pool}: give a data: URL of an SVG, PNG or WebP image, {} KiB at most",
                        crate::quota_logo::MAX_IMAGE / 1024
                    );
                }
                size += image.len();
            }
        }
        if size > MAX_LOGOS {
            bail!("quota logos take {} KiB at most together", MAX_LOGOS / 1024);
        }
        Ok(())
    }

    pub fn free_before_reset_seconds(&self) -> i64 {
        i64::from(self.free_before_reset_hours) * 3600
    }

    /// When client shares stop holding callers back, for [`crate::clients::Clients`].
    pub fn release(&self) -> crate::clients::Release {
        crate::clients::Release {
            before_reset: self.free_before_reset_seconds(),
            last_seventh: self.share_release == ShareRelease::LastSeventh,
        }
    }

    /// Whether the five-hour reset decides the order of a provider's accounts,
    /// chosen for the provider or for the endpoint's route.
    pub fn counts_five_hour(
        &self,
        pool: &str,
        provider: crate::subscriptions::SubscriptionProvider,
    ) -> bool {
        self.count_five_hour.contains(pool) || self.count_five_hour.contains(provider.as_str())
    }

    /// The choice for a provider's id or a custom endpoint's route.
    pub fn quota_windows(&self, id: &str) -> Option<&QuotaWindows> {
        self.quota_windows.get(id)
    }

    /// What its owner chose for a provider's id or a custom endpoint's route.
    pub fn quota_identity(&self, id: &str) -> Option<&QuotaIdentity> {
        self.quota_identity.get(id)
    }

    pub fn quota_display(
        &self,
        provider: crate::subscriptions::SubscriptionProvider,
    ) -> QuotaDisplay {
        self.quota_display
            .get(provider.as_str())
            .copied()
            .unwrap_or_default()
    }

    /// How much one account of `tier` counts in its provider's pool and
    /// average: the user's weight, else the plan's own weight, else 1.
    pub fn plan_weight(
        &self,
        provider: crate::subscriptions::SubscriptionProvider,
        tier: Option<&crate::subscriptions::SubscriptionTier>,
    ) -> f64 {
        tier.and_then(|tier| {
            self.plan_weights
                .get(provider.as_str())
                .and_then(|plans| plans.get(&tier.id))
                .copied()
                .filter(|weight| weight.is_finite() && *weight > 0.0)
        })
        .or_else(|| tier.map(|tier| tier.weight(provider)))
        .unwrap_or(1.0)
    }
}
impl Config {
    /// The sources of `auto/<name>`, or nothing for any other model id.
    pub fn auto_sources(&self, requested: &str) -> Option<&[String]> {
        let (prefix, name) = requested.split_once('/')?;
        (prefix == AUTO_ROUTE)
            .then(|| self.auto_models.get(name))
            .flatten()
            .map(|auto| auto.models.as_slice())
    }

    pub(crate) fn validate_auto_models(&self) -> Result<()> {
        for (name, auto) in &self.auto_models {
            if !window_id(name) || name.contains('/') {
                bail!("an auto model name takes 1 to {MAX_WINDOW_ID} characters without a slash");
            }
            if auto.models.is_empty() || auto.models.len() > MAX_AUTO_SOURCES {
                bail!("auto model {name} takes 1 to {MAX_AUTO_SOURCES} sources");
            }
            for id in &auto.models {
                if !id.split_once('/').is_some_and(|(pool, model)| {
                    !pool.is_empty() && pool != AUTO_ROUTE && !model.is_empty()
                }) {
                    bail!("auto model {name}: {id:?} is not a <provider or route>/<model> id");
                }
                let pool = id.split('/').next().unwrap_or_default();
                match SubscriptionProvider::parse(pool) {
                    Some(SubscriptionProvider::Antigravity) => {
                        bail!(
                            "auto model {name}: Antigravity models are served by the Gemini API only"
                        )
                    }
                    Some(provider) if provider.as_str() != pool => {
                        bail!(
                            "auto model {name}: write {id:?} with {:?}",
                            provider.as_str()
                        )
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut config: Self = toml::from_str(&content).context("invalid configuration; douane 0.2 uses subscription accounts instead of vault/provider/client sections")?;
        config.settings.validate()?;
        config.validate_auto_models()?;
        config.server.normalize()?;
        let parent = path.parent().unwrap_or(Path::new("."));
        if config.server.auth_dir.is_relative() {
            config.server.auth_dir = parent.join(&config.server.auth_dir);
        }
        if config.server.database.is_relative() {
            config.server.database = parent.join(&config.server.database);
        }
        Ok(config)
    }
    pub async fn save(&self, path: &Path) -> Result<()> {
        let data = toml::to_string_pretty(self)?;
        let temporary = path.with_extension("toml.tmp");
        tokio::fs::write(&temporary, data).await?;
        tokio::fs::rename(&temporary, path).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_credits_accept_zero_and_round_trip() {
        let input = r#"[api_credits.sample]
remaining_usd = 0.0
limit_usd = 100.0
observed_at = "2026-10-29T12:00:00Z"
expires_at = "2026-11-02T00:00:00Z"
"#;
        let settings: Settings = toml::from_str(input).unwrap();
        settings.validate().unwrap();
        let saved = toml::to_string(&settings).unwrap();
        let loaded: Settings = toml::from_str(&saved).unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap()["api_credits"]["sample"]["remaining_usd"],
            0.0
        );
        for bad in [
            input.replace("0.0\nlimit", "-1.0\nlimit"),
            input.replace("100.0", "0.0"),
            input.replace("0.0\nlimit", "101.0\nlimit"),
            input.replace("2026-10-29", "invalid"),
            input.replace("2026-11-02", "2026-10-28"),
        ] {
            assert!(
                toml::from_str::<Settings>(&bad)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn retired_replay_settings_still_load_and_leave_on_the_next_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subscriptions.toml");
        std::fs::write(
            &path,
            "[settings]
keep_fable = true
antigravity_replay_mib = 64
antigravity_replay_idle_minutes = 60
",
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.settings.keep_fable);
        config.save(&path).await.unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("antigravity_replay"), "{saved}");
        assert!(Config::load(&path).unwrap().settings.keep_fable);
        let json = serde_json::to_value(&config.settings).unwrap();
        assert!(json.get("antigravity_replay_mib").is_none());
        assert!(json.get("antigravity_replay_idle_minutes").is_none());
    }

    #[test]
    fn share_release_reads_both_choices_and_defaults_to_the_last_seventh() {
        let settings: Settings = toml::from_str("free_before_reset_hours = 6").unwrap();
        assert_eq!(settings.share_release, ShareRelease::LastSeventh);
        assert!(settings.release().last_seventh);
        let toml = "free_before_reset_hours = 4\nshare_release = \"before-reset\"";
        let settings: Settings = toml::from_str(toml).unwrap();
        assert_eq!(
            settings.release(),
            crate::clients::Release {
                before_reset: 4 * 3600,
                last_seventh: false
            }
        );
        assert!(toml::from_str::<Settings>("share_release = \"never\"").is_err());
        assert_eq!(
            serde_json::to_value(ShareRelease::BeforeReset).unwrap(),
            serde_json::json!("before-reset")
        );
    }
}
