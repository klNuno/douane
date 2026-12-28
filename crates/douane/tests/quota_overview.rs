use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use douane::{
    settings::{Config, QuotaDisplay},
    state::AppState,
    subscriptions::SubscriptionProvider,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

fn state(directory: &std::path::Path, path: Option<std::path::PathBuf>) -> Arc<AppState> {
    let mut config = Config::default();
    config.server.auth_dir = directory.join("auth");
    config.server.database = directory.join("requests.sqlite");
    let mut state = AppState::new(config, path).unwrap();
    Arc::get_mut(&mut state).unwrap().management_token = Some("fixture-management".into());
    state
}

/// The key of a new client of `state`; every client API call needs one.
fn client_key(state: &AppState) -> String {
    let name = format!("tests {}", state.clients.list().len());
    state
        .clients
        .create(douane::clients::ClientPatch {
            name: Some(name),
            ..Default::default()
        })
        .unwrap()
        .1
}

async fn send(app: &axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn get(path: &str, bearer: Option<&str>) -> Request<Body> {
    let request = Request::builder().uri(path);
    match bearer {
        Some(bearer) => request.header("authorization", format!("Bearer {bearer}")),
        None => request,
    }
    .body(Body::empty())
    .unwrap()
}

fn patch_settings(value: Value) -> Request<Body> {
    Request::builder()
        .method("PATCH")
        .uri("/admin/api/settings")
        .header("authorization", "Bearer fixture-management")
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

#[tokio::test]
async fn quotas_use_the_same_client_authentication_as_models() {
    let directory = tempfile::tempdir().unwrap();
    let state = state(directory.path(), None);
    state
        .accounts
        .import(
            json!({"type":"claude","access_token":"fixture-access","refresh_token":"fixture-refresh","name":"chris@example.com"}),
            None,
        )
        .await
        .unwrap();
    let key = client_key(&state);
    let app = douane::router(state);
    for bearer in [None, Some("douane"), Some("subscription-proxy-key")] {
        let (models, _) = send(&app, get("/v1/models", bearer)).await;
        let (status, _) = send(&app, get("/v1/quotas", bearer)).await;
        assert_eq!(status, models);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    {
        let (models, _) = send(&app, get("/v1/models", Some(&key))).await;
        let (status, body) = send(&app, get("/v1/quotas", Some(&key))).await;
        assert_eq!(status, models);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["object"], "quotas");
        let entry = &body["providers"][0]["entries"][0];
        assert_eq!(entry["label"], "chris@…");
        assert_eq!(entry["accounts"], 1);
        assert_eq!(entry["status"], "ready");
        for field in ["plan", "error", "updated_at"] {
            assert_eq!(entry.get(field), Some(&Value::Null));
        }
        let text = body.to_string();
        assert!(!text.contains("fixture-"));
        assert!(!text.contains("example.com"));
    }
    // Management credentials are not client credentials and do not change the answer.
    let (status, _) = send(&app, get("/admin/api/quotas", Some("douane"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_client_refresh_reads_every_account_and_reports_failures_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let state = state(directory.path(), None);
    // Without a Google project the read fails before leaving the process.
    state
        .accounts
        .import(
            json!({"type":"antigravity","access_token":"fixture-access","name":"Antigravity"}),
            None,
        )
        .await
        .unwrap();
    // Qwen has no quota reader: it stays out of the overview, refresh or not.
    state
        .accounts
        .import(
            json!({"type":"qwen","access_token":"fixture-access","name":"Qwen"}),
            None,
        )
        .await
        .unwrap();
    let key = client_key(&state);
    let app = douane::router(state);
    let (_, body) = send(&app, get("/v1/quotas", Some(&key))).await;
    assert_eq!(body["providers"].as_array().unwrap().len(), 1);
    assert_eq!(body["providers"][0]["entries"][0]["error"], Value::Null);
    let (status, body) = send(&app, get("/v1/quotas?refresh=1", Some(&key))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["providers"].as_array().unwrap().len(), 1);
    assert_eq!(body["providers"][0]["provider"], "antigravity");
    assert_eq!(
        body["providers"][0]["entries"][0]["error"],
        "invalid authentication file: missing Google project ID"
    );
}

#[tokio::test]
async fn quota_display_defaults_to_accounts_for_every_provider() {
    let directory = tempfile::tempdir().unwrap();
    let state = state(directory.path(), None);
    for name in ["One", "Two"] {
        state
            .accounts
            .import(
                json!({"type":"codex","access_token":"fixture-access","name":name}),
                None,
            )
            .await
            .unwrap();
    }
    let key = client_key(&state);
    let app = douane::router(state.clone());
    let (_, settings) = send(&app, get("/admin/api/settings", Some("fixture-management"))).await;
    assert_eq!(settings["quota_display"], json!({}));
    assert_eq!(
        state
            .config
            .read()
            .await
            .settings
            .quota_display(SubscriptionProvider::Codex),
        QuotaDisplay::Accounts
    );
    let (_, body) = send(&app, get("/v1/quotas", Some(&key))).await;
    assert_eq!(body["providers"].as_array().unwrap().len(), 1);
    assert_eq!(body["providers"][0]["provider"], "codex");
    assert_eq!(body["providers"][0]["name"], "Codex");
    assert_eq!(body["providers"][0]["display"], "accounts");
    let labels: Vec<_> = body["providers"][0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["One", "Two"]);
}

#[tokio::test]
async fn quota_display_persists_through_the_settings_api() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let state = state(directory.path(), Some(path.clone()));
    for name in ["One", "Two"] {
        state
            .accounts
            .import(
                json!({"type":"antigravity","access_token":"fixture-access","name":name}),
                None,
            )
            .await
            .unwrap();
    }
    let key = client_key(&state);
    let app = douane::router(state);

    let (status, settings) = send(
        &app,
        patch_settings(json!({"quota_display":{"antigravity":"average"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["quota_display"], json!({"antigravity":"average"}));
    assert_eq!(settings["strategy"], "smart");

    let saved = Config::load(&path).unwrap();
    assert_eq!(
        saved
            .settings
            .quota_display(SubscriptionProvider::Antigravity),
        QuotaDisplay::Average
    );
    assert_eq!(
        saved.settings.quota_display(SubscriptionProvider::Claude),
        QuotaDisplay::Accounts
    );

    let (_, body) = send(&app, get("/v1/quotas", Some(&key))).await;
    let provider = &body["providers"][0];
    assert_eq!(provider["display"], "average");
    assert_eq!(provider["entries"].as_array().unwrap().len(), 1);
    assert_eq!(provider["entries"][0]["id"], "antigravity");
    assert_eq!(provider["entries"][0]["label"], "Antigravity · 2 comptes");
    assert_eq!(provider["entries"][0]["accounts"], 2);

    for invalid in [
        json!({"quota_display":{"anthropic":"average"}}),
        json!({"quota_display":{"unknown":"average"}}),
        json!({"quota_display":{"claude":"sum"}}),
    ] {
        let (status, _) = send(&app, patch_settings(invalid)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (_, settings) = send(&app, get("/admin/api/settings", Some("fixture-management"))).await;
    assert_eq!(settings["quota_display"], json!({"antigravity":"average"}));

    let (status, settings) = send(&app, patch_settings(json!({"quota_display":{}}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["quota_display"], json!({}));
    let (_, body) = send(&app, get("/v1/quotas", Some(&key))).await;
    assert_eq!(body["providers"][0]["display"], "accounts");
    assert_eq!(body["providers"][0]["entries"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn quota_windows_persist_and_reject_bad_ids() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let app = douane::router(state(directory.path(), Some(path.clone())));
    // A custom endpoint's route takes a choice like a subscription.
    let choice = json!({
        "claude":{"hidden":["seven-day-opus"],"primary":"five-hour"},
        "openrouter":{"hidden":["openrouter-free-daily"],"primary":null}
    });

    let (status, settings) = send(&app, patch_settings(json!({ "quota_windows": choice }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["quota_windows"], choice);
    let saved = Config::load(&path).unwrap();
    let windows = saved.settings.quota_windows("claude").unwrap();
    assert_eq!(windows.primary.as_deref(), Some("five-hour"));
    assert!(windows.hidden.contains("seven-day-opus"));
    let route = saved.settings.quota_windows("openrouter").unwrap();
    assert!(route.hidden.contains("openrouter-free-daily"));
    assert!(saved.settings.quota_windows("codex").is_none());

    let long = "x".repeat(81);
    for invalid in [
        json!({"quota_windows":{"anthropic":{}}}),
        json!({"quota_windows":{"Open Router":{}}}),
        json!({"quota_windows":{"claude":{"hidden":[""]}}}),
        json!({"quota_windows":{"claude":{"hidden":[long]}}}),
        json!({"quota_windows":{"claude":{"primary":"a\nb"}}}),
        json!({"quota_windows":{"claude":{"shown":["five-hour"]}}}),
    ] {
        let (status, _) = send(&app, patch_settings(invalid)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (_, settings) = send(&app, get("/admin/api/settings", Some("fixture-management"))).await;
    assert_eq!(settings["quota_windows"], choice);

    let (status, settings) = send(&app, patch_settings(json!({"quota_windows":{}}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["quota_windows"], json!({}));
}

#[tokio::test]
async fn a_quota_name_and_logo_persist_and_reject_what_a_client_cannot_draw() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let app = douane::router(state(directory.path(), Some(path.clone())));
    let svg = "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=";
    let choice = json!({
        "claude":{"name":"Claude studio","logo":null},
        "openrouter":{"name":null,"logo":{"dark":svg,"light":svg}}
    });
    let (status, settings) = send(&app, patch_settings(json!({"quota_identity":choice}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["quota_identity"], choice);
    let saved = Config::load(&path).unwrap().settings;
    let claude = saved.quota_identity("claude").unwrap();
    assert_eq!(claude.name.as_deref(), Some("Claude studio"));
    let logo = saved.quota_identity("openrouter").unwrap().logo.as_ref();
    assert_eq!(logo.unwrap().light.as_deref(), Some(svg));

    // An SVG of so many bytes in base64, 4 characters for each 3 spaces.
    let svg_of = |spaces: usize| format!("{}{}", svg.replace("4=", "4g"), "ICAg".repeat(spaces));
    let large = svg_of(12 * 1024);
    let full = json!({"logo":{"dark":svg_of(10 * 1024)}});
    let many: serde_json::Map<_, _> = (0..13).map(|n| (format!("r{n}"), full.clone())).collect();
    for (invalid, reason) in [
        (json!({"anthropic":{"name":"A"}}), "provider or route"),
        (json!({"claude":{"name":""}}), "characters"),
        (json!({"claude":{"name":" Claude"}}), "characters"),
        (json!({"claude":{"name":"a\nb"}}), "characters"),
        (json!({"claude":{"name":"x".repeat(81)}}), "characters"),
        (
            json!({"claude":{"logo":{"dark":"https://example.com/a.svg"}}}),
            "data: URL",
        ),
        (
            json!({"claude":{"logo":{"dark":svg,"light":"data:image/png;base64,AAAA"}}}),
            "data: URL",
        ),
        (json!({"claude":{"logo":{"dark":large}}}), "data: URL"),
        (json!(many), "together"),
        (json!({"claude":{"icon":svg}}), "invalid settings"),
    ] {
        let (status, body) = send(&app, patch_settings(json!({"quota_identity":invalid}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.to_string().contains(reason), "{body}");
    }

    // Without any choice the file has no trace of the key, which a version
    // that does not know it would refuse.
    let (status, _) = send(&app, patch_settings(json!({"quota_identity":{}}))).await;
    assert_eq!(status, StatusCode::OK);
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("quota_identity"));
}
