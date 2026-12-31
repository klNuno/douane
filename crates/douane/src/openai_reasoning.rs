//! Reasoning effort for OpenAI-compatible Chat endpoints.
//!
//! A custom endpoint's `/models` row can say a model reasons
//! (`capabilities.reasoning`, as Mistral does) without saying which
//! `reasoning_effort` values it takes. The upstream knows: a value it lacks is
//! refused with the list (`supported values: ['none', 'low', 'high']`). The
//! catalog asks once per account and model with a request that cannot run
//! inference, and the levels it reads let a Messages client's effort reach the
//! upstream as `reasoning_effort`.

use crate::translate::Dialect;
use serde_json::Value;
use std::time::Duration;

/// Every effort name seen on an upstream, lowest first.
const ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Values tried in turn: a model refusing one names what it takes. Two
/// rarely offered ones, so most models answer the first.
const PROBES: [&str; 2] = ["minimal", "medium"];

/// How long one probe may take before the catalog goes on without it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Probes in flight at once for one account.
pub(crate) const PROBE_CONCURRENCY: usize = 4;

/// Whether a `/models` row says the model reasons: Mistral's
/// `capabilities.reasoning` or OpenDesign's `supports_reasoning`.
pub(crate) fn reasons(row: &Value) -> bool {
    [
        row.pointer("/capabilities/reasoning"),
        row.get("supports_reasoning"),
    ]
    .into_iter()
    .flatten()
    .any(|flag| flag.as_bool() == Some(true))
}

/// Whether a `/models` row says the model reasons but not how.
pub(crate) fn needs_probe(row: &Value) -> bool {
    reasons(row) && row.get("thinking").is_none_or(Value::is_null)
}

/// The levels a refusal names, in effort order. `None` when the message
/// carries no `supported values` list.
pub(crate) fn parse_supported(message: &str) -> Option<Vec<String>> {
    let lower = message.to_ascii_lowercase();
    let start = lower.find("supported values")?;
    let rest = &message[start..];
    let open = rest.find('[')?;
    let close = rest[open..].find(']')? + open;
    let inside = &rest[open + 1..close];
    // Both list shapes seen on Mistral quote each value once:
    // `['none', 'low']` and `[<ReasoningEffort.high: 'high'>]`.
    let mut found: Vec<String> = inside
        .split(['\'', '"'])
        .skip(1)
        .step_by(2)
        .map(str::trim)
        .filter(|level| !level.is_empty())
        .map(str::to_owned)
        .collect();
    found.dedup();
    if found.is_empty() {
        return None;
    }
    let rank = |level: &str| ORDER.iter().position(|known| *known == level);
    let mut known: Vec<String> = found
        .iter()
        .filter(|l| rank(l).is_some())
        .cloned()
        .collect();
    known.sort_by_key(|l| rank(l));
    known.dedup();
    known.extend(found.into_iter().filter(|l| rank(l).is_none()));
    Some(known)
}

/// What one probe learned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The upstream named the levels.
    Levels(Vec<String>),
    /// The upstream answered without a list: the model gets no levels.
    Silent,
    /// No usable answer (network, timeout, 5xx, 429, or a refusal of this
    /// model): ask again next refresh.
    Retry,
    /// The key is refused or its budget is spent (401, 402), whatever the
    /// model: the account's other models would get the same answer.
    Refused,
}

/// Asks the endpoint which efforts `model` takes. The body has no messages,
/// so an upstream accepting the effort still refuses the request before any
/// inference, and `max_tokens: 1` bounds one that would not. It carries the
/// account's `metadata` like a relayed request: a Mistral key billed to the
/// Vibe allowance answers 402 to a body without `call_type` once the API
/// budget is spent.
pub(crate) async fn probe(
    client: &reqwest::Client,
    url: &str,
    headers: reqwest::header::HeaderMap,
    metadata: &std::collections::BTreeMap<String, String>,
    model: &str,
) -> Probe {
    for effort in PROBES {
        let mut body = serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [],
            "reasoning_effort": effort,
        });
        crate::endpoint_metadata::merge(&mut body, metadata);
        let response = match client
            .post(url)
            .headers(headers.clone())
            .json(&body)
            .timeout(PROBE_TIMEOUT)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                tracing::warn!(model, error = %e, "reasoning level probe failed");
                return Probe::Retry;
            }
        };
        let status = response.status();
        if status.is_server_error() || status.as_u16() == 429 {
            tracing::warn!(model, %status, "reasoning level probe failed");
            return Probe::Retry;
        }
        let text = match response.text().await {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(model, error = %e, "reasoning level probe failed");
                return Probe::Retry;
            }
        };
        if let Some(levels) = parse_supported(&error_message(&text)) {
            return Probe::Levels(levels);
        }
        // Only an answer about the request itself says the model takes no
        // effort. A refused key, a spent budget (Mistral's 402
        // `billing_api_budget_exhausted`) or an unknown model says nothing
        // about it.
        if !(status.is_success() || matches!(status.as_u16(), 400 | 422)) {
            tracing::warn!(model, %status, "reasoning level probe refused");
            return if matches!(status.as_u16(), 401 | 402) {
                Probe::Refused
            } else {
                Probe::Retry
            };
        }
    }
    Probe::Silent
}

