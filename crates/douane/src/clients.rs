//! Client keys: which subscriptions each caller may use, and the share of a
//! provider's quota windows it holds.
//!
//! Every call to the client API needs a client key: with no client stored,
//! douane refuses every call until one is created. A share is a percentage of each
//! account-wide window (five hours, day, week, month) of every account in a
//! pool. Unused shares stay reserved for their holders until the last seventh
//! of longer windows, when anyone may use them (`share_release = "before-reset"`
//! keeps them reserved until `free_before_reset_hours`); what no share covers is common.
//! Five-hour shares are always hard caps and keep their reservations until reset.
//! A model family's own weekly window (Claude's Fable, Opus or Sonnet week) is
//! split by the same shares, counting only calls to that family.
//! Account shares override pool shares. When authorized holders promise more
//! than 100%, unused quota is common and each holder has its own usage cap.
//! In the hours before an account's weekly reset (`free_before_reset_hours`),
//! only longer-window shares stop holding callers back.
//!
//! Usage is attributed, not read: each rise of a window's utilization goes to
//! the clients whose calls ended on that account since the previous reading,
//! weighted by tokens, or to the calls still running, or to "outside" when no
//! call through douane can explain it.

use crate::subscriptions::{
    AccountCredential, AccountSummary, QuotaSnapshot, parse_timestamp, reserve_kind,
    window_seconds, write_private,
};
use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Mutex, RwLock},
};

pub const KEY_PREFIX: &str = "dk_";
/// Message start of a refusal caused by shares, answered with 429.
pub const SHARE_USED_UP: &str = "this client's share of";
/// A reset that moves by less than this is the same window read again.
const RESET_TOLERANCE: i64 = 600;
/// A fall of usage this large within one window means it was reset early.
const NEW_WINDOW_DROP: f64 = 10.0;
/// Sources may disagree by two points; a full reset must exceed that jitter.
const ZERO_RESET_TOLERANCE: f64 = 2.0;
/// Points after which a learned rate halves its history, so it follows the
/// account's recent calls rather than all of them.
const RATE_HISTORY: f64 = 100.0;
const MAX_CLIENTS: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Client {
    pub id: String,
    pub name: String,
    /// SHA-256 of the key, hex. The key itself is shown once and never stored.
    pub key_hash: String,
    /// The key's prefix and last four characters, to tell keys apart.
    pub key_hint: String,
    /// SHA-256 of the key before this one, still accepted while its callers
    /// move to the new key: one client, so one share and one usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_key_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_key_hint: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub access: Access,
    /// Percent of each account-wide window, by pool (provider or route).
    #[serde(default)]
    pub shares: BTreeMap<String, f64>,
    /// Per-account percentages, overriding the pool's share without granting access.
    #[serde(default)]
    pub account_shares: BTreeMap<String, f64>,
    /// Accounts outside its access it may borrow a model family's week from
    /// (Fable) once its own account's family week holds it back, by account
    /// id. What it spends there counts against its share of the home week.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub borrows: BTreeMap<String, Borrow>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Borrow {
    /// The account whose weekly share pays for the borrowed calls.
    pub home: String,
    /// Home-week points per point of the borrowed account's week: the ratio
    /// of their plans, set from the accounts' tiers.
    #[serde(default = "one")]
    pub scale: f64,
}

fn one() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Access {
    /// Every account, accounts connected later included.
    #[serde(default = "yes")]
    pub all: bool,
    /// Pools whose every account is allowed.
    #[serde(default)]
    pub pools: BTreeSet<String>,
    /// Single accounts allowed beyond the pools.
    #[serde(default)]
    pub accounts: BTreeSet<String>,
}

fn yes() -> bool {
    true
}

impl Default for Access {
    fn default() -> Self {
        Self {
            all: true,
            pools: BTreeSet::new(),
            accounts: BTreeSet::new(),
        }
    }
}

impl Access {
    pub fn allows(&self, account: &AccountCredential) -> bool {
        self.allows_in(account.pool(), &account.id)
    }

    pub fn allows_summary(&self, account: &crate::subscriptions::AccountSummary) -> bool {
        let pool = account
            .route
            .as_deref()
            .unwrap_or(account.provider.as_str());
        self.allows_in(pool, &account.id)
    }

    fn allows_in(&self, pool: &str, account: &str) -> bool {
        self.all || self.pools.contains(pool) || self.accounts.contains(account)
    }
}

impl Client {
    fn accepts(&self, hash: &str) -> bool {
        self.key_hash == hash || self.old_key_hash.as_deref() == Some(hash)
    }

    /// Its access allows the account, or it may borrow from it.
    pub fn may_use(&self, account: &AccountCredential) -> bool {
        self.access.allows(account) || self.borrows.contains_key(&account.id)
    }

    pub fn may_use_summary(&self, account: &crate::subscriptions::AccountSummary) -> bool {
        self.access.allows_summary(account) || self.borrows.contains_key(&account.id)
    }

    /// The home account when this account is reached only by borrowing.
    pub fn borrowed_home(&self, account: &AccountCredential) -> Option<&str> {
        if self.access.allows(account) {
            return None;
        }
        self.borrows.get(&account.id).map(|b| b.home.as_str())
    }

    pub fn share_for(&self, pool: &str, account_id: &str) -> Option<f64> {
        self.account_shares
            .get(account_id)
            .or_else(|| self.shares.get(pool))
            .copied()
    }

    /// Drops the shares its access no longer reaches: an account share on an
    /// account it may not use, a pool share on a pool none of its accounts is
    /// in. `pools` maps each connected account to its pool. True when one went.
    fn drop_unreachable_shares(&mut self, accounts: &BTreeMap<String, (String, f64)>) -> bool {
        let pools: BTreeMap<String, String> = accounts
            .iter()
            .map(|(id, (pool, _))| (id.clone(), pool.clone()))
            .collect();
        let access = &self.access;
        // A borrow needs both accounts and the access to its home; its scale
        // follows their plans.
        let borrows = self.borrows.clone();
        self.borrows.retain(|id, borrow| {
            *id != borrow.home
                && accounts.contains_key(id)
                && pools
                    .get(&borrow.home)
                    .is_some_and(|pool| access.allows_in(pool, &borrow.home))
        });
        for (id, borrow) in &mut self.borrows {
            if let (Some((_, lent)), Some((_, home))) =
                (accounts.get(id), accounts.get(&borrow.home))
            {
                if *home > 0.0 {
                    borrow.scale = lent / home;
                }
            }
        }
        let borrows_changed = borrows != self.borrows;
        let access = &self.access;
        if access.all {
            return borrows_changed;
        }
        let before = self.shares.len() + self.account_shares.len();
        self.account_shares.retain(|id, _| {
            access.accounts.contains(id)
                || pools
                    .get(id)
                    .is_some_and(|pool| access.pools.contains(pool))
        });
        self.shares.retain(|pool, _| {
            access.pools.contains(pool)
                || access.accounts.iter().any(|id| pools.get(id) == Some(pool))
        });
        borrows_changed || before != self.shares.len() + self.account_shares.len()
    }

    /// The listing shown to the dashboard: everything but the key hashes.
    pub fn public(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "key_hint": self.key_hint,
            "old_key_hint": self.old_key_hint,
            "created_at": self.created_at,
            "access": self.access,
            "shares": self.shares,
            "account_shares": self.account_shares,
            "borrows": self.borrows,
        })
    }
}

/// Attributed usage of one account-wide window of one account.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WindowUsage {
    pub account_id: String,
    /// `five-hour`, `daily`, `weekly` or `monthly`.
    pub kind: String,
    /// Unix seconds.
    pub reset: i64,
    /// Percent of the window used at the last reading.
    pub used: f64,
    /// Percent points attributed to each client id; `""` is a call without key.
    #[serde(default)]
    pub clients: BTreeMap<String, f64>,
    /// Percent points no call through douane explains.
    #[serde(default)]
    pub outside: f64,
    /// Points charged to each client for what it borrowed on other accounts
    /// (see [`Client::borrows`]): part of its use, not of the reading.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub charged: BTreeMap<String, f64>,
    /// Snapshot timestamp, persisted so delayed readings cannot undo a reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
}

struct OpenCall {
    account: String,
    client: String,
    model: String,
}

#[derive(Default)]
struct Usage {
    windows: Vec<WindowUsage>,
    /// Token weight since each window's last rise, by (account, kind) then client.
    pending: BTreeMap<(String, &'static str), BTreeMap<String, f64>>,
    /// Calls running, by account then client.
    running: BTreeMap<String, BTreeMap<String, u32>>,
    /// Calls running on a model family with its own weekly window, by
    /// (account, family kind) then client.
    running_family: BTreeMap<(String, &'static str), BTreeMap<String, u32>>,
    /// Points each window rose for the token weight that explained it, by
    /// (account, kind): what a unit of weight costs on that window.
    rates: BTreeMap<(String, &'static str), (f64, f64)>,
    /// Pending weight a newer reading of an account-wide window showed
    /// without a rise, by (account, kind): together those calls cost less
    /// than one point. Kept apart from `pending`, which the next rise needs.
    flat_weight: BTreeMap<(String, &'static str), f64>,
    /// Calls running, by the ticket [`Clients::call_started_on`] gave them.
    open: BTreeMap<u64, OpenCall>,
    next_ticket: u64,
    /// Points of the rises given to a call while it ran, by its ticket then
    /// window: when it ends, that much of its weight is already in the reading.
    credits: BTreeMap<u64, BTreeMap<(String, &'static str), f64>>,
    /// Points of ended calls the reading already holds, by (account, kind)
    /// then client, taken off their unseen estimate until the next rise that
    /// finished calls explain.
    paid: BTreeMap<(String, &'static str), BTreeMap<String, f64>>,
    /// Clients that became part of another, by id: a request authenticated
    /// before that still carries the old id.
    renamed: BTreeMap<String, String>,
    dirty: bool,
}

/// Adds what `from` holds to `to`.
fn move_entry<T: std::ops::AddAssign + Default>(
    map: &mut BTreeMap<String, T>,
    from: &str,
    to: &str,
) -> bool {
    let Some(value) = map.remove(from) else {
        return false;
    };
    *map.entry(to.to_owned()).or_default() += value;
    true
}

impl Usage {
    /// Client `from` became part of `to`: so does all it used, calls still
    /// running included.
    fn rename_client(&mut self, from: &str, to: &str) {
        for window in &mut self.windows {
            self.dirty |= move_entry(&mut window.clients, from, to);
            self.dirty |= move_entry(&mut window.charged, from, to);
        }
        for map in self.pending.values_mut().chain(self.paid.values_mut()) {
            move_entry(map, from, to);
        }
        for map in self
            .running
            .values_mut()
            .chain(self.running_family.values_mut())
        {
            move_entry(map, from, to);
        }
        for call in self.open.values_mut().filter(|c| c.client == from) {
            to.clone_into(&mut call.client);
        }
        for target in self.renamed.values_mut().filter(|t| *t == from) {
            to.clone_into(target);
        }
        self.renamed.insert(from.to_owned(), to.to_owned());
    }

    /// The client an id stands for now.
    fn current(&self, id: &str) -> String {
        self.renamed.get(id).map_or(id, String::as_str).to_owned()
    }

    /// Points each client has likely used on a window since its last rise,
    /// from the weight of its finished calls and the window's learned rate.
    /// A reading rises as usage crosses a whole percent, so what was spent
    /// after that rise is not in it yet: on 2026-11-29 shares that ignored
    /// the first point of it let a busy client end 1.2 points inside the
    /// parents' part. A provider can also leave a reading stale for hours
    /// while calls go on (the Fable week did so for a day).
    fn unseen(&self, account: &str, kind: &'static str) -> BTreeMap<String, f64> {
        let key = (account.to_owned(), kind);
        let (Some(pending), Some(&(points, weight))) =
            (self.pending.get(&key), self.rates.get(&key))
        else {
            return BTreeMap::new();
        };
        if weight <= 0.0 || points <= 0.0 {
            return BTreeMap::new();
        }
        // A rate learned from one rounded tick can price a light call at a
        // whole point. On 2026-12-16 that estimate held a full share at 100 %
        // for two hours while the account week stayed at 57 %, and the
        // refused client never made the call that would have corrected it.
        // A newer flat reading caps those calls at one point together.
        let rate = match self.flat_weight.get(&key) {
            Some(&flat) if flat > 0.0 => (points / weight).min(1.0 / flat),
            _ => points / weight,
        };
        let paid = self.paid.get(&key);
        pending
            .iter()
            .map(|(client, w)| {
                let paid = paid.and_then(|p| p.get(client)).copied().unwrap_or(0.0);
                (client.clone(), w * rate - paid)
            })
            .filter(|(_, points)| points.is_finite() && *points > 0.0)
            .collect()
    }
}

/// Model families with a weekly window of their own, and its share kind.
const FAMILY_KINDS: [(&str, &str); 3] = [
    ("fable", "weekly-fable"),
    ("opus", "weekly-opus"),
    ("sonnet", "weekly-sonnet"),
];

/// The share kind of a window id: an account-wide window, or a model
/// family's weekly window (`seven-day-fable`), which shares split too.
fn share_kind(id: &str) -> Option<&'static str> {
    reserve_kind(id).or_else(|| {
        FAMILY_KINDS
            .iter()
            .find(|(family, _)| id.strip_prefix("seven-day-") == Some(*family))
            .map(|(_, kind)| *kind)
    })
}

/// The model family a kind is limited to; `None` for account-wide kinds.
fn kind_family(kind: &str) -> Option<&'static str> {
    FAMILY_KINDS
        .iter()
        .find(|(_, k)| *k == kind)
        .map(|(family, _)| *family)
}

/// Whether a window of this kind counts calls to `model`.
fn kind_counts(kind: &str, model: &str) -> bool {
    kind_family(kind).is_none_or(|family| model.contains(family))
}

/// Ends `call`: its weight goes to the account-wide windows and to its
/// family's weekly window, never to another family's. What a rise already
/// gave it while it ran is paid, up to what its weight costs.
fn end_call(usage: &mut Usage, ticket: Option<u64>, call: &OpenCall, weight: f64) {
    let (account, client, model) = (
        call.account.as_str(),
        call.client.as_str(),
        call.model.as_str(),
    );
    for (family, kind) in FAMILY_KINDS {
        if !model.contains(family) {
            continue;
        }
        let key = (account.to_owned(), kind);
        if let Some(running) = usage.running_family.get_mut(&key) {
            if let Some(count) = running.get_mut(client) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    running.remove(client);
                }
            }
            if running.is_empty() {
                usage.running_family.remove(&key);
            }
        }
    }
    if let Some(running) = usage.running.get_mut(account) {
        if let Some(count) = running.get_mut(client) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                running.remove(client);
            }
        }
        if running.is_empty() {
            usage.running.remove(account);
        }
    }
    if weight > 0.0 && weight.is_finite() {
        let families = FAMILY_KINDS
            .iter()
            .filter(|(family, _)| model.contains(family))
            .map(|(_, kind)| *kind);
        for kind in ["five-hour", "daily", "weekly", "monthly"]
            .into_iter()
            .chain(families)
        {
            *usage
                .pending
                .entry((account.to_owned(), kind))
                .or_default()
                .entry(client.to_owned())
                .or_default() += weight;
        }
    }
    for (key, points) in ticket
        .and_then(|t| usage.credits.remove(&t))
        .unwrap_or_default()
    {
        let cost = usage
            .rates
            .get(&key)
            .filter(|(p, w)| *p > 0.0 && *w > 0.0)
            .map_or(points, |(p, w)| weight.max(0.0) * p / w);
        *usage
            .paid
            .entry(key)
            .or_default()
            .entry(client.to_owned())
            .or_default() += points.min(cost);
    }
}

