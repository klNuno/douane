//! Custom API endpoints and GitHub Copilot, against loopback upstreams.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use douane::{settings::Config, state::AppState};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

#[derive(Clone)]
struct Seen {
    path: String,
    headers: HeaderMap,
    body: Value,
}

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<Seen>>,
    refused: Mutex<std::collections::BTreeMap<String, StatusCode>>,
}

struct Server {
    url: String,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: Router) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Server { url, task }
}

/// Answers each wire format the way its provider does, and records what
/// douane sent.
async fn answer(
    State(upstream): State<Arc<Upstream>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    let path = uri.path().to_owned();
    upstream.seen.lock().unwrap().push(Seen {
        path: path.clone(),
        headers: headers.clone(),
        body: body.clone(),
    });
    let refused = upstream
        .refused
        .lock()
        .unwrap()
        .get(headers["authorization"].to_str().unwrap())
        .copied();
    if let Some(status) = refused {
        return (
            status,
            Json(json!({"object":"error","message":"API budget exhausted.",
                "type":"billing_api_budget_exhausted","code":"2303"})),
        )
            .into_response();
    }
    let model = body["model"].clone();
    // Copilot lists models a plan cannot use, then refuses them.
    if model == "kimi-k3" {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error":{"message":"The requested model is not supported.",
                "code":"model_not_supported","param":"model","type":"invalid_request_error"}}),
            ),
        )
            .into_response();
    }
    Json(if path.ends_with("/messages") {
        json!({"id":"msg_1","type":"message","role":"assistant","model":model,
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":1}})
    } else if path.ends_with("/responses") {
        json!({"id":"resp_1","object":"response","status":"completed","model":model,
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":3,"output_tokens":1}})
    } else {
        json!({"id":"chat_1","object":"chat.completion","model":model,
            "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":3,"completion_tokens":1}})
    })
    .into_response()
}

/// An OpenAI-compatible API listing `models` under `/v1/models`.
async fn api(models: &'static [&'static str]) -> (Server, Arc<Upstream>) {
    let upstream = Arc::new(Upstream::default());
    let rows: Vec<Value> = models.iter().map(|id| json!({"id":id})).collect();
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(move || {
                    let rows = rows.clone();
                    async move { Json(json!({ "data": rows })) }
                }),
            )
            .route("/v1/chat/completions", post(answer))
            .route("/v1/responses", post(answer))
            .route("/v1/messages", post(answer))
            .with_state(upstream.clone()),
    )
    .await;
    (server, upstream)
}

/// Copilot's API: its catalog with policies and paths, and the three paths.
async fn copilot() -> (Server, Arc<Upstream>) {
    let upstream = Arc::new(Upstream::default());
    let server = serve(
        Router::new()
            .route(
                "/models",
                get(|| async {
                    Json(json!({"data":[
                        {"id":"claude-haiku-4.5","name":"Claude Haiku 4.5","policy":{"state":"enabled"},
                         "supported_endpoints":["/chat/completions","/v1/messages"],
                         "capabilities":{"type":"chat","limits":{"max_context_window_tokens":144000,"max_output_tokens":32000},"supports":{}}},
                        {"id":"gpt-6-luna","name":"GPT-6 Luna","policy":{"state":"enabled"},
                         "supported_endpoints":["/responses","ws:/responses"],
                         "capabilities":{"type":"chat","limits":{"max_context_window_tokens":1000000},"supports":{"reasoning_effort":["low","high"]}}},
                        {"id":"gpt-4.1","name":"GPT-4.1","policy":{"state":"enabled"},
                         "capabilities":{"type":"chat","limits":{"max_prompt_tokens":128000},"supports":{}}},
                        {"id":"claude-opus-5.5","name":"Claude Opus 5.5","policy":{"state":"disabled"},
                         "supported_endpoints":["/v1/messages"],"capabilities":{"type":"chat","supports":{}}},
                        {"id":"kimi-k3","name":"Kimi K3","policy":{"state":"enabled"},
                         "supported_endpoints":["/chat/completions"],"capabilities":{"type":"chat","supports":{}}},
                        {"id":"text-embedding-3-small","policy":{"state":"enabled"},"capabilities":{"type":"embeddings"}}
                    ]}))
                }),
            )
            .route("/chat/completions", post(answer))
            .route("/responses", post(answer))
            .route("/v1/messages", post(answer))
            .with_state(upstream.clone()),
    )
    .await;
    (server, upstream)
}

struct Gateway {
    state: Arc<AppState>,
    server: Server,
    client: reqwest::Client,
    _directory: TempDir,
}

impl Gateway {
    async fn new(accounts: &[Value]) -> Self {
        Self::with_upstream_client(accounts, None).await
    }