/// The upstream's error message, wherever its envelope keeps it.
fn error_message(text: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return text.to_owned();
    };
    for pointer in ["/message", "/error/message", "/error", "/detail"] {
        if let Some(message) = v.pointer(pointer).and_then(Value::as_str) {
            return message.to_owned();
        }
    }
    text.to_owned()
}

/// The effort a Messages or Responses request asks for. `Some("none")` for
/// Messages thinking switched off, whatever effort rides along; `None` when
/// it asks for nothing.
fn requested(original: &Value, from: Dialect) -> Option<&str> {
    match from {
        Dialect::Messages => {
            if original.pointer("/thinking/type").and_then(Value::as_str) == Some("disabled") {
                return Some("none");
            }
            original
                .pointer("/output_config/effort")
                .and_then(Value::as_str)
        }
        Dialect::Responses => original
            .pointer("/reasoning/effort")
            .and_then(Value::as_str),
        _ => None,
    }
}

/// The level sent for `wanted`: itself when listed, otherwise the nearest one
/// above, otherwise the highest. Thinking switched off maps only to `none`.
fn choose(levels: &[String], wanted: &str) -> Option<String> {
    if levels.iter().any(|l| l == wanted) {
        return Some(wanted.to_owned());
    }
    if wanted == "none" {
        return None;
    }
    let rank = |level: &str| ORDER.iter().position(|known| *known == level);
    let target = rank(wanted)?;
    let ranked = || {
        levels
            .iter()
            .filter_map(|l| rank(l).map(|r| (r, l)))
            .filter(|(r, _)| *r > 0)
    };
    ranked()
        .filter(|(r, _)| *r >= target)
        .min_by_key(|(r, _)| *r)
        .or_else(|| ranked().max_by_key(|(r, _)| *r))
        .map(|(_, l)| l.clone())
}

