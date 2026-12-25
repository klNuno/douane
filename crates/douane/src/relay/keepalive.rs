use super::*;
use crate::prompt_cache::Replay;
use std::time::Duration;
use time::OffsetDateTime;

/// Remembers which account now holds the conversation's prompt cache and,
/// when it lasts five minutes because douane asked for that, reads it again in
/// the pauses that follow.
pub(super) fn accepted(
    state: &Arc<AppState>,
    request: &RelayRequest,
    upstream: &UpstreamRequest,
    account: &AccountCredential,
    call: &CallGuard,
) {
    let (Some(prefix), Some(lifetime)) = (&request.prefix, upstream.cached_for) else {
        return;
    };
    let replay = upstream
        .shortened
        .then(|| {
            let mut headers = request.headers.clone();
            headers.extend(upstream.request_headers.clone());
            Replay::new(
                &upstream.url,
                headers,
                &request.model,
                request.client.as_ref(),
                &account.id,
                &upstream.bytes,
            )
        })
        .flatten();
    let turn = state
        .prompt_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .accepted(
            prefix,
            &account.id,
            call.start,
            lifetime,
            call.tool.clone(),
            replay,
        );
    if let Some(turn) = turn {
        let refreshes = refresh(state.clone(), prefix.clone(), turn, call.start);
        let state = state.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = refreshes => {}
                () = state.draining() => {}
            }
        });
    }
}

async fn refresh(state: Arc<AppState>, prefix: Prefix, turn: u64, mut last: Instant) {
    let pause = Duration::from_millis(state.prompt_refresh_ms.load(Ordering::Relaxed));
    for sent in 0.. {
        tokio::time::sleep_until((last + pause).into()).await;
        let due = state
            .prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .due(&prefix, turn, sent);
        let Some(replay) = due else { return };
        last = Instant::now();
        let read = read_again(&state, &replay).await;
        state
            .prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refreshed(&prefix, turn, read.then_some(last));
        if !read {
            return;
        }
    }
}

