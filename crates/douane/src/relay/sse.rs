use super::*;
use crate::subscriptions::cooldown::{Transport, classify_event, credit_spent};
use time::OffsetDateTime;
/// Unwrap Cloud Code’s native response envelope.
pub(super) fn unwrap_gemini(mut answer: Value) -> Value {
    match answer.get_mut("response") {
        Some(inner) if inner.is_object() => inner.take(),
        _ => answer,
    }
}

pub(super) fn gemini_finished(event: &Value) -> bool {
    let body = event.get("response").unwrap_or(event);
    body.pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED")
}

/// A silence longer than `idle` ends the upstream body as stalled.
pub(super) async fn next_chunk<S>(
    body: &mut S,
    idle: Duration,
    interrupted: &str,
) -> Option<Result<Bytes, String>>
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin,
{
    match tokio::time::timeout(idle, body.next()).await {
        Ok(Some(Ok(chunk))) => Some(Ok(chunk)),
        Ok(Some(Err(_))) => Some(Err(interrupted.into())),
        Ok(None) => None,
        Err(_) => Some(Err(STALLED.into())),
    }
}

pub(crate) async fn read_bounded(
    response: reqwest::Response,
    cap: usize,
    idle: Duration,
) -> Result<Vec<u8>, String> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = next_chunk(&mut stream, idle, "upstream body interrupted").await {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > cap {
            return Err("upstream response exceeds size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Subscription telemetry can follow a completed Muse answer. Finish the client
/// promptly, then read only the existing response for its private quota event.
fn meta_tail(
    mut upstream: UpstreamBody,
    mut frames: Frames,
    state: Arc<AppState>,
    account: String,
) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), async move {
            loop {
                let chunk = upstream.next().await;
                let received = OffsetDateTime::now_utc();
                let eof = chunk.is_none();
                let events = match chunk {
                    Some(Ok(chunk)) => frames.feed(&chunk),
                    Some(Err(_)) => return,
                    None => frames.finish(),
                };
                let Ok(events) = events else {
                    return;
                };
                for event in events {
                    if crate::subscriptions::meta::subscription_event(&event) {
                        state
                            .quotas
                            .observe_meta_event_at(&account, &event, received)
                            .await;
                        state.observe_usage(&account).await;
                        return;
                    }
                }
                if eof {
                    return;
                }
                // A finished decoder has no further data; the timeout bounds
                // a provider keeping its transport open without telemetry.
            }
        })
        .await;
    });
}

pub(super) async fn collect_response(
    mut upstream: UpstreamBody,
    to: Dialect,
    call: &mut CallGuard,
    state: &Arc<AppState>,
    account: &AccountCredential,
) -> Result<Value, String> {
    let mut decoder = Frames::default();
    let mut collected = Collected::default();
    loop {
        let next = upstream.next().await;
        let received = OffsetDateTime::now_utc();
        let eof = next.is_none();
        let events = match next {
            Some(chunk) => decoder.feed(&chunk?)?,
            None => decoder.finish()?,
        };
        for mut frame in events {
            if observe_frame(state, account, call, &mut frame, received).await {
                if let Some(error) = &call.call.error {
                    return Err(error.clone());
                }
                collected.frame(&frame, to)?;
            }
        }
        if eof {
            break;
        }
        if account.provider == SubscriptionProvider::Meta && collected.result.is_some() {
            meta_tail(upstream, decoder, state.clone(), account.id.clone());
            break;
        }
    }
    let mut result = collected
        .result
        .ok_or("upstream stream closed before completing its response")?;
    // Codex sends its items as `response.output_item.done` and completes with
    // an empty `output`; the finished items are the answer.
    let empty = result["output"].as_array().is_none_or(Vec::is_empty);
    if empty && !collected.items.is_empty() {
        collected.items.sort_by_key(|(index, _)| *index);
        result["output"] =
            Value::Array(collected.items.into_iter().map(|(_, item)| item).collect());
    }
    Ok(result)
}

#[derive(Default)]
pub(super) struct Collected {
    result: Option<Value>,
    items: Vec<(u64, Value)>,
    gemini: Option<Value>,
    gemini_bytes: usize,
}