/// One shared window of a snapshot with known usage and reset.
struct Reading {
    kind: &'static str,
    used: f64,
    reset: i64,
}

struct Budget {
    mine: f64,
    remaining: f64,
    blocked_until: Option<i64>,
}

fn readings(snapshot: &QuotaSnapshot) -> Vec<Reading> {
    let mut out: Vec<Reading> = vec![];
    for window in &snapshot.windows {
        let Some(kind) = share_kind(&window.id) else {
            continue;
        };
        let (Some(remaining), Some(reset)) = (
            window.remaining_percent,
            window
                .reset_at
                .as_deref()
                .and_then(parse_timestamp)
                .map(|t| t.unix_timestamp()),
        ) else {
            continue;
        };
        if !remaining.is_finite() || out.iter().any(|r| r.kind == kind) {
            continue;
        }
        out.push(Reading {
            kind,
            used: (100.0 - remaining).clamp(0.0, 100.0),
            reset,
        });
    }
    out
}

/// What a call costs relative to another on the same account: Anthropic's
/// price ratios between fresh input, cache writes, cache reads and output.
/// A five-minute write is listed at 1.25, but Claude's quota was measured to
/// count it about 1.8 times (Opus 5.6, 2026-12). `input_tokens` counts cache
/// reads and writes, as the ledger stores it; `hour_writes` is the part of the
/// writes kept for an hour, not five minutes.
pub fn call_weight(call: &crate::ledger::Call, hour_writes: u64) -> f64 {
    let fresh = call
        .input_tokens
        .saturating_sub(call.cache_read_tokens + call.cache_write_tokens);
    let hour_writes = hour_writes.min(call.cache_write_tokens);
    fresh as f64
        + 1.8 * (call.cache_write_tokens - hour_writes) as f64
        + 2.0 * hour_writes as f64
        + cache_read_price(&call.model) * call.cache_read_tokens as f64
        + 5.0 * call.output_tokens as f64
}

/// The price of a cache read against fresh input: a tenth, except on the
/// models Anthropic lists lower.
fn cache_read_price(model: &str) -> f64 {
    // `claude-fable-5-20260401` is a dated Fable 5, not Fable 5.2.
    let is = |name: &&str| {
        model
            .split_once(name)
            .is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    if ["fable-5-1", "fable-5-2", "mythos-5-1", "mythos-5-2"]
        .iter()
        .any(is)
    {
        0.025
    } else if ["opus-5-5", "opus-5-6", "sonnet-5-5", "sonnet-5-6"]
        .iter()
        .any(is)
    {
        0.05
    } else {
        0.1
    }
}

pub fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// The key a caller presents, whatever its SDK calls it.
fn presented_key(headers: &HeaderMap) -> Option<&str> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    header("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| header("x-api-key"))
        .or_else(|| header("x-goog-api-key"))
        .or_else(|| header("api-key"))
}

#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// No client exists yet, so no key can be right.
    NoClient,
    Missing,
    Unknown,
}

impl Refusal {
    pub fn message(&self) -> &'static str {
        match self {
            Refusal::NoClient => {
                "douane has no client yet: create one on the Clients page or with `douanectl client add`, then send its key as the API key"
            }
            Refusal::Missing => {
                "a douane client key is required: create one on the Clients page and send it as the API key"
            }
            Refusal::Unknown => "unknown douane client key",
        }
    }
}

/// Input of a client creation or change from the management API.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientPatch {
    pub name: Option<String>,
    pub access: Option<Access>,
    pub shares: Option<BTreeMap<String, f64>>,
    pub account_shares: Option<BTreeMap<String, f64>>,
    pub borrows: Option<BTreeMap<String, Borrow>>,
    /// Replace the key; the new one is returned once.
    #[serde(default)]
    pub rotate_key: bool,
    /// With `rotate_key`: the key it replaces works until `end_old_key`.
    #[serde(default)]
    pub keep_old_key: bool,
    /// The key kept by an earlier change stops working.
    #[serde(default)]
    pub end_old_key: bool,
}

/// When client shares stop holding callers back on an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Release {
    /// Seconds before the account's weekly reset when no share holds anyone
    /// back on longer windows (`free_before_reset_hours`).
    pub before_reset: i64,
    /// Unused reservations become common in the last seventh of longer windows.
    pub last_seventh: bool,
}

/// Seconds before the weekly reset, with the default release in the last seventh.
impl From<i64> for Release {
    fn from(before_reset: i64) -> Self {
        Self {
            before_reset,
            last_seventh: true,
        }
    }
}

pub struct Clients {
    path: PathBuf,
    usage_path: PathBuf,
    list: RwLock<Vec<Client>>,
    usage: Mutex<Usage>,
    /// Serializes changes so each write starts from the last one.
    write: Mutex<()>,
}

fn new_key() -> String {
    format!("{KEY_PREFIX}{}", hex::encode(rand::random::<[u8; 24]>()))
}

fn hint(key: &str) -> String {
    format!("{KEY_PREFIX}…{}", &key[key.len().saturating_sub(4)..])
}

fn check_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err("name must be 1 to 64 printable characters".into());
    }
    Ok(name.to_owned())
}

fn check_shares(shares: &BTreeMap<String, f64>) -> Result<(), String> {
    for (pool, share) in shares {
        if pool.is_empty() || pool.len() > 64 {
            return Err("a share names a provider or route".into());
        }
        if !share.is_finite() || *share <= 0.0 || *share > 100.0 {
            return Err(format!(
                "the share of {pool} must be above 0 and at most 100"
            ));
        }
    }
    Ok(())
}

fn check_borrows(borrows: &BTreeMap<String, Borrow>) -> Result<(), String> {
    if borrows.len() > 16 {
        return Err("at most 16 borrowed accounts".into());
    }
    for (id, borrow) in borrows {
        if id.is_empty() || id.len() > 128 || borrow.home.is_empty() || borrow.home.len() > 128 {
            return Err("a borrow names two accounts".into());
        }
        if *id == borrow.home {
            return Err("an account cannot lend to itself".into());
        }
        if !borrow.scale.is_finite() || borrow.scale <= 0.0 || borrow.scale > 100.0 {
            return Err("a borrow's scale must be above 0 and at most 100".into());
        }
    }
    Ok(())
}

/// Whether the account's own week (not a family's) is used up.
pub fn account_week_spent(snapshot: &QuotaSnapshot, now: i64) -> bool {
    readings(snapshot)
        .iter()
        .any(|r| r.kind == "weekly" && r.reset > now && r.used >= 100.0 - 1e-9)
}

impl Clients {
    /// The files carry no `.json` extension: the account store reads every
    /// JSON file of the folder as an account.
    pub fn open(auth_dir: &std::path::Path) -> anyhow::Result<Self> {
        let path = auth_dir.join(".clients");
        let usage_path = auth_dir.join(".client-usage");
        let list: Vec<Client> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| anyhow::anyhow!("{} is not a client list: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let windows: Vec<WindowUsage> = std::fs::read(&usage_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Ok(Self {
            path,
            usage_path,
            list: RwLock::new(list),
            usage: Mutex::new(Usage {
                windows,
                ..Usage::default()
            }),
            write: Mutex::new(()),
        })
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<Client>> {
        self.list.read().unwrap_or_else(|e| e.into_inner())
    }

    fn usage(&self) -> std::sync::MutexGuard<'_, Usage> {
        self.usage.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<Client> {
        self.read().clone()
    }

    /// The client whose key the caller presents. There is no keyless access.
    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Client, Refusal> {
        let list = self.read();
        if list.is_empty() {
            return Err(Refusal::NoClient);
        }
        let key = presented_key(headers).ok_or(Refusal::Missing)?;
        let hash = key_hash(key);
        list.iter()
            .find(|c| c.accepts(&hash))
            .cloned()
            .ok_or(Refusal::Unknown)
    }

