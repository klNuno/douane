use super::*;
pub const COPILOT_API: &str = "https://api.githubcopilot.com";
/// Copilot identifies the integration by the OAuth app and these headers;
/// douane signs in through the OpenCode app and presents itself the same way.
pub const COPILOT_USER_AGENT: &str = "opencode/1.19.5";
pub const COPILOT_API_VERSION: &str = "2026-06-01";
pub(crate) const CODEX_USER_AGENT: &str = "codex_cli_rs/0.166.0";
pub(crate) const CLAUDE_USER_AGENT: &str = "claude-cli/2.1.312 (external, cli)";
pub(crate) const GEMINI_USER_AGENT: &str = "GeminiCLI/0.66.0";
/// The Cloud Code host Antigravity itself calls; Google meters it apart.
pub const ANTIGRAVITY_API: &str = "https://daily-cloudcode-pa.googleapis.com";

/// The wire format a custom endpoint was configured with.
pub(super) fn configured_dialect(value: &str) -> Option<Dialect> {
    match value {
        "chat" => Some(Dialect::Chat),
        "responses" => Some(Dialect::Responses),
        "messages" => Some(Dialect::Messages),
        _ => None,
    }
}

/// Anthropic's own API, the only reader of Claude Code's billing line.
fn anthropic_api(account: &AccountCredential, url: &str) -> bool {
    account.provider == SubscriptionProvider::Claude
        || reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com"))
}

/// Mistral's own API, where its Chat dialect departs from OpenAI's.
pub(super) fn mistral_api(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("api.mistral.ai"))
}

/// APIs whose own reference documents `prompt_cache_key`. Another host may
/// refuse a field it does not know.
fn takes_cache_key(account: &AccountCredential, url: &str) -> bool {
    match account.provider {
        // Muse Code sends the field itself.
        SubscriptionProvider::Meta => true,
        SubscriptionProvider::OpenaiCompatible => reqwest::Url::parse(url).is_ok_and(|url| {
            matches!(
                url.host_str(),
                Some("api.openai.com" | "api.mistral.ai" | "openrouter.ai" | "api.x.ai")
            )
        }),
        _ => false,
    }
}

/// The header that keeps a conversation on one cache where the body field is
/// not known to pass, unless the client already names its conversation.
fn conversation_header(
    provider: SubscriptionProvider,
    native: bool,
    incoming: &HeaderMap,
) -> Option<&'static str> {
    let (name, own): (_, &[&str]) = match provider {
        SubscriptionProvider::Xai if !native => ("x-grok-conv-id", &["x-grok-conv-id"]),
        // `upstream_headers` already fills it from the last three.
        SubscriptionProvider::OpencodeGo => (
            "x-opencode-session",
            &[
                "x-opencode-session",
                "session_id",
                "session-id",
                "thread-id",
            ],
        ),
        _ => return None,
    };
    (!own.iter().any(|key| incoming.contains_key(*key))).then_some(name)
}

pub(super) fn prepare_mistral_chat(url: &str, body: &mut Value) {
    if !mistral_api(url) {
        return;
    }
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    // Mistral rejects reasoning_content in history: the empty one of a tool
    // call, and the reasoning of an answer that came from another provider.
    for message in messages {
        if message["role"] == "assistant"
            && let Some(message) = message.as_object_mut()
        {
            message.remove("reasoning_content");
        }
    }
}

/// Mistral answers a reasoning model (DeepSeek among those it hosts) with
/// `content` as an array of blocks, `thinking` first, where OpenAI-compatible
/// clients such as OpenCode accept only a string or null and fail the whole
/// answer. Each choice keeps its text parts as a string, or null when it had
/// only thinking; the thinking is dropped as `wire` drops `reasoning_content`,
/// so it never reaches the client's visible text or any log. Everything else
/// in the chunk (role, tool calls, finish reason, usage) is left as sent.
pub(super) fn mistral_chat_answer(answer: &mut Value) {
    let Some(choices) = answer.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for choice in choices {
        for key in ["delta", "message"] {
            let Some(content) = choice.get_mut(key).and_then(|m| m.get_mut("content")) else {
                continue;
            };
            let Value::Array(parts) = content else {
                continue;
            };
            let texts: Vec<&str> = parts
                .iter()
                .filter(|p| {
                    p.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == "text")
                })
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            *content = if texts.is_empty() {
                Value::Null
            } else {
                Value::String(texts.concat())
            };
        }
    }
}

/// A Gemini API call, `/v1beta/models/{model}:{method}`, as Antigravity's own
/// clients send it to a custom gateway: the model and whether a stream was
/// asked for.
pub(super) fn gemini_call(path: &str) -> Option<Result<(&str, bool), &'static str>> {
    let call = path.strip_prefix("/v1beta/models/")?;
    Some(match call.rsplit_once(':') {
        Some((model, "generateContent")) if !model.is_empty() => Ok((model, false)),
        Some((model, "streamGenerateContent")) if !model.is_empty() => Ok((model, true)),
        _ => Err("only generateContent and streamGenerateContent are offered"),
    })
}