    async fn with_upstream_client(
        accounts: &[Value],
        upstream_client: Option<reqwest::Client>,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        let mut state = AppState::new(config, None).unwrap();
        if let Some(client) = upstream_client {
            Arc::get_mut(&mut state).unwrap().client = client;
        }
        let (_, key) = state
            .clients
            .create(douane::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        for account in accounts {
            state.accounts.import(account.clone(), None).await.unwrap();
        }
        state.refresh_models().await;
        let server = serve(douane::router(state.clone())).await;
        Self {
            state,
            server,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .default_headers(
                    [(
                        reqwest::header::AUTHORIZATION,
                        format!("Bearer {key}").parse().unwrap(),
                    )]
                    .into_iter()
                    .collect(),
                )
                .build()
                .unwrap(),
            _directory: directory,
        }
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.server.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn admin(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let mut request = self
            .client
            .request(method, format!("{}/admin/api{path}", self.server.url));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        assert!(
            response.status().is_success(),
            "{path}: {}",
            response.status()
        );
        response.json().await.unwrap()
    }

    async fn model_ids(&self) -> Vec<String> {
        let models: Value = self
            .client
            .get(format!("{}/v1/models", self.server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut ids: Vec<String> = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    }
}

fn endpoint(route: &str, base: &str, key: &str) -> Value {
    json!({"type":"openai_compatible","route":route,"base_url":format!("{base}/v1"),"api_key":key,"dialect":"chat"})
}

fn chat(model: &str) -> Value {
    json!({"model":model,"messages":[{"role":"user","content":"hi"}]})
}

#[tokio::test]
async fn mistral_chat_omits_the_reasoning_of_earlier_answers() {
    let seen = Arc::new(Upstream::default());
    let mistral = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"deepseek-v4-1-flash-1017"}]})) }),
            )
            .route(
                "/v1/chat/completions",
                post(async |state, uri, headers, body: Bytes| {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    if request["messages"][2].get("reasoning_content").is_some() {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({"detail":[{"type":"extra_forbidden",
                                "loc":["body","messages",2,"assistant","reasoning_content"],
                                "msg":"Extra inputs are not permitted","input":""}]})),
                        )
                            .into_response();
                    }
                    answer(state, uri, headers, body).await
                }),
            )
            .with_state(seen.clone()),
    )
    .await;
    // Resolve the provider hostname only in this client, to the mock listener.
    let address = mistral
        .url
        .trim_start_matches("http://")
        .parse::<std::net::SocketAddr>()
        .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("api.mistral.ai", address)
        .build()
        .unwrap();
    let (other, other_seen) = api(&["deepseek-v4-1-flash-1017"]).await;
    let gateway = Gateway::with_upstream_client(
        &[
            endpoint(
                "mistral",
                &format!("http://api.mistral.ai:{}", address.port()),
                "test-mistral",
            ),
            endpoint("other", &other.url, "test-other"),
        ],
        Some(client),
    )
    .await;
    let mut body = json!({
        "model":"mistral/deepseek-v4-1-flash-1017",
        "messages":[
            {"role":"system","content":"Use the tools provided."},
            {"role":"user","content":"Check the result."},
            {"role":"assistant","content":"Checking.","reasoning_content":"",
                "tool_calls":[{"id":"call1","type":"function","function":{"name":"check","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call1","content":"ok"}
        ]
    });
    let (status, response) = gateway.post("/v1/chat/completions", body.clone()).await;
    assert_eq!(status, 200, "{response}");
    // The reasoning another provider wrote earlier in the conversation.
    body["messages"][2]["reasoning_content"] = json!("The tool knows.");
    let (status, response) = gateway.post("/v1/chat/completions", body.clone()).await;
    assert_eq!(status, 200, "{response}");
    body["model"] = json!("other/deepseek-v4-1-flash-1017");
    assert_eq!(
        gateway.post("/v1/chat/completions", body.clone()).await.0,
        200
    );
    assert_eq!(
        other_seen.seen.lock().unwrap().last().unwrap().body["messages"],
        body["messages"]
    );
    body["messages"][2]
        .as_object_mut()
        .unwrap()
        .remove("reasoning_content");
    assert_eq!(
        seen.seen.lock().unwrap().last().unwrap().body["messages"],
        body["messages"]
    );
}

#[tokio::test]
async fn exhausted_api_budget_tries_the_other_key_and_keeps_the_replacement() {
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let (mistral, seen) = api(&["shared-model"]).await;
        let (other, other_seen) = api(&["shared-model"]).await;
        let gateway = Gateway::new(&[
            endpoint("mistral", &mistral.url, "key-one"),
            endpoint("mistral", &mistral.url, "key-two"),
            endpoint("other", &other.url, "key-other"),
        ])
        .await;
        let mut body = chat("mistral/shared-model");
        body["max_tokens"] = json!(32);
        body["metadata"] = json!({"session_id":"budget-failover"});
        assert_eq!(gateway.post(path, body.clone()).await.0, 200);
        let first = seen.seen.lock().unwrap()[0].headers["authorization"].clone();
        seen.refused
            .lock()
            .unwrap()
            .insert(first.to_str().unwrap().into(), StatusCode::PAYMENT_REQUIRED);
        let (status, response) = gateway.post(path, body.clone()).await;
        assert_eq!(status, 200, "{path}: {response}");
        assert_eq!(gateway.post(path, body).await.0, 200);
        let calls = seen.seen.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[1].headers["authorization"], first);
        assert_ne!(calls[2].headers["authorization"], first);
        assert_eq!(
            calls[3].headers["authorization"],
            calls[2].headers["authorization"]
        );
        assert!(other_seen.seen.lock().unwrap().is_empty());
        let accounts = gateway.state.accounts.list().await;
        assert_eq!(
            accounts.iter().filter(|a| a.status == "cooldown").count(),
            1
        );
    }
}

#[tokio::test]
async fn a_402_in_flight_cannot_rest_a_reconfigured_budget() {
    use douane::subscriptions::EndpointPatch;
    use tokio::sync::Notify;

    for change_url in [false, true] {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (ready, _) = api(&["shared-model"]).await;
        let refused = serve(Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"shared-model"}]})) }))
            .route("/v1/chat/completions", post({
                let gate = (entered.clone(), release.clone());
                move |Json(body): Json<Value>| {
                    let (entered, release) = gate.clone();
                    async move {
                        if body["metadata"]["call_type"] == "main_call" {
                            return Json(json!({"id":"chat","choices":[{"message":{"role":"assistant","content":"ok"}}]})).into_response();
                        }
                        entered.notify_one();
                        release.notified().await;
                        (StatusCode::PAYMENT_REQUIRED, Json(json!({"error":{"code":"budget_exhausted"}}))).into_response()
                    }
                }
            }))).await;
        let gateway = Gateway::new(&[endpoint("budget", &refused.url, "fixture")]).await;
        let account = gateway.state.accounts.list().await.remove(0);
        let body = chat("budget/shared-model");
        let pending = gateway
            .client
            .post(format!("{}/v1/chat/completions", gateway.server.url))
            .json(&body);
        let pending = tokio::spawn(async move { pending.send().await.unwrap() });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        let patch = if change_url {
            EndpointPatch {
                base_url: Some(format!("{}/v1", ready.url)),
                ..Default::default()
            }
        } else {
            EndpointPatch {
                metadata: Some([("call_type".into(), "main_call".into())].into()),
                ..Default::default()
            }
        };
        gateway
            .state
            .accounts
            .update_endpoint(&account.id, patch)
            .await
            .unwrap();
        release.notify_one();
        assert_eq!(pending.await.unwrap().status(), 402);
        let current = gateway.state.accounts.list().await.remove(0);
        assert_eq!(current.status, "ready");
        assert!(current.last_error.is_none());
        assert_eq!(gateway.post("/v1/chat/completions", body).await.0, 200);
    }
}

/// Mistral bills a key's request to the Vibe Code allowance only when the body
/// carries `metadata.call_type`: the key holding that metadata must still get
/// it after the other key's API budget runs out, and only that key.
#[tokio::test]
async fn an_endpoint_adds_its_metadata_to_each_request_it_serves() {
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let (mistral, seen) = api(&["shared-model"]).await;
        let gateway = Gateway::new(&[
            endpoint("mistral", &mistral.url, "key-one"),
            endpoint("mistral", &mistral.url, "key-two"),
        ])
        .await;
        let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
        // A route without quota data takes its keys in id order: the last id
        // is tried after the other key refused, as in production.
        let id = accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["id"].as_str())
            .max()
            .unwrap()
            .to_owned();
        let patch = |body: Value| {
            gateway
                .client
                .patch(format!("{}/admin/api/accounts/{id}", gateway.server.url))
                .json(&body)
                .send()
        };
        assert_eq!(
            patch(json!({"metadata":{"call_type":""}}))
                .await
                .unwrap()
                .status(),
            400
        );
        let set = json!({"api_key":"key-vibe","metadata":{"call_type":"main_call"}});
        assert_eq!(patch(set).await.unwrap().status(), 200);
        let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
        let listed = accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id.as_str())
            .unwrap();
        assert_eq!(listed["metadata"], json!({"call_type":"main_call"}));
        for key in ["Bearer key-one", "Bearer key-two"] {
            seen.refused
                .lock()
                .unwrap()
                .insert(key.into(), StatusCode::PAYMENT_REQUIRED);
        }
        let mut body = chat("mistral/shared-model");
        body["max_tokens"] = json!(32);
        if path.ends_with("/completions") {
            body["metadata"] = json!({"session_id":"client"});
        }
        let (status, response) = gateway.post(path, body.clone()).await;
        assert_eq!(status, 200, "{path}: {response}");
        {
            let calls = seen.seen.lock().unwrap();
            let served = calls.last().unwrap();
            assert_eq!(served.headers["authorization"], "Bearer key-vibe");
            assert_eq!(served.body["metadata"]["call_type"], "main_call", "{path}");
            if path.ends_with("/completions") {
                assert_eq!(served.body["metadata"]["session_id"], "client");
            }
            let refused: Vec<_> = calls
                .iter()
                .filter(|c| c.headers["authorization"] != "Bearer key-vibe")
                .collect();
            assert_eq!(refused.len(), 1, "{path}: the other key answers first");
            for refused in refused {
                assert!(
                    refused.body.pointer("/metadata/call_type").is_none(),
                    "{path}: {}",
                    refused.body
                );
            }
        }
        let mut client_override = body.clone();
        client_override["metadata"]["call_type"] = json!("client_call");
        let (status, response) = gateway.post(path, client_override).await;
        assert_eq!(status, 200, "{path}: {response}");
        assert_eq!(
            seen.seen.lock().unwrap().last().unwrap().body["metadata"]["call_type"],
            "client_call",
            "{path}"
        );
        assert_eq!(patch(json!({"metadata":{}})).await.unwrap().status(), 200);
        seen.seen.lock().unwrap().clear();
        let (status, response) = gateway.post(path, body).await;
        assert_eq!(status, 200, "{path}: {response}");
        let calls = seen.seen.lock().unwrap();
        assert!(
            calls
                .last()
                .unwrap()
                .body
                .pointer("/metadata/call_type")
                .is_none()
        );
    }
}