/// Sets `reasoning_effort` on a Chat request translated from Messages or
/// Responses, from the effort the client asked for and the levels the model
/// lists. An effort with no listed level to stand for it is left out. A model
/// without levels, or a request asking for nothing, is left as translated.
pub(crate) fn configure(
    translated: &mut Value,
    from: Dialect,
    original: &Value,
    thinking: Option<&Value>,
) {
    let Some(levels) = thinking
        .and_then(|t| t.get("levels"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let levels: Vec<String> = levels
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let Some(wanted) = requested(original, from) else {
        return;
    };
    match choose(&levels, wanted) {
        Some(level) => translated["reasoning_effort"] = Value::String(level),
        None => {
            if let Some(request) = translated.as_object_mut() {
                request.remove("reasoning_effort");
            }
        }
    }
}

/// Rewrites a Chat request for an auto model, whose client cannot know which
/// upstream answers. DeepSeek's own fields (`thinking`, `store`) are refused by
/// Mistral and Fireworks, while every source takes `reasoning_effort`, with
/// `none` for thinking switched off, which their lists often leave out; another
/// effort the source does not list becomes the nearest one it does, or leaves.
pub(crate) fn portable(request: &mut Value, thinking: Option<&Value>) {
    let Some(body) = request.as_object_mut() else {
        return;
    };
    body.remove("store");
    if body
        .remove("thinking")
        .is_some_and(|thinking| thinking["type"] == "disabled")
    {
        body.insert("reasoning_effort".into(), "none".into());
    }
    let Some(levels) = thinking.and_then(|t| t["levels"].as_array()) else {
        return;
    };
    let levels: Vec<String> = levels
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let Some(wanted) = body.get("reasoning_effort").and_then(Value::as_str) else {
        return;
    };
    match choose(&levels, wanted) {
        Some(level) => {
            body.insert("reasoning_effort".into(), level.into());
        }
        None if wanted == "none" && !levels.is_empty() => {}
        None => {
            body.remove("reasoning_effort");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_auto_model_sends_only_efforts_its_source_can_take() {
        let sent = |effort: &str, levels: Value| {
            let mut body = json!({"reasoning_effort": effort});
            portable(&mut body, Some(&json!({"levels": levels})));
            body["reasoning_effort"].as_str().map(str::to_owned)
        };
        let listed = json!(["low", "high"]);
        assert_eq!(sent("medium", listed.clone()).as_deref(), Some("high"));
        assert_eq!(sent("max", listed.clone()).as_deref(), Some("high"));
        // Lists leave `none` out although the upstream takes it.
        assert_eq!(sent("none", listed).as_deref(), Some("none"));
        assert_eq!(sent("high", json!([])), None);
        assert_eq!(sent("none", json!([])), None);
    }
    use serde_json::json;

    fn levels(list: &[&str]) -> Vec<String> {
        list.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn both_mistral_refusal_shapes_give_their_levels_in_order() {
        assert_eq!(
            parse_supported(
                "reasoning_effort 'minimal' is not supported for this model; supported values: ['none', 'low', 'high', 'xhigh', 'max']"
            ),
            Some(levels(&["none", "low", "high", "xhigh", "max"]))
        );
        assert_eq!(
            parse_supported(
                "reasoning_effort minimal is not supported for this model, supported values: [<ReasoningEffort.high: 'high'>, <ReasoningEffort.low: 'low'>, <ReasoningEffort.medium: 'medium'>]"
            ),
            Some(levels(&["low", "medium", "high"]))
        );
        assert_eq!(
            parse_supported("Conversation must have at least one message"),
            None
        );
        assert_eq!(parse_supported("supported values: []"), None);
    }

    #[test]
    fn the_error_message_is_read_from_its_envelope() {
        let body = json!({"object":"error","message":"supported values: ['low']","type":"invalid_request_invalid_args"});
        assert_eq!(
            error_message(&body.to_string()),
            "supported values: ['low']"
        );
        let openai = json!({"error":{"message":"supported values: ['high']"}});
        assert_eq!(
            error_message(&openai.to_string()),
            "supported values: ['high']"
        );
    }

    #[test]
    fn a_missing_effort_takes_the_nearest_level_above() {
        let deepseek = levels(&["none", "low", "high", "xhigh", "max"]);
        assert_eq!(choose(&deepseek, "medium").as_deref(), Some("high"));
        assert_eq!(choose(&deepseek, "max").as_deref(), Some("max"));
        assert_eq!(choose(&deepseek, "minimal").as_deref(), Some("low"));
        assert_eq!(choose(&deepseek, "none").as_deref(), Some("none"));
        let large = levels(&["low", "medium", "high"]);
        assert_eq!(choose(&large, "xhigh").as_deref(), Some("high"));
        assert_eq!(choose(&large, "none"), None);
        assert_eq!(choose(&large, "turbo"), None);
        // `none` is never the answer to an effort that asks for some.
        assert_eq!(choose(&levels(&["none"]), "low"), None);
    }

    #[test]
    fn only_a_requested_effort_on_a_model_with_levels_is_sent() {
        let thinking = json!({"levels":["none","low","high","xhigh","max"]});
        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"output_config":{"effort":"medium"},"thinking":{"type":"adaptive"}}),
            Some(&thinking),
        );
        assert_eq!(out["reasoning_effort"], "high");

        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"thinking":{"type":"disabled"}}),
            Some(&thinking),
        );
        assert_eq!(out["reasoning_effort"], "none");

        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"thinking":{"type":"adaptive"}}),
            Some(&thinking),
        );
        assert_eq!(out, json!({"model":"m"}));

        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"output_config":{"effort":"max"}}),
            None,
        );
        assert_eq!(out, json!({"model":"m"}));
    }

    #[test]
    fn thinking_switched_off_wins_over_an_effort() {
        let thinking = json!({"levels":["none","low","high"]});
        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"thinking":{"type":"disabled"},"output_config":{"effort":"high"}}),
            Some(&thinking),
        );
        assert_eq!(out["reasoning_effort"], "none");
        // Without `none` listed, the request goes out with no effort at all.
        let mut out = json!({"model":"m"});
        configure(
            &mut out,
            Dialect::Messages,
            &json!({"thinking":{"type":"disabled"},"output_config":{"effort":"high"}}),
            Some(&json!({"levels":["low","high"]})),
        );
        assert_eq!(out, json!({"model":"m"}));
    }

    #[tokio::test]
    async fn a_probe_whose_body_cannot_be_read_is_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        // Every probe gets headers promising a body the connection then cuts
        // short, as a timeout mid-body would.
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 400 Bad Request
content-length: 1000

