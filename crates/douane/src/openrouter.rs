//! OpenRouter routes: provider sorting offered as speed tiers, and catalog
//! rows that are not chat models.
//!
//! OpenRouter picks the serving provider from a suffix on the model id
//! (https://openrouter.ai/docs/guides/routing/model-variants): `:nitro` sorts
//! by throughput and admits priority endpoints, `:floor` sorts by price and
//! admits flex endpoints. Each base chat row advertises them as the speed
//! tiers Codex rows use, and a request picks one the way its API already
//! does: `service_tier` in Chat Completions and Responses (`priority`,
//! `flex`, the old `fast`), `speed: "fast"` in Messages. The field leaves the
//! body and the suffix joins the upstream model id. A tier the row does not
//! advertise is ignored.

use crate::{
    state::{Model, SpeedCapability, SpeedOption},
    subscriptions::{AccountCredential, SubscriptionProvider},
    translate::Dialect,
};
use serde_json::Value;

/// Whether `url` (a base URL or a request URL) is OpenRouter's API.
pub(crate) fn api(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| url.host_str() == Some("openrouter.ai"))
}

/// `:batch` rows are the Batch API's prices for a base model, not a model a
/// chat request can name.
pub(crate) fn chat_row(id: &str) -> bool {
    !id.ends_with(":batch")
}

/// Only a base model takes a routing suffix: a listed variant (`:free`,
/// `:thinking`) already names its own endpoints.
fn base_model(id: &str) -> bool {
    !id.contains(':')
}

/// The speed tiers an OpenRouter row advertises; `None` for a variant row.
pub(crate) fn speed(id: &str) -> Option<SpeedCapability> {
    let option = |id: &str, label: &str, description: Option<&str>| SpeedOption {
        id: id.into(),
        label: label.into(),
        description: description.map(Into::into),
    };
    base_model(id).then(|| SpeedCapability {
        options: vec![
            option("standard", "Standard", None),
            option(
                "priority",
                "Fast",
                Some("Fastest providers first (OpenRouter :nitro)"),
            ),
            option(
                "flex",
                "Economy",
                Some("Cheapest providers first (OpenRouter :floor)"),
            ),
        ],
        default: Some("standard".into()),
    })
}

/// The tier field a request carries: `speed` in Messages, `service_tier`
/// elsewhere.
fn tier(original: &Value, from: Dialect) -> Option<&str> {
    match from {
        Dialect::Messages => original["speed"].as_str(),
        _ => original["service_tier"].as_str(),
    }
}

/// The suffix for a tier OpenRouter sorts by.
fn suffix(tier: &str) -> Option<&'static str> {
    match tier {
        "priority" | "fast" => Some(":nitro"),
        "flex" => Some(":floor"),
        _ => None,
    }
}

/// Moves the tier a request asks for from its body to its upstream model
/// id. A request without a tier goes out unchanged; a tier OpenRouter does
/// not sort by (`standard`, `ultrafast`, `auto`) leaves the body and the
/// model keeps its id.
pub(crate) fn apply_speed(translated: &mut Value, original: &Value, from: Dialect) {
    let Some(tier) = tier(original, from) else {
        return;
    };
    if let Some(body) = translated.as_object_mut() {
        body.remove("service_tier");
        body.remove("speed");
    }
    let Some(suffix) = suffix(tier) else {
        return;
    };
    if let Some(model) = translated["model"].as_str().filter(|m| base_model(m)) {
        translated["model"] = Value::String(format!("{model}{suffix}"));
    }
}

/// Applies the OpenRouter row rules to the rows of `account`: `:batch`
/// rows leave and base rows advertise provider sorting. Both the live
/// listing and the named models served without one go through here.
pub(crate) fn shape_rows(account: &AccountCredential, base: &str, models: &mut Vec<Model>) {
    if account.provider != SubscriptionProvider::OpenaiCompatible || !api(base) {
        return;
    }
    models.retain(|model| chat_row(&model.id));
    for model in models {
        if let Some(speed) = speed(&model.id) {
            model.capabilities.get_or_insert_default().speed = Some(speed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_known_tier_becomes_the_model_suffix() {
        let cases = [
            (Dialect::Chat, json!({"service_tier":"priority"}), "m:nitro"),
            (Dialect::Chat, json!({"service_tier":"fast"}), "m:nitro"),
            (
                Dialect::Responses,
                json!({"service_tier":"flex"}),
                "m:floor",
            ),
            (Dialect::Messages, json!({"speed":"fast"}), "m:nitro"),
        ];
        for (from, original, model) in cases {
            let mut out = json!({"model":"m","service_tier":original["service_tier"]});
            apply_speed(&mut out, &original, from);
            assert_eq!(out, json!({"model":model}), "{original}");
        }
        // No tier: unchanged.
        let mut out = json!({"model":"m","temperature":1});
        apply_speed(&mut out, &json!({}), Dialect::Chat);
        assert_eq!(out, json!({"model":"m","temperature":1}));
        // A tier it does not know leaves the body, the model keeps its id.
        for tier in ["standard", "ultrafast", "auto"] {
            let original = json!({ "service_tier": tier });
            let mut out = json!({"model":"m","service_tier":tier});
            apply_speed(&mut out, &original, Dialect::Chat);
            assert_eq!(out, json!({"model":"m"}), "{tier}");
        }
        // A variant takes no second suffix; the tier field still leaves.
        let mut out = json!({"model":"m:free","service_tier":"priority"});
        apply_speed(&mut out, &json!({"service_tier":"priority"}), Dialect::Chat);
        assert_eq!(out, json!({"model":"m:free"}));
    }

    #[test]
    fn only_base_rows_advertise_tiers_and_batch_rows_leave() {
        assert!(speed("vendor/model").is_some());
        assert!(speed("vendor/model:free").is_none());
        assert!(chat_row("vendor/model:free"));
        assert!(!chat_row("vendor/model:batch"));
        assert!(api("https://openrouter.ai/api/v1"));
        assert!(!api("https://openrouter.example/api/v1"));
    }
}