#[tokio::test]
async fn exhausted_api_budget_preserves_the_refusal_when_all_keys_refuse() {
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let (mistral, seen) = api(&["shared-model"]).await;
        let gateway = Gateway::new(&[
            endpoint("mistral", &mistral.url, "key-one"),
            endpoint("mistral", &mistral.url, "key-two"),
        ])
        .await;
        for key in ["Bearer key-one", "Bearer key-two"] {
            seen.refused
                .lock()
                .unwrap()
                .insert(key.into(), StatusCode::PAYMENT_REQUIRED);
        }
        let mut body = chat("mistral/shared-model");
        body["max_tokens"] = json!(32);
        let (status, response) = gateway.post(path, body).await;
        assert_eq!(status, 402, "{response}");
        assert!(
            response.to_string().contains("API budget exhausted"),
            "{response}"
        );
        let calls = seen.seen.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_ne!(
            calls[0].headers["authorization"],
            calls[1].headers["authorization"]
        );
    }
}

#[tokio::test]
async fn each_route_keeps_its_own_keys_and_address() {
    let (deepseek, deepseek_seen) = api(&["shared-model", "deepseek-chat"]).await;
    let (nvidia, nvidia_seen) = api(&["shared-model", "nemotron"]).await;
    let gateway = Gateway::new(&[
        endpoint("deepseek", &deepseek.url, "key-deepseek"),
        endpoint("nvidia", &nvidia.url, "key-nvidia"),
    ])
    .await;
    assert_eq!(
        gateway.model_ids().await,
        [
            "deepseek/deepseek-chat",
            "deepseek/shared-model",
            "nvidia/nemotron",
            "nvidia/shared-model"
        ]
    );
    // Both keys accept every model, yet a route never borrows the other's key.
    for _ in 0..4 {
        let (status, _) = gateway
            .post("/v1/chat/completions", chat("deepseek/shared-model"))
            .await;
        assert_eq!(status, 200);
    }
    let (status, _) = gateway
        .post("/v1/chat/completions", chat("nvidia/shared-model"))
        .await;
    assert_eq!(status, 200);
    let deepseek_calls = deepseek_seen.seen.lock().unwrap().clone();
    let nvidia_calls = nvidia_seen.seen.lock().unwrap().clone();
    assert_eq!(deepseek_calls.len(), 4);
    assert_eq!(nvidia_calls.len(), 1);
    for call in &deepseek_calls {
        assert_eq!(call.headers["authorization"], "Bearer key-deepseek");
        assert_eq!(call.body["model"], "shared-model");
    }
    assert_eq!(
        nvidia_calls[0].headers["authorization"],
        "Bearer key-nvidia"
    );
    // A disabled key takes its route out of the list, not the other route.
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let nvidia_id = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["route"] == "nvidia")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway
        .admin(
            reqwest::Method::PATCH,
            &format!("/accounts/{nvidia_id}"),
            Some(json!({"enabled":false})),
        )
        .await;
    assert_eq!(
        gateway.model_ids().await,
        ["deepseek/deepseek-chat", "deepseek/shared-model"]
    );
    // A bare model id still finds its only route.
    let (status, _) = gateway
        .post("/v1/chat/completions", chat("deepseek-chat"))
        .await;
    assert_eq!(status, 200);
    assert_eq!(deepseek_seen.seen.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn a_chat_endpoint_serves_messages_and_moves_with_its_address() {
    let (first, first_seen) = api(&["glm-5"]).await;
    let (second, second_seen) = api(&["glm-5"]).await;
    let gateway = Gateway::new(&[endpoint("zai", &first.url, "key-zai")]).await;
    // A Messages client reaches a Chat Completions endpoint through translation.
    let (status, body) = gateway
        .post(
            "/v1/messages",
            json!({"model":"zai/glm-5","max_tokens":32,"messages":[{"role":"user","content":"hi"}]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"][0]["text"], "ok");
    assert_eq!(
        first_seen.seen.lock().unwrap()[0].path,
        "/v1/chat/completions"
    );
    // Moving the endpoint keeps its key and its route.
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let row = &accounts["accounts"][0];
    assert_eq!(row["route"], "zai");
    assert_eq!(row["dialect"], "chat");
    assert!(
        !accounts.to_string().contains("key-zai"),
        "the key never comes back"
    );
    let id = row["id"].as_str().unwrap();
    let changed = gateway
        .admin(
            reqwest::Method::PATCH,
            &format!("/accounts/{id}"),
            Some(json!({"base_url":format!("{}/v1", second.url)})),
        )
        .await;
    assert_eq!(changed["account"]["base_url"], format!("{}/v1", second.url));
    let (status, _) = gateway
        .post("/v1/chat/completions", chat("zai/glm-5"))
        .await;
    assert_eq!(status, 200);
    let moved = second_seen.seen.lock().unwrap().clone();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].headers["authorization"], "Bearer key-zai");
    // A refused change leaves the endpoint as it was.
    let refused = gateway
        .client
        .patch(format!("{}/admin/api/accounts/{id}", gateway.server.url))
        .json(&json!({"route":"claude","base_url":"https://elsewhere.test/v1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 400);
    let after = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    assert_eq!(after["accounts"][0]["route"], "zai");
    assert_eq!(
        after["accounts"][0]["base_url"],
        format!("{}/v1", second.url)
    );
}

#[tokio::test]
async fn an_endpoint_route_must_not_shadow_a_provider() {
    let gateway = Gateway::new(&[]).await;
    let long = "r".repeat(33);
    for route in [
        "claude",
        "openai",
        "copilot",
        "auto",
        "Deep Seek",
        "-x",
        long.as_str(),
    ] {
        let result = gateway
            .state
            .accounts
            .import(endpoint(route, "https://api.example.test", "key"), None)
            .await;
        assert!(result.is_err(), "{route:?} was accepted");
    }
}

#[tokio::test]
async fn a_failed_listing_keeps_the_previous_catalog() {
    // OpenRouter's listing once timed out during a refresh and its whole
    // pool vanished from /v1/models until douane restarted.
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switch = failing.clone();
    let server = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let failing = switch.load(std::sync::atomic::Ordering::Relaxed);
            async move {
                if failing {
                    StatusCode::BAD_GATEWAY.into_response()
                } else {
                    Json(json!({"data":[{"id":"deepseek/deepseek-v4.1-flash"}]})).into_response()
                }
            }
        }),
    ))
    .await;
    let gateway = Gateway::new(&[endpoint("openrouter", &server.url, "key")]).await;
    let listed = ["openrouter/deepseek/deepseek-v4.1-flash"];
    assert_eq!(gateway.model_ids().await, listed);

    failing.store(true, std::sync::atomic::Ordering::Relaxed);
    gateway.state.refresh_models().await;
    assert_eq!(gateway.model_ids().await, listed);
    assert_eq!(gateway.state.stale_pools(), ["openrouter"]);

    failing.store(false, std::sync::atomic::Ordering::Relaxed);
    gateway.state.refresh_models().await;
    assert_eq!(gateway.model_ids().await, listed);
    assert!(gateway.state.stale_pools().is_empty());
}

#[tokio::test]
async fn a_failed_listing_is_reread_after_a_widening_delay() {
    // A route whose listing always failed was reread every minute for weeks.
    let server = serve(Router::new().route(
        "/v1/models",
        get(|| async { StatusCode::UNAUTHORIZED.into_response() }),
    ))
    .await;
    let gateway = Gateway::new(&[endpoint("broken", &server.url, "key")]).await;
    let first_retry = |seconds| {
        let at = std::time::Instant::now() + Duration::from_secs(seconds);
        gateway.state.stale_pools_due(at)
    };
    assert!(first_retry(40).is_empty());
    assert_eq!(first_retry(80), ["broken"]);
    // Refreshes asked for other reasons do not widen the delay.
    for _ in 0..6 {
        gateway.state.refresh_models().await;
    }
    assert_eq!(first_retry(80), ["broken"]);
    assert_eq!(gateway.state.stale_pools(), ["broken"]);
}

#[tokio::test]
async fn a_disabled_account_does_not_hold_a_model_the_others_lost() {
    let listed = Arc::new(Mutex::new(vec!["a", "b"]));
    let ids = listed.clone();
    let server = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let data: Vec<Value> = ids
                .lock()
                .unwrap()
                .iter()
                .map(|id| json!({"id":id}))
                .collect();
            async move { Json(json!({ "data": data })) }
        }),
    ))
    .await;
    let gateway = Gateway::new(&[
        endpoint("shared", &server.url, "one"),
        endpoint("shared", &server.url, "two"),
    ])
    .await;
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let id = accounts["accounts"][0]["id"].as_str().unwrap();
    gateway
        .admin(
            reqwest::Method::PATCH,
            &format!("/accounts/{id}"),
            Some(json!({"enabled":false})),
        )
        .await;
    assert_eq!(gateway.model_ids().await, ["shared/a", "shared/b"]);
    listed.lock().unwrap().pop();
    gateway.state.refresh_models().await;
    assert_eq!(gateway.model_ids().await, ["shared/a"]);
}

