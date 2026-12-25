//! Which Claude account holds the prompt cache of a conversation, until when,
//! and keeping a five-minute cache alive between two requests.
//!
//! Anthropic caches a prompt per account: a conversation that changes account
//! writes its whole context again, for many times the price of reading it.

use axum::{body::Bytes, http::HeaderMap};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const HOUR: Duration = Duration::from_secs(3600);
const FIVE_MINUTES: Duration = Duration::from_secs(300);
/// A five-minute cache is read again after this long without a request.
/// Anthropic counts from the start of the last one.
pub(crate) const REFRESH_AFTER: Duration = Duration::from_secs(270);
/// Refreshes while the client runs a tool: it comes back, only later.
const REFRESHES_DURING_TOOL: u32 = 6;
/// Refreshes once the answer is over: the next message may never come.
const REFRESHES_AFTER_ANSWER: u32 = 3;
/// Smaller requests cost less to write again than to track.
const SMALLEST_REPLAY: usize = 64 * 1024;
/// All request bodies held for a refresh.
const REPLAY_MEMORY: usize = 256 * 1024 * 1024;
const PREFIXES: usize = 10_000;

/// A conversation as its prompt cache sees it: a compaction or a subagent
/// starts another prefix in the same session, a copy keeps the prefix under a
/// new session id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Prefix {
    session: String,
    /// Model and first message.
    opening: String,
}

impl Prefix {
    pub fn of(session: Option<&str>, messages_request: &Value) -> Option<Self> {
        let first = messages_request["messages"].as_array()?.first()?;
        let mut hash = Sha256::new();
        hash.update(messages_request["model"].as_str()?);
        match &first["content"] {
            // The markers move along the conversation; the text does not.
            Value::Array(blocks) => {
                for block in blocks {
                    let mut block = block.clone();
                    if let Some(fields) = block.as_object_mut() {
                        fields.remove("cache_control");
                    }
                    hash.update(block.to_string());
                }
            }
            content => hash.update(json!({"type":"text","text":content}).to_string()),
        }
        Some(Self {
            session: session?.into(),
            opening: hex::encode(hash.finalize()),
        })
    }
}

/// A request sent again only to read its cache.
pub(crate) struct Replay {
    pub url: String,
    pub headers: HeaderMap,
    pub model: String,
    /// Client id: its rights are read again at each refresh.
    pub client: Option<String>,
    pub account: String,
    body: Bytes,
}

impl Replay {
    /// `None` when the request is too small to matter.
    pub fn new(
        url: &str,
        headers: HeaderMap,
        model: &str,
        client: Option<&crate::clients::Client>,
        account: &str,
        body: &Bytes,
    ) -> Option<Self> {
        (body.len() >= SMALLEST_REPLAY).then(|| Self {
            url: url.into(),
            headers,
            model: model.into(),
            client: client.map(|client| client.id.clone()),
            account: account.into(),
            body: body.clone(),
        })
    }

    /// The same prompt, with no answer asked.
    pub fn body(&self) -> Option<Vec<u8>> {
        let mut body: Value = serde_json::from_slice(&self.body).ok()?;
        body["max_tokens"] = json!(0);
        body["stream"] = json!(false);
        serde_json::to_vec(&body).ok()
    }
}

struct Held {
    account: String,
    warm_until: Instant,
    /// Distinguishes the last request from those it replaced.
    turn: u64,
    /// The last answer ended on a tool call.
    tool: Arc<AtomicBool>,
    replay: Option<Arc<Replay>>,
}

#[derive(Default)]
pub(crate) struct PromptCache {
    prefixes: HashMap<Prefix, Held>,
    turns: u64,
}

impl PromptCache {
    /// The account whose cache still holds this conversation, or the one it
    /// was copied from.
    pub fn holder(&self, prefix: &Prefix) -> Option<String> {
        let now = Instant::now();
        self.prefixes
            .get(prefix)
            .filter(|held| held.warm_until > now)
            .or_else(|| {
                self.prefixes
                    .iter()
                    .filter(|(other, held)| {
                        other.opening == prefix.opening && held.warm_until > now
                    })
                    .map(|(_, held)| held)
                    .max_by_key(|held| held.warm_until)
            })
            .map(|held| held.account.clone())
    }

