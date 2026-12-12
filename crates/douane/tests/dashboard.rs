use axum::{body::Body, http::Request};
use douane::{ledger::Call, settings::Config, state::AppState};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn request_pages_keep_retries_and_filter_before_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.auth_dir = dir.path().join("auth");
    config.server.database = dir.path().join("history.sqlite");
    let state = AppState::new(config, None).unwrap();
    for (id, group, retry, client, status) in [
        ("1", "1", false, "tool", 403),
        ("2", "2", true, "tool", 429),
        ("3", "2", false, "tool", 200),
        ("4", "4", false, "other", 200),
    ] {
        state.ledger.record(Call {
            id: id.into(),
            request_id: group.into(),
            client_id: Some(client.into()),
            is_retry: retry,
            status,
            started_at: format!("2026-12-0{id}T00:00:00.780Z"),
            ..Default::default()
        });
    }
    let app = douane::router(state);
    let list = |query: String| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/admin/api/requests?limit=1&client=tool{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes(),
            )
            .unwrap()
        }
    };
    let first = list(String::new()).await;
    assert_eq!(first["calls"][0]["id"], "3");
    assert_eq!(first["calls"][1]["id"], "2");
    let older = list(format!("&before={}", first["next"])).await;
    assert_eq!(older["calls"][0]["id"], "1");
    assert_eq!(older["next"], Value::Null);
    let errors = list("&errors=true".into()).await;
    assert_eq!(errors, older);
    let day = list("&from=2026-12-03&until=2026-12-04".into()).await;
    assert_eq!(day["calls"], first["calls"]);
    assert_eq!(day["next"], Value::Null);
    let boundary = "2026-12-03T00:00:00Z";
    assert_eq!(list(format!("&from={boundary}")).await, day);
    assert_eq!(list(format!("&until={boundary}")).await, older);
}

#[tokio::test]
async fn setup_checks_the_client_key_independently_of_the_management_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.auth_dir = dir.path().join("auth");
    config.server.database = dir.path().join("history.sqlite");
    let mut state = AppState::new(config, None).unwrap();
    std::sync::Arc::get_mut(&mut state)
        .unwrap()
        .management_token = Some("test-admin".into());
    let patch =
        serde_json::from_value(serde_json::json!({"name":"test tool","access":{"all":true}}))
            .unwrap();
    let (_, key) = state.clients.create(patch).unwrap();
    let app = douane::router(state);
    for (admin, client, expected) in [
        ("test-admin", key.as_str(), 200),
        ("test-admin", "invalid", 401),
        ("invalid", key.as_str(), 401),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/clients/models")
                    .header("authorization", format!("Bearer {admin}"))
                    .header("x-api-key", client)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
}