#[tokio::test]
async fn a_disabled_account_is_not_asked_for_its_models() {
    let reads = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = reads.clone();
    let server = serve(Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let key = headers["authorization"].to_str().unwrap().to_owned();
            seen.lock().unwrap().push(key);
            async { Json(json!({"data":[{"id":"a"}]})) }
        }),
    ))
    .await;
    let gateway = Gateway::new(&[
        endpoint("alone", &server.url, "off"),
        endpoint("shared", &server.url, "on"),
    ])
    .await;
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let id = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["route"] == "alone")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/accounts/{id}");
    let switch = |enabled: bool| {
        gateway.admin(
            reqwest::Method::PATCH,
            &path,
            Some(json!({ "enabled": enabled })),
        )
    };
    let rows = || async {
        let models = gateway.state.models.read().await;
        models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
    };
    switch(false).await;
    reads.lock().unwrap().clear();
    let read_at = || {
        gateway.state.model_listings.lock().unwrap()["alone"]
            .refreshed_at
            .clone()
    };
    let before = read_at();

    gateway.state.refresh_models().await;
    assert_eq!(read_at(), before);
    assert_eq!(*reads.lock().unwrap(), ["Bearer on"]);
    assert_eq!(rows().await, ["alone/a", "shared/a"]);
    assert!(gateway.state.stale_pools().is_empty());

    // Enabled again, it is read at once rather than at the next hourly pass.
    reads.lock().unwrap().clear();
    switch(true).await;
    assert_eq!(*reads.lock().unwrap(), ["Bearer off"]);
    switch(true).await;
    assert_eq!(reads.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_spent_budget_stops_the_level_probes_of_the_account() {
    // Two Mistral keys without budget got 28 probes each, every hour.
    let probes = Arc::new(Mutex::new(0));
    let seen = probes.clone();
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    let rows: Vec<Value> = (0..28)
                        .map(|n| json!({"id":format!("m{n}"),"capabilities":{"completion_chat":true,"reasoning":true}}))
                        .collect();
                    Json(json!({ "data": rows }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    *seen.lock().unwrap() += 1;
                    async {
                        (
                            StatusCode::PAYMENT_REQUIRED,
                            Json(json!({"message":"API budget exhausted."})),
                        )
                    }
                }),
            ),
    )
    .await;
    let gateway = Gateway::new(&[endpoint("mistral", &server.url, "key")]).await;
    let first = *probes.lock().unwrap();
    assert!((1..=4).contains(&first), "{first} probes");
    assert_eq!(gateway.model_ids().await.len(), 28);
    gateway.state.refresh_models().await;
    assert_eq!(*probes.lock().unwrap(), first);

    // A refresh asked by hand tries again.
    gateway
        .admin(reqwest::Method::POST, "/models/refresh", None)
        .await;
    let by_hand = *probes.lock().unwrap();
    assert!(by_hand > first);

    // A new key may have a budget: it is asked again.
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let id = accounts["accounts"][0]["id"].as_str().unwrap();
    gateway
        .admin(
            reqwest::Method::PATCH,
            &format!("/accounts/{id}"),
            Some(json!({"api_key":"another"})),
        )
        .await;
    assert!(*probes.lock().unwrap() > by_hand);
}