impl Collected {
    fn frame(&mut self, frame: &Value, to: Dialect) -> Result<(), String> {
        if frame["type"] == "response.failed" || frame["type"] == "error" {
            return Err("upstream reported a stream error".into());
        }
        if to == Dialect::Gemini {
            let body = frame.get("response").unwrap_or(frame);
            let refused = translate::gemini_refusal(body).is_some();
            if body.get("error").is_some() {
                return Err("upstream reported a stream error".into());
            }
            let result = self.gemini.get_or_insert_with(
                || json!({"candidates":[{"content":{"role":"model","parts":[]}}]}),
            );
            if let Some(parts) = body
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
            {
                self.gemini_bytes += serde_json::to_vec(parts)
                    .map_err(|_| "invalid native Gemini parts")?
                    .len();
                if self.gemini_bytes > 32 * 1024 * 1024 {
                    return Err("upstream response exceeds size limit".into());
                }
                result["candidates"][0]["content"]["parts"]
                    .as_array_mut()
                    .unwrap()
                    .extend(parts.iter().cloned());
            }
            if let Some(usage) = body.get("usageMetadata") {
                result["usageMetadata"] = usage.clone();
            }
            if let Some(feedback) = body.get("promptFeedback") {
                result["promptFeedback"] = feedback.clone();
            }
            if gemini_finished(frame) {
                result["candidates"][0]["finishReason"] =
                    body["candidates"][0]["finishReason"].clone();
            }
            if gemini_finished(result) || refused {
                self.result = Some(result.clone());
            }
            return Ok(());
        }
        if to != Dialect::Responses {
            return Ok(());
        }
        match frame["type"].as_str() {
            Some("response.output_item.done") if frame["item"].is_object() => {
                let index = frame["output_index"]
                    .as_u64()
                    .unwrap_or(self.items.len() as u64);
                self.items.push((index, frame["item"].clone()));
            }
            Some("response.completed" | "response.incomplete") => {
                self.result = Some(frame["response"].clone());
            }
            _ => {}
        }
        Ok(())
    }
}

/// Apply one decoded frame for both the streaming and collected paths.
pub(super) async fn observe_frame(
    state: &AppState,
    account: &AccountCredential,
    call: &mut CallGuard,
    frame: &mut Value,
    received: OffsetDateTime,
) -> bool {
    if account.provider == SubscriptionProvider::Meta {
        if crate::subscriptions::meta::subscription_event(frame) {
            state
                .quotas
                .observe_meta_event_at(&account.id, frame, received)
                .await;
            state.observe_usage(&account.id).await;
            return false;
        }
        crate::subscriptions::meta::sanitize_error_event(frame);
    }
    let body: &Value = if matches!(
        account.provider,
        SubscriptionProvider::Gemini | SubscriptionProvider::Antigravity
    ) {
        frame.get("response").unwrap_or(frame)
    } else {
        &*frame
    };
    call.observe(frame);
    if account.provider == SubscriptionProvider::Antigravity {
        let prints = crate::gemini_signatures::Signatures::prints(body);
        if !prints.is_empty() {
            state
                .signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .record(&account.id, prints);
        }
    }
    if body["type"] == "error"
        && (credit_spent(account.provider, body)
            || (account.api_key && body["error"]["type"] == "billing_error"))
    {
        call.call.status = StatusCode::TOO_MANY_REQUESTS.as_u16();
        rest_spent(state, account, call, received).await;
    } else if let Some(failure) = classify_event(
        account.provider,
        body,
        &call.call.model,
        received,
        Transport::Http,
    ) {
        let mut refusal = failure.refusal;
        refusal.budget_revision = Some(account.budget_revision);
        call.call.status = failure.status;
        call.fail(&refusal.reason);
        let _ = state.accounts.record_refusal(&account.id, refusal).await;
    }
    true
}

pub(super) type UpstreamBody = futures_util::stream::BoxStream<'static, Result<Bytes, String>>;

/// Time each upstream read once, including reads before the first event.
pub(super) fn sse_body<S>(body: S, idle: Duration) -> UpstreamBody
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Unpin + Send + 'static,
{
    futures_util::stream::unfold(body, move |mut body| async move {
        let chunk = next_chunk(&mut body, idle, INTERRUPTED).await?;
        Some((chunk, body))
    })
    .fuse()
    .boxed()
}

