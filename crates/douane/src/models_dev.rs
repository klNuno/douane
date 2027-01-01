//! Model facts from the models.dev catalog (MIT), for API-key routes whose
//! own `/models` listing leaves them out: effort levels, context and output
//! limits, readable names and whether a model chats at all.
//!
//! The catalog is read from disk at start and fetched again at most once a
//! day in the background: bounded in size and time, https only, without any
//! credential. The last good copy stays on disk next to the database, and a
//! model listing never waits for a fetch. A model matches only by its exact
//! upstream id on the provider its account's base URL names; a model the
//! catalog does not know keeps what its listing says. The one exception is a
//! listing row that says its model reasons without naming levels on an
//! endpoint the catalog does not list (OpenDesign): it takes the effort list
//! most catalog providers give that exact upstream id.

use crate::{
    state::Model,
    subscriptions::{AccountCredential, SubscriptionProvider},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant, SystemTime},
};

/// Where the catalog is fetched from.
pub const SOURCE: &str = "https://models.dev/api.json";

/// The file kept next to the database.
pub const FILE: &str = "models.dev.json";

/// The catalog weighed about 7 MB in December 2026.
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// A copy younger than this is not fetched again.
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// A failed fetch is not tried again sooner than this.
const RETRY: Duration = Duration::from_secs(3600);

const TIMEOUT: Duration = Duration::from_secs(60);

/// Hosts whose provider has no `api` base URL in the catalog.
const HOSTS: [(&str, &str); 1] = [("api.mistral.ai", "mistral")];

/// What the catalog says of one model.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Entry {
    pub name: Option<String>,
    /// Effort values in the catalog's order. `Some([])` for a model that
    /// does not reason, `None` when it reasons without listed efforts.
    pub efforts: Option<Vec<String>>,
    pub context: Option<u64>,
    pub output: Option<u64>,
    pub price: Option<Price>,
    /// False for embedding, speech, transcription, image, video, reranking
    /// and realtime models, and for any model without text output.
    pub chat: bool,
}

/// List prices in dollars per million tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

impl Rates {
    /// A cache price left out is Anthropic's usual share of the input price.
    fn parse(cost: &Value) -> Option<Self> {
        let price = |key: &str| cost[key].as_f64().filter(|n| n.is_finite() && *n >= 0.0);
        let input = price("input")?;
        Some(Self {
            input,
            output: price("output")?,
            cache_read: price("cache_read").unwrap_or(0.1 * input),
            cache_write: price("cache_write").unwrap_or(1.25 * input),
        })
    }
}

/// What a model costs, with the dearer rates a long prompt pays.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Price {
    base: Rates,
    /// Rates above a number of prompt tokens, shortest prompt first.
    tiers: Vec<(u64, Rates)>,
}