#[tokio::test]
async fn a_messages_endpoint_is_asked_with_an_anthropic_version() {
    // Anthropic answers 400 to any request without the header, its listing
    // included: such a route had no model and was asked again for ever.
    let versions = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let version = |headers: &HeaderMap| {
        let value = headers.get("anthropic-version")?;
        Some(value.to_str().unwrap().to_owned())
    };
    let seen = versions.clone();
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(move |headers: HeaderMap| async move {
                    if version(&headers).is_none() {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    Json(json!({"data":[{"type":"model","id":"claude-opus-5-6"}]})).into_response()
                }),
            )
            .route(
                "/v1/messages",
                post(move |headers: HeaderMap| async move {
                    seen.lock().unwrap().push(version(&headers));
                    Json(json!({"id":"msg_1","type":"message","role":"assistant",
                        "model":"claude-opus-5-6","content":[{"type":"text","text":"ok"}],
                        "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}}))
                }),
            ),
    )
    .await;
    let mut account = endpoint("credits", &server.url, "key");
    account["dialect"] = json!("messages");
    let gateway = Gateway::new(&[account]).await;
    assert!(gateway.state.stale_pools().is_empty());
    assert_eq!(gateway.model_ids().await, ["credits/claude-opus-5-6"]);

    // A Chat client does not send the header; a version it sends is kept.
    let (status, _) = gateway
        .post("/v1/chat/completions", chat("credits/claude-opus-5-6"))
        .await;
    assert_eq!(status, 200);
    let sent = gateway
        .client
        .post(format!("{}/v1/messages", gateway.server.url))
        .header("anthropic-version", "2099-01-01")
        .json(&json!({"model":"credits/claude-opus-5-6","max_tokens":8,
            "messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200);
    assert_eq!(
        *versions.lock().unwrap(),
        [Some("2023-06-01".to_owned()), Some("2099-01-01".to_owned())]
    );
}

#[tokio::test]
async fn a_pool_refresh_rereads_only_that_pool() {
    // The Models page refreshes one provider at a time: the others keep
    // their rows even when their own listing would now answer differently.
    let first = Arc::new(Mutex::new(vec!["a"]));
    let second = Arc::new(Mutex::new(vec!["x"]));
    let listing = |ids: Arc<Mutex<Vec<&'static str>>>| {
        Router::new().route(
            "/v1/models",
            get(move || {
                let data: Vec<Value> = ids
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|id| json!({"id":id}))
                    .collect();
                async move { Json(json!({ "data": data })) }
            }),
        )
    };
    let one = serve(listing(first.clone())).await;
    let two = serve(listing(second.clone())).await;
    let gateway = Gateway::new(&[
        endpoint("one", &one.url, "key"),
        endpoint("two", &two.url, "key"),
    ])
    .await;
    assert_eq!(gateway.model_ids().await, ["one/a", "two/x"]);
    let before = gateway.admin(reqwest::Method::GET, "/models", None).await;
    assert!(before["listings"]["one"]["refreshed_at"].is_string());
    assert_eq!(before["listings"]["two"]["stale"], false);

    first.lock().unwrap().push("b");
    second.lock().unwrap().push("y");
    let after = gateway
        .admin(reqwest::Method::POST, "/models/refresh?pool=one", None)
        .await;
    assert_eq!(after["models"].as_array().unwrap().len(), 3);
    assert_eq!(gateway.model_ids().await, ["one/a", "one/b", "two/x"]);
    assert!(after["listings"]["two"].is_object());

    gateway
        .admin(reqwest::Method::POST, "/models/refresh", None)
        .await;
    assert_eq!(
        gateway.model_ids().await,
        ["one/a", "one/b", "two/x", "two/y"]
    );
}

#[tokio::test]
async fn an_overlapping_refresh_keeps_newer_rows_and_switches() {
    // A slow pool's refresh must not publish its old copy of another pool
    // over a newer read, nor turn back on a model switched off meanwhile.
    let second = Arc::new(Mutex::new(vec!["x"]));
    let ids = second.clone();
    let slow = serve(Router::new().route(
        "/v1/models",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Json(json!({"data":[{"id":"a"}]}))
        }),
    ))
    .await;
    let fast = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let data: Vec<Value> = ids
                .lock()
                .unwrap()
                .iter()
                .map(|id| json!({ "id": id }))
                .collect();
            async move { Json(json!({ "data": data })) }
        }),
    ))
    .await;
    let gateway = Gateway::new(&[
        endpoint("one", &slow.url, "key"),
        endpoint("two", &fast.url, "key"),
    ])
    .await;
    assert_eq!(gateway.model_ids().await, ["one/a", "two/x"]);

    second.lock().unwrap().push("y");
    let state = gateway.state.clone();
    let slow_refresh = tokio::spawn(async move { state.refresh_models_in(Some("one")).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    gateway
        .admin(
            reqwest::Method::PATCH,
            "/models",
            Some(json!({"ids":["two/x"],"enabled":false})),
        )
        .await;
    gateway.state.refresh_models_in(Some("two")).await;
    slow_refresh.await.unwrap();
    assert_eq!(gateway.model_ids().await, ["one/a", "two/y"]);
}

#[tokio::test]
async fn a_failed_copilot_listing_is_marked_and_retried() {
    let server = serve(Router::new()).await;
    let gateway = Gateway::new(&[
        json!({"type":"copilot","access_token":"gho_fixture","base_url":server.url}),
    ])
    .await;
    assert_eq!(gateway.state.stale_pools(), ["copilot"]);
}

#[tokio::test]
async fn one_answering_account_does_not_hide_another_ones_failure() {
    // Plans differ, so one Copilot account's catalog cannot vouch for
    // another's: the pool stays stale and retried until both answer.
    let (answering, _) = copilot().await;
    let failing = serve(Router::new()).await;
    let gateway = Gateway::new(&[
        json!({"type":"copilot","access_token":"gho_one","base_url":answering.url}),
        json!({"type":"copilot","access_token":"gho_two","base_url":failing.url}),
    ])
    .await;
    assert_eq!(gateway.state.stale_pools(), ["copilot"]);
}

#[tokio::test]
async fn a_whole_provider_turns_off_in_one_call() {
    let server = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"data":[{"id":"a"},{"id":"b"},{"id":"c"}]})) }),
    ))
    .await;
    let gateway = Gateway::new(&[endpoint("one", &server.url, "key")]).await;
    gateway
        .admin(
            reqwest::Method::PATCH,
            "/models",
            Some(json!({"ids":["one/a","one/b"],"enabled":false})),
        )
        .await;
    assert_eq!(gateway.model_ids().await, ["one/c"]);
    let unknown = gateway
        .client
        .patch(format!("{}/admin/api/models", gateway.server.url))
        .json(&json!({"ids":["one/c","one/missing"],"enabled":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    assert_eq!(gateway.model_ids().await, ["one/c"]);
    gateway
        .admin(
            reqwest::Method::PATCH,
            "/models",
            Some(json!({"ids":["one/a","one/b"],"enabled":true})),
        )
        .await;
    assert_eq!(gateway.model_ids().await, ["one/a", "one/b", "one/c"]);
}

#[tokio::test]
async fn an_endpoint_without_a_listing_keeps_its_named_models() {
    // A request path that works beside a `/models` that never answers.
    let server = serve(Router::new()).await;
    let mut account = endpoint("mimo", &server.url, "key");
    account["models"] = json!(["mimo-v3"]);
    let gateway = Gateway::new(&[account]).await;
    assert_eq!(gateway.model_ids().await, ["mimo/mimo-v3"]);
    gateway.state.refresh_models().await;
    assert_eq!(gateway.model_ids().await, ["mimo/mimo-v3"]);
    assert!(gateway.state.stale_pools().is_empty());
}

#[tokio::test]
async fn a_narrowed_model_list_applies_while_the_listing_fails() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switch = failing.clone();
    let server = serve(Router::new().route(
        "/v1/models",
        get(move || {
            let failing = switch.load(std::sync::atomic::Ordering::Relaxed);
            async move {
                if failing {
                    StatusCode::BAD_GATEWAY.into_response()
                } else {
                    Json(json!({"data":[{"id":"a","context_length":64000},{"id":"b"}]}))
                        .into_response()
                }
            }
        }),
    ))
    .await;
    let gateway = Gateway::new(&[endpoint("openrouter", &server.url, "key")]).await;
    assert_eq!(gateway.model_ids().await, ["openrouter/a", "openrouter/b"]);
    failing.store(true, std::sync::atomic::Ordering::Relaxed);
    let id = gateway.state.accounts.list().await[0].id.clone();
    gateway
        .state
        .accounts
        .update_endpoint(
            &id,
            douane::subscriptions::EndpointPatch {
                models: Some(vec!["a".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    gateway.state.refresh_models().await;
    assert_eq!(gateway.model_ids().await, ["openrouter/a"]);
    // The management catalog drops `b` too, and what the last listing said
    // about `a` survives the outage.
    let models = gateway.state.models.read().await;
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["openrouter/a"]);
    assert_eq!(models[0].context_length, Some(64000));
}

#[tokio::test]
async fn copilot_lists_enabled_models_and_uses_each_ones_path() {
    let (server, seen) = copilot().await;
    // OpenCode's own auth file is enough to bring the login over.
    let gateway = Gateway::new(&[json!({
        "github-copilot": {"type":"oauth","refresh":"gho_fixture","access":"gho_fixture","expires":0}
    })])
    .await;
    // The fixture's catalog lives on the loopback, as an enterprise host would.
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    assert_eq!(accounts["accounts"][0]["provider"], "copilot");
    let id = accounts["accounts"][0]["id"].as_str().unwrap().to_owned();
    gateway.state.accounts.delete(&id).await.unwrap();
    gateway
        .state
        .accounts
        .import(
            json!({"type":"copilot","access_token":"gho_fixture","base_url":server.url}),
            None,
        )
        .await
        .unwrap();
    gateway.state.refresh_models().await;
    assert_eq!(
        gateway.model_ids().await,
        [
            "copilot/claude-haiku-4.5",
            "copilot/gpt-4.1",
            "copilot/gpt-6-luna",
            "copilot/kimi-k3"
        ]
    );
    // A listed model the plan refuses says so, leaves the list and leaves
    // the account usable.
    let (status, body) = gateway
        .post("/v1/chat/completions", chat("copilot/kimi-k3"))
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.to_string().contains("does not serve this model"),
        "{body}"
    );
    seen.seen.lock().unwrap().clear();
    gateway.state.refresh_models().await;
    assert!(
        !gateway
            .model_ids()
            .await
            .contains(&"copilot/kimi-k3".to_owned())
    );
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    assert_eq!(accounts["accounts"][0]["status"], "ready");

    // A Claude model keeps the Messages format; the user's turn is billed.
    let (status, body) = gateway
        .post(
            "/v1/messages",
            json!({"model":"copilot/claude-haiku-4.5","max_tokens":16,
                "messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // A tool result is the agent's own follow-up.
    let (status, _) = gateway
        .post(
            "/v1/messages",
            json!({"model":"copilot/claude-haiku-4.5","max_tokens":16,"messages":[
                {"role":"user","content":"hi"},
                {"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"read","input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]}
            ]}),
        )
        .await;
    assert_eq!(status, 200);
    // A Responses-only model gets Responses; one without paths gets Chat.
    let (status, _) = gateway
        .post("/v1/chat/completions", chat("copilot/gpt-6-luna"))
        .await;
    assert_eq!(status, 200);
    let (status, _) = gateway
        .post(
            "/v1/messages",
            json!({"model":"copilot/gpt-4.1","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}),
        )
        .await;
    assert_eq!(status, 200);

    let calls = seen.seen.lock().unwrap().clone();
    let paths: Vec<&str> = calls.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/messages",
            "/v1/messages",
            "/responses",
            "/chat/completions"
        ]
    );
    let initiators: Vec<&str> = calls
        .iter()
        .map(|c| c.headers["x-initiator"].to_str().unwrap())
        .collect();
    assert_eq!(initiators, ["user", "agent", "user", "user"]);
    for call in &calls {
        assert_eq!(call.headers["authorization"], "Bearer gho_fixture");
        assert_eq!(call.headers["openai-intent"], "conversation-edits");
        assert!(call.headers.contains_key("x-github-api-version"));
        assert!(!call.headers.contains_key("x-api-key"));
    }
    assert_eq!(calls[0].headers["anthropic-version"], "2023-06-01");
    assert_eq!(calls[0].body["model"], "claude-haiku-4.5");
}

/// Mistral's chat API as probed on 2026-11-07: `/models` says a model reasons
/// without naming its efforts, a refused effort names them, and a reasoning
/// answer is an array of thinking and text parts.
async fn mistral(listed: bool) -> (Server, Arc<Upstream>) {
    async fn chat(
        State(upstream): State<Arc<Upstream>>,
        OriginalUri(uri): OriginalUri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let body: Value = serde_json::from_slice(&body).unwrap();
        upstream.seen.lock().unwrap().push(Seen {
            path: uri.path().to_owned(),
            headers,
            body: body.clone(),
        });
        let supported = ["none", "low", "high", "xhigh", "max"];
        if let Some(effort) = body["reasoning_effort"].as_str()
            && !supported.contains(&effort)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"object":"error","message":format!(
                    "reasoning_effort '{effort}' is not supported for this model; supported values: ['none', 'low', 'high', 'xhigh', 'max']"),
                    "type":"invalid_request_invalid_args","code":"3051","raw_status_code":400})),
            )
                .into_response();
        }
        if body["messages"].as_array().is_none_or(Vec::is_empty) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"object":"error","message":"Conversation must have at least one message"})),
            )
                .into_response();
        }
        let content = if body["reasoning_effort"].is_string() && body["reasoning_effort"] != "none"
        {
            json!([{"type":"thinking","thinking":[{"type":"text","text":"2+4"}]},{"type":"text","text":"6"}])
        } else {
            json!("5")
        };
        Json(json!({"id":"c1","object":"chat.completion","model":body["model"],
            "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":3,"completion_tokens":2}}))
        .into_response()
    }
    let upstream = Arc::new(Upstream::default());
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(move || async move {
                    let mut deepseek = json!({"id":"deepseek-v4-1-flash-1017","object":"model","max_context_length":1048576,
                         "capabilities":{"completion_chat":true,"reasoning":true,"vision":true}});
                    if listed {
                        deepseek["thinking"] = json!({"levels":["none","low","high","xhigh","max"]});
                    }
                    Json(json!({"object":"list","data":[
                        deepseek,
                        {"id":"mistral-embed","object":"model","max_context_length":8192,
                         "capabilities":{"completion_chat":false,"reasoning":false}}
                    ]}))
                }),
            )
            .route("/v1/chat/completions", post(chat))
            .with_state(upstream.clone()),
    )
    .await;
    (server, upstream)
}