/// Antigravity clients name a leveled model by its family and send the level
/// apart (`gemini-3.8-flash` or `gemini-3.1-pro-preview` with `thinkingLevel:
/// low`), where the catalog lists `gemini-3.8-flash-low` or
/// `gemini-3.1-pro-low`. The leveled variant wins over a listed family; an
/// unlisted id is kept as sent, except by the agent's image tool: it always
/// names a public Gemini API model, which gives way to the image generator the
/// accounts list. One disabled by hand is refused, never replaced.
pub(super) async fn gemini_model(
    state: &AppState,
    client: &crate::clients::Client,
    model: &str,
    body: &Value,
) -> String {
    let models = state.antigravity_catalog_for(client).await;
    let disabled = {
        let config = state.config.read().await;
        [model.to_owned(), format!("antigravity/{model}")]
            .iter()
            .any(|id| config.disabled_models.contains(id))
    };
    let listed = |id: &str| models.iter().any(|m| m.upstream_id == id);
    let families: Vec<&str> = std::iter::once(model)
        .chain(model.strip_suffix("-preview"))
        .collect();
    let level = body
        .pointer("/generationConfig/thinkingConfig/thinkingLevel")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let leveled = level.iter().flat_map(|level| {
        families
            .iter()
            .map(move |family| format!("{family}-{level}"))
    });
    leveled
        .chain(families.iter().map(|family| family.to_string()))
        .find(|id| listed(id))
        .or_else(|| {
            let draws = !disabled
                && body
                    .pointer("/generationConfig/responseModalities")
                    .and_then(Value::as_array)
                    .is_some_and(|modalities| {
                        modalities
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|m| m.eq_ignore_ascii_case("image"))
                    });
            let generator = models.iter().find(|m| draws && m.image_generation)?;
            Some(generator.upstream_id.clone())
        })
        .unwrap_or_else(|| model.to_owned())
}

/// A Gemini API client's signed history belongs to the account that signed
/// it: the one its session was last served by. A signed turn goes there
/// first, and to another account only when that one cannot serve it.
pub(super) fn gemini_owner(state: &AppState, headers: &HeaderMap, body: &Value) -> Option<String> {
    let signed = body["contents"].as_array().is_some_and(|turns| {
        turns.iter().any(|turn| {
            turn["parts"].as_array().is_some_and(|parts| {
                parts.iter().any(|p| {
                    p.get("thoughtSignature").is_some() || p.get("thought_signature").is_some()
                })
            })
        })
    });
    if !signed {
        return None;
    }
    let session = crate::affinity::session_key(headers, body)?;
    state
        .affinity
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(SubscriptionProvider::Antigravity.as_str(), &session)
}

pub(super) fn copilot_path(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Messages => "/v1/messages",
        Dialect::Responses => "/responses",
        _ => "/chat/completions",
    }
}

/// Copilot serves each model on the paths its catalog lists. The client's
/// own format goes through untouched when the model accepts it; otherwise
/// Messages, then Responses, then Chat Completions.
pub(super) fn copilot_wire(client: Dialect, endpoints: &[String]) -> Dialect {
    if endpoints.is_empty() {
        return Dialect::Chat;
    }
    let accepts = |dialect: Dialect| endpoints.iter().any(|e| e == copilot_path(dialect));
    if client != Dialect::Gemini && accepts(client) {
        return client;
    }
    [Dialect::Messages, Dialect::Responses, Dialect::Chat]
        .into_iter()
        .find(|dialect| accepts(*dialect))
        .unwrap_or(Dialect::Chat)
}

/// Copilot bills a premium request for each turn its user starts; tool
/// results and other follow-ups are the agent's own and say so. A system
/// message that translation left in place starts no turn: what precedes it does.
pub(crate) fn copilot_initiator(body: &Value, wire: Dialect, native: bool) -> &'static str {
    let late = |item: &Value| {
        matches!(item["role"].as_str(), Some("system" | "developer"))
            || translate::is_late_system(&item["content"])
            || item["content"].as_array().is_some_and(|parts| {
                !parts.is_empty() && parts.iter().all(translate::is_late_system)
            })
    };
    let user_turn = match wire {
        Dialect::Messages => body["messages"]
            .as_array()
            .and_then(|messages| messages.last())
            .is_some_and(|last| {
                last["role"] == "user"
                    && (last["content"].is_string()
                        || last["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["type"] != "tool_result"
                                    && (native || !translate::is_late_system(part))
                            })
                        }))
            }),
        Dialect::Responses => {
            body["input"].is_string()
                || body["input"]
                    .as_array()
                    .and_then(|items| items.iter().rev().find(|item| native || !late(item)))
                    .is_some_and(|last| last["role"] == "user")
        }
        _ => body["messages"]
            .as_array()
            .and_then(|items| items.iter().rev().find(|item| native || !late(item)))
            .is_some_and(|last| last["role"] == "user"),
    };
    if user_turn { "user" } else { "agent" }
}