/// Sends the request again without an answer. False when the setting or the
/// client is gone, when the account could not serve this client's next request
/// (reserve, share, paid credits), when Claude refuses it or when the cache was
/// already gone.
async fn read_again(state: &Arc<AppState>, replay: &Replay) -> bool {
    let Some(body) = replay.body() else {
        return false;
    };
    let Ok(account) = state.oauth.credential(&replay.account).await else {
        return false;
    };
    let mut clients = state.clients.list();
    clients.retain(|client| Some(&client.id) == replay.client.as_ref());
    let client = clients.first();
    let settings = state.config.read().await.settings.clone();
    if !settings.claude_short_cache
        || client.is_none() && replay.client.is_some()
        || !state
            .can_reuse_socket(&account.id, account.provider, &replay.model, None, client)
            .await
    {
        return false;
    }
    let idle = Duration::from_secs(settings.request_timeout_seconds);
    let mut call = CallGuard::new(state.ledger.clone(), &account, &replay.model)
        .for_client(&state.clients, client);
    let send = state
        .client
        .post(&replay.url)
        .headers(upstream_headers(&account, &replay.headers))
        .body(body)
        .send();
    let response = match tokio::time::timeout(idle, send).await {
        Ok(Ok(response)) => response,
        _ => {
            call.call.status = StatusCode::BAD_GATEWAY.as_u16();
            call.fail("upstream connection failed");
            return false;
        }
    };
    let status = response.status();
    call.call.status = status.as_u16();
    state
        .quotas
        .observe_response_headers_at(
            &account,
            response.headers(),
            OffsetDateTime::now_utc(),
            status.is_success(),
        )
        .await;
    let answer = read_bounded(response, 1024 * 1024, idle)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(answer) = &answer {
        call.observe(answer);
    }
    if !status.is_success() || answer.is_none() {
        call.fail("the prompt cache could not be read again");
        return false;
    }
    call.complete = true;
    call.call.cache_read_tokens > call.call.cache_write_tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scheduler::Strategy, settings::Config, subscriptions::QuotaSnapshot};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Claude {
        /// Token and body of every request received.
        received: Mutex<Vec<(String, Value)>>,
        stop_reason: Mutex<&'static str>,
        /// The next request finds no cache.
        cold: AtomicBool,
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
        let usage = if claude.cold.load(Ordering::Relaxed) {
            json!({"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":90})
        } else {
            json!({"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":90,"cache_creation_input_tokens":0})
        };
        claude.received.lock().unwrap().push((token, body));
        Json(json!({
            "type":"message","role":"assistant","content":[],
            "stop_reason":*claude.stop_reason.lock().unwrap(),"usage":usage,
        }))
    }

    /// Two Claude accounts whose weeks end after `resets`, in hours.
    async fn gateway(resets: [i64; 2]) -> Gateway {
        let claude = Arc::new(Claude::default());
        *claude.stop_reason.lock().unwrap() = "end_turn";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route("/v1/messages", axum::routing::post(answer))
            .route(
                "/v1/models",
                axum::routing::get(|| async { Json(json!({"data":[{"id":"claude-opus-5-6"}]})) }),
            )
            .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024))
            .with_state(claude.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("auth");
        config.server.database = directory.path().join("requests.sqlite");
        config.settings.strategy = Strategy::ResetFirst;
        let state = AppState::new(config, None).unwrap();
        state.prompt_refresh_ms.store(40, Ordering::Relaxed);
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
        let reset = OffsetDateTime::now_utc() + time::Duration::hours(hours);
        let reset = reset
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let quota: QuotaSnapshot = serde_json::from_value(json!({
            "account_id":account,"provider":"claude","updated_at":crate::subscriptions::now(),
            "windows":[{"id":"seven-day","label":"Week","remaining_percent":left,"reset_at":reset,
                "used":null,"limit":null}],
        }))
        .unwrap();
        state.quotas.insert_for_test(quota).await;
    }

    fn turn(first: &str, messages: usize, ttl: &str) -> Value {
        let marker = json!({"type":"ephemeral","ttl":ttl});
        let mut turns = vec![json!({"role":"user","content":[{"type":"text","text":first}]})];
        turns.resize(
            messages,
            json!({"role":"assistant","content":"x".repeat(SIZE)}),
        );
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
    const SIZE: usize = 70 * 1024;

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
        fn count(&self) -> usize {
            self.claude.received.lock().unwrap().len()
        }
        async fn settles_at(&self, count: usize) {
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(self.count(), count);
        }
        async fn short(&self) {
            self.state.config.write().await.settings.claude_short_cache = true;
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

    #[tokio::test]
    async fn the_short_cache_changes_every_marker_and_only_when_asked() {
        let gateway = gateway([48, 96]).await;
        let body = turn("hello", 1, "1h");
        gateway.send("one", &body).await;
        assert_eq!(gateway.claude.received.lock().unwrap()[0].1, body);
        gateway.settles_at(1).await;

        gateway.short().await;
        gateway.claude.received.lock().unwrap().clear();
        gateway.send("one", &body).await;
        assert_eq!(
            gateway.claude.received.lock().unwrap()[0].1,
            turn("hello", 1, "5m")
        );
    }

    #[tokio::test]
    async fn the_short_cache_is_read_again_without_an_answer_for_a_while() {
        let gateway = gateway([48, 96]).await;
        gateway.short().await;
        gateway.send("one", &turn("hello", 3, "1h")).await;
        gateway.settles_at(4).await;
        let received = gateway.claude.received.lock().unwrap().clone();
        let mut expected = turn("hello", 3, "5m");
        expected["max_tokens"] = json!(0);
        expected["stream"] = json!(false);
        assert_eq!(received[1].1, expected);
        assert_eq!(received[1].0, received[0].0, "on the same account");
        let calls = gateway.state.ledger.calls(10).await;
        assert_eq!(calls.len(), 4, "each one is in the call log");
        assert!(calls.iter().all(|call| call.error.is_none()));

        // A running tool brings its client back: wait longer.
        gateway.claude.received.lock().unwrap().clear();
        *gateway.claude.stop_reason.lock().unwrap() = "tool_use";
        gateway.send("one", &turn("hello", 5, "1h")).await;
        gateway.settles_at(7).await;
    }

    #[tokio::test]
    async fn a_side_request_leaves_the_conversation_its_refreshes() {
        let gateway = gateway([48, 96]).await;
        gateway.short().await;
        gateway
            .state
            .prompt_refresh_ms
            .store(300, Ordering::Relaxed);
        gateway.send("one", &turn("hello", 3, "1h")).await;
        // Claude Code asks for a suggestion as soon as an answer ends, and
        // for five minutes only.
        gateway.send("one", &turn("hello", 5, "5m")).await;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if gateway.count() == 5 {
                break;
            }
        }
        let received = gateway.claude.received.lock().unwrap();
        let of = |size| {
            received
                .iter()
                .filter(|(_, body)| body["messages"].as_array().unwrap().len() == size)
                .count()
        };
        assert_eq!((of(4), of(6)), (4, 1), "three refreshes of the first");
    }

    #[tokio::test]
    async fn refreshes_stop_when_they_cannot_help() {
        let gateway = gateway([48, 96]).await;
        gateway.short().await;
        // Too small to matter.
        gateway.send("one", &turn("hello", 1, "1h")).await;
        gateway.settles_at(1).await;
        // Claude refuses these without an output.
        let mut forced = turn("hello", 3, "1h");
        forced["tool_choice"] = json!({"type":"tool","name":"t"});
        gateway.send("one", &forced).await;
        gateway.settles_at(2).await;
        assert_eq!(
            gateway.claude.received.lock().unwrap()[1].1,
            forced,
            "so they keep their hour"
        );
        // Nothing tells which conversation this one belongs to.
        gateway.claude.received.lock().unwrap().clear();
        gateway.send("", &turn("hello", 3, "1h")).await;
        gateway.settles_at(1).await;
        assert_eq!(
            gateway.claude.received.lock().unwrap()[0].1,
            turn("hello", 3, "1h")
        );
        gateway.claude.received.lock().unwrap().clear();
        // The cache was gone: another refresh would only write it again.
        gateway.claude.cold.store(true, Ordering::Relaxed);
        gateway.send("one", &turn("hello", 3, "1h")).await;
        gateway.settles_at(2).await;
    }

    #[tokio::test]
    async fn refreshes_follow_the_rights_of_the_next_request() {
        for end in ["reserve", "client", "setting", "shutdown"] {
            let gateway = gateway([48, 96]).await;
            gateway.short().await;
            gateway
                .state
                .prompt_refresh_ms
                .store(200, Ordering::Relaxed);
            gateway.send("one", &turn("hello", 3, "1h")).await;
            match end {
                "reserve" => {
                    gateway
                        .state
                        .accounts
                        .update(&gateway.accounts[0], None, None, Some(Some(60.0)), None)
                        .await
                        .unwrap();
                }
                "client" => {
                    let client = gateway.state.clients.list().remove(0);
                    gateway.state.clients.delete(&client.id).unwrap();
                }
                "setting" => {
                    gateway
                        .state
                        .config
                        .write()
                        .await
                        .settings
                        .claude_short_cache = false;
                }
                _ => gateway.state.drain(),
            }
            gateway.settles_at(1).await;
        }
    }
}