/// Sends four Messages requests the way Claude Code words effort, and returns
/// the `reasoning_effort` each one reached the endpoint with.
async fn efforts_sent(gateway: &Gateway, seen: &Upstream) -> Vec<Value> {
    let ask = |extra: Value| {
        let mut body = json!({"model":"mistral/deepseek-v4-1-flash-1017","max_tokens":64,
            "messages":[{"role":"user","content":"2+4?"}]});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    };
    // Claude Code 2.1.319 with `--effort medium` on a non-Claude model name.
    let (status, body) = gateway
        .post(
            "/v1/messages",
            ask(json!({"thinking":{"type":"adaptive","display":"omitted"},"output_config":{"effort":"medium"}})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"], json!([{"type":"text","text":"6"}]));
    let (status, _) = gateway
        .post(
            "/v1/messages",
            ask(json!({"output_config":{"effort":"max"}})),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = gateway
        .post("/v1/messages", ask(json!({"thinking":{"type":"disabled"}})))
        .await;
    assert_eq!(status, 200);
    let (status, body) = gateway.post("/v1/messages", ask(json!({}))).await;
    assert_eq!(status, 200);
    assert_eq!(body["content"][0]["text"], "5");
    seen.seen
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.body["messages"].as_array().is_some_and(|m| !m.is_empty()))
        .map(|c| {
            c.body
                .get("reasoning_effort")
                .cloned()
                .unwrap_or(Value::Null)
        })
        .collect()
}

/// A model whose row already names its levels: only the request translation
/// stands between a Messages client's effort and the endpoint.
#[tokio::test]
async fn a_messages_effort_reaches_a_chat_endpoint_as_a_listed_level() {
    let (server, seen) = mistral(true).await;
    let gateway = Gateway::new(&[endpoint("mistral", &server.url, "key-mistral")]).await;
    assert_eq!(
        efforts_sent(&gateway, &seen).await,
        [json!("high"), json!("max"), json!("none"), Value::Null]
    );
}

#[tokio::test]
async fn a_mistral_reasoning_model_lists_its_efforts_and_receives_the_chosen_one() {
    let (server, seen) = mistral(false).await;
    let gateway = Gateway::new(&[endpoint("mistral", &server.url, "key-mistral")]).await;
    let models: Value = gateway
        .client
        .get(format!("{}/v1/models", gateway.server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = |id: &str| {
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .unwrap()
    };
    let deepseek = row("mistral/deepseek-v4-1-flash-1017");
    assert_eq!(
        deepseek["thinking"]["levels"],
        json!(["none", "low", "high", "xhigh", "max"])
    );
    assert_eq!(deepseek["context_length"], 1048576);
    // An embedding model cannot answer a chat: it leaves the list.
    assert!(
        !models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "mistral/mistral-embed")
    );
    let probes = |seen: &Upstream| {
        seen.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.body["messages"].as_array().is_some_and(Vec::is_empty))
            .count()
    };
    // One probe per reasoning model: the second value is never needed here,
    // and a refresh reads the cache instead of asking again.
    assert_eq!(probes(&seen), 1);
    gateway.state.refresh_models().await;
    assert_eq!(probes(&seen), 1);

    assert_eq!(
        efforts_sent(&gateway, &seen).await,
        [json!("high"), json!("max"), json!("none"), Value::Null]
    );
}

#[tokio::test]
async fn only_an_endpoint_configured_for_chat_is_probed_for_levels() {
    for dialect in [None, Some("responses")] {
        let (server, seen) = mistral(false).await;
        let mut account = endpoint("mistral", &server.url, "key-mistral");
        match dialect {
            Some(dialect) => account["dialect"] = json!(dialect),
            None => {
                account.as_object_mut().unwrap().remove("dialect");
            }
        }
        let gateway = Gateway::new(&[account]).await;
        let models: Value = gateway
            .client
            .get(format!("{}/v1/models", gateway.server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let deepseek = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "mistral/deepseek-v4-1-flash-1017")
            .cloned()
            .unwrap();
        assert!(deepseek["thinking"].is_null(), "{dialect:?}");
        let probes = seen
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.body["messages"].as_array().is_some_and(Vec::is_empty))
            .count();
        assert_eq!(probes, 0, "{dialect:?}");
    }
}

/// Mistral's Chat API as seen on 2026-11-07: a request carrying more than 20
/// images answers 503, whatever their size.
async fn mistral_images() -> (Server, Arc<Upstream>) {
    async fn chat(State(upstream): State<Arc<Upstream>>, body: Bytes) -> Response {
        let body: Value = serde_json::from_slice(&body).unwrap();
        upstream.seen.lock().unwrap().push(Seen {
            path: "/v1/chat/completions".into(),
            headers: HeaderMap::new(),
            body: body.clone(),
        });
        if chat_parts(&body, "image_url").len() > 20 {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(
                    json!({"object":"error","message":"Too many images in request. Max is 20.",
                    "type":"invalid_request_error","code":"3051"}),
                ),
            )
                .into_response();
        }
        Json(json!({"id":"c1","object":"chat.completion","model":body["model"],
            "choices":[{"index":0,"message":{"role":"assistant","content":"seen"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":3,"completion_tokens":1}}))
        .into_response()
    }
    let upstream = Arc::new(Upstream::default());
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    Json(
                        json!({"object":"list","data":[{"id":"deepseek-v4-1-flash-1017",
                        "capabilities":{"completion_chat":true,"vision":true}}]}),
                    )
                }),
            )
            .route("/v1/chat/completions", post(chat))
            .with_state(upstream.clone()),
    )
    .await;
    (server, upstream)
}

/// Every content part of a Chat request with this `type`, in order.
fn chat_parts(body: &Value, kind: &str) -> Vec<Value> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|p| p["type"] == kind)
        .cloned()
        .collect()
}

/// A Claude Code session that read `images` PNGs, one per turn.
fn image_session(images: usize) -> Value {
    let mut messages = vec![json!({"role":"user","content":"look at the renders"})];
    for n in 0..images {
        messages.push(json!({"role":"assistant","content":[
            {"type":"tool_use","id":format!("toolu_{n}"),"name":"Read","input":{"file_path":format!("r{n}.png")}}]}));
        messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":format!("toolu_{n}"),
            "content":[{"type":"image","source":{"type":"base64","media_type":"image/png","data":format!("png{n}")}}]}]}));
    }
    json!({"model":"mistral/deepseek-v4-1-flash-1017","max_tokens":64,"messages":messages})
}

