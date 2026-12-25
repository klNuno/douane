//! Which Claude account holds the prompt cache of a conversation, until when.
//!
//! Anthropic caches a prompt per account: a conversation that changes account
//! writes its whole context again, for many times the price of reading it.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const HOUR: Duration = Duration::from_secs(3600);
const FIVE_MINUTES: Duration = Duration::from_secs(300);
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

struct Held {
    account: String,
    warm_until: Instant,
}

#[derive(Default)]
pub(crate) struct PromptCache {
    prefixes: HashMap<Prefix, Held>,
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

    /// Records an accepted request. A side request with a shorter marker, such
    /// as the suggestion Claude Code asks for after each answer, does not
    /// shorten what the account already holds.
    pub fn accepted(
        &mut self,
        prefix: &Prefix,
        account: &str,
        started: Instant,
        lifetime: Duration,
    ) {
        let now = Instant::now();
        if self.prefixes.len() >= PREFIXES && !self.prefixes.contains_key(prefix) {
            self.prefixes.retain(|_, held| held.warm_until > now);
            if self.prefixes.len() >= PREFIXES {
                return;
            }
        }
        let mut warm_until = started + lifetime;
        if let Some(earlier) = self
            .prefixes
            .get(prefix)
            .filter(|held| held.account == account)
        {
            warm_until = warm_until.max(earlier.warm_until);
        }
        self.prefixes.insert(
            prefix.clone(),
            Held {
                account: account.into(),
                warm_until,
            },
        );
    }
}

/// How long Anthropic keeps this request's whole prefix, `None` without a
/// marker. The messages carry the shortest one.
pub(crate) fn lifetime(body: &Value) -> Option<Duration> {
    fn blocks(value: &Value) -> impl Iterator<Item = &Value> {
        value.as_array().into_iter().flatten()
    }
    let messages = blocks(&body["messages"]).flat_map(|message| blocks(&message["content"]));
    std::iter::once(body)
        .chain(blocks(&body["tools"]))
        .chain(blocks(&body["system"]))
        // A tool result holds blocks of its own.
        .chain(messages.flat_map(|block| std::iter::once(block).chain(blocks(&block["content"]))))
        .map(|block| &block["cache_control"])
        .filter(|marker| marker.is_object())
        .map(|marker| {
            if marker["ttl"] == "1h" {
                HOUR
            } else {
                FIVE_MINUTES
            }
        })
        .min()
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
        assert_eq!(lifetime(&marked(hour.clone(), hour.clone())), Some(HOUR));
        assert_eq!(lifetime(&marked(hour, five)), Some(FIVE_MINUTES));
        assert_eq!(lifetime(&marked(Value::Null, Value::Null)), None);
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
            cache.accepted(&prefix, account, start, lifetime);
            cache.prefixes[&prefix].warm_until - start
        };
        assert_eq!(accepted(&mut cache, "a", HOUR), HOUR);
        assert_eq!(accepted(&mut cache, "a", FIVE_MINUTES), HOUR);
        let other = accepted(&mut cache, "b", FIVE_MINUTES);
        assert_eq!(other, FIVE_MINUTES, "another account starts over");
    }
}