    /// Records an accepted request. Returns its turn when `replay` is kept.
    /// One without a replay, such as the suggestion Claude Code asks for after
    /// each answer, leaves the conversation its refreshes.
    pub fn accepted(
        &mut self,
        prefix: &Prefix,
        account: &str,
        started: Instant,
        lifetime: Duration,
        tool: Arc<AtomicBool>,
        replay: Option<Replay>,
    ) -> Option<u64> {
        let now = Instant::now();
        if self.prefixes.len() >= PREFIXES && !self.prefixes.contains_key(prefix) {
            self.prefixes.retain(|_, held| held.warm_until > now);
            if self.prefixes.len() >= PREFIXES {
                return None;
            }
        }
        let earlier = self
            .prefixes
            .remove(prefix)
            .filter(|held| held.account == account);
        let replay = replay
            .filter(|replay| {
                let used: usize = self
                    .prefixes
                    .values()
                    .filter_map(|held| held.replay.as_ref())
                    .map(|replay| replay.body.len())
                    .sum();
                used + replay.body.len() <= REPLAY_MEMORY
            })
            .map(Arc::new);
        let mut warm_until = started + lifetime;
        if let Some(earlier) = earlier {
            warm_until = warm_until.max(earlier.warm_until);
            if replay.is_none() {
                let held = Held {
                    warm_until,
                    ..earlier
                };
                self.prefixes.insert(prefix.clone(), held);
                return None;
            }
        }
        self.turns += 1;
        let turn = self.turns;
        let kept = replay.is_some();
        self.prefixes.insert(
            prefix.clone(),
            Held {
                account: account.into(),
                warm_until,
                turn,
                tool,
                replay,
            },
        );
        kept.then_some(turn)
    }

    /// The replay to send after `sent` earlier ones, while `turn` is still the
    /// conversation's last request.
    pub fn due(&mut self, prefix: &Prefix, turn: u64, sent: u32) -> Option<Arc<Replay>> {
        let held = self
            .prefixes
            .get_mut(prefix)
            .filter(|held| held.turn == turn)?;
        let most = if held.tool.load(Ordering::Relaxed) {
            REFRESHES_DURING_TOOL
        } else {
            REFRESHES_AFTER_ANSWER
        };
        if sent >= most {
            held.replay = None;
        }
        held.replay.clone()
    }

    /// `read_at` is the start of a refresh that read the cache; without one
    /// the refreshes end and the cache dies on its own.
    pub fn refreshed(&mut self, prefix: &Prefix, turn: u64, read_at: Option<Instant>) {
        if let Some(held) = self
            .prefixes
            .get_mut(prefix)
            .filter(|held| held.turn == turn)
        {
            match read_at {
                Some(start) => held.warm_until = held.warm_until.max(start + FIVE_MINUTES),
                None => held.replay = None,
            }
        }
    }
}

fn each_marker(body: &mut Value, mut visit: impl FnMut(&mut Value)) {
    fn mark(value: &mut Value, visit: &mut impl FnMut(&mut Value)) {
        if let Some(marker) = value.get_mut("cache_control").filter(|m| m.is_object()) {
            visit(marker);
        }
    }
    fn blocks(value: &mut Value, visit: &mut impl FnMut(&mut Value)) {
        for block in value.as_array_mut().into_iter().flatten() {
            mark(block, visit);
            // A tool result holds blocks of its own.
            if let Some(content) = block.get_mut("content") {
                for inner in content.as_array_mut().into_iter().flatten() {
                    mark(inner, visit);
                }
            }
        }
    }
    mark(body, &mut visit);
    for field in ["tools", "system"] {
        if let Some(value) = body.get_mut(field) {
            blocks(value, &mut visit);
        }
    }
    for message in body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(content) = message.get_mut("content") {
            blocks(content, &mut visit);
        }
    }
}