#[tokio::test]
async fn a_session_past_twenty_images_reaches_mistral_with_the_newest_ten() {
    let (server, seen) = mistral_images().await;
    let gateway = Gateway::new(&[endpoint("mistral", &server.url, "key-mistral")]).await;
    let (status, body) = gateway.post("/v1/messages", image_session(21)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["content"], json!([{"type":"text","text":"seen"}]));
    let sent = seen.seen.lock().unwrap().last().unwrap().body.clone();
    let images = chat_parts(&sent, "image_url");
    assert_eq!(images.len(), 10);
    assert_eq!(images[0]["image_url"]["url"], "data:image/png;base64,png11");
    assert_eq!(images[9]["image_url"]["url"], "data:image/png;base64,png20");
    let omitted: Vec<Value> = chat_parts(&sent, "text")
        .into_iter()
        .filter(|p| p["text"] == "[image omitted: upstream image limit]")
        .collect();
    assert_eq!(omitted.len(), 11);
    // The placeholder replaces the first tool's image, after its caption.
    let first = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["role"] == "user" && m["content"][0]["text"] == "Image returned by tool call toolu_0:"
        })
        .unwrap();
    assert_eq!(
        first["content"][1]["text"],
        "[image omitted: upstream image limit]"
    );
}

#[tokio::test]
async fn an_upstream_refusal_keeps_its_own_words_in_the_call_log() {
    let (server, _) = mistral_images().await;
    // A limit above what Mistral takes lets the 21st image through.
    let mut account = endpoint("mistral", &server.url, "key-mistral");
    account["image_limit"] = json!(100);
    let gateway = Gateway::new(&[account]).await;
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    assert_eq!(accounts["accounts"][0]["image_limit"], 100, "{accounts}");
    let (status, body) = gateway.post("/v1/messages", image_session(21)).await;
    assert_eq!(status, 503, "{body}");
    assert!(
        body.to_string()
            .contains("Too many images in request. Max is 20."),
        "{body}"
    );
    gateway.state.ledger.flush().await;
    let calls = gateway.state.ledger.calls(10).await;
    assert_eq!(calls.len(), 1);
    let error = calls[0].error.as_deref().unwrap_or_default();
    assert!(error.starts_with("upstream request refused: "), "{error}");
    assert!(
        error.contains("Too many images in request. Max is 20."),
        "{error}"
    );
}

