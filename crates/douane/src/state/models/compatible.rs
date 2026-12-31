use super::{
    AccountCredential, AppState, BTreeSet, Discovery, Model, SubscriptionProvider, Value, json,
};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How long an account whose key or budget was refused is not probed again.
const PROBE_PAUSE: Duration = Duration::from_secs(6 * 3600);

impl AppState {
    pub(super) async fn compatible_models(&self, account: &AccountCredential) -> Discovery {
        use SubscriptionProvider::*;
        let base = listing_base(account);
        if base.is_empty() {
            return Discovery::Bundled;
        }
        let Some(listing) = self.read_compatible_models(account, base).await else {
            return Discovery::CompatibleUnavailable;
        };
        let Some(rows) = listing["data"].as_array() else {
            return Discovery::CompatibleUnavailable;
        };
        let catalog = matches!(account.provider, OpenaiCompatible | OpencodeGo)
            .then(|| self.model_catalog.index())
            .flatten();
        let entry = |id: &str| {
            catalog
                .as_deref()
                .and_then(|index| index.entry(account, id))
        };
        // Embedding, moderation, OCR, speech and image models cannot answer a
        // chat: the row's own fields decide, then the catalog.
        let mut available: Vec<_> = rows
            .iter()
            .filter(|row| {
                let id = row["id"].as_str().unwrap_or_default();
                upstream_chats(row).unwrap_or_else(|| entry(id).is_none_or(|e| e.chat))
            })
            .filter_map(|row| compatible_model(account.provider, row))
            .collect();
        // Only a Chat endpoint carries reasoning_effort.
        if account.provider == OpenaiCompatible && account.dialect.as_deref() == Some("chat") {
            available.retain(|model| account.offers_model(&model.id));
            let probe: BTreeSet<_> = rows
                .iter()
                .filter(|row| crate::openai_reasoning::needs_probe(row))
                .filter_map(|row| row["id"].as_str())
                .collect();
            self.reasoning_levels_for(account, base, &probe, &mut available)
                .await;
        }
        // What the listing and the probe did not say comes from the catalog,
        // for the model's exact upstream id only.
        let rows: std::collections::HashMap<&str, &Value> = rows
            .iter()
            .filter_map(|row| Some((row["id"].as_str()?, row)))
            .collect();
        for model in &mut available {
            if let (Some(entry), Some(row)) = (entry(&model.id), rows.get(model.id.as_str())) {
                crate::models_dev::enrich(model, row, entry);
            }
        }
        // An endpoint the catalog does not list (OpenDesign) may say only
        // that a model reasons, and refuse every probe without naming a
        // level: the levels most catalog providers give that exact id stand in.
        if let Some(index) = catalog.as_deref() {
            for model in &mut available {
                if model.thinking.is_none()
                    && entry(&model.id).is_none()
                    && rows
                        .get(model.id.as_str())
                        .is_some_and(|row| crate::openai_reasoning::reasons(row))
                    && let Some(levels) = index.shared_efforts(&model.id)
                {
                    model.thinking = Some(json!({ "levels": levels }));
                }
            }
        }
        crate::openrouter::shape_rows(account, base, &mut available);
        Discovery::Live(available)
    }

    async fn read_compatible_models(
        &self,
        account: &AccountCredential,
        base: &str,
    ) -> Option<Value> {
        let root = base.trim_end_matches('/');
        let (url, headers) = if account.provider == SubscriptionProvider::Meta {
            let credential = self.oauth.credential(&account.id).await.ok();
            let url = format!(
                "{}/muse-code/models",
                root.strip_suffix("/v1").unwrap_or(root)
            );
            let headers = credential.as_ref().map(listing_headers).unwrap_or_default();
            (url, headers)
        } else {
            (
                crate::relay::endpoint(base, "/v1/models"),
                listing_headers(account),
            )
        };
        self.client
            .get(url)
            .headers(headers)
            .header("Accept", "application/json")
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()
    }

