//! Prompt cache markers for a request translated to the Messages API.
//!
//! Anthropic caches only up to a `cache_control` marker. Chat and Responses
//! clients expect their provider to cache by itself, so without one they would
//! pay their whole conversation again on every turn.

use crate::{
    subscriptions::{AccountCredential, SubscriptionProvider},
    translate::Dialect,
};
use serde_json::{Value, json};

/// Anthropic refuses a request with more.
const LIMIT: usize = 4;

/// Endpoints known to take `cache_control`; another one may refuse it.
pub(crate) fn accepted(account: &AccountCredential, url: &str) -> bool {
    match account.provider {
        SubscriptionProvider::Claude => true,
        SubscriptionProvider::OpenaiCompatible => reqwest::Url::parse(url)
            .is_ok_and(|url| matches!(url.host_str(), Some("api.anthropic.com" | "openrouter.ai"))),
        _ => false,
    }
}

/// Marks `request`, translated from `client`. The client's own markers come
/// first: translation drops those of its tools and system prompt, so they are
/// put back. Douane marks the last message, and the tools, the system prompt
/// and the turn before only when the client marked nothing: its five-minute
/// marker may not come before a one-hour one.
pub(crate) fn apply(request: &mut Value, client: &Value, from: Dialect) {
    if from == Dialect::Chat {
        restore(request, client);
    }
    let marked = markers(request).len();
    if marked == 0 {
        if let Some(tool) = request
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .and_then(|t| t.last_mut())
        {
            mark(tool);
        }
        if let Some(text) = request["system"].as_str().filter(|text| !text.is_empty()) {
            request["system"] = json!([{"type":"text","text":text}]);
            mark(&mut request["system"][0]);
        }
    }
    let turns = request.get_mut("messages").and_then(Value::as_array_mut);
    if let Some((last, before)) = turns.and_then(|messages| messages.split_last_mut()) {
        // Anthropic looks for an earlier entry over 20 blocks only: a turn with
        // many parallel calls passes that. It also misses when the end of the
        // last message changes. The end of the user turn before is then found.
        if marked == 0
            && let Some(turn) = before.iter_mut().rev().find(|m| m["role"] == "user")
        {
            mark_end(turn);
        }
        if marked < LIMIT {
            mark_end(last);
        }
    }
    // The last markers cover the longest prefixes.
    let mut all = markers(request);
    let excess = all.len().saturating_sub(LIMIT);
    for block in all.drain(..excess) {
        block.as_object_mut().map(|b| b.remove("cache_control"));
    }
}

fn mark_end(message: &mut Value) {
    if let Some(block) = message
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .and_then(|blocks| blocks.last_mut())
        .filter(|block| block.get("cache_control").is_none())
    {
        mark(block);
    }
}

fn mark(block: &mut Value) {
    block["cache_control"] = json!({"type":"ephemeral"});
}

/// Every marked block, in the order Anthropic reads the request.
fn markers(request: &mut Value) -> Vec<&mut Value> {
    let Some(request) = request.as_object_mut() else {
        return vec![];
    };
    let (mut tools, mut system, mut messages) = (None, None, None);
    for (key, value) in request {
        match key.as_str() {
            "tools" => tools = value.as_array_mut(),
            "system" => system = value.as_array_mut(),
            "messages" => messages = value.as_array_mut(),
            _ => {}
        }
    }
    tools
        .into_iter()
        .flatten()
        .chain(system.into_iter().flatten())
        .chain(
            messages
                .into_iter()
                .flatten()
                .filter_map(|message| message.get_mut("content")?.as_array_mut())
                .flatten(),
        )
        .filter(|block| block.get("cache_control").is_some())
        .collect()
}

/// Puts back the markers a Chat client set on its tools and system prompt.
fn restore(request: &mut Value, client: &Value) {
    if let (Some(tools), Some(sent)) = (
        request.get_mut("tools").and_then(Value::as_array_mut),
        client["tools"].as_array(),
    ) {
        for (tool, sent) in tools.iter_mut().zip(sent) {
            if let Some(marker) = sent.get("cache_control").filter(|m| m.is_object()) {
                tool["cache_control"] = marker.clone();
            }
        }
    }
    let mut blocks = vec![];
    for message in client["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .take_while(|m| matches!(m["role"].as_str(), Some("system" | "developer")))
    {
        if let Some(text) = message["content"].as_str() {
            blocks.push(json!({"type":"text","text":text}));
        }
        for part in message["content"].as_array().into_iter().flatten() {
            if let Some(text) = part["text"].as_str() {
                let mut block = json!({"type":"text","text":text});
                if let Some(marker) = part.get("cache_control").filter(|m| m.is_object()) {
                    block["cache_control"] = marker.clone();
                }
                blocks.push(block);
            }
        }
    }
    // Anthropic refuses an empty text block.
    blocks.retain(|block| block["text"] != "");
    if blocks.iter().any(|b| b.get("cache_control").is_some()) {
        request["system"] = json!(blocks);
    }
}
