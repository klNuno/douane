//! Which Antigravity account signed each Gemini thought signature.
//!
//! Google binds a `thoughtSignature` to the account (its Cloud project) that
//! produced it: another account refuses a history that carries it. douane
//! notes the signer of every signature it relays, so a conversation can move
//! to another account when its own stops serving. Before a request leaves,
//! signatures the receiving account did not sign are taken out, and the first
//! function call of each model turn gets the validator bypass Google documents
//! for history it did not sign. Only fingerprints are kept, in memory.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};

/// Google's documented bypass for a function call whose signature is absent.
pub const BYPASS: &str = "skip_thought_signature_validator";
const BYPASSES: [&str; 2] = [BYPASS, "context_engineering_is_the_way_to_go"];
/// The protobuf JSON mapping accepts both spellings of the field.
const KEYS: [&str; 2] = ["thoughtSignature", "thought_signature"];

pub type Fingerprint = [u8; 16];

fn fingerprint(signature: &str) -> Fingerprint {
    let digest = Sha256::digest(signature.as_bytes());
    let mut print = [0; 16];
    print.copy_from_slice(&digest[..16]);
    print
}

pub struct Signatures {
    signers: HashMap<Fingerprint, String>,
    order: VecDeque<Fingerprint>,
    limit: usize,
}

impl Default for Signatures {
    fn default() -> Self {
        Self::with_limit(200_000)
    }
}

impl Signatures {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            signers: HashMap::new(),
            order: VecDeque::new(),
            limit: limit.max(1),
        }
    }

    /// Fingerprints of the signatures an answer carries, computed before
    /// the book is locked.
    pub fn prints(answer: &Value) -> Vec<Fingerprint> {
        let mut found = Vec::new();
        collect(answer, &mut found);
        found
            .into_iter()
            .filter(|signature| !BYPASSES.contains(signature))
            .map(fingerprint)
            .collect()
    }

    /// Notes `account` as the signer of these signatures.
    pub fn record(&mut self, account: &str, prints: Vec<Fingerprint>) {
        for print in prints {
            if self.signers.insert(print, account.to_owned()).is_none() {
                self.order.push_back(print);
            }
        }
        while self.order.len() > self.limit {
            if let Some(old) = self.order.pop_front() {
                self.signers.remove(&old);
            }
        }
    }

    /// Prepares a native Gemini request's `contents` for `account`. Returns
    /// how many signatures were taken out.
    pub fn scrub(&self, account: &str, request: &mut Value) -> usize {
        let Some(contents) = request.get_mut("contents").and_then(Value::as_array_mut) else {
            return 0;
        };
        let mut removed = 0;
        for content in contents.iter_mut() {
            let model = content["role"] == "model";
            let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
                continue;
            };
            let mut stripped = vec![false; parts.len()];
            for (part, stripped) in parts.iter_mut().zip(stripped.iter_mut()) {
                let Some(part) = part.as_object_mut() else {
                    continue;
                };
                for key in KEYS {
                    let foreign = part.get(key).and_then(Value::as_str).is_some_and(|s| {
                        !BYPASSES.contains(&s)
                            && self
                                .signers
                                .get(&fingerprint(s))
                                .is_none_or(|by| by != account)
                    });
                    if foreign {
                        part.remove(key);
                        removed += 1;
                        *stripped = true;
                    }
                }
            }
            // Gemini checks the first call of each step: once its turn lost a
            // signature, that call carries none this account can read.
            if model
                && stripped.contains(&true)
                && let Some(call) = parts.iter_mut().find(|p| {
                    p.get("functionCall")
                        .or_else(|| p.get("function_call"))
                        .is_some()
                })
                && KEYS.iter().all(|key| call.get(key).is_none())
            {
                call["thoughtSignature"] = Value::from(BYPASS);
            }
            // A part that only carried a signature now carries nothing; any
            // other part stays as the client sent it.
            let mut index = 0;
            parts.retain(|part| {
                index += 1;
                !(stripped[index - 1] && emptied(part))
            });
        }
        if removed > 0 {
            merge_emptied_turns(contents);
        }
        removed
    }
}