impl Price {
    fn parse(cost: &Value) -> Option<Self> {
        let mut tiers: Vec<_> = cost["tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tier| tier["tier"]["type"] == "context")
            .filter_map(|tier| Some((tier["tier"]["size"].as_u64()?, Rates::parse(tier)?)))
            .collect();
        tiers.sort_by_key(|(size, _)| *size);
        Some(Self {
            base: Rates::parse(cost)?,
            tiers,
        })
    }

    /// The dollars of one Anthropic call. `input_tokens` counts cache reads
    /// and writes, as the ledger stores it; the writes kept for an hour cost
    /// twice the input price.
    pub(crate) fn cost(&self, call: &crate::ledger::Call, hour_writes: u64) -> f64 {
        let rates = self
            .tiers
            .iter()
            .rev()
            .find(|(size, _)| call.input_tokens > *size)
            .map_or(&self.base, |(_, rates)| rates);
        let fresh = call
            .input_tokens
            .saturating_sub(call.cache_read_tokens + call.cache_write_tokens);
        let hour_writes = hour_writes.min(call.cache_write_tokens);
        (fresh as f64 * rates.input
            + call.output_tokens as f64 * rates.output
            + call.cache_read_tokens as f64 * rates.cache_read
            + (call.cache_write_tokens - hour_writes) as f64 * rates.cache_write
            + hour_writes as f64 * 2.0 * rates.input)
            / 1e6
    }
}

/// The parsed catalog, providers by id and base URL.
#[derive(Debug, Default)]
pub(crate) struct Index {
    providers: HashMap<String, HashMap<String, Entry>>,
    /// Normalized base URL to provider id. `None` when several providers
    /// share it, so neither is picked.
    apis: HashMap<String, Option<String>>,
    /// Upstream id to the effort list more than half of the providers that
    /// list efforts for it agree on.
    shared_efforts: HashMap<String, Vec<String>>,
}

impl Index {
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        let catalog: Value = serde_json::from_slice(bytes).ok()?;
        let mut index = Self::default();
        for (id, provider) in catalog.as_object()? {
            let Some(models) = provider["models"].as_object() else {
                continue;
            };
            if let Some(key) = provider["api"].as_str().and_then(normalize) {
                index
                    .apis
                    .entry(key)
                    .and_modify(|known| *known = None)
                    .or_insert_with(|| Some(id.clone()));
            }
            index.providers.insert(
                id.clone(),
                models
                    .iter()
                    .map(|(model, row)| (model.clone(), entry(row)))
                    .collect(),
            );
        }
        let mut lists: HashMap<&str, Vec<&Vec<String>>> = HashMap::new();
        for models in index.providers.values() {
            for (model, entry) in models {
                if let Some(efforts) = entry.efforts.as_ref().filter(|e| !e.is_empty()) {
                    lists.entry(model.as_str()).or_default().push(efforts);
                }
            }
        }
        let shared: HashMap<String, Vec<String>> = lists
            .into_iter()
            .filter_map(|(model, lists)| {
                let agreeing = |list: &Vec<String>| lists.iter().filter(|l| **l == list).count();
                let common = *lists.iter().max_by_key(|list| agreeing(list))?;
                (agreeing(common) * 2 > lists.len()).then(|| (model.to_owned(), common.clone()))
            })
            .collect();
        index.shared_efforts = shared;
        (!index.providers.is_empty()).then_some(index)
    }

    /// The models of the catalog provider serving `account`, if one does.
    fn provider(&self, account: &AccountCredential) -> Option<&HashMap<String, Entry>> {
        let id = match account.provider {
            SubscriptionProvider::OpencodeGo => "opencode-go",
            SubscriptionProvider::OpenaiCompatible => {
                let base = account.base_url.as_deref()?;
                let key = normalize(base)?;
                match self.apis.get(&key) {
                    Some(Some(id)) => id.as_str(),
                    Some(None) => return None,
                    None => {
                        let url = reqwest::Url::parse(base).ok()?;
                        let host = url.host_str()?.to_ascii_lowercase();
                        HOSTS.iter().find(|(h, _)| *h == host)?.1
                    }
                }
            }
            _ => return None,
        };
        self.providers.get(id)
    }

    /// The entry for `account`'s model `upstream_id`, matched exactly.
    pub(crate) fn entry(&self, account: &AccountCredential, upstream_id: &str) -> Option<&Entry> {
        self.provider(account)?.get(upstream_id)
    }

    /// What Anthropic's API charges for a model.
    pub(crate) fn anthropic_price(&self, upstream_id: &str) -> Option<Price> {
        self.providers
            .get("anthropic")?
            .get(upstream_id)?
            .price
            .clone()
    }

    /// The effort list most catalog providers give `upstream_id`, for an
    /// endpoint the catalog does not list.
    pub(crate) fn shared_efforts(&self, upstream_id: &str) -> Option<&[String]> {
        self.shared_efforts.get(upstream_id).map(Vec::as_slice)
    }
}

/// `host[:port]/path` without a trailing slash or a final `/v1`, the scheme
/// left out: the same endpoint written with or without its version segment
/// matches.
fn normalize(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    };
    let path = url.path().trim_end_matches('/');
    let path = path.strip_suffix("/v1").unwrap_or(path);
    Some(format!("{host}{path}"))
}