/// Copilot needs to be told when a request carries an image.
pub(crate) fn copilot_vision(body: &Value, wire: Dialect) -> bool {
    let image = |part: &Value| {
        matches!(
            part["type"].as_str(),
            Some("image" | "image_url" | "input_image")
        ) || (part["type"] == "tool_result"
            && part["content"]
                .as_array()
                .is_some_and(|inner| inner.iter().any(|p| p["type"] == "image")))
    };
    let items = match wire {
        Dialect::Responses => body["input"].as_array(),
        _ => body["messages"].as_array(),
    };
    items.is_some_and(|items| {
        items.iter().any(|item| {
            item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(image))
        })
    })
}

pub fn endpoint(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.ends_with("/v1") && path.starts_with("/v1/") {
        format!("{base}{}", &path[3..])
    } else {
        format!("{base}{path}")
    }
}

pub(crate) fn upstream(
    account: &AccountCredential,
    client: Dialect,
    model: &str,
    endpoints: &[String],
) -> (String, Dialect) {
    use SubscriptionProvider::*;
    let (base, wire, path) = match account.provider {
        Codex => (
            "https://chatgpt.com/backend-api/codex",
            Dialect::Responses,
            "/responses",
        ),
        Claude => (
            "https://api.anthropic.com",
            Dialect::Messages,
            "/v1/messages",
        ),
        Xai => (
            "https://cli-chat-proxy.grok.com/v1",
            Dialect::Chat,
            "/v1/chat/completions",
        ),
        OpencodeGo => {
            // Muse only serves Responses. Translate at the provider boundary
            // even when the caller uses Messages or Chat Completions.
            let wire = if model.starts_with("muse-") {
                Dialect::Responses
            } else {
                Dialect::Chat
            };
            (
                "https://opencode.ai/zen/go",
                wire,
                if wire == Dialect::Responses {
                    "/v1/responses"
                } else {
                    "/v1/chat/completions"
                },
            )
        }
        Kimi => (
            "https://api.kimi.com/coding",
            Dialect::Messages,
            "/v1/messages",
        ),
        Qwen => (
            "https://portal.qwen.ai",
            Dialect::Chat,
            "/v1/chat/completions",
        ),
        Meta => ("https://api.meta.ai", Dialect::Responses, "/v1/responses"),
        Copilot => {
            let wire = copilot_wire(client, endpoints);
            (COPILOT_API, wire, copilot_path(wire))
        }
        OpenaiCompatible => {
            let wire = account
                .dialect
                .as_deref()
                .and_then(configured_dialect)
                .unwrap_or(client);
            (
                "https://api.openai.com",
                wire,
                match wire {
                    Dialect::Responses => "/v1/responses",
                    Dialect::Messages => "/v1/messages",
                    _ => "/v1/chat/completions",
                },
            )
        }
        Gemini => (
            "https://cloudcode-pa.googleapis.com",
            Dialect::Gemini,
            "/v1internal:generateContent",
        ),
        Antigravity => (
            ANTIGRAVITY_API,
            Dialect::Gemini,
            "/v1internal:generateContent",
        ),
    };
    (
        endpoint(account.base_url.as_deref().unwrap_or(base), path),
        wire,
    )
}

