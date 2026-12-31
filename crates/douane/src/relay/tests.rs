use super::*;

#[test]
fn no_client_key_header_reaches_the_provider() {
    let account: AccountCredential = serde_json::from_value(json!({
        "id": "a", "name": "a", "provider": "antigravity", "access_token": "upstream",
        "enabled": true, "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap();
    let mut incoming = HeaderMap::new();
    for name in ["authorization", "x-api-key", "x-goog-api-key", "api-key"] {
        incoming.insert(name, "dk_client".parse().unwrap());
    }
    let sent = upstream_headers(&account, &incoming);
    assert!(sent.values().all(|v| v != "dk_client"), "{sent:?}");
}

#[test]
fn a_reminder_kept_in_place_does_not_change_who_started_a_copilot_turn() {
    let call = json!({"id":"t1","type":"function","function":{"name":"read","arguments":"{}"}});
    let user = json!([{"role":"user","content":"go"}, {"role":"system","content":"reminder"}]);
    let tool = json!([{"role":"user","content":"go"},
        {"role":"assistant","content":null,"tool_calls":[call]},
        {"role":"tool","tool_call_id":"t1","content":"done"},
        {"role":"system","content":"reminder"}]);
    let mut asked = tool.clone();
    asked[3] =
        json!({"role":"user","content":"<system-reminder>\nx\n</system-reminder>\nmy question"});
    for (messages, initiator) in [(user, "user"), (tool, "agent"), (asked, "user")] {
        let chat = json!({"model":"m","messages":messages});
        for wire in [Dialect::Messages, Dialect::Responses, Dialect::Chat] {
            let sent = translate::request(&chat, Dialect::Chat, wire).unwrap();
            assert_eq!(copilot_initiator(&sent, wire, false), initiator, "{sent}");
        }
    }
    // Chat gives a text-only message its text as a string.
    let reminder = "<system-reminder>\nx\n</system-reminder>";
    for (last, initiator) in [(reminder, "agent"), ("my question", "user")] {
        let messages = json!({"model":"m","max_tokens":9,"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"read","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]},
            {"role":"user","content":[{"type":"text","text":last}]}]});
        let sent = translate::request(&messages, Dialect::Messages, Dialect::Chat).unwrap();
        assert_eq!(
            copilot_initiator(&sent, Dialect::Chat, false),
            initiator,
            "{sent}"
        );
    }
}

fn fixture_account(provider: SubscriptionProvider) -> AccountCredential {
    serde_json::from_value(json!({
        "id":"fixture-account", "name":"fixture", "provider":provider,
        "access_token":"fixture-not-a-real-token", "enabled":true,
        "created_at":"2026-10-03T12:00:00Z", "updated_at":"2026-10-03T12:00:00Z"
    }))
    .unwrap()
}

#[tokio::test]
async fn anthropic_cache_write_then_read_counts_input_once_across_usage_events() {
    let ledger = Ledger::open(std::path::Path::new(":memory:")).unwrap();
    let account = fixture_account(SubscriptionProvider::Claude);
    let mut writing = CallGuard::new(ledger.clone(), &account, "claude-sonnet-4-6");
    let write_id = writing.call.id.clone();
    writing.observe(&json!({"type":"message_start","message":{"usage":{
            "input_tokens":13,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":7231
        }}}));
    assert_eq!(writing.call.input_tokens, 7244);
    writing.observe(&json!({"type":"message_delta","usage":{"output_tokens":22}}));
    writing.observe(&json!({"type":"message_delta","usage":{"output_tokens":22,"cache_creation_input_tokens":7231}}));
    assert_eq!(writing.call.input_tokens, 7244);
    writing.observe(&json!({"type":"message_stop"}));
    drop(writing);

    let mut reading = CallGuard::new(ledger.clone(), &account, "claude-sonnet-4-6");
    let read_id = reading.call.id.clone();
    reading.observe(&json!({"type":"message_start","message":{"usage":{
            "input_tokens":19,"output_tokens":0,"cache_read_input_tokens":7231,"cache_creation_input_tokens":0
        }}}));
    assert_eq!(reading.call.input_tokens, 7250);
    reading.observe(&json!({"type":"message_delta","usage":{"output_tokens":16}}));
    reading.observe(&json!({"type":"message_delta","usage":{"output_tokens":16,"cache_read_input_tokens":7231}}));
    assert_eq!(reading.call.input_tokens, 7250);
    reading.observe(&json!({"type":"message_stop"}));
    drop(reading);

    assert_eq!(ledger.requests.load(Ordering::Relaxed), 2);
    assert_eq!(ledger.errors.load(Ordering::Relaxed), 0);
    assert_eq!(ledger.input_tokens.load(Ordering::Relaxed), 14494);
    assert_eq!(ledger.output_tokens.load(Ordering::Relaxed), 38);
    assert_eq!(ledger.cache_read_tokens.load(Ordering::Relaxed), 7231);
    assert_eq!(ledger.cache_write_tokens.load(Ordering::Relaxed), 7231);
    assert_eq!(ledger.in_flight.load(Ordering::Relaxed), 0);
    let calls = ledger.calls(2).await;
    let written = calls.iter().find(|call| call.id == write_id).unwrap();
    let read = calls.iter().find(|call| call.id == read_id).unwrap();
    assert_eq!(
        (
            written.input_tokens,
            written.cache_read_tokens,
            written.cache_write_tokens
        ),
        (7244, 0, 7231)
    );
    assert_eq!(
        (
            read.input_tokens,
            read.cache_read_tokens,
            read.cache_write_tokens
        ),
        (7250, 7231, 0)
    );
}