fn entry(row: &Value) -> Entry {
    let reasoning = row["reasoning"].as_bool();
    let efforts = match reasoning {
        Some(false) => Some(vec![]),
        _ => row["reasoning_options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["type"] == "effort")
            .and_then(|option| option["values"].as_array())
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|values| !values.is_empty()),
    };
    let positive = |v: &Value| v.as_u64().filter(|n| *n > 0);
    let text_out = row["modalities"]["output"]
        .as_array()
        .is_none_or(|out| out.iter().any(|m| m == "text"));
    Entry {
        name: row["name"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
        efforts,
        context: positive(&row["limit"]["context"]),
        output: positive(&row["limit"]["output"]),
        price: Price::parse(&row["cost"]),
        chat: row["type"].as_str().is_none_or(|t| t == "chat") && text_out,
    }
}

/// Fills what `model` lacks from `entry`. The listing row's own facts and
/// the probe's levels stay. The name is replaced only when the listing gives
/// none, the bare id, or one of the row's aliases (Mistral names
/// `codestral-latest` "codestral-2508").
pub(crate) fn enrich(model: &mut Model, row: &Value, entry: &Entry) {
    if model.thinking.is_none()
        && let Some(efforts) = &entry.efforts
    {
        model.thinking = Some(json!({ "levels": efforts }));
    }
    model.context_length = model.context_length.or(entry.context);
    model.max_output_tokens = model.max_output_tokens.or(entry.output);
    let aliased = row["aliases"]
        .as_array()
        .is_some_and(|aliases| aliases.iter().any(|a| a == model.name.as_str()));
    if let Some(name) = &entry.name
        && (model.name.is_empty() || model.name == model.id || aliased)
    {
        model.name = name.clone();
    }
}

/// The catalog held by a running gateway.
pub struct ModelCatalog {
    path: Option<PathBuf>,
    index: RwLock<Option<Arc<Index>>>,
    last_attempt: Mutex<Option<Instant>>,
}

impl ModelCatalog {
    /// Reads the copy kept in `directory`, when there is one.
    pub(crate) fn open(directory: Option<PathBuf>) -> Self {
        let path = directory.map(|d| d.join(FILE));
        let index = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| Index::parse(&bytes))
            .map(Arc::new);
        Self {
            path,
            index: RwLock::new(index),
            last_attempt: Mutex::new(None),
        }
    }

    pub(crate) fn index(&self) -> Option<Arc<Index>> {
        self.index.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether the kept copy is missing or a day old, and no fetch failed
    /// within the last hour.
    fn due(&self) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let fresh = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age < MAX_AGE);
        let tried = self
            .last_attempt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < RETRY);
        !fresh && !tried
    }

    /// Fetches the catalog when due. True when a new copy replaced the one
    /// in use, so the model listing can be read again with it.
    pub async fn refresh(&self) -> bool {
        if !self.due() {
            return false;
        }
        *self.last_attempt.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        let Some(path) = self.path.clone() else {
            return false;
        };
        let bytes = match fetch(SOURCE).await {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(error = %e, "model catalog fetch failed, keeping the last copy");
                return false;
            }
        };
        let Some(index) = Index::parse(&bytes) else {
            tracing::warn!("model catalog unreadable, keeping the last copy");
            return false;
        };
        let temporary = path.with_extension("json.part");
        let kept = tokio::fs::write(&temporary, &bytes).await.is_ok()
            && tokio::fs::rename(&temporary, &path).await.is_ok();
        if !kept {
            tracing::warn!("model catalog could not be saved");
        }
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(index));
        tracing::info!(bytes = bytes.len(), "model catalog refreshed");
        true
    }
}