    /// Whether the endpoint refused this account's key or budget less than
    /// [`PROBE_PAUSE`] ago. A change to the endpoint or a refresh asked by hand
    /// ends the pause.
    fn probes_paused(&self, account: &AccountCredential, now: Instant) -> bool {
        self.probe_refusals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&account.id)
            .is_some_and(|(revision, refused_at)| {
                *revision == account.endpoint_revision
                    && now.saturating_duration_since(*refused_at) < PROBE_PAUSE
            })
    }

    /// Lets the next refresh probe the accounts whose key or budget was refused.
    pub fn forget_probe_refusals(&self) {
        self.probe_refusals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Fills the effort levels of `available` rows named in `probe`, asking
    /// the endpoint only for the models this account has not answered yet.
    async fn reasoning_levels_for(
        &self,
        account: &AccountCredential,
        base: &str,
        probe: &BTreeSet<&str>,
        available: &mut [Model],
    ) {
        use crate::openai_reasoning::Probe;
        use futures_util::StreamExt;
        let known = |model: &str| {
            self.reasoning_levels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(account.id.clone(), model.to_owned()))
                .cloned()
        };
        let missing: Vec<String> = available
            .iter()
            .filter(|m| probe.contains(m.id.as_str()) && known(&m.id).is_none())
            .map(|m| m.id.clone())
            .collect();
        if !missing.is_empty() && !self.probes_paused(account, Instant::now()) {
            let url = crate::relay::endpoint(base, "/v1/chat/completions");
            let headers = crate::relay::upstream_headers(account, &axum::http::HeaderMap::new());
            // Once the key or the budget is refused, the models not asked yet
            // would get the same answer.
            let refused = std::sync::atomic::AtomicBool::new(false);
            let refused = &refused;
            let answers: Vec<(String, Probe)> = futures_util::stream::iter(missing)
                .map(|model| {
                    let (url, headers) = (url.clone(), headers.clone());
                    async move {
                        if refused.load(Ordering::Relaxed) {
                            return (model, Probe::Refused);
                        }
                        let answer = crate::openai_reasoning::probe(
                            &self.client,
                            &url,
                            headers,
                            &account.metadata,
                            &model,
                        )
                        .await;
                        refused.fetch_or(answer == Probe::Refused, Ordering::Relaxed);
                        (model, answer)
                    }
                })
                .buffer_unordered(crate::openai_reasoning::PROBE_CONCURRENCY)
                .collect()
                .await;
            if refused.load(Ordering::Relaxed) {
                self.probe_refusals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        account.id.clone(),
                        (account.endpoint_revision, Instant::now()),
                    );
            }
            let mut cache = self
                .reasoning_levels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (model, answer) in answers {
                let levels = match answer {
                    Probe::Levels(levels) => levels,
                    Probe::Silent => vec![],
                    Probe::Retry | Probe::Refused => continue,
                };
                cache.insert((account.id.clone(), model), levels);
            }
        }
        for model in available
            .iter_mut()
            .filter(|m| probe.contains(m.id.as_str()))
        {
            if let Some(levels) = known(&model.id).filter(|levels| !levels.is_empty()) {
                model.thinking = Some(json!({ "levels": levels }));
            }
        }
    }
}

impl AppState {
    /// The rows a custom endpoint or OpenCode Go serves without a live
    /// listing take the same facts as a listing: the OpenRouter row rules,
    /// then the catalog, where a model that cannot chat leaves and only the
    /// fields still missing are filled.
    pub(super) fn with_catalog_facts(&self, account: &AccountCredential, models: &mut Vec<Model>) {
        use SubscriptionProvider::*;
        crate::openrouter::shape_rows(account, listing_base(account), models);
        let Some(index) = matches!(account.provider, OpenaiCompatible | OpencodeGo)
            .then(|| self.model_catalog.index())
            .flatten()
        else {
            return;
        };
        models.retain(|model| index.entry(account, &model.id).is_none_or(|e| e.chat));
        for model in models {
            if let Some(entry) = index.entry(account, &model.id) {
                crate::models_dev::enrich(model, &Value::Null, entry);
            }
        }
    }
}

/// The API base the model listing reads; empty for a provider without one.
fn listing_base(account: &AccountCredential) -> &str {
    use SubscriptionProvider::*;
    account
        .base_url
        .as_deref()
        .unwrap_or(match account.provider {
            Meta => crate::subscriptions::meta::API,
            OpencodeGo => "https://opencode.ai/zen/go/v1",
            Qwen => "https://portal.qwen.ai/v1",
            _ => "",
        })
}

fn listing_headers(account: &AccountCredential) -> axum::http::HeaderMap {
    crate::relay::upstream_headers(account, &axum::http::HeaderMap::new())
}

fn compatible_model(provider: SubscriptionProvider, row: &Value) -> Option<Model> {
    let id = row["id"].as_str()?;
    let native = (provider == SubscriptionProvider::Meta)
        .then(|| &row["metadata"]["muse-code"])
        .filter(|v| v.is_object());
    Some(Model {
        id: id.into(),
        name: row["name"].as_str().unwrap_or(id).into(),
        provider,
        context_length: row["context_length"]
            .as_u64()
            .or_else(|| row["context_window"].as_u64())
            .or_else(|| row["max_context_length"].as_u64())
            .or_else(|| native.and_then(|v| v["limit"]["context"].as_u64())),
        max_output_tokens: row["max_output_tokens"]
            .as_u64()
            .or_else(|| row["max_completion_tokens"].as_u64())
            .or_else(|| row["top_provider"]["max_completion_tokens"].as_u64())
            .or_else(|| native.and_then(|v| v["limit"]["output"].as_u64())),
        thinking: row
            .get("thinking")
            .filter(|thinking| !thinking.is_null())
            .cloned()
            .or_else(|| {
                // A row that says the model does not reason (Mistral's
                // `capabilities.reasoning: false`) offers no effort at all.
                (row.pointer("/capabilities/reasoning")
                    .and_then(Value::as_bool)
                    == Some(false))
                .then(|| json!({ "levels": [] }))
            }),
        metadata: native.map(|v| json!({"muse-code":v})),
        ..Model::default()
    })
}

/// Whether a listing row says its model answers a chat: Mistral's
/// `capabilities.completion_chat`, OpenRouter's
/// `architecture.output_modalities`, OpenCode Go's `modalities.output`.
/// `None` when the row does not say.
fn upstream_chats(row: &Value) -> Option<bool> {
    if let Some(chat) = row
        .pointer("/capabilities/completion_chat")
        .and_then(Value::as_bool)
    {
        return Some(chat);
    }
    row.pointer("/architecture/output_modalities")
        .or_else(|| row.pointer("/modalities/output"))
        .and_then(Value::as_array)
        .map(|out| out.iter().any(|m| m == "text"))
}