#[test]
fn google_refusal_keeps_enum_fields_and_retry_delay_only() {
    let body = br#"{"error":{"code":429,"message":"No capacity on project secret-project-42 for you@example.com","status":"RESOURCE_EXHAUSTED",
            "details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"MODEL_CAPACITY_EXHAUSTED","domain":"cloudcode-pa.googleapis.com","metadata":{"model":"gemini-3.8-flash-high"}},
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2.5s"}]}}"#;
    let refusal =
        crate::subscriptions::cooldown::google_refusal(body, "gemini-3.8-flash-high").unwrap();
    assert_eq!(
        refusal.reason,
        "RESOURCE_EXHAUSTED/MODEL_CAPACITY_EXHAUSTED"
    );
    assert_eq!(refusal.retry_seconds, Some(3));
    let quota = br#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"reason":"QUOTA_EXHAUSTED","metadata":{"quotaResetDelay":"1h2m3.4s"}}]}}"#;
    assert_eq!(
        crate::subscriptions::cooldown::google_refusal(quota, "gemini-3.8-flash-high")
            .unwrap()
            .retry_seconds,
        Some(3724)
    );
    assert_eq!(
        crate::subscriptions::cooldown::google_duration("750ms"),
        Some(1)
    );
    assert_eq!(
        crate::subscriptions::cooldown::google_duration("soon"),
        None
    );
    let free_text = br#"{"error":{"status":"Project secret-project-42 is blocked"}}"#;
    assert_eq!(
        crate::subscriptions::cooldown::google_refusal(free_text, "gemini-3.8-flash-high"),
        None
    );
    assert_eq!(
        crate::subscriptions::cooldown::google_refusal(b"not json", "gemini-3.8-flash-high"),
        None
    );
}