pub(crate) fn upstream_headers(account: &AccountCredential, incoming: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in incoming {
        if !matches!(
            name.as_str(),
            "host"
                | "authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "api-key"
                | "x-douane-admin"
                | "x-management-key"
                | "x-douane-provider"
                | "x-douane-model-catalog"
                | "proxy-authorization"
                | "connection"
                | "keep-alive"
                | "te"
                | "trailer"
                | "upgrade"
                | "content-length"
                | "transfer-encoding"
                | "accept-encoding"
                | "cookie"
                | "origin"
                | "referer"
        ) && !name.as_str().starts_with("sec-websocket-")
        {
            if name == "anthropic-beta" {
                out.append(name.clone(), value.clone());
            } else {
                out.insert(name.clone(), value.clone());
            }
        }
    }
    out.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    if let Ok(token) = format!("Bearer {}", account.access_token).parse() {
        out.insert(header::AUTHORIZATION, token);
    }
    match account.provider {
        SubscriptionProvider::Claude | SubscriptionProvider::Kimi => {
            out.entry("anthropic-version")
                .or_insert(header::HeaderValue::from_static("2023-06-01"));
            if account.api_key {
                // An API key is no OAuth session, whatever its client sends.
                drop_oauth_beta(&mut out);
            } else if account.provider == SubscriptionProvider::Claude {
                merge_anthropic_betas(&mut out);
                out.entry("user-agent")
                    .or_insert(header::HeaderValue::from_static(CLAUDE_USER_AGENT));
                out.entry("x-app")
                    .or_insert(header::HeaderValue::from_static("cli"));
            }
        }
        // Anthropic's own API refuses every request without a version.
        SubscriptionProvider::OpenaiCompatible
            if account.dialect.as_deref() == Some("messages") =>
        {
            out.entry("anthropic-version")
                .or_insert(header::HeaderValue::from_static("2023-06-01"));
        }
        SubscriptionProvider::Codex => {
            if let Some(id) = &account.account_id {
                if let Ok(value) = id.parse() {
                    out.insert("chatgpt-account-id", value);
                }
            }
            out.entry("originator")
                .or_insert(header::HeaderValue::from_static("codex_cli_rs"));
            out.entry("user-agent")
                .or_insert(header::HeaderValue::from_static(CODEX_USER_AGENT));
        }
        SubscriptionProvider::Xai => {
            out.insert(
                "x-xai-token-auth",
                header::HeaderValue::from_static("xai-grok-cli"),
            );
            out.insert(
                "x-grok-client-version",
                header::HeaderValue::from_static("1.0.44"),
            );
            out.insert(
                "user-agent",
                header::HeaderValue::from_static(
                    "grok-pager/1.0.44 grok-shell/1.0.44 (linux; x86_64)",
                ),
            );
            if let Some(id) = &account.account_id {
                if let Ok(v) = id.parse() {
                    out.insert("x-userid", v);
                }
            }
        }
        SubscriptionProvider::OpencodeGo => {
            out.entry("user-agent")
                .or_insert(header::HeaderValue::from_static(concat!(
                    "douane/",
                    env!("CARGO_PKG_VERSION")
                )));
            if !out.contains_key("x-opencode-session") {
                if let Some(value) = ["session_id", "session-id", "thread-id"]
                    .iter()
                    .find_map(|h| incoming.get(*h))
                {
                    out.insert("x-opencode-session", value.clone());
                }
            }
        }
        SubscriptionProvider::Meta => {
            out.insert(
                header::USER_AGENT,
                header::HeaderValue::from_static(crate::subscriptions::meta::USER_AGENT),
            );
            out.insert("x-client-id", header::HeaderValue::from_static("tbh:tui"));
            out.insert(
                header::ACCEPT,
                header::HeaderValue::from_static("text/event-stream"),
            );
            out.insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            );
        }
        SubscriptionProvider::Copilot => {
            out.insert(
                header::USER_AGENT,
                header::HeaderValue::from_static(COPILOT_USER_AGENT),
            );
            out.insert(
                "x-github-api-version",
                header::HeaderValue::from_static(COPILOT_API_VERSION),
            );
            out.insert(
                "openai-intent",
                header::HeaderValue::from_static("conversation-edits"),
            );
        }
        SubscriptionProvider::Gemini => {
            out.insert(
                header::USER_AGENT,
                header::HeaderValue::from_static(GEMINI_USER_AGENT),
            );
        }
        SubscriptionProvider::Antigravity => {
            out.insert(
                header::USER_AGENT,
                header::HeaderValue::from_static(antigravity_user_agent()),
            );
            out.insert(
                "x-goog-api-client",
                header::HeaderValue::from_static("gl-node/22.21.1"),
            );
        }
        _ => {}
    }
    out
}

pub(crate) fn uses_codex_catalog(headers: &HeaderMap) -> bool {
    headers
        .get("x-douane-model-catalog")
        .is_some_and(|v| v == "codex")
}

const OAUTH_BETA: &str = "oauth-2025-04-20";

fn anthropic_betas(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .filter(|beta| !beta.is_empty())
        .collect()
}

fn drop_oauth_beta(headers: &mut HeaderMap) {
    let mut betas = anthropic_betas(headers);
    betas.retain(|beta| *beta != OAUTH_BETA);
    let kept = betas.join(",");
    headers.remove("anthropic-beta");
    if let Some(value) = (!kept.is_empty()).then(|| kept.parse().ok()).flatten() {
        headers.insert("anthropic-beta", value);
    }
}

fn merge_anthropic_betas(headers: &mut HeaderMap) {
    let mut betas = anthropic_betas(headers);
    for required in [OAUTH_BETA, "claude-code-20250219"].into_iter().rev() {
        if !betas.contains(&required) {
            betas.insert(0, required);
        }
    }
    if let Ok(value) = betas.join(",").parse() {
        headers.insert("anthropic-beta", value);
    }
}

pub(super) async fn provider_hint<'a>(
    state: &AppState,
    body: &Value,
    headers: &'a HeaderMap,
    client: Option<&crate::clients::Client>,
) -> Option<&'a str> {
    let explicit = headers
        .get("x-douane-provider")
        .and_then(|v| v.to_str().ok());
    if explicit.is_some() {
        return explicit;
    }
    // A catalog hint applies only to bare IDs the requesting key can see.
    let client = client?;
    let model = body["model"].as_str().filter(|m| !m.contains('/'))?;
    match headers.get("x-douane-model-catalog")?.to_str().ok()? {
        "codex" if state.codex_catalog_contains(client, model).await => Some("codex"),
        "claude" if state.claude_catalog_contains(client, model).await => Some("claude"),
        _ => None,
    }
}

