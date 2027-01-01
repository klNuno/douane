//! Claude API keys spent like subscriptions, against loopback upstreams.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use douane::{settings::Config, state::AppState};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

const LOW: &str = "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";
const WORKSPACE_LIMIT: &str = "You have reached your specified workspace API usage limits. You will regain access on 2027-02-01 at 00:00 UTC.";

/// The key each call carried, with its headers.
type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

/// Anthropic: a key named `empty` has no credit left, `unpaid` has a billing
/// problem, and a `wrong` message is refused for itself.
async fn anthropic(State(seen): State<Seen>, headers: HeaderMap, body: Bytes) -> Response {
    let key = headers["authorization"]
        .to_str()
        .unwrap()
        .trim_start_matches("Bearer ")
        .to_owned();
    seen.lock().unwrap().push((key.clone(), headers));
    let refusal = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"type":"error","error":{"type":"invalid_request_error","message":message}}),
            ),
        )
            .into_response()
    };
    if key.starts_with("empty") {
        return refusal(LOW);
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    if body["stream"] == true {
        return stream(&key);
    }
    if key == "workspace-limit" {
        return refusal(WORKSPACE_LIMIT);
    }
    if key == "unpaid" {
        return (
            StatusCode::PAYMENT_REQUIRED,
            Json(json!({"type":"error","error":{"type":"billing_error",
                "message":"There is an issue with your billing."}})),
        )
            .into_response();
    }
    if body["messages"][0]["content"] == "wrong" {
        return refusal("messages.0: the text said: Your credit balance is too low");
    }
    if body["messages"][0]["content"] == "wrong-workspace" {
        return refusal(
            "messages.0: the text said: You have reached your specified workspace API usage limits",
        );
    }
    Json(json!({
        "id":"msg_1","type":"message","role":"assistant","model":body["model"],
        "content":[{"type":"text","text":key}],"stop_reason":"end_turn",
        "usage":{"input_tokens":1_000_000,"output_tokens":300_000,
            "cache_read_input_tokens":0,"cache_creation_input_tokens":0}
    }))
    .into_response()
}

/// An answer whose key may run dry on the way: the error then comes inside the
/// stream, here cut in the middle of its frame.
fn stream(key: &str) -> Response {
    let event = |data: Value| {
        format!(
            "event: {}\ndata: {data}\n\n",
            data["type"].as_str().unwrap()
        )
    };
    let begun = event(
        json!({"type":"message_start","message":{"id":"msg_1","type":"message",
        "role":"assistant","model":OPUS,"content":[],"usage":{"input_tokens":10,"output_tokens":1}}}),
    ) + &event(json!({"type":"content_block_start","index":0,
            "content_block":{"type":"text","text":""}}))
        + &event(json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":key}}));
    let end = match key {
        "drained" => event(json!({"type":"error",
            "error":{"type":"invalid_request_error","message":LOW}})),
        "workspace-limit" => event(json!({"type":"error",
            "error":{"type":"invalid_request_error","message":WORKSPACE_LIMIT}})),
        "unpaid" => event(json!({"type":"error",
            "error":{"type":"billing_error","message":"There is an issue with your billing."}})),
        "refused" => event(json!({"type":"error",
            "error":{"type":"invalid_request_error","message":"messages: too long"}})),
        // The connection closes before the answer ends.
        "cut" => String::new(),
        _ => {
            event(json!({"type":"content_block_stop","index":0}))
                + &event(
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                    "usage":{"output_tokens":5}}),
                )
                + &event(json!({"type":"message_stop"}))
        }
    };
    let (head, tail) = end.split_at(end.len() / 2);
    let mut parts = vec![Ok(begun + head), Ok(tail.to_owned())];
    if key == "dropped" {
        parts.push(Err(std::io::Error::other("connection lost")));
    }
    sse(parts)
}

/// A Chat endpoint that starts an answer, then stops or reports its quota.
async fn chat(body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    let begun = json!({"id":"c1","object":"chat.completion.chunk","model":body["model"],
        "choices":[{"index":0,"delta":{"content":"Bon"},"finish_reason":null}]});
    let mut parts = vec![Ok(format!("data: {begun}\n\n"))];
    if body["model"] == "spent" {
        let end = json!({"error":{"code":"insufficient_quota","message":"no quota left"}});
        parts.push(Ok(format!("data: {end}\n\n")));
    }
    sse(parts)
}