#[test]
fn google_refusal_keeps_the_longest_explicit_delay_in_any_order() {
    let details = [
        json!({"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"60s"}),
        json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED","metadata":{"model":"gemini-4-argon","quotaResetDelay":"172800s"}}),
    ];
    for details in [json!(details), json!([details[1], details[0]])] {
        let body =
            serde_json::to_vec(&json!({"error":{"status":"RESOURCE_EXHAUSTED","details":details}}))
                .unwrap();
        assert_eq!(
            crate::subscriptions::cooldown::google_refusal(&body, "gemini-4-argon")
                .unwrap()
                .retry_seconds,
            Some(172800)
        );
    }
}

#[tokio::test]
async fn calls_that_cost_the_same_in_cache_share_a_rise_equally() {
    let ledger = Ledger::open(std::path::Path::new(":memory:")).unwrap();
    let account = fixture_account(SubscriptionProvider::Claude);
    let directory = tempfile::TempDir::new().unwrap();
    let clients = Arc::new(crate::clients::Clients::open(directory.path()).unwrap());
    let now = 2_000_000_000;
    let reading = |used: f64| crate::subscriptions::QuotaSnapshot {
        account_id: account.id.clone(),
        provider: account.provider,
        windows: vec![crate::subscriptions::QuotaWindow {
            id: "weekly".into(),
            label: "Weekly".into(),
            remaining_percent: Some(100.0 - used),
            reset_at: Some("2033-05-20T00:00:00Z".into()),
            used: None,
            limit: None,
        }],
        updated_at: crate::subscriptions::now(),
        error: None,
        subscription: None,
        credits: vec![],
        verification_required: false,
        verification_available: false,
    };
    clients.observe(&reading(0.0), now);
    // Each call uses as much quota as 9,000 fresh input tokens.
    let hour = json!({"cache_creation_input_tokens":4500,"cache_creation":{
        "ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":4500}});
    let both = json!({"cache_creation_input_tokens":4750,"cache_creation":{
        "ephemeral_5m_input_tokens":2500,"ephemeral_1h_input_tokens":2250}});
    let minutes = json!({"cache_creation_input_tokens":5000});
    let read = |tokens: u64| json!({"cache_read_input_tokens":tokens});
    let calls = [
        ("claude-opus-5-6", hour),
        ("claude-opus-5-6", both),
        ("claude-opus-5-6", minutes),
        ("claude-opus-5-6", read(180_000)),
        ("claude-sonnet-5-5", read(180_000)),
        ("claude-fable-5-2", read(360_000)),
        ("claude-fable-5-20260401", read(90_000)),
        ("claude-haiku-5-5", read(90_000)),
    ];
    for (i, (model, mut usage)) in calls.into_iter().enumerate() {
        let (client, _) = clients
            .create(crate::clients::ClientPatch {
                name: Some(format!("{i} {model}")),
                ..Default::default()
            })
            .unwrap();
        let mut call =
            CallGuard::new(ledger.clone(), &account, model).for_client(&clients, Some(&client));
        usage["input_tokens"] = json!(0);
        call.observe(&json!({"type":"message_start","message":{"usage":usage}}));
        // The last event repeats the totals without the lifetimes.
        usage.as_object_mut().unwrap().remove("cache_creation");
        call.observe(&json!({"type":"message_delta","usage":usage}));
        call.observe(&json!({"type":"message_stop"}));
    }
    clients.observe(&reading(16.0), now + 60);
    let report = clients.usage_report(now + 60);
    let points: Vec<(String, f64)> = clients
        .list()
        .iter()
        .map(|c| (c.name.clone(), report[0].clients[&c.id]))
        .collect();
    assert_eq!(points.len(), 8);
    assert!(
        points.iter().all(|(_, p)| (p - 2.0).abs() < 1e-9),
        "{points:?}"
    );
}

#[tokio::test]
async fn codex_input_total_already_includes_cache_reads_and_is_not_added_again() {
    let ledger = Ledger::open(std::path::Path::new(":memory:")).unwrap();
    let account = fixture_account(SubscriptionProvider::Codex);
    let mut call = CallGuard::new(ledger.clone(), &account, "gpt-fixture");
    let completed = json!({"type":"response.completed","response":{"usage":{
        "input_tokens":900,"output_tokens":40,"input_tokens_details":{"cached_tokens":800}
    }}});
    // Buffered collection can observe both the terminal event and its response.
    call.observe(&completed);
    call.observe(&completed["response"]);
    assert_eq!(call.call.input_tokens, 900);
    assert_eq!(call.call.cache_read_tokens, 800);
    assert_eq!(call.call.cache_write_tokens, 0);
    drop(call);
    assert_eq!(ledger.input_tokens.load(Ordering::Relaxed), 900);
    assert_eq!(ledger.cache_read_tokens.load(Ordering::Relaxed), 800);
    assert_eq!(ledger.requests.load(Ordering::Relaxed), 1);
    assert_eq!(ledger.errors.load(Ordering::Relaxed), 0);
    let recorded = ledger.calls(1).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        (
            recorded[0].input_tokens,
            recorded[0].output_tokens,
            recorded[0].cache_read_tokens
        ),
        (900, 40, 800)
    );
}

#[tokio::test]
async fn codex_probe_preserves_the_first_idle_timeout() {
    use futures_util::FutureExt;
    let pending = sse_body(futures_util::stream::pending(), Duration::ZERO);
    let (mut body, refusal) = initial_codex_refusal(pending).await;
    assert!(refusal.is_none());
    assert!(matches!(body.next().now_or_never(), Some(Some(Err(_)))));
}

/// A conversation stays where its prompt cache is.
mod warm {
    use super::*;
    use crate::{scheduler::Strategy, settings::Config, subscriptions::QuotaSnapshot};
    use std::sync::Mutex;
    use time::OffsetDateTime;

    #[derive(Default)]
    struct Claude {
        /// Token and body of every request received.
        received: Mutex<Vec<(String, Value)>>,
    }

    struct Gateway {
        state: Arc<AppState>,
        claude: Arc<Claude>,
        accounts: Vec<String>,
        key: String,
        _directory: tempfile::TempDir,
    }

    async fn answer(
        State(claude): State<Arc<Claude>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let token = headers["authorization"].to_str().unwrap().to_owned();
        claude.received.lock().unwrap().push((token, body));
        Json(json!({
            "type":"message","role":"assistant","content":[],
            "stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":0},
        }))
    }

    /// Two Claude accounts whose weeks end after `resets`, in hours.
    async fn gateway(resets: [i64; 2]) -> Gateway {
        let claude = Arc::new(Claude::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route("/v1/messages", axum::routing::post(answer))
            .route(
                "/v1/models",
                axum::routing::get(|| async { Json(json!({"data":[{"id":"claude-opus-5-6"}]})) }),
            )
            .with_state(claude.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("auth");
        config.server.database = directory.path().join("requests.sqlite");
        config.settings.strategy = Strategy::ResetFirst;
        let state = AppState::new(config, None).unwrap();
        let (_, key) = state
            .clients
            .create(crate::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        let mut accounts = vec![];
        for (name, hours) in ["soon", "later"].into_iter().zip(resets) {
            let account = state
                .accounts
                .import(
                    json!({"type":"claude","access_token":name,"account_id":name,"base_url":url,
                        "models":["claude-opus-5-6"]}),
                    None,
                )
                .await
                .unwrap();
            week(&state, &account.id, hours, 50.0).await;
            accounts.push(account.id);
        }
        state.refresh_models().await;
        Gateway {
            state,
            claude,
            accounts,
            key,
            _directory: directory,
        }
    }

    async fn week(state: &AppState, account: &str, hours: i64, left: f64) {
        windows(state, account, hours, left, None).await;
    }

    /// `five`: minutes before its five-hour window resets, half used.
    async fn windows(state: &AppState, account: &str, hours: i64, left: f64, five: Option<i64>) {
        let at = |minutes| {
            crate::subscriptions::timestamp(
                OffsetDateTime::now_utc() + time::Duration::minutes(minutes),
            )
        };
        let mut windows = vec![
            json!({"id":"seven-day","label":"Week","remaining_percent":left,
            "reset_at":at(hours * 60),"used":null,"limit":null}),
        ];
        windows.extend(five.map(|minutes| {
            json!({"id":"five-hour","label":"5 hours","remaining_percent":50.0,
                "reset_at":at(minutes),"used":null,"limit":null})
        }));
        let quota: QuotaSnapshot = serde_json::from_value(json!({
            "account_id":account,"provider":"claude","updated_at":crate::subscriptions::now(),
            "windows":windows,
        }))
        .unwrap();
        state.quotas.insert_for_test(quota).await;
    }

    fn turn(first: &str, messages: usize, ttl: &str) -> Value {
        let marker = json!({"type":"ephemeral","ttl":ttl});
        let mut turns = vec![json!({"role":"user","content":[{"type":"text","text":first}]})];
        turns.resize(messages, json!({"role":"assistant","content":"x"}));
        turns.push(json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"r","cache_control":marker}]},
            {"type":"text","text":"go on","cache_control":marker},
        ]}));
        json!({
            "model":"claude-opus-5-6","max_tokens":100,"messages":turns,
            "thinking":{"type":"adaptive"},
            "system":[{"type":"text","text":"rules","cache_control":marker}],
            "tools":[{"name":"t","input_schema":{},"cache_control":marker}],
        })
    }

    impl Gateway {
        async fn send(&self, session: &str, body: &Value) {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {}", self.key).parse().unwrap(),
            );
            if !session.is_empty() {
                headers.insert("x-claude-code-session-id", session.parse().unwrap());
            }
            let answer = forward(
                State(self.state.clone()),
                OriginalUri("/v1/messages".parse().unwrap()),
                headers,
                serde_json::to_vec(body).unwrap().into(),
            )
            .await;
            assert_eq!(answer.status(), StatusCode::OK);
        }
        /// The account that served the last request.
        fn last(&self) -> String {
            let received = self.claude.received.lock().unwrap();
            received.last().unwrap().0.replace("Bearer ", "")
        }
    }

    #[tokio::test]
    async fn a_cached_conversation_stays_on_its_account_until_the_leader_is_about_to_reset() {
        let gateway = gateway([48, 96]).await;
        let (soon, later) = (&gateway.accounts[0], &gateway.accounts[1]);
        week(&gateway.state, soon, 48, 0.0).await;
        gateway.send("one", &turn("hello", 1, "1h")).await;
        assert_eq!(gateway.last(), "later", "the first account is empty");

        // Quota returns on the account reset-first prefers.
        week(&gateway.state, soon, 48, 50.0).await;
        gateway.send("one", &turn("hello", 3, "1h")).await;
        assert_eq!(gateway.last(), "later", "its context is cached there");
        gateway.send("copy", &turn("hello", 3, "1h")).await;
        assert_eq!(gateway.last(), "later", "so is the copy's");
        gateway.send("two", &turn("other", 1, "1h")).await;
        assert_eq!(gateway.last(), "soon", "a new conversation has no cache");

        // A compaction starts over in the same session, and a subagent there
        // does not take the conversation along.
        gateway.send("one", &turn("summary", 1, "1h")).await;
        assert_eq!(gateway.last(), "soon");
        gateway.send("one", &turn("hello", 5, "1h")).await;
        assert_eq!(gateway.last(), "later");

        // What is left on the leader is lost in five hours, unless it is crumbs.
        week(&gateway.state, soon, 5, 2.0).await;
        gateway.send("one", &turn("hello", 7, "1h")).await;
        assert_eq!(gateway.last(), "later");
        week(&gateway.state, soon, 5, 50.0).await;
        gateway.send("one", &turn("hello", 9, "1h")).await;
        assert_eq!(gateway.last(), "soon");

        // An empty holder never keeps anyone.
        week(&gateway.state, soon, 48, 0.0).await;
        week(&gateway.state, later, 96, 50.0).await;
        gateway.send("one", &turn("hello", 11, "1h")).await;
        assert_eq!(gateway.last(), "later");
    }

    #[tokio::test]
    async fn a_five_hour_reset_takes_new_conversations_but_no_cached_one() {
        let gateway = gateway([48, 96]).await;
        let (soon, later) = (&gateway.accounts[0], &gateway.accounts[1]);
        let settings = &gateway.state.config;
        settings.write().await.settings.count_five_hour = ["claude".to_owned()].into();
        windows(&gateway.state, later, 96, 50.0, Some(60)).await;
        gateway.send("one", &turn("hello", 1, "1h")).await;
        assert_eq!(gateway.last(), "later", "its five hours end first");

        windows(&gateway.state, soon, 48, 50.0, Some(30)).await;
        gateway.send("one", &turn("hello", 3, "1h")).await;
        assert_eq!(gateway.last(), "later", "its context is cached there");
        gateway.send("two", &turn("other", 1, "1h")).await;
        assert_eq!(gateway.last(), "soon");

        // A week about to be lost still moves it, whoever leads by five hours.
        windows(&gateway.state, soon, 5, 50.0, Some(120)).await;
        gateway.send("one", &turn("hello", 5, "1h")).await;
        assert_eq!(gateway.last(), "soon");
    }

    #[tokio::test]
    async fn a_conversation_without_a_cache_follows_the_strategy() {
        let gateway = gateway([48, 96]).await;
        week(&gateway.state, &gateway.accounts[0], 48, 0.0).await;
        let mut body = turn("hello", 1, "1h");
        body["system"] = json!("rules");
        body["tools"] = json!([]);
        body["messages"] = json!([{"role":"user","content":"hello"}]);
        gateway.send("one", &body).await;
        assert_eq!(gateway.last(), "later");
        week(&gateway.state, &gateway.accounts[0], 48, 50.0).await;
        gateway.send("one", &body).await;
        assert_eq!(gateway.last(), "soon");
    }
}