/// GETs `url` over https without credentials, within [`TIMEOUT`] and
/// [`MAX_BYTES`].
async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err("the catalog is fetched over https only".into());
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        .connect_timeout(Duration::from_secs(10))
        .timeout(TIMEOUT)
        .user_agent(concat!("douane/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    read_capped(response, MAX_BYTES).await
}

async fn read_capped(response: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    use futures_util::StreamExt;
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err(format!("the catalog is larger than {cap} bytes"));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if body.len() + chunk.len() > cap {
            return Err(format!("the catalog is larger than {cap} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Value {
        json!({
            "mistral": {"id":"mistral","models":{
                "mistral-small-latest": {"name":"Mistral Small","reasoning":true,
                    "reasoning_options":[{"type":"effort","values":["none","high"]}],
                    "modalities":{"input":["text","image"],"output":["text"]},"limit":{"context":256000,"output":256000}},
                "mistral-embed": {"name":"Mistral Embed","type":"embedding","reasoning":false,
                    "modalities":{"input":["text"],"output":["text"]},"limit":{"context":8000,"output":3072}}
            }},
            "router": {"api":"https://router.example/api/v1","models":{
                "maker/image-1": {"name":"Image 1","reasoning":false,
                    "modalities":{"input":["text"],"output":["image"]},"limit":{"context":0,"output":0}},
                "maker/think-1": {"name":"Think 1","reasoning":true,
                    "reasoning_options":[{"type":"toggle"},{"type":"budget_tokens","max":32000}],
                    "modalities":{"input":["text"],"output":["text"]},"limit":{"context":64000,"output":8000}}
            }},
            "twin-a": {"api":"https://shared.example/v1","models":{"m":{"name":"A","reasoning":false}}},
            "twin-b": {"api":"https://shared.example/v1/","models":{"m":{"name":"B","reasoning":false}}}
        })
    }

    fn account(provider: &str, base_url: Option<&str>) -> AccountCredential {
        serde_json::from_value(json!({
            "id":"fixture","name":"Fixture","provider":provider,"access_token":"fixture-key",
            "base_url":base_url,"route":"fixture","enabled":true,
            "created_at":"2026-12-14T00:00:00Z","updated_at":"2026-12-14T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn providers_match_by_base_url_or_known_host() {
        let index = Index::parse(catalog().to_string().as_bytes()).unwrap();
        let mistral = account("openai_compatible", Some("https://API.mistral.ai/v1/"));
        let small = index.entry(&mistral, "mistral-small-latest").unwrap();
        assert_eq!(small.efforts, Some(vec!["none".into(), "high".into()]));
        assert_eq!(small.name.as_deref(), Some("Mistral Small"));
        assert!(small.chat);
        let embed = index.entry(&mistral, "mistral-embed").unwrap();
        assert!(!embed.chat);
        assert_eq!(embed.efforts, Some(vec![]));
        // No fuzzy match: the id must be the upstream id.
        assert!(index.entry(&mistral, "mistral-small").is_none());
        // A known host matches on any port, as a local relay writes it.
        let relayed = account("openai_compatible", Some("http://api.mistral.ai:8080/v1"));
        assert!(index.entry(&relayed, "mistral-small-latest").is_some());

        // The version segment may be left out of either URL.
        let router = account("openai_compatible", Some("https://router.example/api"));
        assert!(!index.entry(&router, "maker/image-1").unwrap().chat);
        let think = index.entry(&router, "maker/think-1").unwrap();
        assert_eq!(think.efforts, None);
        assert_eq!(think.context, Some(64000));
        // A path that differs is another endpoint.
        let elsewhere = account("openai_compatible", Some("https://router.example/v1"));
        assert!(index.entry(&elsewhere, "maker/think-1").is_none());
        // Two providers on one base URL: neither is picked.
        let shared = account("openai_compatible", Some("https://shared.example/v1"));
        assert!(index.entry(&shared, "m").is_none());
        // Subscriptions other than OpenCode Go never take catalog facts.
        assert!(
            index
                .entry(
                    &account("qwen", Some("https://api.mistral.ai/v1")),
                    "mistral-embed"
                )
                .is_none()
        );
    }

    #[test]
    fn an_api_call_costs_its_list_price() {
        let index = Index::parse(
            json!({"anthropic":{"models":{
                "claude-opus-5-6":{"cost":{"input":4,"output":20,"cache_read":0.2,"cache_write":5}},
                "claude-haiku-5-5":{"cost":{"input":0.1,"output":0.5,"cache_read":0.01,"cache_write":0.125,
                    "tiers":[{"input":0.5,"output":2.5,"cache_read":0.05,"cache_write":0.625,
                        "tier":{"type":"context","size":100000}}]}},
                "claude-free":{}
            }}})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let call = |input, read, write, output| crate::ledger::Call {
            input_tokens: input,
            cache_read_tokens: read,
            cache_write_tokens: write,
            output_tokens: output,
            ..Default::default()
        };
        let close = |got: f64, want: f64| assert!((got - want).abs() < 1e-9, "{got} != {want}");
        let opus = index.anthropic_price("claude-opus-5-6").unwrap();
        close(opus.cost(&call(1_000_000, 0, 0, 1_000_000), 0), 24.0);
        // 100k fresh, 600k read, 200k written for five minutes, 100k for an hour.
        close(
            opus.cost(&call(1_000_000, 600_000, 300_000, 0), 100_000),
            0.4 + 0.12 + 1.0 + 0.8,
        );
        // A long prompt pays the dearer rates for the whole call.
        let haiku = index.anthropic_price("claude-haiku-5-5").unwrap();
        close(haiku.cost(&call(100_000, 0, 0, 0), 0), 0.01);
        close(haiku.cost(&call(200_000, 0, 0, 100_000), 0), 0.1 + 0.25);
        assert!(index.anthropic_price("claude-free").is_none());
        assert!(index.anthropic_price("claude-unknown").is_none());
    }

    #[test]
    fn a_catalog_without_providers_is_not_used() {
        assert!(Index::parse(b"{}").is_none());
        assert!(Index::parse(b"[1,2]").is_none());
        assert!(Index::parse(b"not json").is_none());
    }

    #[test]
    fn listing_facts_and_probe_levels_win_over_the_catalog() {
        let entry = Entry {
            name: Some("Codestral".into()),
            efforts: Some(vec!["low".into(), "high".into()]),
            context: Some(128000),
            output: Some(4096),
            price: None,
            chat: true,
        };
        let row =
            json!({"id":"codestral-latest","name":"codestral-2508","aliases":["codestral-2508"]});
        let mut model = Model {
            id: "codestral-latest".into(),
            name: "codestral-2508".into(),
            context_length: Some(256000),
            thinking: Some(json!({"levels":["high"]})),
            ..Model::default()
        };
        enrich(&mut model, &row, &entry);
        assert_eq!(model.name, "Codestral");
        assert_eq!(model.context_length, Some(256000));
        assert_eq!(model.max_output_tokens, Some(4096));
        assert_eq!(model.thinking, Some(json!({"levels":["high"]})));

        // A name of its own stays.
        let mut named = Model {
            id: "house".into(),
            name: "House Model".into(),
            ..Model::default()
        };
        enrich(&mut named, &json!({"id":"house"}), &entry);
        assert_eq!(named.name, "House Model");
        assert_eq!(named.thinking, Some(json!({"levels":["low","high"]})));
    }

    #[tokio::test]
    async fn the_fetch_is_https_only_and_bounded() {
        assert!(fetch("http://models.dev/api.json").await.is_err());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api.json", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let router = axum::Router::new().route(
                "/api.json",
                axum::routing::get(|| async { vec![b'x'; 4096] }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let response = reqwest::get(&url).await.unwrap();
        assert!(read_capped(response, 1024).await.is_err());
        let response = reqwest::get(&url).await.unwrap();
        assert_eq!(read_capped(response, 8192).await.unwrap().len(), 4096);
        task.abort();
    }

    #[test]
    fn a_missing_or_day_old_copy_is_due_once_an_hour() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = ModelCatalog::open(Some(directory.path().to_owned()));
        assert!(catalog.index().is_none());
        assert!(catalog.due());
        *catalog.last_attempt.lock().unwrap() = Some(Instant::now());
        assert!(!catalog.due());
        std::fs::write(directory.path().join(FILE), catalog_bytes()).unwrap();
        *catalog.last_attempt.lock().unwrap() = None;
        assert!(!catalog.due(), "a fresh copy is not fetched again");
        let reopened = ModelCatalog::open(Some(directory.path().to_owned()));
        assert!(reopened.index().is_some());
        assert!(!ModelCatalog::open(None).due());
    }

    fn catalog_bytes() -> Vec<u8> {
        catalog().to_string().into_bytes()
    }
}
