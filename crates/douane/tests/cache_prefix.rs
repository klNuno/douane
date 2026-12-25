//! What each provider's prompt cache needs from two turns of one conversation:
//! the body of the first one stays the start of the second.
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
};
use douane::{
    settings::Config,
    state::AppState,
    translate::{self, Dialect},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

const RULES: &str = "RULES";
const REMINDER: &str = "REMINDER";

struct Sent {
    headers: HeaderMap,
    bytes: Bytes,
    body: Value,
}

type Seen = Arc<Mutex<Vec<Sent>>>;

/// Records every request and answers it in the format of its path.
async fn answer(
    State(seen): State<Seen>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    // Meta serves only the models of its own catalog.
    if uri.path() == "/muse-code/models" {
        return Json(json!({"data":[{"id":"m","metadata":{"muse-code":{"name":"M"}}}]}))
            .into_response();
    }
    if method == Method::GET {
        return Json(json!({"data":[]})).into_response();
    }
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    let stream = body["stream"] == true;
    seen.lock().unwrap().push(Sent {
        headers,
        bytes,
        body,
    });
    if uri.path().ends_with("/messages") {
        return Json(
            json!({"id":"msg_1","type":"message","role":"assistant","model":"m",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":1}}),
        )
        .into_response();
    }
    if uri.path().ends_with("/responses") {
        let response = json!({"id":"resp_1","object":"response","status":"completed","model":"m",
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":3,"output_tokens":1}});
        if stream {
            let event = json!({"type":"response.completed","response":response});
            return (
                [("content-type", "text/event-stream")],
                format!("event: response.completed\ndata: {event}\n\n"),
            )
                .into_response();
        }
        return Json(response).into_response();
    }
    Json(json!({"id":"chat_1","object":"chat.completion","model":"m",
        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":1}}))
    .into_response()
}

async fn serve(router: Router) -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (address, task)
}

/// One account behind the gateway, and everything its provider receives.
struct Route {
    seen: Seen,
    url: String,
    client: reqwest::Client,
    tasks: [JoinHandle<()>; 2],
    _directory: TempDir,
}
impl Drop for Route {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
    }
}

impl Route {
    /// `host` names the provider in the account's address; only this client
    /// resolves it, to the loopback server.
    async fn new(mut account: Value, host: &str) -> Self {
        let seen = Seen::default();
        let (address, upstream) =
            serve(Router::new().fallback(answer).with_state(seen.clone())).await;
        let base = format!("http://{host}:{}", address.port());
        account["base_url"] = json!(match account["type"].as_str() {
            Some("openai_compatible") => format!("{base}/v1"),
            _ => base,
        });
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        let mut state = AppState::new(config, None).unwrap();
        Arc::get_mut(&mut state).unwrap().client = reqwest::Client::builder()
            .no_proxy()
            .resolve(host, address)
            .build()
            .unwrap();
        let (_, key) = state
            .clients
            .create(douane::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        state.accounts.import(account, None).await.unwrap();
        state.refresh_models().await;
        // Listing the models may have probed the endpoint.
        seen.lock().unwrap().clear();
        let (address, gateway) = serve(douane::router(state)).await;
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {key}").parse().unwrap());
        headers.insert("x-claude-code-session-id", "conv-1".parse().unwrap());
        Self {
            seen,
            url: format!("http://{address}"),
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(5))
                .default_headers(headers)
                .build()
                .unwrap(),
            tasks: [upstream, gateway],
            _directory: directory,
        }
    }

    /// Sends one request and returns what the provider received for it.
    async fn send(&self, path: &str, body: &Value) -> Sent {
        let response = self
            .client
            .post(format!("{}{path}", self.url))
            .json(body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{}: {status}: {text}", body["model"]);
        let mut seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        seen.pop().unwrap()
    }
}

fn custom(dialect: &str, model: &str) -> Value {
    json!({"type":"openai_compatible","route":"custom","api_key":"fixture","dialect":dialect,"models":[model]})
}

fn subscription(provider: &str, model: &str) -> Value {
    json!({"type":provider,"access_token":"fixture","account_id":"fixture","models":[model]})
}

/// A Claude Code conversation; its second turn carries a reminder after the
/// tool result, where Claude Code puts it.
fn claude_code(model: &str, turn: usize) -> Value {
    let mut messages = vec![json!({"role":"user","content":"read the file"})];
    if turn > 1 {
        messages.extend([
            json!({"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"read","input":{"path":"a.rs"}}]}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"file content"}]}),
            json!({"role":"system","content":REMINDER}),
        ]);
    }
    json!({"model":model,"max_tokens":32,"system":[{"type":"text","text":RULES}],"messages":messages,
        "tools":[{"name":"read","description":"Read","input_schema":{"type":"object"}}]})
}

fn starts_with(later: &Value, earlier: &Value) -> bool {
    later
        .as_array()
        .unwrap()
        .starts_with(earlier.as_array().unwrap())
}

#[tokio::test]
async fn claude_code_on_a_claude_account_is_forwarded_as_sent() {
    let route = Route::new(
        subscription("claude", "claude-opus-5-6"),
        "claude.example.test",
    )
    .await;
    for turn in [1, 2] {
        let mut body = claude_code("claude/claude-opus-5-6", turn);
        let marker = json!({"type":"ephemeral","ttl":"1h"});
        body["system"] = json!([
            {"type":"text","text":format!("x-anthropic-billing-header: cc_version=2.1.0; cch={turn};")},
            {"type":"text","text":RULES,"cache_control":marker}]);
        body["tools"][0]["cache_control"] = marker;
        let sent = route.send("/v1/messages", &body).await;
        body["model"] = json!("claude-opus-5-6");
        assert_eq!(sent.bytes, serde_json::to_vec(&body).unwrap());
        assert!(!sent.headers.contains_key("x-opencode-session"));
        assert!(
            sent.headers["anthropic-beta"]
                .to_str()
                .unwrap()
                .contains("claude-code-20250219")
        );
    }
}

#[tokio::test]
async fn a_later_reminder_stays_in_its_place_in_responses() {
    for (account, prefix, model) in [
        (subscription("codex", "gpt-test"), "codex", "gpt-test"),
        (
            subscription("opencode_go", "muse-test"),
            "opencode_go",
            "muse-test",
        ),
        (custom("responses", "gpt-test"), "custom", "gpt-test"),
        (custom("responses", "other"), "custom", "other"),
    ] {
        let route = Route::new(account, "responses.example.test").await;
        let model_id = format!("{prefix}/{model}");
        let first = route
            .send("/v1/messages", &claude_code(&model_id, 1))
            .await
            .body;
        let second = route
            .send("/v1/messages", &claude_code(&model_id, 2))
            .await
            .body;
        assert_eq!(first["instructions"], second["instructions"], "{model_id}");
        assert!(starts_with(&second["input"], &first["input"]), "{second}");
        let developer = |text: &str| {
            json!({"type":"message","role":"developer",
                "content":[{"type":"input_text","text":text}]})
        };
        // Newer GPT models never cache `instructions`: the rules open the
        // input there. Others keep them where they already were, and get a
        // reminder as user text: they may not know the developer role.
        let gpt = model.starts_with("gpt-");
        let reminder = if gpt {
            developer(REMINDER)
        } else {
            json!({"type":"message","role":"user","content":[{"type":"input_text",
                "text":format!("<system-reminder>\n{REMINDER}\n</system-reminder>")}]})
        };
        assert_eq!(
            second["input"].as_array().unwrap().last(),
            Some(&reminder),
            "{model_id}"
        );
        if gpt {
            assert_eq!(first["instructions"], "");
            assert_eq!(first["input"][0], developer(RULES));
        } else {
            assert_eq!(first["instructions"], RULES);
            assert_eq!(first["input"][0]["role"], "user");
        }
    }
}

#[test]
fn a_later_reminder_stays_in_its_place_in_messages_and_gemini() {
    let turn = |turn| {
        translate::request(
            &claude_code("fixture", turn),
            Dialect::Messages,
            Dialect::Chat,
        )
        .unwrap()
    };
    let marked = format!("<system-reminder>\n{REMINDER}\n</system-reminder>");

    let [first, second] =
        [1, 2].map(|n| translate::request(&turn(n), Dialect::Chat, Dialect::Messages).unwrap());
    assert_eq!(first["system"], RULES);
    assert_eq!(first["system"], second["system"]);
    assert!(starts_with(&second["messages"], &first["messages"]));
    let last = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert_eq!(last["content"][0]["type"], "tool_result");
    assert_eq!(last["content"][1], json!({"type":"text","text":marked}));

    let [first, second] =
        [1, 2].map(|n| translate::request(&turn(n), Dialect::Chat, Dialect::Gemini).unwrap());
    assert_eq!(first["systemInstruction"]["parts"][0]["text"], RULES);
    assert_eq!(first["systemInstruction"], second["systemInstruction"]);
    assert!(starts_with(&second["contents"], &first["contents"]));
    assert_eq!(
        second["contents"].as_array().unwrap().last(),
        Some(&json!({"role":"user","parts":[{"text":marked}]}))
    );
}

#[test]
fn a_reminder_among_parallel_tool_results_comes_after_them() {
    let call =
        |id: &str| json!({"id":id,"type":"function","function":{"name":"read","arguments":"{}"}});
    let body = json!({"model":"fixture","messages":[
        {"role":"user","content":"read both"},
        {"role":"assistant","content":null,"tool_calls":[call("t1"),call("t2")]},
        {"role":"tool","tool_call_id":"t1","content":"one"},
        {"role":"system","content":REMINDER},
        {"role":"tool","tool_call_id":"t2","content":"two"}]});
    let sent = translate::request(&body, Dialect::Chat, Dialect::Messages).unwrap();
    // The Messages API refuses a tool result that follows other content.
    let kinds: Vec<&Value> = sent["messages"][2]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| &block["type"])
        .collect();
    assert_eq!(kinds, ["tool_result", "tool_result", "text"]);

    // Gemini refuses a function response that does not follow its call.
    let sent = translate::request(&body, Dialect::Chat, Dialect::Gemini).unwrap();
    let kinds: Vec<&str> = sent["contents"].as_array().unwrap()[2..]
        .iter()
        .map(|turn| match turn["parts"][0].get("functionResponse") {
            Some(_) => "response",
            None => "text",
        })
        .collect();
    assert_eq!(kinds, ["response", "response", "text"]);
}

#[test]
fn another_providers_responses_api_gets_no_developer_role() {
    for (model, first, late) in [
        ("gpt-6.3-astra", "developer", "developer"),
        ("gpt-oss-120b", "user", "user"),
        ("grok-5", "user", "user"),
    ] {
        let body = json!({"model":model,"messages":[
            {"role":"system","content":RULES},
            {"role":"user","content":"hi"},
            {"role":"system","content":REMINDER}]});
        let sent = translate::request(&body, Dialect::Chat, Dialect::Responses).unwrap();
        let input = sent["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], first, "{sent}");
        assert_eq!(input.last().unwrap()["role"], late, "{sent}");
        assert_eq!(sent["instructions"] == RULES, first == "user", "{sent}");
    }
}

#[tokio::test]
async fn a_translated_conversation_carries_a_stable_cache_key() {
    for (account, host, header) in [
        (custom("chat", "m"), "api.mistral.ai", None),
        (custom("chat", "m"), "openrouter.ai", None),
        (custom("responses", "m"), "api.openai.com", None),
        (custom("responses", "m"), "api.x.ai", None),
        (subscription("meta", "m"), "localhost", None),
        (
            subscription("xai", "m"),
            "grok.example.test",
            Some("x-grok-conv-id"),
        ),
        (
            subscription("opencode_go", "m"),
            "go.example.test",
            Some("x-opencode-session"),
        ),
        (
            subscription("opencode_go", "muse-m"),
            "go.example.test",
            Some("x-opencode-session"),
        ),
    ] {
        let prefix = match account["type"].as_str().unwrap() {
            "openai_compatible" => "custom",
            provider => provider,
        }
        .to_owned();
        let model = format!("{prefix}/{}", account["models"][0].as_str().unwrap());
        let route = Route::new(account, host).await;
        let mut keys = vec![];
        for turn in [1, 2] {
            let sent = route.send("/v1/messages", &claude_code(&model, turn)).await;
            keys.push(match header {
                Some(name) => {
                    assert!(sent.body.get("prompt_cache_key").is_none(), "{host}");
                    sent.headers.get(name).map(|v| v.to_str().unwrap().into())
                }
                None => sent.body["prompt_cache_key"].as_str().map(str::to_owned),
            });
        }
        let key = keys[0].clone().unwrap_or_else(|| panic!("no key: {host}"));
        assert_eq!(keys[1].as_ref(), Some(&key), "{host}");
        // Only the hash leaves, within the 64 characters OpenAI takes.
        assert!(key.len() == 64 && !key.contains("conv-1"), "{key}");
    }
}

#[tokio::test]
async fn a_cache_key_is_never_replaced_nor_sent_to_an_unknown_host() {
    let route = Route::new(custom("chat", "m"), "api.mistral.ai").await;
    let mut body = json!({"model":"custom/m","messages":[{"role":"user","content":"hi"}],
        "prompt_cache_key":"client-key"});
    let sent = route.send("/v1/chat/completions", &body).await.body;
    assert_eq!(sent["prompt_cache_key"], "client-key");

    let route = Route::new(custom("chat", "m"), "strict.example.test").await;
    body.as_object_mut().unwrap().remove("prompt_cache_key");
    let sent = route.send("/v1/chat/completions", &body).await.body;
    assert!(sent.get("prompt_cache_key").is_none(), "{sent}");
}

fn markers(body: &Value) -> usize {
    body.to_string().matches("\"cache_control\"").count()
}

fn chat_client(model: &str) -> Value {
    json!({"model":model,"max_tokens":32,"messages":[
        {"role":"system","content":[{"type":"text","text":RULES}]},
        {"role":"user","content":"first"},
        {"role":"assistant","content":"answer"},
        {"role":"user","content":[{"type":"text","text":"second"}]}],
        "tools":[{"type":"function","function":{"name":"a","parameters":{"type":"object"}}},
            {"type":"function","function":{"name":"b","parameters":{"type":"object"}}}]})
}

#[tokio::test]
async fn a_chat_client_on_claude_gets_its_prefix_marked() {
    let marker = json!({"type":"ephemeral"});
    for (account, host, model) in [
        (
            subscription("claude", "claude-opus-5-6"),
            "claude.example.test",
            "claude/claude-opus-5-6",
        ),
        (custom("messages", "m"), "openrouter.ai", "custom/m"),
    ] {
        let route = Route::new(account, host).await;
        let sent = route
            .send("/v1/chat/completions", &chat_client(model))
            .await
            .body;
        assert_eq!(markers(&sent), 4, "{sent}");
        assert_eq!(sent["tools"][1]["cache_control"], marker);
        // The end of the turn before, for a turn longer than Anthropic looks back.
        assert_eq!(sent["messages"][0]["content"][0]["cache_control"], marker);
        assert_eq!(
            sent["system"],
            json!([{"type":"text","text":RULES,"cache_control":marker}])
        );
        assert_eq!(sent["messages"][2]["content"][0]["cache_control"], marker);
    }
    // Nothing appears in a request that has no tools and no system prompt.
    let route = Route::new(
        subscription("claude", "claude-opus-5-6"),
        "claude.example.test",
    )
    .await;
    let bare = json!({"model":"claude/claude-opus-5-6","max_tokens":32,
        "messages":[{"role":"user","content":"hi"}]});
    let sent = route.send("/v1/chat/completions", &bare).await.body;
    assert_eq!(
        sent,
        json!({"model":"claude-opus-5-6","max_tokens":32,"messages":[{"role":"user",
            "content":[{"type":"text","text":"hi","cache_control":marker}]}]})
    );
    // An endpoint not known to take them receives none of Douane's own.
    let route = Route::new(custom("messages", "m"), "strict.example.test").await;
    let sent = route
        .send("/v1/chat/completions", &chat_client("custom/m"))
        .await
        .body;
    assert_eq!(markers(&sent), 0, "{sent}");
    assert_eq!(sent["system"], RULES);
}

#[tokio::test]
async fn a_chat_clients_own_markers_win() {
    let hour = json!({"type":"ephemeral","ttl":"1h"});
    let mut body = chat_client("claude/claude-opus-5-6");
    body["messages"][0]["content"][0]["cache_control"] = hour.clone();
    body["tools"][1]["cache_control"] = hour.clone();
    let claude = Route::new(
        subscription("claude", "claude-opus-5-6"),
        "claude.example.test",
    )
    .await;
    let sent = claude.send("/v1/chat/completions", &body).await.body;
    assert_eq!(markers(&sent), 3, "{sent}");
    assert_eq!(sent["system"][0]["cache_control"], hour);
    assert_eq!(sent["tools"][1]["cache_control"], hour);
    // Douane's own comes after them: a shorter one may not come first.
    assert_eq!(
        sent["messages"][2]["content"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );

    // Claude refuses a fifth marker: the ones of the longest prefixes stay.
    let part = |n: usize| json!({"type":"text","text":format!("part {n}"),"cache_control":hour});
    body["messages"][3]["content"] = json!([part(0), part(1), part(2)]);
    let sent = claude.send("/v1/chat/completions", &body).await.body;
    assert_eq!(markers(&sent), 4, "{sent}");
    assert_eq!(markers(&sent["messages"]), 3);
    assert_eq!(markers(&sent["tools"]), 0);
}

#[tokio::test]
async fn images_past_the_limit_leave_in_blocks() {
    let route = Route::new(custom("chat", "m"), "images.example.test").await;
    let mut messages = vec![json!({"role":"user","content":"look"})];
    let mut previous: Option<Value> = None;
    let mut rewrites = vec![];
    for n in 1..=32 {
        messages.push(json!({"role":"assistant","content":"next"}));
        messages.push(json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{n}")}}]}));
        let sent = route
            .send(
                "/v1/chat/completions",
                &json!({"model":"custom/m","messages":messages}),
            )
            .await
            .body;
        if previous.is_some_and(|p| !starts_with(&sent["messages"], &p["messages"])) {
            rewrites.push(n);
        }
        previous = Some(sent);
    }
    assert_eq!(rewrites, [21, 32]);
}

#[tokio::test]
async fn the_billing_line_of_claude_code_stays_with_anthropic() {
    for (account, model) in [
        (custom("messages", "m"), "custom/m"),
        (subscription("kimi", "m"), "kimi/m"),
    ] {
        let route = Route::new(account, "messages.example.test").await;
        let mut systems = vec![];
        for cch in ["aaaaa", "bbbbb"] {
            let mut body = claude_code(model, 2);
            let rules = json!({"type":"text","text":RULES,"cache_control":{"type":"ephemeral"}});
            body["system"] = json!([
                {"type":"text","text":format!("x-anthropic-billing-header: cc_version=2.1.0; cch={cch};")},
                rules]);
            let mut sent = route.send("/v1/messages", &body).await.body;
            systems.push(sent["system"].take());
            // Nothing else of a native request changes.
            body["system"] = Value::Null;
            body["model"] = json!("m");
            assert_eq!(sent, body);
        }
        assert_eq!(systems[0], systems[1], "{model}");
        assert_eq!(systems[0][0]["text"], RULES);
        // A system prompt made of that line alone leaves no empty list.
        let mut body = claude_code(model, 1);
        body["system"] = json!([{"type":"text","text":"x-anthropic-billing-header: cch=aaaaa;"}]);
        let sent = route.send("/v1/messages", &body).await.body;
        assert!(sent.get("system").is_none(), "{sent}");
    }
}