/// Look only at the first event, before binding a session or releasing
/// headers. Replay the original bytes to the ordinary decoder on any doubt.
pub(super) async fn initial_codex_refusal(mut body: UpstreamBody) -> (UpstreamBody, Option<Value>) {
    let mut chunks = Vec::new();
    let mut decoder = Frames::default();
    let mut size = 0;
    let first = loop {
        let Some(chunk) = body.next().await else {
            break decoder.finish().ok().and_then(|v| v.into_iter().next());
        };
        chunks.push(chunk);
        let Some(Ok(bytes)) = chunks.last() else {
            break None;
        };
        size += bytes.len();
        if size > 64 * 1024 {
            break None;
        }
        match decoder.feed(bytes) {
            Ok(events) if events.is_empty() => continue,
            Ok(events) => break events.into_iter().next(),
            Err(_) => break None,
        }
    };
    let refusal = first.filter(|event| {
        let error = event
            .get("error")
            .or_else(|| event.pointer("/response/error"))
            .unwrap_or(event);
        let status = event["status"]
            .as_u64()
            .or_else(|| error["status"].as_u64())
            .or_else(|| error["code"].as_u64());
        matches!(event["type"].as_str(), Some("error" | "response.failed"))
            && status == Some(429)
            && [event, &event["response"]].iter().all(|body| {
                body["usage"].is_null()
                    && (body["output"].is_null()
                        || body["output"].as_array().is_some_and(Vec::is_empty))
            })
    });
    (
        futures_util::stream::iter(chunks).chain(body).boxed(),
        refusal,
    )
}

enum StreamFormat {
    Native,
    /// Native Chat from Mistral, each chunk rewritten by
    /// [`mistral_chat_answer`].
    MistralChat,
    Meta,
    Gemini,
    Translated(Box<Bridge>),
}

const INTERRUPTED: &str = "upstream stream interrupted";

/// The type of the error that ends a stream. Claude Code gives up its turn on
/// one it does not know, and asks again on an overload: it is told so when
/// another try can succeed, on this account or, once it rests, the next.
fn stream_error_type(from: Dialect, call: &Call, error: &str) -> &'static str {
    let cut = [super::STOPPED, STALLED, INTERRUPTED, translate::ENDED_EARLY].contains(&error);
    if from == Dialect::Messages && (cut || call.status == 429) {
        "overloaded_error"
    } else {
        "upstream_error"
    }
}

struct StreamRelay {
    upstream: Option<UpstreamBody>,
    frames: Frames,
    /// The start of a native frame whose end has not come: sent whole, or
    /// not at all when an error takes its place.
    held: Vec<u8>,
    from: Dialect,
    format: StreamFormat,
    call: CallGuard,
    state: Arc<AppState>,
    account: AccountCredential,
}

impl StreamRelay {
    async fn next_output(&mut self) -> Result<Option<Bytes>, String> {
        while let Some(upstream) = self.upstream.as_mut() {
            let next = upstream.next().await;
            let received = OffsetDateTime::now_utc();
            let (events, raw) = match next {
                Some(chunk) => {
                    let chunk = chunk?;
                    (self.frames.feed(&chunk)?, Some(chunk))
                }
                None => {
                    self.upstream.take();
                    (self.frames.finish()?, None)
                }
            };
            let mut output = self.encode(events, received).await?;
            match raw {
                Some(chunk) if matches!(self.format, StreamFormat::Native) => {
                    if let Some(whole) = self.whole_frames(chunk) {
                        return Ok(Some(whole));
                    }
                }
                Some(_) => self.detach_meta_tail(),
                None => {
                    self.finish(&mut output).await?;
                    if !self.held.is_empty() {
                        return Ok(Some(std::mem::take(&mut self.held).into()));
                    }
                }
            }
            if !output.is_empty() {
                return Ok(Some(output.into()));
            }
        }
        Ok(None)
    }

    /// The bytes received up to the end of the last whole frame, for the
    /// clients whose errors may take the place of a frame.
    fn whole_frames(&mut self, chunk: Bytes) -> Option<Bytes> {
        if self.from != Dialect::Messages {
            return Some(chunk);
        }
        let open = self.frames.pending();
        if open == 0 && self.held.is_empty() {
            return Some(chunk);
        }
        self.held.extend_from_slice(&chunk);
        let end = self.held.len() - open;
        if end == 0 {
            return None;
        }
        let rest = self.held.split_off(end);
        Some(std::mem::replace(&mut self.held, rest).into())
    }

