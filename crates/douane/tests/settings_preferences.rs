use axum::{body::Body, http::Request};
use douane::{settings::Config, state::AppState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn provider_pace_is_opt_in_and_persists_through_partial_settings_updates() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let mut config = Config::default();
    config.server.auth_dir = directory.path().join("auth");
    config.server.database = directory.path().join("calls.sqlite");
    let state = AppState::new(config, Some(path.clone())).unwrap();
    let app = douane::router(state);
    for (method, patch, expected) in [
        ("GET", None, false),
        ("PATCH", Some(json!({"show_provider_pace":true})), true),
        ("PATCH", Some(json!({"quota_refresh_seconds":600})), true),
        ("PATCH", Some(json!({"show_provider_pace":false})), false),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/admin/api/settings")
                    .header("content-type", "application/json")
                    .body(patch.map_or_else(Body::empty, |value| Body::from(value.to_string())))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let settings: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(settings["show_provider_pace"], expected);
        if method == "PATCH" {
            let saved = serde_json::to_value(Config::load(&path).unwrap().settings).unwrap();
            assert_eq!(saved["show_provider_pace"], expected);
        }
    }
}

async fn patch(app: &axum::Router, body: Value) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/admin/api/settings")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn plan_weights_persist_per_provider_plan_and_reject_nonsense() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let mut config = Config::default();
    config.server.auth_dir = directory.path().join("auth");
    config.server.database = directory.path().join("calls.sqlite");
    let app = douane::router(AppState::new(config, Some(path.clone())).unwrap());
    let (status, settings) = patch(
        &app,
        json!({"plan_weights":{"claude":{"ultra":10,"pro":1}}}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(settings["plan_weights"]["claude"]["ultra"], 10.0);
    let saved = serde_json::to_value(Config::load(&path).unwrap().settings).unwrap();
    assert_eq!(saved["plan_weights"]["claude"]["ultra"], 10.0);
    for invalid in [
        json!({"plan_weights":{"claude":{"ultra":0}}}),
        json!({"plan_weights":{"claude":{"ultra":-2}}}),
        json!({"plan_weights":{"claude":{"ultra":5000}}}),
        json!({"plan_weights":{"nowhere":{"pro":1}}}),
        json!({"plan_weights":{"claude":{"":1}}}),
    ] {
        assert_eq!(patch(&app, invalid.clone()).await.0, 400, "{invalid}");
    }
    let (_, settings) = patch(&app, json!({"quota_refresh_seconds":600})).await;
    assert_eq!(settings["plan_weights"]["claude"]["pro"], 1.0);
}

#[tokio::test]
async fn api_credit_readings_persist_until_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let mut config = Config::default();
    config.server.auth_dir = directory.path().join("auth");
    config.server.database = directory.path().join("calls.sqlite");
    let app = douane::router(AppState::new(config, Some(path.clone())).unwrap());
    let reading = json!({"observed_at":"2026-01-01T00:00:00Z","remaining_usd":0.0});
    assert_eq!(
        patch(&app, json!({"api_credits":{"sample":reading}}))
            .await
            .0,
        200
    );
    let invalid = json!({"api_credits":{"sample":{"observed_at":"bad"}}});
    assert_eq!(patch(&app, invalid).await.0, 400);
    let (_, settings) = patch(&app, json!({"quota_refresh_seconds":600})).await;
    assert_eq!(settings["api_credits"]["sample"]["remaining_usd"], 0.0);
    let saved = Config::load(&path).unwrap().settings;
    assert_eq!(saved.api_credits["sample"].remaining_usd, Some(0.0));
    assert_eq!(patch(&app, json!({"api_credits":{}})).await.0, 200);
    assert!(Config::load(&path).unwrap().settings.api_credits.is_empty());
}

#[tokio::test]
async fn five_hour_counting_persists_per_provider_and_rejects_unknown_ones() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let mut config = Config::default();
    config.server.auth_dir = directory.path().join("auth");
    config.server.database = directory.path().join("calls.sqlite");
    let app = douane::router(AppState::new(config, Some(path.clone())).unwrap());
    let on = json!({"count_five_hour":["claude"]});
    assert_eq!(patch(&app, on).await.0, 200);
    let (_, settings) = patch(&app, json!({"quota_refresh_seconds":600})).await;
    assert_eq!(settings["count_five_hour"], json!(["claude"]));
    let saved = Config::load(&path).unwrap().settings;
    assert!(saved.count_five_hour.contains("claude"));
    let unknown = json!({"count_five_hour":["No Where"]});
    assert_eq!(patch(&app, unknown).await.0, 400);
    assert_eq!(patch(&app, json!({"count_five_hour":[]})).await.0, 200);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("count_five_hour"), "{saved}");
}