/// Turns every one-hour marker into a five-minute one. All of them: Anthropic
/// refuses a longer marker after a shorter one. A request it would refuse
/// without an output keeps its hour, since nothing could read it again.
pub(crate) fn shorten(body: &mut Value) -> bool {
    if body["thinking"]["type"] == "enabled"
        || !body["output_config"]["format"].is_null()
        || matches!(body["tool_choice"]["type"].as_str(), Some("any" | "tool"))
    {
        return false;
    }
    let mut shortened = false;
    each_marker(body, |marker| {
        if marker["ttl"] == "1h" {
            marker["ttl"] = json!("5m");
            shortened = true;
        }
    });
    shortened
}

/// How long Anthropic keeps this request's whole prefix, `None` without a
/// marker. The messages carry the shortest one.
pub(crate) fn lifetime(body: &mut Value) -> Option<Duration> {
    let mut lifetime: Option<Duration> = None;
    each_marker(body, |marker| {
        let ttl = if marker["ttl"] == "1h" {
            HOUR
        } else {
            FIVE_MINUTES
        };
        lifetime = Some(lifetime.map_or(ttl, |shortest| shortest.min(ttl)));
    });
    lifetime
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prefix_lives_as_long_as_its_shortest_marker() {
        let marked = |system: Value, message: Value| {
            json!({
                "system":[{"type":"text","text":"rules","cache_control":system}],
                "messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":message}]}],
            })
        };
        let (hour, five) = (
            json!({"type":"ephemeral","ttl":"1h"}),
            json!({"type":"ephemeral"}),
        );
        assert_eq!(
            lifetime(&mut marked(hour.clone(), hour.clone())),
            Some(HOUR)
        );
        assert_eq!(lifetime(&mut marked(hour, five)), Some(FIVE_MINUTES));
        assert_eq!(lifetime(&mut marked(Value::Null, Value::Null)), None);
    }

    #[test]
    fn a_side_request_does_not_shorten_an_hour() {
        let prefix = Prefix {
            session: "one".into(),
            opening: "hello".into(),
        };
        let mut cache = PromptCache::default();
        let start = Instant::now();
        let accepted = |cache: &mut PromptCache, account: &str, lifetime| {
            cache.accepted(&prefix, account, start, lifetime, Arc::default(), None);
            cache.prefixes[&prefix].warm_until - start
        };
        assert_eq!(accepted(&mut cache, "a", HOUR), HOUR);
        assert_eq!(accepted(&mut cache, "a", FIVE_MINUTES), HOUR);
        // Nor does a refresh of an earlier request.
        let turn = cache.prefixes[&prefix].turn;
        cache.refreshed(&prefix, turn, Some(start));
        assert_eq!(cache.prefixes[&prefix].warm_until - start, HOUR);
        let other = accepted(&mut cache, "b", FIVE_MINUTES);
        assert_eq!(other, FIVE_MINUTES, "another account starts over");
    }

    #[test]
    fn a_new_request_replaces_the_refreshes_of_the_last_one() {
        let prefix = Prefix {
            session: "one".into(),
            opening: "hello".into(),
        };
        let mut cache = PromptCache::default();
        let accepted = |cache: &mut PromptCache, size: usize| {
            let body = Bytes::from(vec![b' '; size]);
            let replay = Replay::new("", HeaderMap::new(), "", None, "a", &body);
            cache
                .accepted(
                    &prefix,
                    "a",
                    Instant::now(),
                    FIVE_MINUTES,
                    Arc::default(),
                    replay,
                )
                .unwrap()
        };
        let first = accepted(&mut cache, SMALLEST_REPLAY);
        assert!(cache.due(&prefix, first, 0).is_some());
        let second = accepted(&mut cache, SMALLEST_REPLAY + 1);
        assert!(cache.due(&prefix, first, 0).is_none());
        // A refresh of the first, still on its way, changes nothing either.
        cache.refreshed(&prefix, first, None);
        let due = cache.due(&prefix, second, 0).unwrap();
        assert_eq!(due.body.len(), SMALLEST_REPLAY + 1);
    }
}
