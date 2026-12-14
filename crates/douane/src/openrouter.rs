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
    state::{SpeedCapability, SpeedOption},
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

/// The suffix for the tier `original` asks for, if it names a known one.
fn suffix(original: &Value, from: Dialect) -> Option<&'static str> {
    let tier = match from {
        Dialect::Messages => original["speed"].as_str(),
        _ => original["service_tier"].as_str(),
    }?;
    match tier {
        "priority" | "fast" => Some(":nitro"),
        "flex" => Some(":floor"),
        _ => None,
    }
}

/// Moves the tier a request asks for from its body to its upstream model
/// id. A request without a known tier goes out unchanged.
pub(crate) fn apply_speed(translated: &mut Value, original: &Value, from: Dialect) {
    let Some(suffix) = suffix(original, from) else {
        return;
    };
    if let Some(body) = translated.as_object_mut() {
        body.remove("service_tier");
        body.remove("speed");
    }
    if let Some(model) = translated["model"].as_str().filter(|m| base_model(m)) {
        translated["model"] = Value::String(format!("{model}{suffix}"));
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
        // No tier, or one it does not know: unchanged.
        for original in [json!({}), json!({"service_tier":"auto"})] {
            let mut out = json!({"model":"m","service_tier":original["service_tier"]});
            let before = out.clone();
            apply_speed(&mut out, &original, Dialect::Chat);
            assert_eq!(out, before);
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