fn sse(parts: Vec<Result<String, std::io::Error>>) -> Response {
    let parts = futures_util::stream::iter(parts).then(|part| async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        part.map(Bytes::from)
    });
    (
        [("content-type", "text/event-stream")],
        axum::body::Body::from_stream(parts),
    )
        .into_response()
}

struct Gateway {
    state: Arc<AppState>,
    url: String,
    upstream: String,
    seen: Seen,
    client: reqwest::Client,
    tasks: Vec<JoinHandle<()>>,
    directory: TempDir,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn serve(router: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (url, task)
}

impl Gateway {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("models.dev.json"),
            json!({"anthropic":{"models":{"claude-opus-5-6":{
                "cost":{"input":4,"output":20,"cache_read":0.2,"cache_write":5}}}}})
            .to_string(),
        )
        .unwrap();
        let seen = Seen::default();
        let (upstream, first) = serve(
            Router::new()
                .route("/v1/messages", post(anthropic))
                .route("/v1/chat/completions", post(chat))
                .with_state(seen.clone()),
        )
        .await;
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        config.settings.strategy = douane::scheduler::Strategy::Manual;
        let state = AppState::new(config, None).unwrap();
        let (_, key) = state
            .clients
            .create(douane::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        let (url, second) = serve(douane::router(state.clone())).await;
        let headers = [(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {key}").parse().unwrap(),
        )];
        Self {
            state,
            url,
            upstream,
            seen,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .default_headers(headers.into_iter().collect())
                .build()
                .unwrap(),
            tasks: vec![first, second],
            directory,
        }
    }

    /// Imports accounts through the dashboard's route, in the order they serve.
    async fn import(&self, accounts: &[Value]) -> Vec<String> {
        let mut ids = vec![];
        for account in accounts {
            let mut account = account.clone();
            account["base_url"] = json!(format!("{}/v1", self.upstream));
            let answer = self
                .admin(reqwest::Method::POST, "/accounts/import", account)
                .await;
            ids.push(answer["accounts"][0]["id"].as_str().unwrap().to_owned());
        }
        self.admin(
            reqwest::Method::PATCH,
            "/settings",
            json!({"account_order":{"claude":ids}}),
        )
        .await;
        ids
    }

    async fn admin(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let request = self
            .client
            .request(method.clone(), format!("{}/admin/api{path}", self.url));
        let request = if method == reqwest::Method::GET {
            request
        } else {
            request.json(&body)
        };
        let answer = request.send().await.unwrap();
        assert!(answer.status().is_success(), "{path}: {}", answer.status());
        answer.json().await.unwrap()
    }