{\"message\":",
                    )
                    .await;
            }
        });
        let client = reqwest::Client::new();
        assert_eq!(
            probe(
                &client,
                &url,
                reqwest::header::HeaderMap::new(),
                &Default::default(),
                "m"
            )
            .await,
            Probe::Retry
        );
    }

    #[tokio::test]
    async fn only_an_answer_about_the_request_makes_a_model_silent() {
        use axum::{Json, http::StatusCode, routing::post};
        async fn answering(status: u16) -> Probe {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            );
            let task = tokio::spawn(async move {
                let router = axum::Router::new().route(
                    "/v1/chat/completions",
                    post(move || async move {
                        (
                            StatusCode::from_u16(status).unwrap(),
                            Json(
                                json!({"object":"error","message":"Monthly API limit reached.",
                                "type":"billing_api_budget_exhausted"}),
                            ),
                        )
                    }),
                );
                axum::serve(listener, router).await.unwrap();
            });
            let answer = probe(
                &reqwest::Client::new(),
                &url,
                reqwest::header::HeaderMap::new(),
                &Default::default(),
                "m",
            )
            .await;
            task.abort();
            answer
        }
        // A refused key, then Mistral's spent budget.
        for status in [401, 402] {
            assert_eq!(answering(status).await, Probe::Refused, "{status}");
        }
        // A model the key may not use, an unknown one, a timeout.
        for status in [403, 404, 408] {
            assert_eq!(answering(status).await, Probe::Retry, "{status}");
        }
        for status in [200, 400, 422] {
            assert_eq!(answering(status).await, Probe::Silent, "{status}");
        }
    }

    #[tokio::test]
    async fn a_probe_carries_the_account_metadata() {
        use axum::{Json, http::StatusCode, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        // Mistral with its API budget spent: only a body billed to the Vibe
        // allowance reaches the effort check.
        let task = tokio::spawn(async move {
            let router = axum::Router::new().route(
                "/v1/chat/completions",
                post(|Json(body): Json<Value>| async move {
                    if body["metadata"]["call_type"] == "main_call" {
                        (StatusCode::BAD_REQUEST, Json(json!({"object":"error",
                            "message":"reasoning_effort minimal is not supported for this model, supported values: [<ReasoningEffort.low: 'low'>, <ReasoningEffort.high: 'high'>, <ReasoningEffort.max: 'max'>]"})))
                    } else {
                        (StatusCode::PAYMENT_REQUIRED, Json(json!({"object":"error",
                            "message":"Your plan's monthly included API usage is used up.",
                            "type":"billing_api_budget_exhausted"})))
                    }
                }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let metadata = [("call_type".to_owned(), "main_call".to_owned())].into();
        let client = reqwest::Client::new();
        let headers = reqwest::header::HeaderMap::new;
        assert_eq!(
            probe(&client, &url, headers(), &metadata, "m").await,
            Probe::Levels(vec!["low".into(), "high".into(), "max".into()])
        );
        assert_eq!(
            probe(&client, &url, headers(), &Default::default(), "m").await,
            Probe::Refused
        );
        task.abort();
    }

    #[test]
    fn a_responses_effort_takes_a_listed_level() {
        let thinking = json!({"levels":["low","high","max"]});
        let mut out = json!({"model":"m","reasoning_effort":"medium"});
        configure(
            &mut out,
            Dialect::Responses,
            &json!({"reasoning":{"effort":"medium"}}),
            Some(&thinking),
        );
        assert_eq!(out["reasoning_effort"], "high");
        // An effort no level stands for is left out rather than refused.
        let mut out = json!({"model":"m","reasoning_effort":"none"});
        configure(
            &mut out,
            Dialect::Responses,
            &json!({"reasoning":{"effort":"none"}}),
            Some(&thinking),
        );
        assert_eq!(out, json!({"model":"m"}));
        // A model that does not reason gets none.
        let mut out = json!({"model":"m","reasoning_effort":"high"});
        configure(
            &mut out,
            Dialect::Responses,
            &json!({"reasoning":{"effort":"high"}}),
            Some(&json!({"levels":[]})),
        );
        assert_eq!(out, json!({"model":"m"}));
        // Unknown levels: the translated value goes on unchanged.
        let mut out = json!({"model":"m","reasoning_effort":"medium"});
        configure(
            &mut out,
            Dialect::Responses,
            &json!({"reasoning":{"effort":"medium"}}),
            None,
        );
        assert_eq!(out["reasoning_effort"], "medium");
    }

    #[test]
    fn only_reasoning_rows_without_levels_are_probed() {
        assert!(needs_probe(
            &json!({"id":"a","capabilities":{"reasoning":true}})
        ));
        assert!(!needs_probe(
            &json!({"id":"a","capabilities":{"reasoning":false}})
        ));
        assert!(!needs_probe(&json!({"id":"a"})));
        assert!(!needs_probe(
            &json!({"id":"a","capabilities":{"reasoning":true},"thinking":{"levels":["low"]}})
        ));
        assert!(needs_probe(&json!({"id":"a","supports_reasoning":true})));
        assert!(!needs_probe(&json!({"id":"a","supports_reasoning":false})));
    }
}