    fn save(&self, list: &[Client]) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        write_private(&self.path, &bytes).map_err(|_| "the client list could not be saved".into())
    }

    /// Applies `change` to a copy, checks and writes it, then publishes it.
    fn change<T>(
        &self,
        change: impl FnOnce(&mut Vec<Client>) -> Result<T, String>,
    ) -> Result<T, String> {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = self.list();
        let out = change(&mut list)?;
        self.save(&list)?;
        *self.list.write().unwrap_or_else(|e| e.into_inner()) = list;
        Ok(out)
    }

    /// The new client and its key, shown once.
    pub fn create(&self, patch: ClientPatch) -> Result<(Client, String), String> {
        let name = check_name(patch.name.as_deref().unwrap_or(""))?;
        let shares = patch.shares.unwrap_or_default();
        check_shares(&shares)?;
        let account_shares = patch.account_shares.unwrap_or_default();
        check_shares(&account_shares)?;
        let borrows = patch.borrows.unwrap_or_default();
        check_borrows(&borrows)?;
        let key = new_key();
        let client = self.change(|list| {
            if list.len() >= MAX_CLIENTS {
                return Err(format!("at most {MAX_CLIENTS} clients"));
            }
            let id = loop {
                let id = hex::encode(rand::random::<[u8; 4]>());
                if !list.iter().any(|c| c.id == id) {
                    break id;
                }
            };
            let client = Client {
                id,
                name,
                key_hash: key_hash(&key),
                key_hint: hint(&key),
                old_key_hash: None,
                old_key_hint: None,
                created_at: crate::subscriptions::now(),
                access: patch.access.unwrap_or_default(),
                shares,
                account_shares,
                borrows,
            };
            list.push(client.clone());
            Ok(client)
        })?;
        Ok((client, key))
    }

    /// The changed client, and its new key when one was asked for.
    pub fn update(&self, id: &str, patch: ClientPatch) -> Result<(Client, Option<String>), String> {
        let name = patch.name.as_deref().map(check_name).transpose()?;
        if patch.keep_old_key && (!patch.rotate_key || patch.end_old_key) {
            return Err("keep_old_key goes with rotate_key, without end_old_key".into());
        }
        if let Some(shares) = &patch.shares {
            check_shares(shares)?;
        }
        if let Some(shares) = &patch.account_shares {
            check_shares(shares)?;
        }
        if let Some(borrows) = &patch.borrows {
            check_borrows(borrows)?;
        }
        let key = patch.rotate_key.then(new_key);
        let client = self.change(|list| {
            let client = list
                .iter_mut()
                .find(|c| c.id == id)
                .ok_or("client not found")?;
            if let Some(name) = name {
                client.name = name;
            }
            if let Some(access) = patch.access {
                client.access = access;
            }
            if let Some(shares) = patch.shares {
                client.shares = shares;
            }
            if let Some(shares) = patch.account_shares {
                client.account_shares = shares;
            }
            if let Some(borrows) = patch.borrows {
                client.borrows = borrows;
            }
            if patch.keep_old_key && client.old_key_hash.is_some() {
                return Err("an older key is still accepted: end it first".into());
            }
            // A replacement that keeps nothing ends the older key too.
            if patch.end_old_key || key.is_some() {
                client.old_key_hash = None;
                client.old_key_hint = None;
            }
            if let Some(key) = &key {
                if patch.keep_old_key {
                    client.old_key_hash = Some(client.key_hash.clone());
                    client.old_key_hint = Some(client.key_hint.clone());
                }
                client.key_hash = key_hash(key);
                client.key_hint = hint(key);
            }
            Ok(client.clone())
        })?;
        Ok((client, key))
    }

    /// Drops every share a client's access no longer reaches, so a share never
    /// outlives the access it came with. Writes only when one went.
    pub fn drop_unreachable_shares(&self, accounts: &[AccountSummary]) -> Result<(), String> {
        let pools: BTreeMap<String, (String, f64)> = accounts
            .iter()
            .map(|a| {
                let pool = a
                    .route
                    .clone()
                    .unwrap_or_else(|| a.provider.as_str().to_owned());
                let weight = a
                    .subscription
                    .as_ref()
                    .map_or(1.0, |tier| tier.weight(a.provider));
                (a.id.clone(), (pool, weight))
            })
            .collect();
        if !self
            .read()
            .iter()
            .any(|c| c.clone().drop_unreachable_shares(&pools))
        {
            return Ok(());
        }
        self.change(|list| {
            for client in list.iter_mut() {
                if client.drop_unreachable_shares(&pools) {
                    tracing::info!(client = %client.name, "dropped shares its access no longer reaches");
                }
            }
            Ok(())
        })
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        self.change(|list| {
            let before = list.len();
            list.retain(|c| c.id != id);
            if list.len() == before {
                Err("client not found".into())
            } else {
                Ok(())
            }
        })
    }

    /// Replaces or adds clients from an export, keeping their key hashes.
    /// A client whose key a restored one holds is replaced by it, and its usage
    /// follows. `accounts` maps account ids of the export to the ids they got here.
    /// With `dry_run`, only checks that the restore would be accepted.
    pub fn restore(
        &self,
        mut restored: Vec<Client>,
        accounts: &BTreeMap<String, String>,
        dry_run: bool,
    ) -> Result<usize, String> {
        for client in &mut restored {
            check_name(&client.name)?;
            check_shares(&client.shares)?;
            check_shares(&client.account_shares)?;
            check_borrows(&client.borrows)?;
            if client.id.is_empty() || client.key_hash.len() != 64 {
                return Err("a restored client lacks its id or key hash".into());
            }
            if client.old_key_hash.as_ref().is_some_and(|h| h.len() != 64) {
                return Err("a restored client's old key hash is not valid".into());
            }
            client.access.accounts = std::mem::take(&mut client.access.accounts)
                .into_iter()
                .map(|id| accounts.get(&id).cloned().unwrap_or(id))
                .collect();
            let mut account_shares = BTreeMap::new();
            for (id, share) in std::mem::take(&mut client.account_shares) {
                let id = accounts.get(&id).cloned().unwrap_or(id);
                if account_shares.insert(id, share).is_some() {
                    return Err("conflicting account shares after account id remapping".into());
                }
            }
            client.account_shares = account_shares;
            client.borrows = std::mem::take(&mut client.borrows)
                .into_iter()
                .map(|(id, mut borrow)| {
                    borrow.home = accounts.get(&borrow.home).cloned().unwrap_or(borrow.home);
                    (accounts.get(&id).cloned().unwrap_or(id), borrow)
                })
                .collect();
        }
        let count = restored.len();
        let merge = move |list: &mut Vec<Client>| {
            let mut replaced = vec![];
            for client in restored {
                list.retain_mut(|c| {
                    if c.id == client.id {
                        return false;
                    }
                    if client.accepts(&c.key_hash) {
                        replaced.push((c.id.clone(), client.id.clone()));
                        return false;
                    }
                    // Only its old key is taken: it keeps its own.
                    if c.old_key_hash.as_deref().is_some_and(|h| client.accepts(h)) {
                        c.old_key_hash = None;
                        c.old_key_hint = None;
                    }
                    true
                });
                list.push(client);
            }
            // One replaced, then restored itself, keeps its usage.
            replaced.retain(|(from, _)| !list.iter().any(|c| c.id == *from));
            if list.len() > MAX_CLIENTS {
                return Err(format!("at most {MAX_CLIENTS} clients"));
            }
            Ok(replaced)
        };
        if dry_run {
            let mut list = self.list();
            merge(&mut list)?;
            return Ok(count);
        }
        let replaced = self.change(merge)?;
        let present: BTreeSet<String> = self.read().iter().map(|c| c.id.clone()).collect();
        {
            let mut usage = self.usage();
            usage.renamed.retain(|from, _| !present.contains(from));
            for (from, to) in replaced {
                usage.rename_client(&from, &to);
            }
        }
        // The client list is on disk already: a restart must find both.
        self.save_usage();
        Ok(count)
    }

    pub fn call_started(&self, account: &str, client: Option<&str>) -> u64 {
        self.call_started_on(account, client, "")
    }

    /// A call to `model` starts: it also counts for its family's weekly window.
    /// Its ticket ends it with [`Self::call_finished`].
    pub fn call_started_on(&self, account: &str, client: Option<&str>, model: &str) -> u64 {
        let mut usage = self.usage();
        let client = usage.current(client.unwrap_or(""));
        usage.next_ticket += 1;
        let ticket = usage.next_ticket;
        usage.open.insert(
            ticket,
            OpenCall {
                account: account.to_owned(),
                client: client.clone(),
                model: model.to_owned(),
            },
        );
        *usage
            .running
            .entry(account.to_owned())
            .or_default()
            .entry(client.clone())
            .or_default() += 1;
        for (family, kind) in FAMILY_KINDS {
            if model.contains(family) {
                *usage
                    .running_family
                    .entry((account.to_owned(), kind))
                    .or_default()
                    .entry(client.clone())
                    .or_default() += 1;
            }
        }
        ticket
    }

    /// The call with this ticket ends with `weight`.
    pub fn call_finished(&self, ticket: u64, weight: f64) {
        let mut usage = self.usage();
        if let Some(call) = usage.open.remove(&ticket) {
            end_call(&mut usage, Some(ticket), &call, weight);
        }
    }

    pub fn call_ended(&self, account: &str, client: Option<&str>, weight: f64) {
        self.call_ended_on(account, client, weight, "");
    }

    /// A call to `model` ends without its ticket: the oldest such call that
    /// runs ends, or one that never was counted as running.
    pub fn call_ended_on(&self, account: &str, client: Option<&str>, weight: f64, model: &str) {
        let mut usage = self.usage();
        let call = OpenCall {
            account: account.to_owned(),
            client: usage.current(client.unwrap_or("")),
            model: model.to_owned(),
        };
        let ticket = usage
            .open
            .iter()
            .find(|(_, c)| {
                c.account == call.account && c.client == call.client && c.model == call.model
            })
            .map(|(ticket, _)| *ticket);
        if let Some(ticket) = ticket {
            usage.open.remove(&ticket);
        }
        end_call(&mut usage, ticket, &call, weight);
    }

    /// Attributes each rise of the account's windows since the last reading.
    pub fn observe(&self, snapshot: &QuotaSnapshot, now: i64) {
        let readings = readings(snapshot);
        if readings.is_empty() {
            return;
        }
        let observed_at = parse_timestamp(&snapshot.updated_at);
        let account = snapshot.account_id.as_str();
        // Clients that reach this account only by borrowing: their share of a
        // weekly rise is charged to their home account's week.
        let borrowers: BTreeMap<String, (String, f64)> = self
            .read()
            .iter()
            .filter(|c| !c.access.allows_in(snapshot.provider.as_str(), account))
            .filter_map(|c| {
                c.borrows
                    .get(account)
                    .map(|b| (c.id.clone(), (b.home.clone(), b.scale)))
            })
            .collect();
        let mut charges: Vec<(String, String, f64)> = vec![];
        let mut usage = self.usage();
        let usage = &mut *usage;
        let running: Vec<(String, f64)> = usage
            .running
            .get(account)
            .map(|r| r.iter().map(|(c, n)| (c.clone(), *n as f64)).collect())
            .unwrap_or_default();
        for reading in readings {
            let key = (account.to_owned(), reading.kind);
            let position = usage
                .windows
                .iter()
                .position(|w| w.account_id == account && w.kind == reading.kind);
            let window = match position {
                Some(index) => &mut usage.windows[index],
                None => {
                    // First sight: what was used before has no known origin.
                    usage.windows.push(WindowUsage {
                        account_id: account.to_owned(),
                        kind: reading.kind.to_owned(),
                        reset: reading.reset,
                        used: reading.used,
                        clients: BTreeMap::new(),
                        charged: BTreeMap::new(),
                        outside: 0.0,
                        observed_at: observed_at.map(|_| snapshot.updated_at.clone()),
                    });
                    usage.dirty = true;
                    continue;
                }
            };
            let previous = window.observed_at.as_deref().and_then(parse_timestamp);
            if let Some(observed_at) = observed_at {
                if previous.is_some_and(|previous| observed_at < previous) {
                    continue;
                }
                if window.observed_at.as_deref() != Some(snapshot.updated_at.as_str()) {
                    window.observed_at = Some(snapshot.updated_at.clone());
                    usage.dirty = true;
                }
            }
            // A provider can move a reset earlier as well as later. A manual
            // reset can leave its deadline intact and clear less than ten
            // points; keep small near-zero rounding disagreements protected.
            let new_window = reading.reset.abs_diff(window.reset) > RESET_TOLERANCE as u64
                || reading.used + NEW_WINDOW_DROP < window.used
                || (reading.used <= 1e-9 && window.used > ZERO_RESET_TOLERANCE);
            if new_window {
                // Old completions cannot charge a fresh budget. Other windows
                // retain their weights until their own rise or reset.
                usage.pending.remove(&key);
                usage.paid.remove(&key);
                for credits in usage.credits.values_mut() {
                    credits.remove(&key);
                }
                window.reset = reading.reset;
                window.used = 0.0;
                window.clients.clear();
                window.charged.clear();
                window.outside = 0.0;
                usage.dirty = true;
            }
            let delta = reading.used - window.used;
            // Family meters can stay stale for a day while calls go on, so
            // only account-wide readings bound the estimate when flat.
            if new_window || delta > 1e-9 {
                usage.flat_weight.remove(&key);
            } else if kind_family(reading.kind).is_none()
                && observed_at > previous
                && snapshot.error.is_none()
            {
                if let Some(pending) = usage.pending.get(&key) {
                    usage
                        .flat_weight
                        .insert(key.clone(), pending.values().sum());
                }
            }
            // A slightly lower reading is the other source's rounding: the
            // highest reading stays the base, so an oscillation counts once.
            if delta <= 1e-9 {
                continue;
            }
            let explained = usage
                .pending
                .get(&key)
                .is_some_and(|pending| !pending.is_empty());
            let weights: Vec<(String, f64)> = match usage.pending.remove(&key) {
                Some(pending) if !pending.is_empty() => {
                    let weight: f64 = pending.values().sum();
                    if weight > 0.0 && weight.is_finite() {
                        let rate = usage.rates.entry(key.clone()).or_default();
                        rate.0 += delta;
                        rate.1 += weight;
                        if rate.0 > RATE_HISTORY {
                            rate.0 /= 2.0;
                            rate.1 /= 2.0;
                        }
                    }
                    pending.into_iter().collect()
                }
                // A family's window only rises with calls to that family.
                _ if kind_family(reading.kind).is_some() => usage
                    .running_family
                    .get(&key)
                    .map(|r| r.iter().map(|(c, n)| (c.clone(), *n as f64)).collect())
                    .unwrap_or_default(),
                _ => running.clone(),
            };
            let total: f64 = weights.iter().map(|(_, w)| w).sum();
            if explained {
                usage.paid.remove(&key);
            } else if total > 0.0 {
                // Each running call holds its part of the rise until it ends.
                let family = kind_family(reading.kind);
                for (ticket, _) in usage.open.iter().filter(|(_, c)| {
                    c.account == account && family.is_none_or(|f| c.model.contains(f))
                }) {
                    *usage
                        .credits
                        .entry(*ticket)
                        .or_default()
                        .entry(key.clone())
                        .or_default() += delta / total;
                }
            }
            if total > 0.0 {
                for (client, weight) in &weights {
                    *window.clients.entry(client.clone()).or_default() += delta * weight / total;
                    if reading.kind == "weekly" {
                        if let Some((home, scale)) = borrowers.get(client) {
                            charges.push((
                                home.clone(),
                                client.clone(),
                                delta * weight / total * scale,
                            ));
                        }
                    }
                }
            } else {
                window.outside += delta;
            }
            window.used = reading.used;
            usage.dirty = true;
        }
        for (home, client, points) in charges {
            if let Some(window) = usage
                .windows
                .iter_mut()
                .find(|w| w.account_id == home && w.kind == "weekly" && w.reset > now)
            {
                *window.charged.entry(client).or_default() += points;
                usage.dirty = true;
            }
        }
        // Windows that ended a day ago have nothing left to tell.
        let before = usage.windows.len();
        usage.windows.retain(|w| w.reset > now - 86_400);
        usage.dirty |= usage.windows.len() != before;
    }

    /// Drops the usage of accounts that no longer exist.
    pub fn forget_accounts(&self, existing: &BTreeSet<String>) {
        let mut usage = self.usage();
        let before = usage.windows.len();
        usage.windows.retain(|w| existing.contains(&w.account_id));
        usage.pending.retain(|(id, _), _| existing.contains(id));
        usage.flat_weight.retain(|(id, _), _| existing.contains(id));
        usage.paid.retain(|(id, _), _| existing.contains(id));
        for credits in usage.credits.values_mut() {
            credits.retain(|(id, _), _| existing.contains(id));
        }
        usage.dirty |= usage.windows.len() != before;
    }

    pub fn save_usage(&self) {
        let _write = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = {
            let mut usage = self.usage();
            if !usage.dirty {
                return;
            }
            usage.dirty = false;
            serde_json::to_vec(&usage.windows).unwrap_or_default()
        };
        if let Err(error) = write_private(&self.usage_path, &bytes) {
            tracing::warn!(%error, "client usage was not saved");
        }
    }

    /// Current windows with their attribution.
    pub fn usage_report(&self, now: i64) -> Vec<WindowUsage> {
        self.usage()
            .windows
            .iter()
            .filter(|w| w.reset > now)
            .cloned()
            .collect()
    }

    /// Effective holders that may actually use this account.
    fn holders(&self, pool: &str, account: &str) -> Vec<(String, f64)> {
        self.read()
            .iter()
            .filter(|c| c.access.allows_in(pool, account))
            .filter_map(|c| c.share_for(pool, account).map(|s| (c.id.clone(), s)))
            .collect()
    }

    /// Attributed usage, remaining budget and whether shares forbid another call.
    /// `last_seventh` frees unused reservations in the last seventh of longer windows.
    /// Overbooking removes reservations and caps each holder at its own share.
    /// Physical exhaustion stays the scheduler's responsibility (including credits).
    fn budget(
        &self,
        holders: &[(String, f64)],
        me: &str,
        account: &str,
        reading: &Reading,
        now: i64,
        last_seventh: bool,
    ) -> Budget {
        // Borrowed accounts charge their borrowers on this account's week.
        let lent: Vec<(String, String, f64)> = if reading.kind == "weekly" {
            self.read()
                .iter()
                .flat_map(|c| {
                    c.borrows
                        .iter()
                        .filter(|(_, b)| b.home == account)
                        .map(|(id, b)| (c.id.clone(), id.clone(), b.scale))
                })
                .collect()
        } else {
            vec![]
        };
        let usage = self.usage();
        let window = usage.windows.iter().find(|w| {
            w.account_id == account
                && w.kind == reading.kind
                && (w.reset - reading.reset).abs() <= RESET_TOLERANCE
        });
        // Calls the reading has not shown yet count as their estimate.
        let unseen = if window.is_some() {
            usage.unseen(account, reading.kind)
        } else {
            BTreeMap::new()
        };
        let charged_by = |id: &str| {
            let Some(window) = window else {
                return 0.0;
            };
            window.charged.get(id).copied().unwrap_or(0.0)
                + lent
                    .iter()
                    .filter(|(client, _, _)| client == id)
                    .map(|(_, borrowed, scale)| {
                        usage
                            .unseen(borrowed, "weekly")
                            .get(id)
                            .copied()
                            .unwrap_or(0.0)
                            * scale
                    })
                    .sum::<f64>()
        };
        let used_by = |id: &str| {
            window
                .and_then(|w| w.clients.get(id))
                .copied()
                .unwrap_or(0.0)
                + unseen.get(id).copied().unwrap_or(0.0)
                + charged_by(id)
        };
        let mine = used_by(me);
        let physical = (100.0 - reading.used - unseen.values().sum::<f64>()).max(0.0);
        let overbooked = holders.iter().map(|(_, s)| s).sum::<f64>() > 100.0 + 1e-9;
        // A borrower is held to its own share: the home week it was charged
        // for stays free for the other holders. A whole share caps nothing
        // the account does not: physical exhaustion is the scheduler's.
        let borrowing = charged_by(me) > 1e-9;
        let cap = if reading.kind == "five-hour" || overbooked || borrowing {
            holders
                .iter()
                .find(|(id, _)| id == me)
                .filter(|(_, s)| borrowing || *s < 100.0 - 1e-9)
                .map(|(_, s)| (s - mine).max(0.0))
        } else {
            None
        };
        let reserved_until = if last_seventh && reading.kind != "five-hour" {
            // Family windows are weekly. Round down the duration so release
            // never starts a second before the last seventh.
            let length = window_seconds(reading.kind).unwrap_or(604_800.0);
            reading.reset - (length / 7.0) as i64
        } else {
            reading.reset
        };
        let reserved = if overbooked || now >= reserved_until {
            0.0
        } else {
            holders
                .iter()
                .filter(|(id, _)| id != me)
                .map(|(id, share)| (share - used_by(id)).max(0.0))
                .sum()
        };
        let remaining = (physical - reserved).max(0.0);
        let blocked_until = if cap.is_some_and(|c| c <= 1e-9) {
            Some(reading.reset)
        } else if reserved > 0.0 && physical <= reserved + 1e-9 {
            Some(reserved_until)
        } else {
            None
        };
        Budget {
            mine,
            remaining: cap.map_or(remaining, |c| remaining.min(c)),
            blocked_until,
        }
    }

    /// The first time all applicable shares allow another call. The final
    /// hours of the longest window lift longer limits but never five-hour ones.
    pub fn share_blocks(
        &self,
        client: Option<&Client>,
        account: &AccountCredential,
        snapshot: Option<&QuotaSnapshot>,
        now: i64,
        release: impl Into<Release>,
    ) -> Option<i64> {
        self.share_blocks_for(client, account, snapshot, now, release, "")
    }

    /// [`Self::share_blocks`] for a call to `model`: the weekly window of the
    /// model's family (Fable, Opus, Sonnet) is split by the same shares, and
    /// holds back only calls to that family.
    pub fn share_blocks_for(
        &self,
        client: Option<&Client>,
        account: &AccountCredential,
        snapshot: Option<&QuotaSnapshot>,
        now: i64,
        release: impl Into<Release>,
        model: &str,
    ) -> Option<i64> {
        let snapshot = snapshot?;
        let holders = self.holders(account.pool(), &account.id);
        if holders.is_empty() {
            return None;
        }
        let release = release.into();
        let me = self
            .usage()
            .current(client.map(|c| c.id.as_str()).unwrap_or(""));
        let mut short = now;
        let mut longer = now;
        for reading in readings(snapshot) {
            if reading.reset <= now || !kind_counts(reading.kind, model) {
                continue;
            }
            let budget = self.budget(
                &holders,
                &me,
                &account.id,
                &reading,
                now,
                release.last_seventh,
            );
            if let Some(until) = budget.blocked_until {
                if reading.kind == "five-hour" {
                    short = until;
                } else {
                    longer = longer.max(until);
                }
            }
        }
        // A release can start before the five-hour cap lifts, or even
        // finish by then. Check the same longest-window rule as the view.
        if longer > short && release.before_reset > 0 {
            for window in &snapshot.windows {
                let Some(reset) = window.reset_at.as_deref().and_then(parse_timestamp) else {
                    continue;
                };
                let at = short.max(reset.unix_timestamp() - release.before_reset);
                if at < longer && snapshot.longest_window_ends_within(release.before_reset, at) {
                    longer = at;
                }
            }
        }
        let retry = short.max(longer);
        (retry > now).then_some(retry)
    }

    /// Holders see their remaining budget as a fraction of their own total.
    /// Other clients see the account percentage they can still spend.
    /// Keep raw measurements when no reservation affects the balance.
    pub fn client_view(
        &self,
        client: &Client,
        mut snapshot: QuotaSnapshot,
        pool: &str,
        now: i64,
        release: impl Into<Release>,
    ) -> QuotaSnapshot {
        let holders = self.holders(pool, &snapshot.account_id);
        if holders.is_empty() {
            return snapshot;
        }
        let holder = holders.iter().any(|(id, _)| id == &client.id);
        // A whole share caps nothing below the account unless the client
        // borrows through it, as in `budget`: show it raw rather than an
        // estimate a newer reading has not bounded yet.
        let borrowing = client
            .borrows
            .values()
            .any(|borrow| borrow.home == snapshot.account_id)
            || self.usage().windows.iter().any(|window| {
                window.account_id == snapshot.account_id
                    && window.charged.get(&client.id).is_some_and(|c| *c > 1e-9)
            });
        if !borrowing
            && holders
                .iter()
                .any(|(id, share)| id == &client.id && *share >= 100.0 - 1e-9)
        {
            return snapshot;
        }
        let release = release.into();
        let weekly_free = snapshot.longest_window_ends_within(release.before_reset, now);
        let account = snapshot.account_id.clone();
        let readings = readings(&snapshot);
        for window in &mut snapshot.windows {
            let Some(kind) = share_kind(&window.id) else {
                continue;
            };
            let Some(reading) = readings.iter().find(|r| r.kind == kind) else {
                continue;
            };
            if reading.reset <= now || (weekly_free && reading.kind != "five-hour") {
                continue;
            }
            let budget = self.budget(
                &holders,
                &client.id,
                &account,
                reading,
                now,
                release.last_seventh,
            );
            let remaining = if budget.blocked_until.is_some() {
                0.0
            } else if !holder {
                if budget.remaining >= 100.0 - reading.used {
                    continue;
                }
                budget.remaining
            } else if budget.mine + budget.remaining <= 1e-9 {
                0.0
            } else {
                100.0 - (budget.mine / (budget.mine + budget.remaining) * 100.0).clamp(0.0, 100.0)
            };
            window.remaining_percent = Some(remaining);
            window.used = None;
            window.limit = None;
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscriptions::{QuotaWindow, SubscriptionProvider};

    const NOW: i64 = 2_000_000_000;

    fn clients() -> (tempfile::TempDir, Clients) {
        let directory = tempfile::TempDir::new().unwrap();
        let clients = Clients::open(directory.path()).unwrap();
        (directory, clients)
    }

    fn named(name: &str) -> ClientPatch {
        ClientPatch {
            name: Some(name.into()),
            ..ClientPatch::default()
        }
    }

    fn snapshot(account: &str, used: f64, reset: i64) -> QuotaSnapshot {
        QuotaSnapshot {
            account_id: account.into(),
            provider: SubscriptionProvider::Claude,
            windows: vec![QuotaWindow {
                id: "weekly".into(),
                label: "Weekly".into(),
                remaining_percent: Some(100.0 - used),
                reset_at: Some(
                    time::OffsetDateTime::from_unix_timestamp(reset)
                        .unwrap()
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap(),
                ),
                used: None,
                limit: None,
            }],
            updated_at: crate::subscriptions::now(),
            error: None,
            subscription: None,
            credits: vec![],
            verification_required: false,
            verification_available: false,
        }
    }

    fn account(id: &str) -> AccountCredential {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "provider": "claude", "access_token": "fixture",
            "enabled": true, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn bearer(key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
        headers
    }

    #[test]
    fn shares_totaling_100_despite_float_rounding_keep_their_reservations() {
        let (_dir, clients) = clients();
        for percent in [0.2, 83.9, 15.9] {
            clients
                .create(ClientPatch {
                    shares: Some([("claude".into(), percent)].into()),
                    ..named(&format!("holder {percent}"))
                })
                .unwrap();
        }
        let (unshared, _) = clients.create(named("unshared")).unwrap();
        let reset = NOW + 3 * 86_400;
        let full = snapshot("a", 99.0, reset);
        clients.observe(&full, NOW);
        assert_eq!(
            clients.share_blocks(Some(&unshared), &account("a"), Some(&full), NOW, 0),
            Some(reset - 86_400)
        );
    }

    #[test]
    fn fresh_weekly_readings_bound_a_rate_learned_from_one_tick() {
        let (_dir, clients) = clients();
        let holder = |name: &str, percent| {
            clients
                .create(ClientPatch {
                    shares: Some([("claude".into(), percent)].into()),
                    ..named(name)
                })
                .unwrap()
                .0
        };
        let big = holder("big", 95.0);
        let small = holder("small", 10.0);
        let reset = NOW + 3 * 86_400;
        let read = |used, t| observed_at(snapshot("a", used, reset), NOW + t);
        clients.observe(&read(56.0, 0), NOW);
        clients.call_ended("a", Some(&big.id), 1.0);
        let tick = read(57.0, 1);
        clients.observe(&tick, NOW + 1);
        clients.call_ended("a", Some(&big.id), 44.0);
        clients.observe(&tick, NOW + 2);
        let left = |c: &Client, q| {
            clients.client_view(c, q, "claude", NOW + 3, 0).windows[0]
                .remaining_percent
                .unwrap()
        };
        // A replay of the old reading says nothing about the newer calls.
        assert_eq!(left(&big, tick), 0.0);
        let fresh = read(57.0, 3);
        clients.observe(&fresh, NOW + 3);
        assert!(left(&big, fresh.clone()) > 0.0);
        assert_eq!(
            clients.share_blocks(Some(&big), &account("a"), Some(&fresh), NOW + 3, 0),
            None
        );
        // Keep the weights for the actual rise, including calls by another holder.
        clients.call_ended("a", Some(&small.id), 44.0);
        let next = read(59.0, 4);
        clients.observe(&next, NOW + 4);
        let report = clients.usage_report(NOW);
        assert_eq!(report[0].clients[&big.id], 2.0);
        assert_eq!(report[0].clients[&small.id], 1.0);
    }

    #[test]
    fn stale_weekly_estimate_cannot_exhaust_a_full_share() {
        let (_dir, clients) = clients();
        let holder = |name: &str, percent| {
            clients
                .create(ClientPatch {
                    shares: Some([("claude".into(), percent)].into()),
                    ..named(name)
                })
                .unwrap()
                .0
        };
        let big = holder("big", 100.0);
        let small = holder("small", 10.0);
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&big.id), 57.0);
        let q = snapshot("a", 57.0, reset);
        clients.observe(&q, NOW);
        clients.call_ended("a", Some(&big.id), 44.0);
        let blocked = |c| clients.share_blocks(Some(c), &account("a"), Some(&q), NOW, 0);
        assert_eq!(blocked(&big), None);
        clients.call_ended("a", Some(&small.id), 10.0);
        assert_eq!(blocked(&small), Some(reset));
    }

    #[test]
    fn a_light_tick_cannot_hold_a_whole_share_until_the_weekly_reset() {
        // 2026-12-16: one client held 100 % of an account, another 10 %. A
        // tick learned from a light call priced each later call at a whole
        // point, so the whole share was refused until the reset with 43 % of
        // the week left.
        let (_dir, clients) = clients();
        let holder = |name: &str, percent| {
            clients
                .create(ClientPatch {
                    account_shares: Some([("a".into(), percent)].into()),
                    ..named(name)
                })
                .unwrap()
                .0
        };
        let whole = holder("whole", 100.0);
        let part = holder("part", 10.0);
        let reset = NOW + 3 * 86_400;
        let read = |used, t| observed_at(snapshot("a", used, reset), NOW + t);
        clients.observe(&read(56.0, 0), NOW);
        clients.call_ended("a", Some(&whole.id), 1.0);
        clients.observe(&read(57.0, 1), NOW + 1);
        clients.call_ended("a", Some(&whole.id), 120.0);
        let blocks = |c: &Client, q: &QuotaSnapshot| {
            clients.share_blocks(Some(c), &account("a"), Some(q), NOW + 2, 0)
        };
        let replay = read(57.0, 1);
        assert_eq!(blocks(&whole, &replay), None);
        let shown = clients.client_view(&whole, replay.clone(), "claude", NOW + 2, 0);
        assert_eq!(shown.windows[0].remaining_percent, Some(43.0));
        // A partial holder is still held to its own share by the estimate.
        clients.call_ended("a", Some(&part.id), 12.0);
        assert_eq!(blocks(&part, &replay), Some(reset));
        // A newer flat reading proves those calls cost under one point.
        let fresh = read(57.0, 2);
        clients.observe(&fresh, NOW + 2);
        assert_eq!(blocks(&part, &fresh), None);
        let left = clients
            .client_view(&whole, fresh, "claude", NOW + 2, 0)
            .windows[0]
            .remaining_percent
            .unwrap();
        assert!(
            left > 40.0,
            "the week's remainder is back in view, got {left}"
        );
    }

    #[test]
    fn a_whole_share_shows_an_estimate_only_while_borrowing_through_its_account() {
        let (_dir, clients) = clients();
        let make = |name: &str, shares: &[(&str, f64)], borrow: (&str, &str)| {
            clients
                .create(ClientPatch {
                    account_shares: Some(shares.iter().map(|(a, s)| ((*a).into(), *s)).collect()),
                    borrows: Some(
                        [(
                            borrow.0.to_owned(),
                            Borrow {
                                home: borrow.1.into(),
                                scale: 1.0,
                            },
                        )]
                        .into(),
                    ),
                    ..named(name)
                })
                .unwrap()
                .0
        };
        // Borrows elsewhere, against another home: nothing is charged to a.
        let roams = make("roams", &[("a", 100.0), ("h", 50.0)], ("b", "h"));
        // Borrows with a as its home: its share of a is a real cap.
        let home = make("home", &[("a", 100.0)], ("c", "a"));
        let reset = NOW + 3 * 86_400;
        let read = |used, t| observed_at(snapshot("a", used, reset), NOW + t);
        clients.observe(&read(56.0, 0), NOW);
        clients.call_ended("a", Some(&roams.id), 1.0);
        clients.observe(&read(57.0, 1), NOW + 1);
        clients.call_ended("a", Some(&roams.id), 120.0);
        let left = |c: &Client| {
            clients
                .client_view(c, read(57.0, 1), "claude", NOW + 2, 0)
                .windows[0]
                .remaining_percent
                .unwrap()
        };
        assert_eq!(left(&roams), 43.0);
        assert!(left(&home) < 43.0, "a borrower through a sees the estimate");
    }

    #[test]
    fn a_flat_five_hour_reading_bounds_a_rate_learned_from_one_tick() {
        let (_dir, clients) = clients();
        let half = clients
            .create(ClientPatch {
                account_shares: Some([("a".into(), 50.0)].into()),
                ..named("half")
            })
            .unwrap()
            .0;
        let weekly_reset = NOW + 3 * 86_400;
        let reset = NOW + 3 * 3600;
        let read = |used, t| {
            let mut q = snapshot("a", 20.0, weekly_reset);
            let mut short = snapshot("a", used, reset).windows.remove(0);
            short.id = "five-hour".into();
            q.windows.push(short);
            observed_at(q, NOW + t)
        };
        clients.observe(&read(19.0, 0), NOW);
        clients.call_ended("a", Some(&half.id), 1.0);
        clients.observe(&read(20.0, 1), NOW + 1);
        clients.call_ended("a", Some(&half.id), 60.0);
        let blocks = |q: &QuotaSnapshot| {
            clients.share_blocks(Some(&half), &account("a"), Some(q), NOW + 2, 0)
        };
        assert_eq!(blocks(&read(20.0, 1)), Some(reset));
        let fresh = read(20.0, 2);
        clients.observe(&fresh, NOW + 2);
        assert_eq!(blocks(&fresh), None);
    }

    #[test]
    fn calls_since_the_last_rise_count_in_full_against_the_others_part() {
        // 2026-11-29: the first point spent after a rise was ignored, so a
        // busy 92 % holder ended 1.2 points inside the parents' 8 %.
        let (_dir, clients) = clients();
        let (big, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 92.0)].into()),
                ..named("big")
            })
            .unwrap();
        let (small, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 8.0)].into()),
                ..named("small")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        // One unit of weight explains 90 points: 0.01 costs 0.9.
        clients.call_ended("a", Some(&big.id), 1.0);
        let reading = snapshot("a", 90.0, reset);
        clients.observe(&reading, NOW);
        let blocks =
            |c: &Client| clients.share_blocks(Some(c), &account("a"), Some(&reading), NOW, 0);
        clients.call_ended("a", Some(&big.id), 0.01);
        clients.call_ended("a", Some(&big.id), 0.01);
        // 1.8 points since the rise: 8.2 left, above the 8 small holds.
        assert_eq!(blocks(&big), None);
        clients.call_ended("a", Some(&big.id), 0.01);
        // 2.7 points: 7.3 left, inside small's part.
        assert_eq!(blocks(&big), Some(reset - 86_400));
        assert_eq!(blocks(&small), None);
    }

    #[test]
    fn a_rise_given_to_a_running_call_is_not_counted_again_when_it_ends() {
        let (_dir, clients) = clients();
        let (large, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 93.0)].into()),
                ..named("large")
            })
            .unwrap();
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 7.0)].into()),
                ..named("small")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&large.id), 91.0);
        clients.observe(&snapshot("a", 91.0, reset), NOW);
        // The next point rises while a call runs: it is that call's.
        clients.call_started("a", Some(&large.id));
        let reading = snapshot("a", 92.0, reset);
        clients.observe(&reading, NOW);
        let blocks = || clients.share_blocks(Some(&large), &account("a"), Some(&reading), NOW, 0);
        assert_eq!(blocks(), None);
        clients.call_ended("a", Some(&large.id), 1.0);
        clients.observe(&reading, NOW);
        // 92 of its 93 are spent, not 93: the ended call is in the reading.
        assert_eq!(blocks(), None);
        // What runs after that rise still counts in full.
        clients.call_ended("a", Some(&large.id), 1.0);
        assert_eq!(blocks(), Some(reset - 86_400));
    }

    #[test]
    fn a_running_call_credit_never_hides_a_later_call() {
        let (_dir, clients) = clients();
        let (large, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 93.0)].into()),
                ..named("large")
            })
            .unwrap();
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 7.0)].into()),
                ..named("small")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&large.id), 91.0);
        clients.observe(&snapshot("a", 91.0, reset), NOW);
        // The point to 92 rises while call `old` runs.
        let old = clients.call_started("a", Some(&large.id));
        let reading = snapshot("a", 92.0, reset);
        clients.observe(&reading, NOW);
        let blocks = || clients.share_blocks(Some(&large), &account("a"), Some(&reading), NOW, 0);
        // A call started after that rise ends first: its point is new.
        let new = clients.call_started("a", Some(&large.id));
        clients.call_finished(new, 1.0);
        clients.observe(&reading, NOW);
        assert_eq!(blocks(), Some(reset - 86_400));
        // The old call ends: its point was in the reading, nothing more.
        clients.call_finished(old, 1.0);
        assert_eq!(blocks(), Some(reset - 86_400));
    }

    #[test]
    fn a_credit_pays_no_more_than_its_call_cost() {
        let (_dir, clients) = clients();
        let (large, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 93.0)].into()),
                ..named("large")
            })
            .unwrap();
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 7.0)].into()),
                ..named("small")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&large.id), 91.0);
        clients.observe(&snapshot("a", 91.0, reset), NOW);
        let cheap = clients.call_started("a", Some(&large.id));
        let reading = snapshot("a", 92.0, reset);
        clients.observe(&reading, NOW);
        // The rise gave it a point, but it cost a tenth: the rest stays unpaid.
        clients.call_finished(cheap, 0.1);
        clients.call_ended("a", Some(&large.id), 1.0);
        let blocks = clients.share_blocks(Some(&large), &account("a"), Some(&reading), NOW, 0);
        assert_eq!(blocks, Some(reset - 86_400));
    }

    #[test]
    fn two_rises_during_one_call_pay_no_more_than_its_cost() {
        let (_dir, clients) = clients();
        let (large, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 93.0)].into()),
                ..named("large")
            })
            .unwrap();
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 7.0)].into()),
                ..named("small")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&large.id), 90.0);
        clients.observe(&snapshot("a", 90.0, reset), NOW);
        let old = clients.call_started("a", Some(&large.id));
        clients.observe(&snapshot("a", 91.0, reset), NOW);
        let reading = snapshot("a", 92.0, reset);
        clients.observe(&reading, NOW);
        // Two points rose while it ran, but it cost one: one is paid.
        clients.call_finished(old, 1.0);
        let new = clients.call_started("a", Some(&large.id));
        clients.call_finished(new, 1.0);
        let blocks = clients.share_blocks(Some(&large), &account("a"), Some(&reading), NOW, 0);
        assert_eq!(blocks, Some(reset - 86_400));
    }

    #[test]
    fn restore_rejects_colliding_account_overrides_without_changing_clients() {
        for mapped_orphan in [false, true] {
            let (dir, clients) = clients();
            let (original, _) = clients.create(named("unchanged")).unwrap();
            let before = std::fs::read(dir.path().join(".clients")).unwrap();
            let mut restored = original.clone();
            restored.name = "restored".into();
            restored.account_shares = [("a".into(), 10.0), ("b".into(), 95.0)].into();
            let mapping = if mapped_orphan {
                [("a".into(), "c".into()), ("b".into(), "c".into())].into()
            } else {
                [("a".into(), "b".into())].into()
            };
            for dry_run in [true, false] {
                let error = clients
                    .restore(vec![restored.clone()], &mapping, dry_run)
                    .unwrap_err();
                assert!(error.contains("conflicting account shares"), "{error}");
                assert_eq!(clients.list(), vec![original.clone()]);
                assert_eq!(std::fs::read(dir.path().join(".clients")).unwrap(), before);
            }
        }
    }

    #[test]
    fn overbooked_95_plus_10_shares_are_accepted() {
        let (_dir, clients) = clients();
        for percent in [95.0, 10.0] {
            clients
                .create(ClientPatch {
                    name: Some(format!("holder {percent}")),
                    shares: Some([("claude".to_owned(), percent)].into()),
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(clients.list().len(), 2);
        let (_target_dir, target) = self::clients();
        target
            .restore(clients.list(), &BTreeMap::new(), true)
            .unwrap();
        target
            .restore(clients.list(), &BTreeMap::new(), false)
            .unwrap();
        assert_eq!(target.list().len(), 2);
    }

    #[test]
    fn account_shares_json_is_accepted_and_listed() {
        let (_dir, clients) = clients();
        let patch: ClientPatch = serde_json::from_value(serde_json::json!({
            "name": "account holder", "account_shares": {"a": 10.0}
        }))
        .unwrap();
        let (client, _) = clients.create(patch).unwrap();
        assert_eq!(client.public()["account_shares"]["a"], 10.0);
    }

    #[test]
    fn removing_access_drops_the_shares_it_reached() {
        let (dir, clients) = clients();
        let (diogo, _) = clients
            .create(ClientPatch {
                access: Some(Access {
                    all: false,
                    pools: BTreeSet::new(),
                    accounts: ["a".to_owned(), "b".to_owned()].into(),
                }),
                shares: Some([("claude".into(), 20.0), ("codex".into(), 30.0)].into()),
                account_shares: Some([("a".into(), 50.0), ("b".into(), 10.0)].into()),
                ..named("diogo")
            })
            .unwrap();
        let (owner, _) = clients
            .create(ClientPatch {
                account_shares: Some([("a".into(), 50.0)].into()),
                ..named("owner")
            })
            .unwrap();
        let mut codex = account("c");
        codex.provider = SubscriptionProvider::Codex;
        let accounts = [
            account("a").summary(),
            account("b").summary(),
            codex.summary(),
        ];
        clients
            .update(
                &diogo.id,
                ClientPatch {
                    access: Some(Access {
                        all: false,
                        pools: BTreeSet::new(),
                        accounts: ["b".to_owned()].into(),
                    }),
                    ..ClientPatch::default()
                },
            )
            .unwrap();
        clients.drop_unreachable_shares(&accounts).unwrap();
        for list in [clients.list(), Clients::open(dir.path()).unwrap().list()] {
            let kept = list.iter().find(|c| c.id == diogo.id).unwrap();
            assert_eq!(kept.account_shares, [("b".to_owned(), 10.0)].into());
            assert_eq!(kept.shares, [("claude".to_owned(), 20.0)].into());
            let all = list.iter().find(|c| c.id == owner.id).unwrap();
            assert_eq!(all.account_shares, [("a".to_owned(), 50.0)].into());
        }
    }

    #[test]
    fn a_kept_old_key_stays_the_same_client_until_it_is_ended() {
        let (dir, clients) = clients();
        let (nuno, first) = clients.create(named("nuno")).unwrap();
        let rotate = |keep_old_key| ClientPatch {
            rotate_key: true,
            keep_old_key,
            ..Default::default()
        };
        let second = clients.update(&nuno.id, rotate(true)).unwrap().1.unwrap();
        let reopened = Clients::open(dir.path()).unwrap();
        for key in [&first, &second] {
            assert_eq!(clients.authenticate(&bearer(key)).unwrap().id, nuno.id);
            assert_eq!(reopened.authenticate(&bearer(key)).unwrap().id, nuno.id);
        }
        let end = ClientPatch {
            end_old_key: true,
            ..Default::default()
        };
        clients.update(&nuno.id, end).unwrap();
        assert_eq!(clients.authenticate(&bearer(&first)), Err(Refusal::Unknown));
        assert!(clients.authenticate(&bearer(&second)).is_ok());
        let third = clients.update(&nuno.id, rotate(true)).unwrap().1.unwrap();
        assert!(clients.update(&nuno.id, rotate(true)).is_err());
        clients.update(&nuno.id, rotate(false)).unwrap();
        for key in [&second, &third] {
            assert_eq!(clients.authenticate(&bearer(key)), Err(Refusal::Unknown));
        }
        let alone = ClientPatch {
            keep_old_key: true,
            ..Default::default()
        };
        assert!(clients.update(&nuno.id, alone).is_err());
    }

    /// 2026-12-30: two keys of one person were two clients with 20 % and 72 %
    /// of an account; one key showed 99 % left while the account had 69 %.
    #[test]
    fn a_client_that_takes_over_a_key_takes_its_usage() {
        let (dir, clients) = clients();
        let share = |name: &str, percent| ClientPatch {
            name: Some(name.into()),
            account_shares: Some([("a".to_owned(), percent)].into()),
            ..Default::default()
        };
        let (nuno, _) = clients.create(share("nuno", 20.0)).unwrap();
        let (twin, old_key) = clients.create(share("twin", 72.0)).unwrap();
        clients.create(share("parents", 8.0)).unwrap();
        let reset = NOW + 6 * 86_400;
        let left = |client: &Client, used| {
            clients
                .client_view(client, snapshot("a", used, reset), "claude", NOW, 0)
                .windows[0]
                .remaining_percent
                .unwrap()
        };
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&twin.id), 1.0);
        clients.observe(&snapshot("a", 31.0, reset), NOW);
        assert_eq!(left(&nuno, 31.0), 100.0);

        let ticket = clients.call_started("a", Some(&twin.id));
        let mut whole = nuno.clone();
        whole.account_shares = [("a".to_owned(), 92.0)].into();
        whole.old_key_hash = Some(twin.key_hash.clone());
        whole.old_key_hint = Some(twin.key_hint.clone());
        let none = BTreeMap::new();
        clients.restore(vec![whole.clone()], &none, true).unwrap();
        assert_eq!(clients.list().len(), 3);
        clients.restore(vec![whole.clone()], &none, false).unwrap();
        assert_eq!(clients.list().len(), 2);
        let found = clients.authenticate(&bearer(&old_key)).unwrap();
        assert_eq!(found.id, nuno.id);
        let expected = 61.0 / 92.0 * 100.0;
        assert!((left(&found, 31.0) - expected).abs() < 1e-6);

        // A restart right after the restore finds the usage moved.
        let saved = Clients::open(dir.path()).unwrap().usage_report(NOW);
        assert_eq!(saved[0].clients, [(nuno.id.clone(), 31.0)].into());

        // Calls begun, or only authenticated, under the old client count for
        // the new one and are not refused.
        let read = snapshot("a", 31.0, reset);
        let blocked = clients.share_blocks(Some(&twin), &account("a"), Some(&read), NOW, 0);
        assert_eq!(blocked, None);
        clients.call_finished(ticket, 1.0);
        let late = clients.call_started("a", Some(&twin.id));
        clients.call_finished(late, 1.0);
        clients.observe(&snapshot("a", 33.0, reset), NOW);
        clients.save_usage();
        let saved = Clients::open(dir.path()).unwrap().usage_report(NOW);
        assert_eq!(saved[0].clients, [(nuno.id.clone(), 33.0)].into());
    }

    #[test]
    fn restoring_a_client_by_its_old_key_never_removes_a_current_one() {
        for order in [[0, 1], [1, 0]] {
            let (_dir, clients) = clients();
            let (mut nuno, key) = clients.create(named("nuno")).unwrap();
            let (twin, old_key) = clients.create(named("twin")).unwrap();
            nuno.old_key_hash = Some(twin.key_hash.clone());
            let bundle = [nuno.clone(), twin.clone()];
            let restored = order.map(|i| bundle[i].clone()).to_vec();
            let none = BTreeMap::new();
            clients.restore(restored, &none, false).unwrap();
            assert_eq!(clients.authenticate(&bearer(&key)).unwrap().id, nuno.id);
            assert!(clients.authenticate(&bearer(&old_key)).is_ok());
            // The twin alone takes back its key, and nothing else.
            clients.restore(vec![twin.clone()], &none, false).unwrap();
            assert_eq!(clients.authenticate(&bearer(&key)).unwrap().id, nuno.id);
            let found = clients.authenticate(&bearer(&old_key)).unwrap();
            assert_eq!(found.id, twin.id);
        }
    }

    #[test]
    fn overbooking_is_first_consumer_wins_and_each_holder_has_a_cap() {
        for small_first in [false, true] {
            let (_dir, clients) = clients();
            let mut holders = vec![];
            for percent in [95.0, 10.0] {
                holders.push(
                    clients
                        .create(ClientPatch {
                            name: Some(format!("holder {percent}")),
                            shares: Some([("claude".into(), percent)].into()),
                            ..Default::default()
                        })
                        .unwrap()
                        .0,
                );
            }
            let (unshared, _) = clients.create(named("unshared")).unwrap();
            let a = account("a");
            let reset = NOW + 3 * 86_400;
            clients.observe(&snapshot("a", 0.0, reset), NOW);
            let (first, next, amount, leftover) = if small_first {
                (&holders[1], &holders[0], 10.0, 90.0)
            } else {
                (&holders[0], &holders[1], 95.0, 5.0)
            };
            clients.call_ended("a", Some(&first.id), 1.0);
            let after = snapshot("a", amount, reset);
            clients.observe(&after, NOW);
            assert_eq!(
                clients.share_blocks(Some(first), &a, Some(&after), NOW, 0),
                Some(reset)
            );
            assert_eq!(
                clients
                    .client_view(first, after.clone(), "claude", NOW, 0)
                    .windows[0]
                    .remaining_percent,
                Some(0.0)
            );
            assert_eq!(
                clients.share_blocks(Some(next), &a, Some(&after), NOW, 0),
                None
            );
            assert_eq!(
                clients.share_blocks(Some(&unshared), &a, Some(&after), NOW, 0),
                None
            );
            assert_eq!(
                clients
                    .client_view(&unshared, after.clone(), "claude", NOW, 0)
                    .windows[0]
                    .remaining_percent,
                Some(leftover)
            );
            // The last seventh frees reservations, but does not remove overbooked caps.
            let late = reset - 3600;
            assert_eq!(
                clients.share_blocks(Some(first), &a, Some(&after), late, 0),
                Some(reset)
            );
            assert_eq!(
                clients.share_blocks(Some(first), &a, Some(&after), late, 7200),
                None
            );
            assert_eq!(
                clients
                    .client_view(first, after, "claude", late, 7200)
                    .windows[0]
                    .remaining_percent,
                Some(leftover)
            );
            clients.call_ended("a", Some(&next.id), 1.0);
            let full = snapshot("a", 100.0, reset);
            clients.observe(&full, NOW);
            assert_eq!(
                clients.client_view(next, full, "claude", NOW, 0).windows[0].remaining_percent,
                Some(0.0)
            );
            // A new window clears the cap's attributed usage.
            let fresh = snapshot("a", 0.0, reset + 7 * 86_400);
            clients.observe(&fresh, NOW);
            assert_eq!(
                clients.share_blocks(Some(first), &a, Some(&fresh), NOW, 0),
                None
            );
        }
    }

    #[test]
    fn account_overrides_replace_pool_shares_and_only_authorized_holders_count() {
        let (_dir, clients) = clients();
        let (holder, _) = clients
            .create(ClientPatch {
                name: Some("holder".into()),
                shares: Some([("claude".into(), 95.0)].into()),
                account_shares: Some([("a".into(), 10.0)].into()),
                ..Default::default()
            })
            .unwrap();
        clients
            .create(ClientPatch {
                name: Some("restricted".into()),
                shares: Some([("claude".into(), 95.0)].into()),
                access: Some(Access {
                    all: false,
                    pools: Default::default(),
                    accounts: ["a".into()].into(),
                }),
                ..Default::default()
            })
            .unwrap();
        let (unshared, _) = clients.create(named("unshared")).unwrap();
        assert_eq!(holder.share_for("claude", "a"), Some(10.0));
        assert_eq!(holder.share_for("claude", "b"), Some(95.0));
        let reset = NOW + 3 * 86_400;
        for id in ["a", "b"] {
            clients.observe(&snapshot(id, 0.0, reset), NOW);
            clients.call_ended(id, Some(&holder.id), 1.0);
            clients.observe(&snapshot(id, 10.0, reset), NOW);
        }
        assert_eq!(
            clients.share_blocks(
                Some(&holder),
                &account("a"),
                Some(&snapshot("a", 10.0, reset)),
                NOW,
                0
            ),
            Some(reset)
        );
        assert_eq!(
            clients.share_blocks(
                Some(&holder),
                &account("b"),
                Some(&snapshot("b", 10.0, reset)),
                NOW,
                0
            ),
            None
        );
        // Only 5 points are common on b: the restricted holder cannot overbook it.
        assert_eq!(
            clients.share_blocks(
                Some(&unshared),
                &account("b"),
                Some(&snapshot("b", 15.0, reset)),
                NOW,
                0
            ),
            Some(reset - 86_400)
        );
        // An account override never authorizes access, even to an unlisted pool.
        let (restricted, _) = clients
            .create(ClientPatch {
                account_shares: Some([("c".into(), 100.0)].into()),
                access: Some(Access {
                    all: false,
                    pools: Default::default(),
                    accounts: Default::default(),
                }),
                ..named("denied")
            })
            .unwrap();
        assert!(!restricted.access.allows(&account("c")));
        assert!(
            clients
                .holders("claude", "c")
                .iter()
                .all(|(id, _)| id != &restricted.id)
        );
    }

    #[test]
    fn overbooked_view_is_bounded_by_the_physical_remainder() {
        let (_dir, clients) = clients();
        let (small, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 10.0)].into()),
                ..named("small")
            })
            .unwrap();
        let (large, _) = clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 95.0)].into()),
                ..named("large")
            })
            .unwrap();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&small.id), 1.0);
        clients.observe(&snapshot("a", 5.0, reset), NOW);
        clients.call_ended("a", Some(&large.id), 1.0);
        let almost_full = snapshot("a", 99.0, reset);
        clients.observe(&almost_full, NOW);
        let view = clients.client_view(&small, almost_full, "claude", NOW, 0);
        assert!((view.windows[0].remaining_percent.unwrap() - 100.0 / 6.0).abs() < 1e-9);
    }

    #[test]
    fn account_shares_persist_validate_and_restore_without_broadening_access() {
        let (dir, clients) = clients();
        let (client, _) = clients
            .create(ClientPatch {
                account_shares: Some([("old".into(), 95.0), ("missing".into(), 10.0)].into()),
                access: Some(Access {
                    all: false,
                    pools: Default::default(),
                    accounts: ["old".into()].into(),
                }),
                ..named("scoped")
            })
            .unwrap();
        assert_eq!(
            Clients::open(dir.path()).unwrap().list(),
            vec![client.clone()]
        );
        let (_target_dir, target) = self::clients();
        let mapping = [("old".into(), "new".into())].into();
        target
            .restore(vec![client.clone()], &mapping, true)
            .unwrap();
        assert!(target.list().is_empty());
        target.restore(vec![client], &mapping, false).unwrap();
        let restored = target.list().remove(0);
        assert_eq!(
            restored.account_shares,
            [("new".into(), 95.0), ("missing".into(), 10.0)].into()
        );
        assert_eq!(restored.access.accounts, ["new".into()].into());
        assert!(!restored.access.all);
        assert!(restored.access.pools.is_empty());
        assert!(!restored.access.allows(&account("missing")));
        for percent in [0.0, -1.0, 101.0, f64::NAN, f64::INFINITY] {
            assert!(
                clients
                    .update(
                        &restored.id,
                        ClientPatch {
                            account_shares: Some([("a".into(), percent)].into()),
                            ..Default::default()
                        }
                    )
                    .is_err()
            );
        }
        clients
            .update(
                &restored.id,
                ClientPatch {
                    account_shares: Some(Default::default()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(clients.list()[0].account_shares.is_empty());
        // Legacy client records inherit pool shares without a migration.
        let mut legacy = serde_json::to_value(restored).unwrap();
        legacy.as_object_mut().unwrap().remove("account_shares");
        assert!(
            serde_json::from_value::<Client>(legacy)
                .unwrap()
                .account_shares
                .is_empty()
        );
    }

    #[test]
    fn every_call_needs_a_client_key_even_before_the_first_client() {
        let (_dir, clients) = clients();
        assert_eq!(
            clients.authenticate(&HeaderMap::new()),
            Err(Refusal::NoClient)
        );
        assert_eq!(
            clients.authenticate(&bearer("boite-subscription-proxy")),
            Err(Refusal::NoClient)
        );
        let (client, key) = clients.create(named("famille")).unwrap();
        assert!(key.starts_with(KEY_PREFIX));
        assert!(
            !serde_json::to_string(&clients.list())
                .unwrap()
                .contains(&key)
        );
        assert_eq!(
            clients.authenticate(&HeaderMap::new()),
            Err(Refusal::Missing)
        );
        assert_eq!(
            clients.authenticate(&bearer("boite-subscription-proxy")),
            Err(Refusal::Unknown)
        );
        assert_eq!(clients.authenticate(&bearer(&key)).unwrap().id, client.id);
        let mut anthropic = HeaderMap::new();
        anthropic.insert("authorization", "Bearer ".parse().unwrap());
        anthropic.insert("x-api-key", key.parse().unwrap());
        assert_eq!(clients.authenticate(&anthropic).unwrap().id, client.id);
        // A rotated key replaces the old one.
        let (_, rotated) = clients
            .update(
                &client.id,
                ClientPatch {
                    rotate_key: true,
                    ..ClientPatch::default()
                },
            )
            .unwrap();
        assert_eq!(clients.authenticate(&bearer(&key)), Err(Refusal::Unknown));
        assert!(clients.authenticate(&bearer(&rotated.unwrap())).is_ok());
    }

    #[test]
    fn clients_survive_a_restart() {
        let (dir, clients) = clients();
        let (client, key) = clients.create(named("m2")).unwrap();
        drop(clients);
        let reopened = Clients::open(dir.path()).unwrap();
        assert_eq!(reopened.list(), vec![client]);
        assert!(reopened.authenticate(&bearer(&key)).is_ok());
    }

    #[test]
    fn access_limits_a_client_to_its_pools_and_accounts() {
        let access = Access {
            all: false,
            pools: ["codex".to_owned()].into(),
            accounts: ["famille".to_owned()].into(),
        };
        assert!(access.allows(&account("famille")));
        assert!(!access.allows(&account("perso")));
        assert!(Access::default().allows(&account("perso")));
    }

    #[test]
    fn individual_shares_remain_valid_with_overbooking() {
        let (_dir, clients) = clients();
        let share = |pool: &str, percent: f64| ClientPatch {
            name: Some("x".into()),
            shares: Some([(pool.to_owned(), percent)].into()),
            ..ClientPatch::default()
        };
        clients.create(share("claude", 60.0)).unwrap();
        clients.create(share("claude", 50.0)).unwrap();
        clients.create(share("claude", 40.0)).unwrap();
        clients.create(share("codex", 100.0)).unwrap();
        assert!(clients.create(share("claude", 0.0)).is_err());
        assert_eq!(clients.list().len(), 4);
    }

    #[test]
    fn a_rise_goes_to_the_calls_that_ended_by_weight_then_to_running_calls_then_outside() {
        let (_dir, clients) = clients();
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 10.0, reset), NOW);
        clients.call_started("a", Some("perso"));
        clients.call_ended("a", Some("perso"), 300.0);
        clients.call_started("a", Some("famille"));
        clients.call_ended("a", Some("famille"), 100.0);
        clients.observe(&snapshot("a", 18.0, reset), NOW);
        // A long call still running explains the next rise.
        clients.call_started("a", Some("famille"));
        clients.observe(&snapshot("a", 20.0, reset), NOW);
        clients.call_ended("a", Some("famille"), 0.0);
        // Nobody calls through douane: someone outside used it.
        clients.observe(&snapshot("a", 23.0, reset), NOW);
        let window = &clients.usage_report(NOW)[0];
        assert!((window.clients["perso"] - 6.0).abs() < 1e-9);
        assert!((window.clients["famille"] - 4.0).abs() < 1e-9);
        assert!((window.outside - 3.0).abs() < 1e-9);
        // The weight of calls with no visible rise waits for the next one.
        clients.call_ended("a", Some("perso"), 50.0);
        clients.observe(&snapshot("a", 23.0, reset), NOW);
        clients.observe(&snapshot("a", 24.0, reset), NOW);
        assert!((clients.usage_report(NOW)[0].clients["perso"] - 7.0).abs() < 1e-9);
        // Two sources rounding differently count each rise once.
        clients.observe(&snapshot("a", 22.0, reset), NOW);
        clients.call_ended("a", Some("perso"), 50.0);
        clients.observe(&snapshot("a", 24.0, reset), NOW);
        clients.observe(&snapshot("a", 25.0, reset), NOW);
        assert!((clients.usage_report(NOW)[0].clients["perso"] - 8.0).abs() < 1e-9);
        // A new window starts from zero and drops the old completions.
        clients.call_ended("a", Some("perso"), 10.0);
        clients.observe(&snapshot("a", 2.0, reset + 7 * 86_400), NOW);
        let window = &clients.usage_report(NOW)[0];
        assert!(window.clients.is_empty());
        assert_eq!(window.outside, 2.0);
    }

    #[test]
    fn a_family_weekly_window_is_split_by_shares_and_holds_back_only_that_family() {
        let (_dir, clients) = clients();
        let share = |name: &str| ClientPatch {
            name: Some(name.into()),
            shares: Some([("claude".to_owned(), 50.0)].into()),
            ..ClientPatch::default()
        };
        let (moi, _) = clients.create(share("moi")).unwrap();
        let (pote, _) = clients.create(share("pote")).unwrap();
        let a = account("a");
        let reset = NOW + 3 * 86_400;
        // The account week at `week`, the Fable week at `fable`.
        let both = |week: f64, fable: f64| {
            let mut s = snapshot("a", week, reset);
            let mut w = s.windows[0].clone();
            w.id = "seven-day-fable".into();
            w.label = "Fable weekly".into();
            w.remaining_percent = Some(100.0 - fable);
            s.windows.push(w);
            s
        };
        let reserved = Release {
            before_reset: 6 * 3600,
            last_seventh: false,
        };
        clients.observe(&both(0.0, 0.0), NOW);
        // Moi spends Opus: the week rises, the Fable week does not.
        clients.call_ended_on("a", Some(&moi.id), 1.0, "claude-opus-5-5");
        clients.observe(&both(10.0, 0.0), NOW);
        // Moi then spends its half of the Fable week; pote a little.
        clients.call_ended_on("a", Some(&moi.id), 1.0, "claude-fable-5-2");
        clients.observe(&both(20.0, 50.0), NOW);
        clients.call_ended_on("a", Some(&pote.id), 1.0, "claude-fable-5-2");
        clients.observe(&both(22.0, 60.0), NOW);
        let full = both(22.0, 60.0);
        let blocks = |c: &Client, model: &str| {
            clients.share_blocks_for(Some(c), &a, Some(&full), NOW, reserved, model)
        };
        // Pote's unused 40 points of Fable stay pote's: moi is held back on Fable only.
        assert_eq!(blocks(&moi, "claude-fable-5-2"), Some(reset - 6 * 3600));
        assert_eq!(
            blocks(&moi, "claude/claude-fable-5-2"),
            Some(reset - 6 * 3600)
        );
        assert_eq!(blocks(&moi, "claude-opus-5-5"), None);
        assert_eq!(blocks(&pote, "claude-fable-5-2"), None);
        // The Opus call was never charged to the Fable week.
        let report = clients.usage_report(NOW);
        let fable = report.iter().find(|w| w.kind == "weekly-fable").unwrap();
        assert_eq!(fable.clients[&moi.id], 50.0);
        assert_eq!(fable.clients[&pote.id], 10.0);
        // Each client's Fable bar shows its own half.
        let bar = |c: &Client| {
            clients
                .client_view(c, full.clone(), "claude", NOW, reserved)
                .windows[1]
                .remaining_percent
        };
        assert_eq!(bar(&moi), Some(0.0));
        assert_eq!(bar(&pote), Some(80.0));
        // Before the weekly reset, shares let go of the Fable week too.
        assert_eq!(
            clients.share_blocks_for(
                Some(&moi),
                &a,
                Some(&full),
                reset - 3600,
                reserved,
                "claude-fable-5-2"
            ),
            None
        );
    }

    #[test]
    fn borrowed_weekly_use_is_charged_to_the_home_share_and_frees_it_for_the_others() {
        let (_dir, clients) = clients();
        let (moi, _) = clients
            .create(ClientPatch {
                name: Some("moi".into()),
                account_shares: Some([("x5".to_owned(), 50.0)].into()),
                ..ClientPatch::default()
            })
            .unwrap();
        let (pote, _) = clients
            .create(ClientPatch {
                name: Some("pote".into()),
                access: Some(Access {
                    all: false,
                    pools: BTreeSet::new(),
                    accounts: ["x5".to_owned()].into(),
                }),
                account_shares: Some([("x5".to_owned(), 50.0)].into()),
                borrows: Some(
                    [(
                        "magali".to_owned(),
                        Borrow {
                            home: "x5".into(),
                            scale: 1.0,
                        },
                    )]
                    .into(),
                ),
                ..ClientPatch::default()
            })
            .unwrap();
        let x5 = account("x5");
        let reset = NOW + 3 * 86_400;
        let reserved = Release {
            before_reset: 0,
            last_seventh: false,
        };
        clients.observe(&snapshot("x5", 0.0, reset), NOW);
        clients.observe(&snapshot("magali", 0.0, reset + 7 * 3600), NOW);
        // Each spends 30 points of the x5 week.
        clients.call_ended("x5", Some(&moi.id), 1.0);
        clients.call_ended("x5", Some(&pote.id), 1.0);
        clients.observe(&snapshot("x5", 60.0, reset), NOW);
        // Pote borrows 15 points of Magali's week.
        clients.call_ended("magali", Some(&pote.id), 1.0);
        clients.observe(&snapshot("magali", 15.0, reset + 7 * 3600), NOW);
        let x5_week = clients
            .usage_report(NOW)
            .into_iter()
            .find(|w| w.account_id == "x5" && w.kind == "weekly")
            .unwrap();
        assert_eq!(x5_week.charged[&pote.id], 15.0);
        let full = snapshot("x5", 60.0, reset);
        let blocks =
            |c: &Client| clients.share_blocks_for(Some(c), &x5, Some(&full), NOW, reserved, "");
        let bar = |c: &Client| {
            clients
                .client_view(c, full.clone(), "claude", NOW, reserved)
                .windows[0]
                .remaining_percent
                .unwrap()
        };
        // Pote used 30 + 15 of its 50: 5 left. Moi may take 35 of the 40.
        assert!((bar(&pote) - 10.0).abs() < 1e-9);
        assert!((bar(&moi) - 100.0 * 35.0 / 65.0).abs() < 1e-9);
        assert_eq!(blocks(&pote), None);
        // Once moi has taken them, pote still has its 5; then it is held back.
        clients.call_ended("x5", Some(&moi.id), 1.0);
        clients.observe(&snapshot("x5", 95.0, reset), NOW);
        let full = snapshot("x5", 95.0, reset);
        let blocks =
            |c: &Client| clients.share_blocks_for(Some(c), &x5, Some(&full), NOW, reserved, "");
        assert_eq!(blocks(&moi), Some(reset));
        assert_eq!(blocks(&pote), None);
        clients.call_ended("x5", Some(&pote.id), 1.0);
        clients.observe(&snapshot("x5", 100.0, reset), NOW);
        let full = snapshot("x5", 100.0, reset);
        assert_eq!(
            clients.share_blocks_for(Some(&pote), &x5, Some(&full), NOW, reserved, ""),
            Some(reset)
        );
        // A new home week forgets the charges.
        clients.observe(&snapshot("x5", 0.0, reset + 7 * 86_400), NOW);
        let x5_week = clients
            .usage_report(NOW)
            .into_iter()
            .find(|w| w.account_id == "x5" && w.kind == "weekly")
            .unwrap();
        assert!(x5_week.charged.is_empty());
    }

    #[test]
    fn a_stale_family_reading_still_holds_back_the_client_spending_it() {
        let (_dir, clients) = clients();
        let share = |name: &str| ClientPatch {
            name: Some(name.into()),
            shares: Some([("claude".to_owned(), 50.0)].into()),
            ..ClientPatch::default()
        };
        let (moi, _) = clients.create(share("moi")).unwrap();
        let (pote, _) = clients.create(share("pote")).unwrap();
        let a = account("a");
        let reset = NOW + 3 * 86_400;
        let both = |week: f64, fable: f64| {
            let mut s = snapshot("a", week, reset);
            let mut w = s.windows[0].clone();
            w.id = "seven-day-fable".into();
            w.label = "Fable weekly".into();
            w.remaining_percent = Some(100.0 - fable);
            s.windows.push(w);
            s
        };
        let reserved = Release {
            before_reset: 0,
            last_seventh: false,
        };
        clients.observe(&both(0.0, 0.0), NOW);
        // While readings move, a unit of Fable weight costs one point.
        for step in 1..=10 {
            clients.call_ended_on("a", Some(&moi.id), 1.0, "claude-fable-5-2");
            clients.call_ended_on("a", Some(&pote.id), 1.0, "claude-fable-5-2");
            clients.observe(&both(step as f64, 2.0 * step as f64), NOW);
        }
        // Then the Fable reading freezes at 20 while moi keeps calling.
        let frozen = both(30.0, 20.0);
        let blocks = |c: &Client| {
            clients.share_blocks_for(
                Some(c),
                &a,
                Some(&frozen),
                NOW,
                reserved,
                "claude-fable-5-2",
            )
        };
        for _ in 0..30 {
            clients.call_ended_on("a", Some(&moi.id), 1.0, "claude-fable-5-2");
        }
        clients.observe(&frozen, NOW);
        // 10 seen and 29 estimated points: moi still has room, pote too.
        assert_eq!(blocks(&moi), None);
        for _ in 0..15 {
            clients.call_ended_on("a", Some(&moi.id), 1.0, "claude-fable-5-2");
        }
        clients.observe(&frozen, NOW);
        // Past its half by the estimate: moi waits, pote keeps its part.
        assert_eq!(blocks(&moi), Some(reset));
        assert_eq!(blocks(&pote), None);
        let bar = clients.client_view(&moi, frozen.clone(), "claude", NOW, reserved);
        assert_eq!(bar.windows[1].remaining_percent, Some(0.0));
        // The reading catches up: the rise goes to moi and the estimate stops.
        clients.observe(&both(30.0, 66.0), NOW);
        let report = clients.usage_report(NOW);
        let fable = report.iter().find(|w| w.kind == "weekly-fable").unwrap();
        assert!((fable.clients[&moi.id] - 56.0).abs() < 1e-9);
        assert!((fable.clients[&pote.id] - 10.0).abs() < 1e-9);
        let caught_up = both(30.0, 66.0);
        assert_eq!(
            clients.share_blocks_for(
                Some(&pote),
                &a,
                Some(&caught_up),
                NOW,
                reserved,
                "claude-fable-5-2",
            ),
            None
        );
    }

    #[test]
    fn before_reset_release_keeps_unused_shares_reserved_through_the_last_day() {
        let (_dir, clients) = clients();
        let share = |name: &str| ClientPatch {
            name: Some(name.into()),
            shares: Some([("claude".to_owned(), 50.0)].into()),
            ..ClientPatch::default()
        };
        let (moi, _) = clients.create(share("moi")).unwrap();
        let (pote, _) = clients.create(share("pote")).unwrap();
        let a = account("a");
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&moi.id), 1.0);
        clients.observe(&snapshot("a", 50.0, reset), NOW);
        clients.call_ended("a", Some(&pote.id), 1.0);
        clients.observe(&snapshot("a", 70.0, reset), NOW);
        let full = snapshot("a", 70.0, reset);
        let six_hours = 6 * 3600;
        let reserved = Release {
            before_reset: six_hours,
            last_seventh: false,
        };
        // Moi has used its 50: pote's unused 30 stay pote's.
        assert_eq!(
            clients.share_blocks(Some(&moi), &a, Some(&full), NOW, reserved),
            Some(reset - 6 * 3600)
        );
        // In the last day of the week the default opens them, this release does not.
        let late = reset - 20 * 3600;
        assert_eq!(
            clients.share_blocks(Some(&moi), &a, Some(&full), late, six_hours),
            None
        );
        assert_eq!(
            clients.share_blocks(Some(&moi), &a, Some(&full), late, reserved),
            Some(reset - 6 * 3600)
        );
        assert_eq!(
            clients
                .client_view(&moi, full.clone(), "claude", late, reserved)
                .windows[0]
                .remaining_percent,
            Some(0.0)
        );
        // Pote keeps its own share all along.
        assert_eq!(
            clients.share_blocks(Some(&pote), &a, Some(&full), late, reserved),
            None
        );
        // Within free_before_reset_hours of the reset, shares hold no one back.
        let last_hours = reset - 5 * 3600;
        assert_eq!(
            clients.share_blocks(Some(&moi), &a, Some(&full), last_hours, reserved),
            None
        );
    }

    #[test]
    fn unused_shares_stay_reserved_until_the_last_seventh_of_the_window() {
        let (_dir, clients) = clients();
        let (famille, _) = clients
            .create(ClientPatch {
                name: Some("famille".into()),
                shares: Some([("claude".to_owned(), 25.0)].into()),
                ..ClientPatch::default()
            })
            .unwrap();
        let (perso, _) = clients.create(named("perso")).unwrap();
        let a = account("a");
        let reset = NOW + 3 * 86_400;
        clients.observe(&snapshot("a", 0.0, reset), NOW);
        clients.call_ended("a", Some(&perso.id), 1.0);
        clients.observe(&snapshot("a", 70.0, reset), NOW);
        // Perso may still use 5 points before touching famille's 25.
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&snapshot("a", 70.0, reset)), NOW, 0),
            None
        );
        clients.call_ended("a", Some(&perso.id), 1.0);
        clients.observe(&snapshot("a", 75.0, reset), NOW);
        let full = snapshot("a", 75.0, reset);
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&full), NOW, 0),
            Some(reset - 86_400)
        );
        // Famille keeps its share.
        assert_eq!(
            clients.share_blocks(Some(&famille), &a, Some(&full), NOW, 0),
            None
        );
        // The unshared client has spent the common quota. Famille still has its 25.
        let view = |c: &Client| {
            clients
                .client_view(c, full.clone(), "claude", NOW, 0)
                .windows[0]
                .remaining_percent
        };
        assert_eq!(view(&perso), Some(0.0));
        assert_eq!(view(&famille), Some(100.0));
        // In the last day of the week, famille's unused share opens to all.
        let late = NOW + 3 * 86_400 - 20 * 3600;
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&full), late, 0),
            None
        );
        // Accounts of a pool without shares never hold anyone back.
        let mut codex = account("c");
        codex.provider = SubscriptionProvider::Codex;
        assert_eq!(
            clients.share_blocks(Some(&perso), &codex, Some(&full), NOW, 0),
            None
        );
    }

    #[test]
    fn unshared_clients_see_only_spendable_points_until_release() {
        let (_dir, clients) = clients();
        let (guest, _) = clients.create(named("guest")).unwrap();
        let reset = NOW + 3 * 86_400;
        let mut quota = snapshot("a", 70.0, reset);
        quota.windows[0].used = Some(70.0);
        quota.windows[0].limit = Some(100.0);
        let view = |now| {
            clients
                .client_view(&guest, quota.clone(), "claude", now, 0)
                .windows
        };
        assert_eq!(view(NOW), quota.windows);
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 25.0)].into()),
                ..named("holder")
            })
            .unwrap();
        let visible = view(NOW);
        assert_eq!(visible[0].remaining_percent, Some(5.0));
        assert_eq!((visible[0].used, visible[0].limit), (None, None));
        assert_eq!(view(reset - 86_400), quota.windows);
    }

    #[test]
    fn retry_waits_for_all_relevant_windows_in_either_order() {
        let (_dir, clients) = clients();
        clients
            .create(ClientPatch {
                shares: Some([("claude".into(), 25.0)].into()),
                ..named("holder")
            })
            .unwrap();
        let (guest, _) = clients.create(named("guest")).unwrap();
        let account = account("a");
        let hour = 3600;
        for (week_left, last_seventh, wait) in
            [(27, true, 4), (32, true, 8), (9, false, 4), (13, false, 7)]
        {
            let release = Release {
                before_reset: 6 * hour,
                last_seventh,
            };
            let mut quota = snapshot("a", 75.0, NOW + week_left * hour);
            for (id, hours) in [("five-hour", 4), ("seven-day-fable", 36)] {
                let mut window = snapshot("a", 75.0, NOW + hours * hour).windows.remove(0);
                window.id = id.into();
                quota.windows.push(window);
            }
            for _ in 0..2 {
                let blocked = |model, at| {
                    clients.share_blocks_for(
                        Some(&guest),
                        &account,
                        Some(&quota),
                        at,
                        release,
                        model,
                    )
                };
                let resume = NOW + wait * hour;
                assert_eq!(blocked("opus", NOW), Some(resume));
                assert_eq!(blocked("opus", resume - 1), Some(resume));
                assert_eq!(blocked("opus", resume), None);
                let fable = if last_seventh {
                    NOW + 12 * hour
                } else {
                    resume
                };
                assert_eq!(blocked("fable", NOW), Some(fable));
                assert_eq!(blocked("fable", fable), None);
                quota.windows.reverse();
            }
        }
    }

    #[test]
    fn five_hour_caps_survive_common_quota_and_both_release_periods() {
        for overbooked in [false, true] {
            for five_hour_left in [2 * 3600, 15 * 60] {
                for weekly_free in [false, true] {
                    let (_dir, clients) = clients();
                    let mut holders = vec![];
                    for (name, share) in [
                        ("main", 90.0),
                        ("other", if overbooked { 15.0 } else { 4.0 }),
                        ("third", 4.0),
                    ] {
                        holders.push(
                            clients
                                .create(ClientPatch {
                                    name: Some(name.into()),
                                    account_shares: Some([("a".into(), share)].into()),
                                    ..Default::default()
                                })
                                .unwrap()
                                .0,
                        );
                    }
                    let main = &holders[0];
                    let reset = NOW + five_hour_left;
                    let weekly_reset = NOW + if weekly_free { 3600 } else { 3 * 86_400 };
                    let quota = |used| {
                        let mut q = snapshot("a", 20.0, weekly_reset);
                        let mut short = snapshot("a", used, reset).windows.remove(0);
                        short.id = "five-hour".into();
                        q.windows.push(short);
                        q
                    };
                    clients.observe(&quota(0.0), NOW);
                    clients.call_ended("a", Some(&main.id), 1.0);
                    clients.observe(&quota(89.0), NOW);
                    let view = clients.client_view(main, quota(89.0), "claude", NOW, 8 * 3600);
                    assert!(
                        (view.windows[1].remaining_percent.unwrap() - 100.0 / 90.0).abs() < 1e-9
                    );
                    assert_eq!(
                        clients.share_blocks(
                            Some(main),
                            &account("a"),
                            Some(&quota(89.0)),
                            NOW,
                            8 * 3600
                        ),
                        None
                    );
                    clients.call_ended("a", Some(&main.id), 1.0);
                    clients.observe(&quota(90.0), NOW);
                    assert_eq!(
                        clients.share_blocks(
                            Some(main),
                            &account("a"),
                            Some(&quota(90.0)),
                            NOW,
                            8 * 3600
                        ),
                        Some(reset)
                    );
                    let view = clients.client_view(main, quota(90.0), "claude", NOW, 8 * 3600);
                    assert_eq!(view.windows[1].remaining_percent, Some(0.0));
                    if weekly_free {
                        assert_eq!(view.windows[0].remaining_percent, Some(80.0));
                    }
                    let mut fresh = quota(0.0);
                    fresh.windows[1].reset_at = snapshot("a", 0.0, reset + 18_000)
                        .windows
                        .remove(0)
                        .reset_at;
                    clients.observe(&fresh, NOW);
                    assert_eq!(
                        clients.share_blocks(
                            Some(main),
                            &account("a"),
                            Some(&fresh),
                            NOW,
                            8 * 3600
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn five_hour_reservations_still_protect_other_clients_near_resets() {
        let (_dir, clients) = clients();
        clients
            .create(ClientPatch {
                name: Some("holder".into()),
                shares: Some([("claude".into(), 90.0)].into()),
                ..Default::default()
            })
            .unwrap();
        let (unshared, _) = clients.create(named("unshared")).unwrap();
        let mut quota = snapshot("a", 20.0, NOW + 3600);
        let reset = NOW + 15 * 60;
        let mut short = snapshot("a", 10.0, reset).windows.remove(0);
        short.id = "five-hour".into();
        quota.windows.push(short);
        clients.observe(&quota, NOW);
        assert_eq!(
            clients.share_blocks(Some(&unshared), &account("a"), Some(&quota), NOW, 8 * 3600),
            Some(reset)
        );
    }

    #[test]
    fn old_pending_calls_cannot_spend_another_clients_new_five_hour_window() {
        for first_used in [0.0, 10.0] {
            for running in [false, true] {
                let (_dir, clients) = clients();
                let mut holders = vec![];
                for share in [10.0, 20.0] {
                    holders.push(
                        clients
                            .create(ClientPatch {
                                name: Some(format!("holder {share}")),
                                shares: Some([("claude".into(), share)].into()),
                                ..Default::default()
                            })
                            .unwrap()
                            .0,
                    );
                }
                let old = &holders[0];
                let next = &holders[1];
                let quota = |used, reset| {
                    let mut q = snapshot("a", 20.0, NOW + 3 * 86_400);
                    let mut short = snapshot("a", used, reset).windows.remove(0);
                    short.id = "five-hour".into();
                    q.windows.push(short);
                    q
                };
                clients.observe(&quota(9.0, NOW + 60), NOW);
                clients.call_ended("a", Some(&old.id), 300.0);
                if running {
                    clients.call_started("a", Some(&next.id));
                }
                let reset = NOW + 18_060;
                clients.observe(&quota(first_used, reset), NOW + 61);
                clients.observe(&quota(10.0, reset), NOW + 62);
                let usage = clients.usage_report(NOW + 62);
                let short = usage.iter().find(|w| w.kind == "five-hour").unwrap();
                assert_eq!(short.clients.get(&old.id).copied().unwrap_or(0.0), 0.0);
                assert_eq!(
                    short.clients.get(&next.id).copied().unwrap_or(0.0),
                    if running { 10.0 } else { 0.0 }
                );
                assert_eq!(short.outside, if running { 0.0 } else { 10.0 });
                assert_eq!(
                    clients.share_blocks(
                        Some(old),
                        &account("a"),
                        Some(&quota(10.0, reset)),
                        NOW + 62,
                        0
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn five_hour_resets_preserve_completions_for_a_delayed_weekly_rise() {
        for first_used in [0.0, 10.0] {
            for short_first in [false, true] {
                let (_dir, clients) = clients();
                let quota = |short_used, weekly_used, reset| {
                    let mut q = snapshot("a", weekly_used, NOW + 3 * 86_400);
                    let mut short = snapshot("a", short_used, reset).windows.remove(0);
                    short.id = "five-hour".into();
                    q.windows.push(short);
                    if short_first {
                        q.windows.reverse();
                    }
                    q
                };
                clients.observe(&quota(9.0, 20.0, NOW + 60), NOW);
                clients.call_ended("a", Some("old"), 300.0);
                let reset = NOW + 18_060;
                clients.observe(&quota(first_used, 20.0, reset), NOW + 61);
                clients.call_ended("a", Some("next"), 100.0);
                clients.observe(&quota(first_used + 10.0, 20.0, reset), NOW + 62);
                clients.observe(&quota(first_used + 10.0, 24.0, reset), NOW + 63);
                let usage = clients.usage_report(NOW + 63);
                let weekly = usage.iter().find(|w| w.kind == "weekly").unwrap();
                assert_eq!(weekly.clients.get("old").copied().unwrap_or(0.0), 3.0);
                assert_eq!(weekly.clients.get("next").copied().unwrap_or(0.0), 1.0);
                assert_eq!(weekly.outside, 0.0);
                let short = usage.iter().find(|w| w.kind == "five-hour").unwrap();
                assert_eq!(short.clients.get("old").copied().unwrap_or(0.0), 0.0);
                assert_eq!(short.clients["next"], 10.0);
                assert_eq!(short.outside, first_used);
            }
        }
    }

    #[test]
    fn pending_completions_do_not_cross_longer_window_resets() {
        for kind in ["daily", "weekly", "monthly"] {
            for first_used in [0.0, 2.0] {
                let (_dir, clients) = clients();
                let quota = |used, reset| {
                    let mut q = snapshot("a", used, reset);
                    q.windows[0].id = kind.into();
                    q
                };
                clients.observe(&quota(20.0, NOW + 60), NOW);
                clients.call_ended("a", Some("old"), 300.0);
                let reset = NOW + 3 * 86_400;
                clients.observe(&quota(first_used, reset), NOW + 61);
                clients.call_ended("a", Some("next"), 100.0);
                clients.observe(&quota(first_used + 4.0, reset), NOW + 62);
                let usage = clients.usage_report(NOW + 62);
                let window = &usage[0];
                assert_eq!(window.clients.get("old").copied().unwrap_or(0.0), 0.0);
                assert_eq!(window.clients["next"], 4.0);
                assert_eq!(window.outside, first_used);
            }
        }
    }

    #[test]
    fn shares_stop_holding_back_hours_before_the_weekly_reset() {
        let (_dir, clients) = clients();
        let (famille, _) = clients
            .create(ClientPatch {
                name: Some("famille".into()),
                shares: Some([("claude".to_owned(), 25.0)].into()),
                ..ClientPatch::default()
            })
            .unwrap();
        let (perso, _) = clients.create(named("perso")).unwrap();
        let a = account("a");
        // The week ends in five hours; a five-hour window started an hour ago.
        let weekly = NOW + 5 * 3600;
        let five = NOW + 4 * 3600;
        let with = |used: f64| {
            let mut snapshot = snapshot("a", 10.0, weekly);
            let mut window = snapshot.windows[0].clone();
            window.id = "five-hour".into();
            window.remaining_percent = Some(100.0 - used);
            window.reset_at = Some(
                time::OffsetDateTime::from_unix_timestamp(five)
                    .unwrap()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap(),
            );
            snapshot.windows.push(window);
            snapshot
        };
        clients.observe(&with(0.0), NOW);
        clients.call_ended("a", Some(&perso.id), 1.0);
        clients.observe(&with(75.0), NOW);
        let full = with(75.0);
        // Kept to the end, famille's five-hour share holds perso back.
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&full), NOW, 0),
            Some(five)
        );
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&full), NOW, 4 * 3600),
            Some(five)
        );
        // Weekly release never removes the five-hour reservation.
        assert_eq!(
            clients.share_blocks(Some(&perso), &a, Some(&full), NOW, 6 * 3600),
            Some(five)
        );
        let view = |free_before: i64| {
            clients
                .client_view(&famille, full.clone(), "claude", NOW, free_before)
                .windows[1]
                .remaining_percent
        };
        assert_eq!(view(0), Some(100.0));
        assert_eq!(view(6 * 3600), Some(100.0));
    }

    #[test]
    fn usage_survives_a_restart() {
        let (dir, clients) = clients();
        let reset = NOW + 86_400;
        clients.observe(&snapshot("a", 5.0, reset), NOW);
        clients.call_ended("a", Some("perso"), 1.0);
        clients.observe(&snapshot("a", 9.0, reset), NOW);
        clients.save_usage();
        let reopened = Clients::open(dir.path()).unwrap();
        assert_eq!(reopened.usage_report(NOW), clients.usage_report(NOW));
    }

    fn observed_at(mut quota: QuotaSnapshot, at: i64) -> QuotaSnapshot {
        quota.updated_at = time::OffsetDateTime::from_unix_timestamp(at)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        quota
    }

    #[test]
    fn an_early_backward_reset_clears_attribution_and_pending_calls() {
        for first_used in [2.0, 8.0] {
            let (dir, clients) = clients();
            let old_reset = NOW + 6 * 86_400;
            let new_reset = NOW + 3 * 86_400;
            clients.observe(&observed_at(snapshot("a", 0.0, old_reset), NOW), NOW);
            clients.call_ended("a", Some("old"), 1.0);
            clients.observe(
                &observed_at(snapshot("a", 8.0, old_reset), NOW + 1),
                NOW + 1,
            );
            clients.call_ended("a", Some("old"), 1.0);
            clients.observe(
                &observed_at(snapshot("a", first_used, new_reset), NOW + 2),
                NOW + 2,
            );
            clients.save_usage();
            let reopened = Clients::open(dir.path()).unwrap();
            let report = reopened.usage_report(NOW + 2);
            assert_eq!(report[0].reset, new_reset);
            assert_eq!(report[0].used, first_used);
            assert!(report[0].clients.is_empty());
            assert_eq!(report[0].outside, first_used);
            clients.call_ended("a", Some("next"), 1.0);
            clients.observe(
                &observed_at(snapshot("a", first_used + 2.0, new_reset), NOW + 3),
                NOW + 3,
            );
            let report = clients.usage_report(NOW + 3);
            assert_eq!(report[0].clients, [("next".to_owned(), 2.0)].into());
        }
    }

    #[test]
    fn small_manual_resets_restore_shares_and_survive_a_restart() {
        for kind in ["five-hour", "weekly", "seven-day-fable"] {
            for spent in [3.0, 8.0, 10.0] {
                let (dir, clients) = clients();
                let (holder, _) = clients
                    .create(ClientPatch {
                        shares: Some([("claude".into(), spent)].into()),
                        ..named("holder")
                    })
                    .unwrap();
                clients
                    .create(ClientPatch {
                        shares: Some([("claude".into(), 100.0)].into()),
                        ..named("other")
                    })
                    .unwrap();
                let reset = NOW + 3 * 86_400;
                let quota = |used, at| {
                    let mut q = observed_at(snapshot("a", used, reset), at);
                    q.windows[0].id = kind.into();
                    q
                };
                clients.observe(&quota(0.0, NOW), NOW);
                clients.call_ended_on("a", Some(&holder.id), 1.0, "claude-fable");
                clients.observe(&quota(spent, NOW + 1), NOW + 1);
                assert_eq!(
                    clients.share_blocks_for(
                        Some(&holder),
                        &account("a"),
                        Some(&quota(spent, NOW + 1)),
                        NOW + 1,
                        0,
                        "claude-fable"
                    ),
                    Some(reset)
                );
                clients.call_ended_on("a", Some(&holder.id), 1.0, "claude-fable");
                let fresh = quota(0.0, NOW + 2);
                clients.observe(&fresh, NOW + 2);
                assert_eq!(
                    clients.share_blocks_for(
                        Some(&holder),
                        &account("a"),
                        Some(&fresh),
                        NOW + 2,
                        0,
                        "claude-fable"
                    ),
                    None,
                    "{kind}, previously spent {spent}"
                );
                clients.save_usage();
                let reopened = Clients::open(dir.path()).unwrap();
                let report = reopened.usage_report(NOW + 2);
                assert_eq!(report[0].used, 0.0);
                assert!(report[0].clients.is_empty());
                assert_eq!(report[0].outside, 0.0);
                assert_eq!(
                    reopened
                        .client_view(&holder, fresh, "claude", NOW + 2, 0)
                        .windows[0]
                        .remaining_percent,
                    Some(100.0)
                );
                clients.observe(&quota(1.0, NOW + 3), NOW + 3);
                assert!(clients.usage_report(NOW + 3)[0].clients.is_empty());
                assert_eq!(clients.usage_report(NOW + 3)[0].outside, 1.0);
            }
        }
    }

    #[test]
    fn reset_and_usage_jitter_keep_attribution_and_pending_calls() {
        for (high, low) in [(24.0, 22.0), (2.0, 0.0), (0.5, 0.0)] {
            let (_dir, clients) = clients();
            let reset = NOW + 3 * 86_400;
            clients.observe(&observed_at(snapshot("a", 0.0, reset), NOW), NOW);
            clients.call_ended("a", Some("old"), 1.0);
            clients.observe(&observed_at(snapshot("a", high, reset), NOW + 1), NOW + 1);
            clients.call_ended("a", Some("next"), 1.0);
            for (at, used, drift) in [(2, low, -600), (3, high, 600), (4, high + 1.0, 0)] {
                clients.observe(
                    &observed_at(snapshot("a", used, reset + drift), NOW + at),
                    NOW + at,
                );
            }
            let report = clients.usage_report(NOW + 4);
            assert_eq!(report[0].reset, reset);
            assert_eq!(report[0].clients["old"], high);
            assert_eq!(report[0].clients["next"], 1.0);
            assert_eq!(report[0].outside, 0.0);
        }
    }

    #[test]
    fn delayed_snapshots_cannot_undo_a_reset_even_after_restart() {
        for new_reset in [NOW + 3 * 86_400, NOW + 9 * 86_400] {
            let (dir, clients) = clients();
            let old_reset = NOW + 6 * 86_400;
            clients.observe(&observed_at(snapshot("a", 30.0, old_reset), NOW), NOW);
            let fresh = observed_at(snapshot("a", 0.0, new_reset), NOW + 2);
            clients.observe(&fresh, NOW + 2);
            clients.call_ended("a", Some("next"), 1.0);
            clients.observe(
                &observed_at(snapshot("a", 4.0, new_reset), NOW + 3),
                NOW + 3,
            );
            // Even a reading with no usage delta advances the persisted watermark.
            clients.observe(
                &observed_at(snapshot("a", 4.0, new_reset), NOW + 5),
                NOW + 5,
            );
            clients.save_usage();
            for target in [&clients, &Clients::open(dir.path()).unwrap()] {
                let before = target.usage_report(NOW + 5);
                for stale in [
                    observed_at(snapshot("a", 30.0, old_reset), NOW + 1),
                    fresh.clone(),
                    observed_at(snapshot("a", 0.0, new_reset), NOW + 4),
                ] {
                    target.observe(&stale, NOW + 6);
                    assert_eq!(target.usage_report(NOW + 6), before);
                }
            }
        }
    }

    #[test]
    fn usage_without_observation_timestamps_still_loads_and_resets() {
        let dir = tempfile::TempDir::new().unwrap();
        let reset = NOW + 3 * 86_400;
        let legacy = serde_json::json!([{
            "account_id": "a", "kind": "weekly", "reset": reset,
            "used": 8.0, "clients": {"old": 8.0}, "outside": 0.0
        }]);
        std::fs::write(
            dir.path().join(".client-usage"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let clients = Clients::open(dir.path()).unwrap();
        assert_eq!(clients.usage_report(NOW)[0].clients["old"], 8.0);
        clients.observe(&observed_at(snapshot("a", 0.0, reset), NOW), NOW);
        clients.save_usage();
        let reopened = Clients::open(dir.path()).unwrap();
        assert!(reopened.usage_report(NOW)[0].clients.is_empty());
        assert_eq!(reopened.usage_report(NOW)[0].used, 0.0);
    }
}