/// Drops the turns left without parts and joins the neighbours of the same
/// role they separated, as one turn.
fn merge_emptied_turns(contents: &mut Vec<Value>) {
    let mut kept: Vec<Value> = Vec::with_capacity(contents.len());
    let mut gap = false;
    for content in contents.drain(..) {
        if content["parts"].as_array().is_some_and(Vec::is_empty) {
            gap = true;
            continue;
        }
        if std::mem::take(&mut gap)
            && let Some(previous) = kept.last_mut()
            && previous["role"] == content["role"]
            && let (Some(into), Some(from)) = (
                previous.get_mut("parts").and_then(Value::as_array_mut),
                content["parts"].as_array(),
            )
        {
            into.extend(from.iter().cloned());
            continue;
        }
        kept.push(content);
    }
    *contents = kept;
}

/// What is left once a signature went: nothing, or an empty thought.
fn emptied(part: &Value) -> bool {
    part.as_object().is_some_and(|p| {
        p.iter()
            .all(|(key, value)| key == "thought" || key == "text" && value == "")
    })
}

fn collect<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                match (key.as_str(), inner) {
                    ("thoughtSignature" | "thought_signature", Value::String(s)) => found.push(s),
                    _ => collect(inner, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn history(first: &str, second: &str) -> Value {
        json!({"contents":[
            {"role":"user","parts":[{"text":"hi"}]},
            {"role":"model","parts":[
                {"text":"","thought":true,"thoughtSignature":first},
                {"functionCall":{"name":"a","args":{}},"thoughtSignature":first},
                {"functionCall":{"name":"b","args":{}}}
            ]},
            {"role":"user","parts":[{"functionResponse":{"name":"a","response":{}}},{"functionResponse":{"name":"b","response":{}}}]},
            {"role":"model","parts":[{"text":"done","thoughtSignature":second}]}
        ]})
    }

    #[test]
    fn the_signing_account_gets_its_history_untouched() {
        let mut book = Signatures::default();
        book.record("a", Signatures::prints(&json!({"response":{"candidates":[{"content":{"parts":[{"text":"x","thoughtSignature":"SIG_A"}]}}]}})));
        book.record("a", Signatures::prints(&json!({"candidates":[{"content":{"parts":[{"text":"y","thoughtSignature":"SIG_A2"}]}}]})));
        let mut request = history("SIG_A", "SIG_A2");
        let sent = request.clone();
        assert_eq!(book.scrub("a", &mut request), 0);
        assert_eq!(request, sent);
    }

    #[test]
    fn another_account_gets_no_foreign_signature_and_a_bypassed_first_call() {
        let mut book = Signatures::default();
        book.record(
            "a",
            Signatures::prints(
                &json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"SIG_A"}]}}]}),
            ),
        );
        book.record(
            "b",
            Signatures::prints(
                &json!({"candidates":[{"content":{"parts":[{"thoughtSignature":"SIG_B"}]}}]}),
            ),
        );
        let mut request = history("SIG_A", "SIG_B");
        assert_eq!(book.scrub("b", &mut request), 2);
        let model = &request["contents"][1]["parts"];
        // The empty thought carrier is gone; the first call is bypassed.
        assert_eq!(model.as_array().unwrap().len(), 2);
        assert_eq!(model[0]["thoughtSignature"], BYPASS);
        assert_eq!(model[0]["functionCall"]["name"], "a");
        assert!(model[1].get("thoughtSignature").is_none());
        // Its own later signature stays.
        assert_eq!(
            request["contents"][3]["parts"][0]["thoughtSignature"],
            "SIG_B"
        );
    }

    #[test]
    fn an_unknown_signer_counts_as_foreign_and_a_bypass_stays() {
        let book = Signatures::default();
        let mut request = json!({"contents":[{"role":"model","parts":[
            {"functionCall":{"name":"a"},"thoughtSignature":"FROM_BEFORE_A_RESTART"},
            {"functionCall":{"name":"b"},"thoughtSignature":BYPASS}
        ]}]});
        assert_eq!(book.scrub("x", &mut request), 1);
        assert_eq!(
            request["contents"][0]["parts"][0]["thoughtSignature"],
            BYPASS
        );
        assert_eq!(
            request["contents"][0]["parts"][1]["thoughtSignature"],
            BYPASS
        );
    }

    #[test]
    fn a_turn_left_empty_leaves_the_history() {
        let book = Signatures::default();
        let mut request = json!({"contents":[
            {"role":"user","parts":[{"text":"hi"}]},
            {"role":"model","parts":[{"text":"","thoughtSignature":"OLD"}]},
            {"role":"user","parts":[{"text":"again"}]}
        ]});
        assert_eq!(book.scrub("x", &mut request), 1);
        assert_eq!(
            request["contents"],
            json!([{"role":"user","parts":[{"text":"hi"},{"text":"again"}]}])
        );
    }

    #[test]
    fn a_part_left_with_nothing_goes_and_untouched_parts_stay() {
        let book = Signatures::default();
        let mut request = json!({"contents":[
            {"role":"user","parts":[{"text":""},{"text":"hi"}]},
            {"role":"model","parts":[
                {"thoughtSignature":"OLD"},
                {"thought":true,"thought_signature":"OLD"},
                {"text":""},
                {"text":"answer"}
            ]}
        ]});
        assert_eq!(book.scrub("x", &mut request), 2);
        // The client's own empty text parts are not douane's to drop.
        assert_eq!(
            request["contents"],
            json!([
                {"role":"user","parts":[{"text":""},{"text":"hi"}]},
                {"role":"model","parts":[{"text":""},{"text":"answer"}]}
            ])
        );
    }

    #[test]
    fn a_turn_that_lost_its_signature_elsewhere_still_bypasses_its_first_call() {
        let book = Signatures::default();
        let mut request = json!({"contents":[{"role":"model","parts":[
            {"text":"plan","thought":true,"thoughtSignature":"OLD"},
            {"functionCall":{"name":"a"}},
            {"functionCall":{"name":"b"}}
        ]}]});
        assert_eq!(book.scrub("x", &mut request), 1);
        let parts = &request["contents"][0]["parts"];
        assert!(parts[0].get("thoughtSignature").is_none());
        assert_eq!(parts[1]["thoughtSignature"], BYPASS);
        assert!(parts[2].get("thoughtSignature").is_none());
    }

    #[test]
    fn a_snake_case_call_gets_the_bypass_too() {
        let book = Signatures::default();
        let mut request = json!({"contents":[{"role":"model","parts":[
            {"function_call":{"name":"a"},"thought_signature":"OLD"}
        ]}]});
        assert_eq!(book.scrub("x", &mut request), 1);
        assert_eq!(
            request["contents"][0]["parts"][0],
            json!({"function_call":{"name":"a"},"thoughtSignature":BYPASS})
        );
    }

    #[test]
    fn model_turns_split_by_an_emptied_turn_join() {
        let book = Signatures::default();
        let mut request = json!({"contents":[
            {"role":"model","parts":[{"text":"one"}]},
            {"role":"user","parts":[{"thoughtSignature":"OLD"}]},
            {"role":"model","parts":[{"text":"two"}]}
        ]});
        assert_eq!(book.scrub("x", &mut request), 1);
        assert_eq!(
            request["contents"],
            json!([{"role":"model","parts":[{"text":"one"},{"text":"two"}]}])
        );
    }

    #[test]
    fn the_book_forgets_its_oldest_signatures_past_its_limit() {
        let mut book = Signatures::with_limit(2);
        for sig in ["S1", "S2", "S3"] {
            book.record("a", Signatures::prints(&json!({"thoughtSignature":sig})));
        }
        let mut first =
            json!({"contents":[{"role":"model","parts":[{"text":"t","thoughtSignature":"S1"}]}]});
        let mut last =
            json!({"contents":[{"role":"model","parts":[{"text":"t","thoughtSignature":"S3"}]}]});
        assert_eq!(book.scrub("a", &mut first), 1);
        assert_eq!(book.scrub("a", &mut last), 0);
    }
}