pub(crate) async fn choose(
    state: &AppState,
    body: &Value,
    headers: &HeaderMap,
    client: Option<&crate::clients::Client>,
) -> Result<(String, Vec<AccountCredential>, Option<String>), String> {
    if let Some((requested, sources)) = auto_model(state, body).await {
        let session = crate::affinity::session_key(headers, body);
        let (mut routes, _) = state
            .auto_routes(&requested, &sources, session.as_deref(), client, false)
            .await
            .inspect_err(|reason| selection_refused(state, client, reason))?;
        let first = routes.swap_remove(0);
        return Ok((first.model, first.accounts, session));
    }
    let hint = provider_hint(state, body, headers, client).await;
    let prefix = cached_prefix(headers, body);
    choose_with_owner(
        state,
        body,
        headers,
        client,
        hint,
        prefix.as_ref(),
        None,
        false,
        false,
    )
    .await
}

/// The conversation of a Messages request, as Anthropic's cache sees it.
fn cached_prefix(headers: &HeaderMap, body: &Value) -> Option<Prefix> {
    Prefix::of(crate::affinity::session_key(headers, body).as_deref(), body)
}

/// The auto model a request names and its configured sources.
pub(crate) async fn auto_model(state: &AppState, body: &Value) -> Option<(String, Vec<String>)> {
    let requested = body["model"].as_str()?;
    let config = state.config.read().await;
    let sources = config.auto_sources(requested)?;
    Some((requested.to_owned(), sources.to_vec()))
}

/// `gemini` for a Gemini API request, the only one Antigravity accounts serve.
#[allow(clippy::too_many_arguments)]
pub(super) async fn choose_with_owner(
    state: &AppState,
    body: &Value,
    headers: &HeaderMap,
    client: Option<&crate::clients::Client>,
    provider_hint: Option<&str>,
    prefix: Option<&Prefix>,
    owner: Option<&str>,
    gemini: bool,
    advance_rotation: bool,
) -> Result<(String, Vec<AccountCredential>, Option<String>), String> {
    let model = body["model"]
        .as_str()
        .filter(|m| !m.is_empty())
        .ok_or("model is required")
        .inspect_err(|reason| selection_refused(state, client, reason))?;
    let session = crate::affinity::session_key(headers, body);
    let holder = prefix.and_then(|prefix| {
        state
            .prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder(prefix)
    });
    let (upstream, accounts) = state
        .candidates_with_owner(
            model,
            provider_hint,
            session.as_deref(),
            client,
            holder.as_deref(),
            owner,
            gemini,
            advance_rotation,
        )
        .await
        .inspect_err(|reason| selection_refused(state, client, reason))?;
    Ok((upstream, accounts, session))
}

/// One account to try. For an auto model, `source` is the model it is tried
/// with: its configured id and the name its provider knows.
pub(super) struct Candidate {
    pub account: AccountCredential,
    pub source: Option<Arc<(String, String)>>,
}

pub(super) struct RelayRequest {
    pub client: Option<crate::clients::Client>,
    pub model: String,
    /// The auto model asked for, whose sources may be tried in turn.
    pub auto: Option<String>,
    /// When a source of the auto model left out for its limits is back.
    pub auto_back: Option<time::OffsetDateTime>,
    pub session: Option<String>,
    pub prefix: Option<Prefix>,
    pub from: Dialect,
    pub stream: bool,
    pub headers: HeaderMap,
    value: Value,
    pub count_tokens: bool,
    compact: bool,
}

pub(super) struct UpstreamRequest {
    pub url: String,
    pub to: Dialect,
    pub custom: std::collections::BTreeSet<String>,
    pub codex_sse: bool,
    pub native: bool,
    /// A Chat client reads Mistral's Chat answers through
    /// [`mistral_chat_answer`].
    pub mistral_chat: bool,
    pub request_headers: HeaderMap,
    pub bytes: Bytes,
    /// How long Claude keeps this prompt cached, when it does.
    pub cached_for: Option<Duration>,
}