#[tokio::test]
async fn an_endpoint_image_limit_is_set_reset_and_bounded() {
    let (server, seen) = mistral_images().await;
    let gateway = Gateway::new(&[endpoint("mistral", &server.url, "key-mistral")]).await;
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    let id = accounts["accounts"][0]["id"].as_str().unwrap().to_owned();
    assert!(accounts["accounts"][0].get("image_limit").is_none());
    let patch = |body: Value| {
        gateway
            .client
            .patch(format!("{}/admin/api/accounts/{id}", gateway.server.url))
            .json(&body)
            .send()
    };
    assert_eq!(
        patch(json!({"image_limit":1001})).await.unwrap().status(),
        400
    );
    assert_eq!(patch(json!({"image_limit":2})).await.unwrap().status(), 200);
    let (status, _) = gateway.post("/v1/messages", image_session(3)).await;
    assert_eq!(status, 200);
    let sent = seen.seen.lock().unwrap().last().unwrap().body.clone();
    assert_eq!(chat_parts(&sent, "image_url").len(), 1);
    assert_eq!(
        patch(json!({"image_limit":null})).await.unwrap().status(),
        200
    );
    let accounts = gateway.admin(reqwest::Method::GET, "/accounts", None).await;
    assert!(accounts["accounts"][0].get("image_limit").is_none());
    // Subscriptions take no image limit.
    let refused = gateway
        .state
        .accounts
        .import(
            json!({"type":"kimi","access_token":"t","image_limit":5}),
            None,
        )
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("image_limit")),
        "{:?}",
        refused.map(|_| ())
    );
}

/// What Mistral streams for a reasoning model it hosts, such as DeepSeek:
/// `delta.content` as an array of blocks, the `thinking` blocks first.
const MISTRAL_THOUGHT: &str = "private chain of thought";

fn mistral_reasoning_chunks() -> Vec<Value> {
    let chunk = |delta: Value, finish: Value| {
        json!({"id":"c1","object":"chat.completion.chunk","created":1,"model":"deepseek-v4-1-flash-1017",
            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    };
    let mut last = chunk(
        json!({"tool_calls":[{"id":"call_1","type":"function","index":0,
            "function":{"name":"read","arguments":"{\"path\":\"a.rs\"}"}}]}),
        json!("tool_calls"),
    );
    last["usage"] = json!({"prompt_tokens":43,"completion_tokens":21,
        "completion_tokens_details":{"reasoning_tokens":18}});
    vec![
        chunk(json!({"role":"assistant","content":""}), Value::Null),
        chunk(
            json!({"index":0,"content":[{"type":"thinking","thinking":[{"type":"text","text":MISTRAL_THOUGHT}],"closed":false}]}),
            Value::Null,
        ),
        chunk(
            json!({"index":0,"content":[{"type":"thinking","thinking":[{"type":"text","text":" ends"}],"closed":true}]}),
            Value::Null,
        ),
        chunk(
            json!({"index":0,"content":[{"type":"text","text":"Bonjour"}]}),
            Value::Null,
        ),
        chunk(json!({"content":" café"}), Value::Null),
        last,
    ]
}

async fn reasoning_stream(body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    if request["stream"] != true {
        return Json(
            json!({"id":"c1","object":"chat.completion","model":request["model"],
            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":[
                {"type":"thinking","thinking":[{"type":"text","text":MISTRAL_THOUGHT}]},
                {"type":"text","text":"6"}]}}],
            "usage":{"prompt_tokens":10,"completion_tokens":5}}),
        )
        .into_response();
    }
    let mut text: String = mistral_reasoning_chunks()
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
    text.push_str("data: [DONE]\n\n");
    // Split inside frames, as a network would.
    let chunks: Vec<_> = text
        .into_bytes()
        .chunks(11)
        .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(b)))
        .collect();
    (
        [("content-type", "text/event-stream")],
        axum::body::Body::from_stream(futures_util::stream::iter(chunks)),
    )
        .into_response()
}

async fn reasoning_api() -> Server {
    serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"deepseek-v4-1-flash-1017"}]})) }),
            )
            .route("/v1/chat/completions", post(reasoning_stream)),
    )
    .await
}

/// The `data:` documents of an event stream, `[DONE]` as a string.
fn data_frames(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter_map(|frame| {
            let data = frame
                .lines()
                .filter_map(|l| l.strip_prefix("data:").map(str::trim_start))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                None
            } else if data == "[DONE]" {
                Some(json!("[DONE]"))
            } else {
                Some(serde_json::from_str(&data).unwrap())
            }
        })
        .collect()
}

/// OpenCode reads Mistral through its OpenAI-compatible SDK, which accepts
/// only a string or null in `delta.content`. The array Mistral streams for
/// a reasoning model became 12 failed answers behind an HTTP 200.
#[tokio::test]
async fn mistral_reasoning_streams_reach_chat_clients_as_plain_text() {
    let mistral = reasoning_api().await;
    let address = mistral
        .url
        .trim_start_matches("http://")
        .parse::<std::net::SocketAddr>()
        .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("api.mistral.ai", address)
        .build()
        .unwrap();
    let other = reasoning_api().await;
    let gateway = Gateway::with_upstream_client(
        &[
            endpoint(
                "mistral",
                &format!("http://api.mistral.ai:{}", address.port()),
                "test-mistral",
            ),
            endpoint("other", &other.url, "test-other"),
        ],
        Some(client),
    )
    .await;
    let stream = |model: &str| {
        json!({"model":model,"stream":true,"stream_options":{"include_usage":true},
            "messages":[{"role":"user","content":"read a.rs"}]})
    };
    let response = gateway
        .client
        .post(format!("{}/v1/chat/completions", gateway.server.url))
        .json(&stream("mistral/deepseek-v4-1-flash-1017"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let body = response.text().await.unwrap();
    assert!(!body.contains(MISTRAL_THOUGHT), "{body}");
    assert!(!body.contains("thinking"), "{body}");
    let frames = data_frames(&body);
    assert_eq!(frames.last(), Some(&json!("[DONE]")), "{body}");
    let chunks = &frames[..frames.len() - 1];
    // The thinking-only chunks still arrive, with nothing to show.
    assert_eq!(chunks.len(), mistral_reasoning_chunks().len(), "{body}");
    let mut text = String::new();
    for chunk in chunks {
        let content = &chunk["choices"][0]["delta"]["content"];
        assert!(content.is_string() || content.is_null(), "{chunk}");
        text.push_str(content.as_str().unwrap_or_default());
    }
    assert_eq!(text, "Bonjour café");
    let last = chunks.last().unwrap();
    let expected = mistral_reasoning_chunks().pop().unwrap();
    assert_eq!(last, &expected, "tools, finish and usage pass unchanged");
    assert_eq!(chunks[0], mistral_reasoning_chunks()[0]);

    // A buffered answer carries the same array in `message.content`.
    let mut buffered = stream("mistral/deepseek-v4-1-flash-1017");
    buffered["stream"] = json!(false);
    let (status, answer) = gateway.post("/v1/chat/completions", buffered).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["choices"][0]["message"]["content"], "6", "{answer}");
    assert!(!answer.to_string().contains(MISTRAL_THOUGHT), "{answer}");

    // Another provider's stream reaches its client byte for byte.
    let other_body = gateway
        .client
        .post(format!("{}/v1/chat/completions", gateway.server.url))
        .json(&stream("other/deepseek-v4-1-flash-1017"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let upstream_body = reasoning_stream(Bytes::from(
        serde_json::to_vec(&stream("deepseek-v4-1-flash-1017")).unwrap(),
    ))
    .await;
    let upstream_body = axum::body::to_bytes(upstream_body.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(other_body.as_bytes(), &upstream_body[..]);

    gateway.state.ledger.flush().await;
    let calls = gateway.state.ledger.calls(10).await;
    assert_eq!(calls.len(), 3);
    for call in &calls {
        assert_eq!(call.status, 200);
        assert_eq!(call.error, None, "{:?}", call.error);
    }
    let logged =
        serde_json::to_string(&gateway.admin(reqwest::Method::GET, "/calls", None).await).unwrap();
    assert!(!logged.contains(MISTRAL_THOUGHT));
    assert!(calls.iter().any(|call| call.output_tokens == 21));
}