    async fn message(&self, model: &str, text: &str) -> (u16, Option<u64>, Value) {
        let answer = self
            .client
            .post(format!("{}/v1/messages", self.url))
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "oauth-2025-04-20,context-1m-2025-08-07")
            .json(&json!({"model":model,"max_tokens":16,
                "messages":[{"role":"user","content":text}]}))
            .send()
            .await
            .unwrap();
        let status = answer.status().as_u16();
        let wait = answer
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.parse().ok());
        (status, wait, answer.json().await.unwrap())
    }

    /// The events of a streamed answer, each one read whole.
    async fn events(&self, model: &str) -> Vec<Value> {
        let answer = self
            .client
            .post(format!("{}/v1/messages", self.url))
            .header("anthropic-version", "2023-06-01")
            .json(&json!({"model":model,"max_tokens":16,"stream":true,
                "messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        let text = answer.text().await.unwrap();
        assert!(!text.contains("credit balance"), "{text}");
        text.split_terminator("\n\n")
            .map(|frame| {
                let (event, data) = frame.split_once("\ndata: ").expect(frame);
                let data: Value = serde_json::from_str(data).expect(frame);
                assert_eq!(event.strip_prefix("event: "), data["type"].as_str());
                data
            })
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.into_iter().map(|(key, _)| key).collect()
    }
}

fn key(name: &str) -> Value {
    json!({"type":"claude","api_key":name,"name":name})
}

const OPUS: &str = "claude-opus-5-6";
const DAY: u64 = 86_400;

#[tokio::test]
async fn an_empty_key_hands_over_to_the_next_account_and_rests_a_day() {
    for name in ["empty-1", "workspace-limit", "unpaid"] {
        let gateway = Gateway::new().await;
        let ids = gateway.import(&[key(name), key("full")]).await;
        let (status, _, answer) = gateway.message(OPUS, "hi").await;
        assert_eq!(
            (status, &answer["content"][0]["text"]),
            (200, &json!("full"))
        );
        assert_eq!(gateway.keys(), [name, "full"]);
        // The next request does not ask the empty key again.
        assert_eq!(gateway.message(OPUS, "hi").await.0, 200);
        assert_eq!(gateway.keys(), ["full"]);
        let accounts = gateway
            .admin(reqwest::Method::GET, "/accounts", Value::Null)
            .await;
        let empty = accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|account| account["id"] == ids[0].as_str())
            .unwrap();
        assert_eq!(empty["status"], "cooldown");
    }
}

/// Claude Code ends the turn on a balance error inside an answer and asks
/// again on an overload: the next account then takes the conversation.
#[tokio::test]
async fn a_key_that_runs_dry_in_an_answer_has_the_client_ask_again() {
    for name in ["drained", "workspace-limit", "unpaid"] {
        let gateway = Gateway::new().await;
        gateway.import(&[key(name), key("full")]).await;
        let events = gateway.events(OPUS).await;
        let last = events.last().unwrap();
        assert_eq!(last["error"]["type"], "overloaded_error", "{events:?}");
        assert_eq!(events[2]["delta"]["text"], name);
        assert_eq!(events.len(), 4, "{events:?}");
        // The key rests: the client's retry and the next turn go elsewhere.
        for _ in 0..2 {
            let events = gateway.events(OPUS).await;
            assert_eq!(events.last().unwrap()["type"], "message_stop");
            assert_eq!(events[2]["delta"]["text"], "full");
        }
        assert_eq!(gateway.keys(), [name, "full", "full"]);
        let accounts = gateway
            .admin(reqwest::Method::GET, "/accounts", Value::Null)
            .await;
        let accounts = accounts["accounts"].as_array().unwrap();
        let dry = accounts.iter().find(|a| a["name"] == name).unwrap();
        let rest = time::OffsetDateTime::parse(
            dry["retry_at"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
            - time::OffsetDateTime::now_utc();
        assert!(rest > time::Duration::hours(23), "{rest}");
    }
}

/// An answer the connection cut is worth asking again, a request Anthropic
/// refused is not.
#[tokio::test]
async fn only_an_answer_cut_short_is_asked_again() {
    for (name, kind) in [
        ("cut", json!("overloaded_error")),
        ("refused", json!("invalid_request_error")),
        // Its connection is lost once the answer is whole.
        ("dropped", Value::Null),
    ] {
        let gateway = Gateway::new().await;
        gateway.import(&[key(name)]).await;
        let events = gateway.events(OPUS).await;
        assert_eq!(events.last().unwrap()["error"]["type"], kind, "{events:?}");
        gateway.state.ledger.flush().await;
        let error = gateway.state.ledger.calls(1).await[0].error.clone();
        assert_eq!(error.is_none(), name == "dropped", "{error:?}");
    }
    // The same through a translation.
    let gateway = Gateway::new().await;
    gateway
        .admin(
            reqwest::Method::POST,
            "/accounts/import",
            json!({"type":"openai_compatible","route":"chat","dialect":"chat",
                "base_url":format!("{}/v1", gateway.upstream),"api_key":"one",
                "models":["cut","spent"]}),
        )
        .await;
    for model in ["chat/cut", "chat/spent"] {
        let events = gateway.events(model).await;
        let last = events.last().unwrap();
        assert_eq!(last["error"]["type"], "overloaded_error", "{events:?}");
    }
}

#[tokio::test]
async fn empty_keys_ask_the_client_to_wait_until_credits_are_back() {
    let gateway = Gateway::new().await;
    let ids = gateway.import(&[key("empty-1"), key("empty-2")]).await;
    // The first answer comes from the refused calls, the next from the rest
    // those left: neither may look like an outage.
    for asked in [2, 0] {
        let (status, wait, answer) = gateway.message(OPUS, "hi").await;
        assert_eq!(status, 429, "{answer}");
        assert!(
            wait.is_some_and(|wait| (DAY - 60..=DAY).contains(&wait)),
            "{wait:?}"
        );
        assert_eq!(gateway.keys().len(), asked);
    }
    // A balance read after the refusal opens the key again, an older one
    // or an empty one does not.
    let now = time::OffsetDateTime::now_utc() + time::Duration::seconds(1);
    for (minutes, left, asked) in [(-5, 200.0, 0), (0, 0.0, 0), (0, 200.0, 1)] {
        let observed = (now + time::Duration::minutes(minutes))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        gateway
            .admin(
                reqwest::Method::PATCH,
                "/settings",
                json!({"api_credits":{&ids[0]:{"observed_at":observed,
                    "remaining_usd":left,"limit_usd":200.0}}}),
            )
            .await;
        assert_eq!(gateway.message(OPUS, "hi").await.0, 429);
        assert_eq!(gateway.keys().len(), asked, "{minutes} {left}");
    }
}

#[tokio::test]
async fn a_key_is_an_account_of_its_own() {
    let gateway = Gateway::new().await;
    let mail = "owner@example.com";
    let ids = gateway
        .import(&[
            json!({"type":"claude","access_token":"session","email":mail,"name":"plan"}),
            json!({"type":"claude","api_key":"one","email":mail,"name":"one"}),
            json!({"type":"claude","api_key":"two","email":mail,"name":"two"}),
            json!({"type":"claude","api_key":"one","email":mail,"name":"one again"}),
            json!({"type":"claude","access_token":"sk-ant-api03-fixture","name":"named token"}),
            json!({"type":"claude","api_key":"sk-ant-oat01-fixture","name":"named key"}),
        ])
        .await;
    assert_eq!(ids[1], ids[3]);
    let accounts = gateway
        .admin(reqwest::Method::GET, "/accounts", Value::Null)
        .await;
    let accounts = accounts["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 5);
    let is_key = |id: &str| accounts.iter().find(|a| a["id"] == id).unwrap()["api_key"] == true;
    let keys: Vec<bool> = ids.iter().map(|id| is_key(id)).collect();
    assert_eq!(keys, [false, true, true, true, true, false]);
}

#[tokio::test]
async fn a_custom_anthropic_route_hands_over_too() {
    let gateway = Gateway::new().await;
    for name in ["empty-1", "full"] {
        gateway
            .admin(
                reqwest::Method::POST,
                "/accounts/import",
                json!({"type":"openai_compatible","route":"reserve","dialect":"messages",
                    "base_url":format!("{}/v1", gateway.upstream),"api_key":name,
                    "models":[OPUS]}),
            )
            .await;
    }
    for _ in 0..2 {
        let (status, _, answer) = gateway.message(&format!("reserve/{OPUS}"), "hi").await;
        assert_eq!(
            (status, &answer["content"][0]["text"]),
            (200, &json!("full"))
        );
    }
    let asked = gateway.keys();
    assert!(
        asked.iter().filter(|key| *key == "empty-1").count() <= 1,
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_bad_request_stays_the_clients_to_read() {
    for prompt in ["wrong", "wrong-workspace"] {
        let gateway = Gateway::new().await;
        gateway.import(&[key("one"), key("two")]).await;
        let (status, _, answer) = gateway.message(OPUS, prompt).await;
        assert_eq!(
            (status, &answer["error"]["type"]),
            (400, &json!("invalid_request_error"))
        );
        assert_eq!(gateway.keys(), ["one"]);
    }
}

#[tokio::test]
async fn only_a_subscription_is_sent_as_an_oauth_session() {
    let gateway = Gateway::new().await;
    let ids = gateway
        .import(&[
            key("paid"),
            json!({"type":"claude","access_token":"session","name":"session"}),
        ])
        .await;
    assert_eq!(gateway.message(OPUS, "hi").await.0, 200);
    gateway
        .admin(
            reqwest::Method::PATCH,
            &format!("/accounts/{}", ids[0]),
            json!({"enabled":false}),
        )
        .await;
    assert_eq!(gateway.message(OPUS, "hi").await.0, 200);
    let seen = gateway.seen.lock().unwrap();
    let betas = |index: usize| seen[index].1["anthropic-beta"].to_str().unwrap();
    assert_eq!(
        (seen[0].0.as_str(), betas(0)),
        ("paid", "context-1m-2025-08-07")
    );
    assert!(!seen[0].1.contains_key("x-app"));
    assert_eq!(seen[1].0, "session");
    assert!(betas(1).contains("oauth-2025-04-20"));
}

#[tokio::test]
async fn calls_come_off_the_recorded_balance() {
    let gateway = Gateway::new().await;
    let ids = gateway.import(&[key("full")]).await;
    let id = &ids[0];
    let now = time::OffsetDateTime::now_utc();
    let text = |at: time::OffsetDateTime| {
        at.format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    let expires = text(
        (now + time::Duration::days(20))
            .replace_nanosecond(0)
            .unwrap(),
    );
    gateway
        .admin(
            reqwest::Method::PATCH,
            "/settings",
            json!({"api_credits":{id:{"observed_at":text(now - time::Duration::minutes(1)),
                "expires_at":expires,"remaining_usd":150.0,"limit_usd":200.0}}}),
        )
        .await;
    let quota = || async {
        let answer = gateway
            .admin(reqwest::Method::GET, "/quotas", Value::Null)
            .await;
        answer["quotas"][0].clone()
    };
    // Shown at once, without a read.
    let before = quota().await;
    assert_eq!(before["windows"][0]["remaining_percent"], 75.0);
    assert_eq!(before["windows"][0]["reset_at"], expires);
    // A million tokens in at 4 dollars and 300,000 out at 20 a million.
    assert_eq!(gateway.message(OPUS, "hi").await.0, 200);
    gateway.state.ledger.flush().await;
    let refreshed = gateway
        .admin(
            reqwest::Method::POST,
            "/quotas/refresh",
            json!({"account_id":id}),
        )
        .await;
    assert_eq!(refreshed["quotas"][0]["credits"][0]["remaining"], 140.0);
    assert_eq!(
        refreshed["quotas"][0]["windows"][0]["remaining_percent"],
        70.0
    );
    // Neither usage nor resets were asked of Anthropic.
    let resets = gateway
        .admin(
            reqwest::Method::GET,
            &format!("/accounts/{id}/resets"),
            Value::Null,
        )
        .await;
    assert_eq!(resets["status"], "unsupported");
    assert_eq!(gateway.keys(), ["full"]);
}

/// `expires_at` beside a key dates its credits, which come back.
#[tokio::test]
async fn a_key_outlives_the_date_it_came_with() {
    let gateway = Gateway::new().await;
    let mut dated = key("dated");
    dated["expires_at"] = json!("2026-12-01T00:00:00Z");
    gateway.import(&[dated]).await;
    assert_eq!(gateway.message(OPUS, "hi").await.0, 200);
    assert_eq!(gateway.keys(), ["dated"]);
}

#[tokio::test]
async fn a_balance_read_in_the_future_is_refused() {
    let gateway = Gateway::new().await;
    let ids = gateway.import(&[key("full")]).await;
    for (seconds, status) in [(30, 200), (3600, 400)] {
        let observed = (time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let answer = gateway
            .client
            .patch(format!("{}/admin/api/settings", gateway.url))
            .json(&json!({"api_credits":{&ids[0]:{"observed_at":observed,
                "remaining_usd":10.0,"limit_usd":200.0}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), status);
    }
}

#[tokio::test]
async fn a_balance_opens_a_custom_route_again() {
    let gateway = Gateway::new().await;
    let answer = gateway
        .admin(
            reqwest::Method::POST,
            "/accounts/import",
            json!({"type":"openai_compatible","route":"reserve","dialect":"messages",
                "base_url":format!("{}/v1", gateway.upstream),"api_key":"empty-1",
                "models":[OPUS]}),
        )
        .await;
    let id = answer["accounts"][0]["id"].as_str().unwrap();
    let model = format!("reserve/{OPUS}");
    for asked in [1, 0] {
        assert_eq!(gateway.message(&model, "hi").await.0, 429);
        assert_eq!(gateway.keys().len(), asked);
    }
    let observed = (time::OffsetDateTime::now_utc() + time::Duration::seconds(1))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    gateway
        .admin(
            reqwest::Method::PATCH,
            "/settings",
            json!({"api_credits":{id:{"observed_at":observed,
                "remaining_usd":200.0,"limit_usd":200.0}}}),
        )
        .await;
    assert_eq!(gateway.message(&model, "hi").await.0, 429);
    assert_eq!(gateway.keys().len(), 1);
}

/// A release without API keys drops the mark when it writes the account.
#[tokio::test]
async fn a_stored_key_is_known_by_its_prefix() {
    let gateway = Gateway::new().await;
    let ids = gateway.import(&[key("sk-ant-api03-fixture")]).await;
    let directory = gateway.directory.path();
    let path = directory.join(format!("accounts/{}.json", ids[0]));
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["api_key"], true);
    saved.as_object_mut().unwrap().remove("api_key");
    std::fs::write(&path, saved.to_string()).unwrap();
    let mut config = Config::default();
    config.server.auth_dir = directory.join("accounts");
    config.server.database = directory.join("later.sqlite");
    let state = AppState::new(config, None).unwrap();
    assert!(state.accounts.list().await[0].api_key);
}