    async fn encode(
        &mut self,
        events: Vec<Value>,
        received: OffsetDateTime,
    ) -> Result<String, String> {
        let mut output = String::new();
        for mut event in events {
            if !observe_frame(
                &self.state,
                &self.account,
                &mut self.call,
                &mut event,
                received,
            )
            .await
            {
                continue;
            }
            match &mut self.format {
                StreamFormat::Native => {
                    if self.call.call.error.as_deref() == Some(CREDIT_SPENT) {
                        return Err(CREDIT_SPENT.into());
                    }
                }
                StreamFormat::MistralChat => {
                    if event["type"] == "__douane_stream_done" {
                        output.push_str("data: [DONE]\n\n");
                    } else {
                        mistral_chat_answer(&mut event);
                        output.push_str(&format!("data: {event}\n\n"));
                    }
                }
                StreamFormat::Meta => {
                    let kind = event["type"].as_str().unwrap_or("message");
                    output.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
                }
                StreamFormat::Gemini => {
                    if let Some(message) = translate::gemini_refusal(&event) {
                        self.call.fail(message);
                    } else if gemini_finished(&event) {
                        self.call.complete = true;
                    }
                    let answer = unwrap_gemini(event);
                    output.push_str(&format!("data: {answer}\r\n\r\n"));
                }
                StreamFormat::Translated(bridge) => {
                    if let Some(error) = &self.call.call.error {
                        return Err(error.clone());
                    }
                    output.push_str(&bridge.feed(event)?);
                }
            }
        }
        Ok(output)
    }

    async fn finish(&mut self, output: &mut String) -> Result<(), String> {
        if self.call.call.error.is_some() {
            return Ok(());
        }
        if let StreamFormat::Translated(bridge) = &mut self.format {
            output.push_str(&bridge.finish()?);
            self.call.complete = true;
        }
        if !self.call.complete {
            return Err(translate::ENDED_EARLY.into());
        }
        self.state.accounts.clear_error_for(&self.account).await;
        Ok(())
    }

    fn detach_meta_tail(&mut self) {
        if self.account.provider != SubscriptionProvider::Meta
            || !self.call.complete
            || self.call.call.error.is_some()
        {
            return;
        }
        if let Some(upstream) = self.upstream.take() {
            meta_tail(
                upstream,
                std::mem::take(&mut self.frames),
                self.state.clone(),
                self.account.id.clone(),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn stream_response(
    upstream: UpstreamBody,
    from: Dialect,
    to: Dialect,
    mistral_chat: bool,
    call: CallGuard,
    custom: std::collections::BTreeSet<String>,
    state: Arc<AppState>,
    account: AccountCredential,
) -> Response {
    let format = match (from == to, to, account.provider) {
        (false, _, _) => StreamFormat::Translated(Box::new(
            Bridge::new(to, from, &call.call.model).with_custom_tools(custom),
        )),
        (true, Dialect::Gemini, _) => StreamFormat::Gemini,
        (true, _, SubscriptionProvider::Meta) => StreamFormat::Meta,
        _ if mistral_chat => StreamFormat::MistralChat,
        _ => StreamFormat::Native,
    };
    let relay = StreamRelay {
        upstream: Some(upstream),
        frames: Frames::default(),
        held: Vec::new(),
        from,
        format,
        call,
        state,
        account,
    };
    let stream = futures_util::stream::unfold(relay, |mut relay| async move {
        // Past a stopping douane's grace period an open upstream ends here,
        // once: the error below closes it, and the next turn ends the body.
        let state = relay.state.clone();
        let next = if relay.upstream.is_some() {
            tokio::select! {
                next = relay.next_output() => next,
                () = state.stopped() => Err(super::STOPPED.to_owned()),
            }
        } else {
            relay.next_output().await
        };
        let output = match next {
            Ok(output) => output?,
            // The answer is whole: how its connection ends is no concern of
            // the client, which would ask for it again.
            Err(_)
                if matches!(relay.format, StreamFormat::Native)
                    && relay.call.complete
                    && relay.call.call.error.is_none() =>
            {
                return None;
            }
            Err(error) => {
                // The bridge and frame readers return fixed diagnostic text.
                relay.call.fail(&error);
                relay.upstream.take();
                let kind = stream_error_type(relay.from, &relay.call.call, &error);
                let body = json!({"type":"error","error":{"type":kind,"message":error}});
                Bytes::from(format!("event: error\ndata: {body}\n\n"))
            }
        };
        Some((Ok::<_, std::io::Error>(output), relay))
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}