impl RelayRequest {
    pub async fn parse(
        state: &AppState,
        path: &str,
        mut headers: HeaderMap,
        body: Bytes,
    ) -> Result<(Self, Vec<Candidate>), Response> {
        let client = match state.clients.authenticate(&headers) {
            Ok(client) => client,
            Err(refusal) => return Err(error(StatusCode::UNAUTHORIZED, refusal.message())),
        };
        let count_tokens = path.ends_with("/messages/count_tokens");
        let gemini = match gemini_call(path) {
            Some(Ok(call)) => Some(call),
            Some(Err(e)) => return Err(error(StatusCode::NOT_FOUND, e)),
            None => None,
        };
        let from = if gemini.is_some() {
            Dialect::Gemini
        } else if path.ends_with("/messages") || count_tokens {
            Dialect::Messages
        } else if path.ends_with("/chat/completions") {
            Dialect::Chat
        } else {
            Dialect::Responses
        };
        let mut value: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return Err(error(StatusCode::BAD_REQUEST, "body must be valid JSON")),
        };
        if path.starts_with("/muse-code/") {
            // Native Muse uses bare model ids. Pin this endpoint to its own
            // subscription even when another provider serves the same model.
            headers.insert("x-douane-provider", "meta".parse().unwrap());
            if value["model"]
                .as_str()
                .is_some_and(|model| model.contains('/') && !model.starts_with("meta/"))
            {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "Muse Code requires a Meta model",
                ));
            }
        }
        let mut owner = None;
        if let Some((model, streamed)) = gemini {
            if !value.is_object() {
                return Err(error(StatusCode::BAD_REQUEST, "body must be a JSON object"));
            }
            // Only Antigravity accounts serve the Gemini API natively. The model
            // and stream choice travel in the path; both leave the body again
            // before it goes upstream.
            // A prefix names a provider; this route has only one.
            let model = model.strip_prefix("antigravity/").unwrap_or(model);
            if model.is_empty() || model.contains('/') {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    "the Gemini API serves Antigravity models only",
                ));
            }
            headers.insert("x-douane-provider", "antigravity".parse().unwrap());
            value["stream"] = json!(streamed);
            // The client's own session id keeps its turns, and the signatures
            // they carry, on one account.
            if let Some(session) = value["sessionId"].as_str().filter(|s| !s.is_empty()) {
                value["prompt_cache_key"] = json!(session);
            }
            owner = gemini_owner(state, &headers, &value);
            value["model"] = json!(gemini_model(state, &client, model, &value).await);
        }
        let stream = value["stream"].as_bool().unwrap_or(false);
        if gemini.is_none()
            && let Some((requested, sources)) = auto_model(state, &value).await
        {
            let session = crate::affinity::session_key(&headers, &value);
            let (mut routes, auto_back) = state
                .auto_routes(
                    &requested,
                    &sources,
                    session.as_deref(),
                    Some(&client),
                    true,
                )
                .await
                .inspect_err(|reason| selection_refused(state, Some(&client), reason))
                .map_err(|reason| refusal(&reason))?;
            // Only the provider that kept the earlier answer can continue it.
            if !value["previous_response_id"].is_null() || !value["conversation"].is_null() {
                let kept = session.as_deref().and_then(|key| {
                    state
                        .affinity
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&requested, key)
                });
                routes.retain(|route| kept.as_deref() == Some(route.id.as_str()));
                if routes.is_empty() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error":{"type":"invalid_request_error",
                            "code":"previous_response_not_found","param":"previous_response_id",
                            "message":"The source that kept this response is not available. \
                                       Send the full input without previous_response_id."}})),
                    )
                        .into_response());
                }
            }
            let candidates = routes
                .into_iter()
                .flat_map(|route| {
                    let source = Arc::new((route.id, route.model));
                    route.accounts.into_iter().map(move |account| Candidate {
                        account,
                        source: Some(source.clone()),
                    })
                })
                .collect();
            return Ok((
                Self {
                    client: Some(client),
                    // `target` names the source's model before each attempt.
                    model: requested.clone(),
                    auto: Some(requested),
                    auto_back,
                    session,
                    prefix: None,
                    from,
                    stream,
                    headers,
                    value,
                    count_tokens,
                    compact: path.ends_with("/responses/compact"),
                },
                candidates,
            ));
        }
        let prefix = if from == Dialect::Messages && !count_tokens {
            cached_prefix(&headers, &value)
        } else {
            None
        };
        let hint = provider_hint(state, &value, &headers, Some(&client)).await;
        let (model, candidates, session) = match choose_with_owner(
            state,
            &value,
            &headers,
            Some(&client),
            hint,
            prefix.as_ref(),
            owner.as_deref(),
            gemini.is_some(),
            true,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => return Err(refusal(&e)),
        };
        value["model"] = json!(model);
        // The Grok CLI repeats its model in a header, which gets the provider's id
        // as the body does: xAI does not know the gateway's prefix.
        if headers.contains_key("x-grok-model-override") {
            if let Ok(named) = model.parse() {
                headers.insert("x-grok-model-override", named);
            }
        }

        Ok((
            Self {
                client: Some(client),
                model,
                auto: None,
                auto_back: None,
                session,
                prefix,
                from,
                stream,
                headers,
                value,
                count_tokens,
                compact: path.ends_with("/responses/compact"),
            },
            candidates
                .into_iter()
                .map(|account| Candidate {
                    account,
                    source: None,
                })
                .collect(),
        ))
    }

    /// Points the request at the model of the candidate about to be tried.
    pub fn target(&mut self, candidate: &Candidate) {
        if let Some(source) = &candidate.source
            && self.model != source.1
        {
            self.model.clone_from(&source.1);
            self.value["model"] = json!(source.1);
            if self.headers.contains_key("x-grok-model-override")
                && let Ok(named) = source.1.parse()
            {
                self.headers.insert("x-grok-model-override", named);
            }
        }
    }

    /// Whether an auto model may ask its next source after `status`, which the
    /// relay would otherwise hand to the client: this source does not serve
    /// the model or is down. Any other refusal is about the request itself.
    pub fn may_change_source(&self, status: StatusCode) -> bool {
        self.auto.is_some() && (status == StatusCode::NOT_FOUND || status.is_server_error())
    }

    pub fn can_retry_codex(&self) -> bool {
        self.value["previous_response_id"].is_null() && self.value["conversation"].is_null()
    }

    pub async fn prepare(
        &self,
        state: &AppState,
        account: &AccountCredential,
    ) -> Result<UpstreamRequest, Response> {
        let Self {
            model,
            session,
            headers,
            value,
            ..
        } = self;
        let (from, stream, count_tokens) = (self.from, self.stream, self.count_tokens);
        let endpoints: Vec<String> = if account.provider == SubscriptionProvider::Copilot {
            state
                .models
                .read()
                .await
                .iter()
                .find(|m| m.provider == account.provider && m.upstream_id == *model)
                .map(|m| m.endpoints.clone())
                .unwrap_or_default()
        } else {
            vec![]
        };
        let (mut url, to) = upstream(account, from, model, &endpoints);
        if self.compact {
            if to != Dialect::Responses {
                return Err(error(
                    StatusCode::BAD_REQUEST,
                    "this provider does not offer native compaction",
                ));
            }
            url.push_str("/compact");
        }
        if count_tokens {
            if account.provider != SubscriptionProvider::Claude {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    "token counting is offered only by Claude accounts",
                ));
            }
            url.push_str("/count_tokens");
        }
        let custom = translate::custom_tools(value, from);
        let mut portable = None;
        if self.auto.is_some() && from == Dialect::Chat {
            let thinking = state
                .models
                .read()
                .await
                .iter()
                .find(|m| {
                    m.provider == account.provider
                        && m.upstream_id == *model
                        && m.route == account.route
                })
                .and_then(|m| m.thinking.clone());
            let body = portable.insert(value.clone());
            crate::openai_reasoning::portable(body, thinking.as_ref());
        }
        let value = portable.as_ref().unwrap_or(value);
        let mut translated = match translate::request(value, from, to) {
            Ok(v) => v,
            Err(e) => return Err(error(StatusCode::BAD_REQUEST, &e)),
        };
        if from == Dialect::Gemini {
            if let Some(request) = translated.as_object_mut() {
                request.remove("model");
                request.remove("stream");
                request.remove("prompt_cache_key");
            }
            // Another account refuses a signature it did not make: a
            // conversation that moved here sends only this account's own.
            if account.provider == SubscriptionProvider::Antigravity {
                let removed = state
                    .signatures
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .scrub(&account.id, &mut translated);
                if removed > 0 {
                    tracing::info!(
                        model = %model,
                        removed,
                        "signatures from another account left the Gemini history"
                    );
                }
            }
        }
        // Chat Completions has no `output_config` or `reasoning` object: a
        // Messages or Responses client's effort reaches an API-key route as
        // the `reasoning_effort` its model lists.
        if matches!(
            account.provider,
            SubscriptionProvider::OpenaiCompatible | SubscriptionProvider::OpencodeGo
        ) && matches!(from, Dialect::Messages | Dialect::Responses)
            && to == Dialect::Chat
        {
            let thinking = state
                .models
                .read()
                .await
                .iter()
                .find(|m| {
                    m.provider == account.provider
                        && m.upstream_id == *model
                        && m.route == account.route
                })
                .and_then(|m| m.thinking.clone());
            crate::openai_reasoning::configure(&mut translated, from, value, thinking.as_ref());
        }
        // OpenRouter picks its providers from a suffix on the model id: the
        // tier the client asks for leaves the body and names the variant.
        if account.provider == SubscriptionProvider::OpenaiCompatible
            && crate::openrouter::api(&url)
        {
            crate::openrouter::apply_speed(&mut translated, value, from);
        }
        // Mistral refuses a Chat request past 20 images with a 503 no retry
        // can fix: the oldest images give way to a placeholder instead.
        if account.provider == SubscriptionProvider::OpenaiCompatible && to == Dialect::Chat {
            prepare_mistral_chat(&url, &mut translated);
            let limit = account.image_limit();
            let omitted = crate::chat_images::cap(&mut translated, limit);
            if omitted > 0 {
                tracing::info!(
                    provider = account.pool(),
                    model = %model,
                    omitted,
                    limit,
                    "older images replaced by a placeholder to fit the endpoint's image limit"
                );
            }
        }
        if account.provider == SubscriptionProvider::OpenaiCompatible {
            // The client's value takes precedence even if translation dropped it.
            let client_metadata = &value["metadata"];
            let metadata = account
                .metadata
                .iter()
                .map(|(key, default)| {
                    let entry = client_metadata[key.as_str()].as_str().unwrap_or(default);
                    (key.clone(), entry.to_owned())
                })
                .collect();
            crate::endpoint_metadata::merge(&mut translated, &metadata);
        }
        if account.provider == SubscriptionProvider::Meta {
            crate::subscriptions::meta::prepare_request(&mut translated);
        }
        let codex_sse = account.provider == SubscriptionProvider::Codex && !self.compact;
        // Same dialect: the agent talks to its own provider and reads its
        // answers, limits and refusals exactly as a direct subscription would.
        let native = from == to;
        if codex_sse {
            translated["stream"] = json!(true);
            translated["store"] = json!(false);
            if translated.get("instructions").is_none() {
                translated["instructions"] = json!("");
            }
            // Codex's backend refuses a plain text input: "Input must be a list".
            if let Some(text) = translated["input"].as_str() {
                translated["input"] =
                    json!([{"role":"user","content":[{"type":"input_text","text":text}]}]);
            }
            for key in ["max_output_tokens", "max_tokens", "temperature", "top_p"] {
                translated.as_object_mut().map(|m| m.remove(key));
            }
            if translated.get("prompt_cache_key").is_none() {
                if let Some(key) = session {
                    translated["prompt_cache_key"] = json!(key);
                }
            }
        }
        // Translation already drops it.
        if native && to == Dialect::Messages && !anthropic_api(account, &url) {
            translated = translate::without_anthropic_billing(&translated);
            if translated["system"].as_array().is_some_and(Vec::is_empty) {
                translated.as_object_mut().map(|body| body.remove("system"));
            }
        }
        if !native && to == Dialect::Messages && crate::cache_markers::accepted(account, &url) {
            crate::cache_markers::apply(&mut translated, value, from);
        }
        // The client's format had no place for a cache key; its session does.
        if !native
            && matches!(to, Dialect::Chat | Dialect::Responses)
            && takes_cache_key(account, &url)
            && translated.get("prompt_cache_key").is_none()
            && let Some(key) = session
        {
            translated["prompt_cache_key"] = json!(key);
        }
        if to == Dialect::Gemini {
            if stream {
                url = url.replace(":generateContent", ":streamGenerateContent?alt=sse");
            }
            translated = json!({"model":model,"project":account.project_id,"request":translated});
            if account.provider == SubscriptionProvider::Antigravity {
                translated["userAgent"] = json!("antigravity");
                translated["requestType"] = json!("agent");
                translated["requestId"] = json!(format!("douane-{:016x}", rand::random::<u64>()));
            }
        }
        // Headers that depend on the request itself, not on the account.
        let mut request_headers = HeaderMap::new();
        if let Some(name) = conversation_header(account.provider, native, headers)
            && let Some(id) = session.as_deref().and_then(|s| s.parse().ok())
        {
            request_headers.insert(name, id);
        }
        if account.provider == SubscriptionProvider::Copilot {
            request_headers.insert(
                "x-initiator",
                header::HeaderValue::from_static(copilot_initiator(&translated, to, native)),
            );
            if copilot_vision(&translated, to) {
                request_headers.insert(
                    "copilot-vision-request",
                    header::HeaderValue::from_static("true"),
                );
            }
            if let Some(id) = session.as_deref().and_then(|s| s.parse().ok()) {
                request_headers.insert("x-interaction-id", id);
            }
            if to == Dialect::Messages {
                request_headers.insert(
                    "anthropic-version",
                    headers
                        .get("anthropic-version")
                        .cloned()
                        .unwrap_or(header::HeaderValue::from_static("2023-06-01")),
                );
            }
        }
        let cached_for = (account.provider == SubscriptionProvider::Claude && native)
            .then(|| crate::prompt_cache::lifetime(&translated))
            .flatten();
        let bytes = match serde_json::to_vec(&translated) {
            Ok(v) => Bytes::from(v),
            Err(_) => return Err(error(StatusCode::BAD_REQUEST, "cannot serialize request")),
        };

        let mistral_chat = native
            && to == Dialect::Chat
            && account.provider == SubscriptionProvider::OpenaiCompatible
            && mistral_api(&url);
        Ok(UpstreamRequest {
            url,
            to,
            custom,
            codex_sse,
            native,
            mistral_chat,
            request_headers,
            bytes,
            cached_for,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_anthropic_betas_keeps_both_baselines_without_duplicates() {
        let mut oauth_only = HeaderMap::new();
        oauth_only.insert(
            "anthropic-beta",
            header::HeaderValue::from_static("oauth-2025-04-20,fast-mode-2026-02-01"),
        );
        merge_anthropic_betas(&mut oauth_only);
        assert_eq!(
            oauth_only.get("anthropic-beta").unwrap(),
            "claude-code-20250219,oauth-2025-04-20,fast-mode-2026-02-01"
        );

        let mut claude_only = HeaderMap::new();
        claude_only.insert(
            "anthropic-beta",
            header::HeaderValue::from_static("claude-code-20250219,fast-mode-2026-02-01"),
        );
        merge_anthropic_betas(&mut claude_only);
        assert_eq!(
            claude_only.get("anthropic-beta").unwrap(),
            "oauth-2025-04-20,claude-code-20250219,fast-mode-2026-02-01"
        );
    }
}
