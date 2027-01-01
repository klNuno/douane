use super::*;
use crate::subscriptions::cooldown::{
    Transport, classify_http, credit_refusal, credit_spent, google_refusal,
};
use time::OffsetDateTime;

/// On an auto model's answer: the id of the source that gave it.
const SOURCE_HEADER: &str = "x-douane-source";

pub async fn forward(
    State(state): State<Arc<AppState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Past a stopping douane's grace period the request ends here; its
    // calls record why as they drop.
    tokio::select! {
        answer = relay_request(state.clone(), uri, headers, body) => answer,
        () = state.stopped() => error(StatusCode::SERVICE_UNAVAILABLE, super::STOPPED),
    }
}

async fn relay_request(
    state: Arc<AppState>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (mut request, candidates) =
        match RelayRequest::parse(&state, uri.path(), headers, body).await {
            Ok(request) => request,
            Err(answer) => return answer,
        };
    // This bounds each wait on upstream. A long stream may keep sending events.
    let idle = Duration::from_secs(state.config.read().await.settings.request_timeout_seconds);
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_native = None;
    let mut last_reason = None;
    let mut previous = None;
    let mut tried = Vec::new();
    let mut gone = None;
    let mut candidates = candidates.into_iter();
    while let Some(candidate) = candidates.next() {
        request.target(&candidate);
        let Candidate {
            account: candidate,
            source,
        } = candidate;
        let mut account = match state.oauth.credential(&candidate.id).await {
            Ok(account) => account,
            Err(_) => {
                let _ = state
                    .accounts
                    .cooldown(&candidate.id, 300, "authentication needs reconnecting")
                    .await;
                continue;
            }
        };
        let upstream = match request.prepare(&state, &account).await {
            Ok(upstream) => upstream,
            // Another source may speak a dialect this one cannot.
            Err(_) if request.auto.is_some() && (candidates.len() > 0 || !tried.is_empty()) => {
                continue;
            }
            Err(answer) => return answer,
        };
        tried.push((account.id.clone(), request.model.clone()));
        let (mut call, receipt) = send(
            &state,
            &request,
            &upstream,
            &mut account,
            idle,
            previous.take(),
        )
        .await;
        let (response, received) = match receipt {
            Ok(receipt) => receipt,
            Err((reason, received)) => {
                last_status = StatusCode::BAD_GATEWAY;
                last_native = None;
                last_reason = None;
                call.call.status = last_status.as_u16();
                call.fail(reason);
                previous = Some(call);
                let refusal = crate::subscriptions::cooldown::Refusal::timed(
                    received,
                    10,
                    reason,
                    crate::subscriptions::cooldown::QuotaScope::Global,
                    false,
                );
                let _ = state.accounts.record_refusal(&account.id, refusal).await;
                continue;
            }
        };
        let earlier = last_status;
        last_status = response.status();
        call.call.status = last_status.as_u16();
        state.observe_usage(&account.id).await;
        let passed = if upstream.native {
            passthrough_headers(response.headers())
        } else {
            HeaderMap::new()
        };
        if last_status.is_success() {
            // Codex can answer with an event stream without a content type.
            let body = if upstream.codex_sse
                || response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.contains("text/event-stream"))
            {
                let mut stream = sse_body(response.bytes_stream(), idle);
                if upstream.codex_sse && candidates.len() > 0 && request.can_retry_codex() {
                    let (buffered, refusal) = initial_codex_refusal(stream).await;
                    if let Some(mut event) = refusal {
                        observe_frame(
                            &state,
                            &account,
                            &mut call,
                            &mut event,
                            OffsetDateTime::now_utc(),
                        )
                        .await;
                        last_status = StatusCode::TOO_MANY_REQUESTS;
                        last_native = None;
                        last_reason = call.call.error.clone();
                        previous = Some(call);
                        continue;
                    }
                    stream = buffered;
                }
                SuccessBody::Stream(stream)
            } else {
                SuccessBody::Json(response)
            };
            let mut answer = success(
                &state, &request, upstream, account, body, passed, call, idle,
            )
            .await;
            if let (Some(auto), Some(source)) = (&request.auto, &source) {
                serve_from(&state, auto, &source.0, &request, &mut answer);
            }
            return answer;
        }
        match refusal(
            &state, &request, &upstream, &account, response, passed, &mut call, idle, received,
        )
        .await
        {
            Attempt::Finish(answer) => {
                if !request.may_change_source(last_status) {
                    return answer;
                }
                // Every account of this source would answer the same.
                while candidates
                    .as_slice()
                    .first()
                    .is_some_and(|next| next.source == source)
                {
                    candidates.next();
                }
                // A refusal that names a wait says more to the client than
                // this one, so it stays the answer when no source is left.
                tried.pop();
                last_status = earlier;
                previous = Some(call);
                gone = Some(answer);
            }
            Attempt::Retry(native, reason) => {
                previous = Some(call);
                last_native = native;
                last_reason = reason;
            }
            Attempt::Spent => {
                previous = Some(call);
                last_status = StatusCode::TOO_MANY_REQUESTS;
                last_native = None;
                last_reason = Some(CREDIT_SPENT.into());
            }
        }
    }
    if tried.is_empty() {
        if let Some(until) = request.auto_back {
            let mut answer = error(
                StatusCode::TOO_MANY_REQUESTS,
                "the sources of this model that can serve it are out of quota",
            );
            super::wait_until(&mut answer, until, false);
            return answer;
        }
        if let Some(answer) = gone {
            return answer;
        }
    }
    let mut answer = match (last_native, last_reason) {
        (Some(refusal), _) => refusal,
        (None, Some(reason)) => error(
            last_status,
            &format!(
                "all accounts for this provider are unavailable; last upstream refusal: {reason}"
            ),
        ),
        (None, None) => error(
            last_status,
            "all accounts for this provider are unavailable; check their quotas and connection status",
        ),
    };
    // A native refusal describes only the last account. Another account
    // tried for this request can be available sooner.
    if (tried.len() > 1
        || request.auto_back.is_some()
        || !answer.headers().contains_key(header::RETRY_AFTER))
        && let Some(until) = first_retry(&state, &tried).await
    {
        let until = request.auto_back.map_or(until, |back| back.min(until));
        super::wait_until(&mut answer, until, false);
    }
    answer
}

/// Tells the client which source of an auto model answered, and keeps the
/// conversation on it.
fn serve_from(
    state: &AppState,
    auto: &str,
    source: &str,
    request: &RelayRequest,
    answer: &mut Response,
) {
    if !answer.status().is_success() {
        return;
    }
    if let Ok(value) = source.parse() {
        answer.headers_mut().insert(SOURCE_HEADER, value);
    }
    // Few sources count tokens: the one that does is not the conversation's.
    if let Some(key) = request.session.as_ref().filter(|_| !request.count_tokens) {
        state
            .affinity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bind(auto, key, source);
    }
}

/// When douane will ask one of the accounts it just tried again: the
/// earliest cooldown they now hold for the model each was asked. A provider that refuses
/// without naming a wait still gets its client the real one.
async fn first_retry(state: &AppState, tried: &[(String, String)]) -> Option<OffsetDateTime> {
    let now = OffsetDateTime::now_utc();
    let mut first: Option<OffsetDateTime> = None;
    for (id, model) in tried {
        let until = state.accounts.get(id).await?.retry_at(model)?;
        if until <= now {
            // That account is free again at once: no wait to name.
            return None;
        }
        first = Some(first.map_or(until, |first| first.min(until)));
    }
    first
}

pub(super) const CREDIT_SPENT: &str = "upstream API credits are used up";

/// Rests an account whose API credits have run out.
pub(super) async fn rest_spent(
    state: &AppState,
    account: &AccountCredential,
    call: &mut CallGuard,
    received: OffsetDateTime,
) {
    call.fail(CREDIT_SPENT);
    tracing::warn!(
        provider = account.pool(),
        account = account.id,
        model = %call.call.model,
        "the API credits of this account are used up or unpaid"
    );
    let mut refusal = credit_refusal(received);
    refusal.budget_revision = Some(account.budget_revision);
    let _ = state.accounts.record_refusal(&account.id, refusal).await;
}

enum SuccessBody {
    Stream(UpstreamBody),
    Json(reqwest::Response),
}

enum Attempt {
    Finish(Response),
    Retry(Option<Response>, Option<String>),
    /// The credits behind the account's API key are used up: the client is
    /// told to wait, not that its request is wrong.
    Spent,
}

async fn send(
    state: &AppState,
    request: &RelayRequest,
    upstream: &UpstreamRequest,
    account: &mut AccountCredential,
    idle: Duration,
    mut previous: Option<CallGuard>,
) -> (
    CallGuard,
    Result<(reqwest::Response, OffsetDateTime), (&'static str, OffsetDateTime)>,
) {
    let UpstreamRequest {
        url,
        bytes,
        request_headers,
        ..
    } = upstream;
    let headers = &request.headers;
    let mut retry_auth =
        account.provider != SubscriptionProvider::OpenaiCompatible && !account.api_key;
    let price = account
        .api_key
        .then(|| state.model_catalog.index()?.anthropic_price(&request.model))
        .flatten()
        .filter(|_| !request.count_tokens);
    if account.api_key && price.is_none() && !request.count_tokens {
        tracing::warn!(model = %request.model, "no list price: this call will not come off the API credits");
    }
    loop {
        let mut call = CallGuard::new(state.ledger.clone(), account, &request.model)
            .priced(price.clone())
            .after(previous.take())
            .for_client(&state.clients, request.client.as_ref());
        let send = state
            .client
            .post(url)
            .headers({
                let mut sent = upstream_headers(account, headers);
                sent.extend(request_headers.clone());
                sent
            })
            .body(bytes.clone())
            .send();
        let result = tokio::time::timeout(idle, send).await;
        let received = OffsetDateTime::now_utc();
        let result = match result {
            Ok(Ok(response)) => {
                state
                    .quotas
                    .observe_response_headers_at(
                        account,
                        response.headers(),
                        received,
                        response.status().is_success(),
                    )
                    .await;
                Ok((response, received))
            }
            Ok(Err(_)) => Err(("upstream connection failed", received)),
            Err(_) => Err(("upstream request timed out", received)),
        };
        match result {
            Ok((r, received)) if r.status() == StatusCode::UNAUTHORIZED && retry_auth => {
                retry_auth = false;
                match state
                    .oauth
                    .renew_refused(&account.id, &account.access_token)
                    .await
                {
                    Ok(fresh) => {
                        call.call.status = r.status().as_u16();
                        if let Ok(body) = read_bounded(r, 64 * 1024, idle).await
                            && let Ok(parsed) = serde_json::from_slice(&body)
                        {
                            call.observe(&parsed);
                        }
                        call.fail("upstream authentication refused");
                        previous = Some(call);
                        *account = fresh;
                    }
                    Err(_) => break (call, Ok((r, received))),
                }
            }
            result => break (call, result),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn success(
    state: &Arc<AppState>,
    request: &RelayRequest,
    upstream: UpstreamRequest,
    account: AccountCredential,
    body: SuccessBody,
    passed: HeaderMap,
    mut call: CallGuard,
    idle: Duration,
) -> Response {
    let RelayRequest { model, session, .. } = request;
    let (from, stream) = (request.from, request.stream);
    if let Some(key) = session {
        state
            .affinity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bind(account.pool(), key, &account.id);
    }
    if let (Some(prefix), Some(lifetime)) = (&request.prefix, upstream.cached_for) {
        state
            .prompt_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accepted(prefix, &account.id, call.start, lifetime);
    }
    let UpstreamRequest {
        to,
        custom,
        mistral_chat,
        ..
    } = upstream;
    let result = match body {
        SuccessBody::Stream(upstream) if stream => {
            let mut streamed = stream_response(
                upstream,
                from,
                to,
                mistral_chat,
                call,
                custom,
                state.clone(),
                account,
            );
            streamed.headers_mut().extend(passed);
            return streamed;
        }
        SuccessBody::Stream(upstream) => {
            collect_response(upstream, to, &mut call, state, &account).await
        }
        SuccessBody::Json(response) => match read_bounded(response, 32 * 1024 * 1024, idle).await {
            Ok(b) => serde_json::from_slice::<Value>(&b)
                .map_err(|_| "upstream returned invalid JSON".into()),
            Err(e) => Err(e),
        },
    };
    let mut result = match result {
        Ok(v) => v,
        Err(e) => {
            call.fail(&e);
            return error(StatusCode::BAD_GATEWAY, &e);
        }
    };
    let refusal = if to == Dialect::Gemini {
        translate::gemini_refusal(&result)
    } else {
        None
    };
    if let Some(message) = refusal {
        if from == Dialect::Gemini {
            // A Gemini API client reads Google's refusal as Google wrote it.
            call.observe(&result);
            call.fail(message);
            let mut answer = Json(unwrap_gemini(result)).into_response();
            answer.headers_mut().extend(passed);
            return answer;
        }
        call.fail(message);
        return error(StatusCode::BAD_GATEWAY, message);
    }
    if to == Dialect::Gemini && !gemini_finished(&result) {
        call.fail("upstream response did not contain a Gemini completion");
        return error(
            StatusCode::BAD_GATEWAY,
            "upstream response did not contain a Gemini completion",
        );
    }
    observe_frame(
        state,
        &account,
        &mut call,
        &mut result,
        OffsetDateTime::now_utc(),
    )
    .await;
    if call.call.error.is_some() {
        return error(
            StatusCode::BAD_GATEWAY,
            "upstream reported an error in its response",
        );
    }
    let mut result = match translate::response(&result, to, from, model, &custom) {
        Ok(v) => v,
        Err(e) => {
            call.fail(&e);
            return error(StatusCode::BAD_GATEWAY, &e);
        }
    };
    if from == Dialect::Gemini {
        result = unwrap_gemini(result);
    }
    if mistral_chat {
        mistral_chat_answer(&mut result);
    }
    call.complete = true;
    state.accounts.clear_error_for(&account).await;
    let mut answer = Json(result).into_response();
    answer.headers_mut().extend(passed);
    return answer;
}

#[allow(clippy::too_many_arguments)]
async fn refusal(
    state: &AppState,
    request: &RelayRequest,
    upstream: &UpstreamRequest,
    account: &AccountCredential,
    response: reqwest::Response,
    passed: HeaderMap,
    call: &mut CallGuard,
    idle: Duration,
    received: OffsetDateTime,
) -> Attempt {
    let RelayRequest { model, .. } = request;
    let (to, native) = (upstream.to, upstream.native);
    let last_status = response.status();
    let limit_headers = response.headers().clone();
    // Copilot refuses a request it cannot serve with 400; the account
    // is fine, and a model its plan lacks leaves the list.
    if account.provider == SubscriptionProvider::Copilot && last_status == StatusCode::BAD_REQUEST {
        let body = read_bounded(response, 64 * 1024, idle)
            .await
            .unwrap_or_default();
        let refusal: Option<Value> = serde_json::from_slice(&body).ok();
        if let Some(value) = &refusal {
            call.observe(value);
        }
        let code = refusal
            .as_ref()
            .and_then(|v| v.pointer("/error/code"))
            .and_then(Value::as_str);
        if code == Some("model_not_supported") {
            const UNSERVED: &str =
                "GitHub Copilot does not serve this model on this account's plan";
            call.fail(UNSERVED);
            state
                .model_refused(account.provider, &account.id, model)
                .await;
            return Attempt::Retry(None, Some(UNSERVED.into()));
        }
        call.fail("upstream request refused");
        tracing::warn!(
            provider = account.pool(),
            model = %model,
            status = last_status.as_u16(),
            error = call.call.error.as_deref().unwrap_or_default(),
            "upstream refused the request"
        );
        if native && refusal.is_some() {
            let mut answer = (last_status, Body::from(body)).into_response();
            answer.headers_mut().extend(passed);
            answer.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/json"),
            );
            return Attempt::Finish(answer);
        }
        return Attempt::Finish(error(last_status, "upstream request refused"));
    }
    let limit = if to == Dialect::Gemini {
        64 * 1024
    } else {
        256 * 1024
    };
    let body = read_bounded(response, limit, idle).await.ok();
    let google = if to == Dialect::Gemini {
        body.as_deref().and_then(|body| google_refusal(body, model))
    } else {
        None
    };
    let parsed = body
        .as_deref()
        .and_then(|body| serde_json::from_slice::<Value>(body).ok());
    if let Some(value) = &parsed {
        call.observe(value);
    }
    if let Some(value) = &parsed
        && ((last_status == StatusCode::BAD_REQUEST && credit_spent(account.provider, value))
            || (account.api_key && last_status == StatusCode::PAYMENT_REQUIRED))
    {
        rest_spent(state, account, call, received).await;
        return Attempt::Spent;
    }
    let diagnostic = parsed.as_ref().and_then(crate::refusal::image_limit);
    // An Antigravity plan answers NOT_FOUND for a model it lacks
    // (the newest Claude on a trial or partner plan) while another
    // account of the pool may serve it: the account itself is fine.
    if account.provider == SubscriptionProvider::Antigravity && last_status == StatusCode::NOT_FOUND
    {
        const UNSERVED: &str = "this Antigravity account does not serve this model";
        call.fail(UNSERVED);
        state
            .model_refused(account.provider, &account.id, model)
            .await;
        return Attempt::Retry(None, Some(UNSERVED.into()));
    }
    let summary = match last_status {
        StatusCode::PAYMENT_REQUIRED => "upstream API budget exhausted",
        StatusCode::TOO_MANY_REQUESTS => "upstream quota or rate limit reached",
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "upstream authentication refused",
        _ => "upstream request refused",
    };
    if let Some(diagnostic) = &diagnostic {
        call.fail(&format!("{summary}: {diagnostic}"));
    } else {
        call.fail(summary);
    }
    let google_reason = google
        .as_ref()
        .filter(|google| !google.reason.is_empty())
        .map(|google| google.reason.clone());
    tracing::warn!(
        provider = account.pool(),
        model = %model,
        status = last_status.as_u16(),
        "upstream refused the request"
    );
    if let Some(mut refusal) = classify_http(
        account.provider,
        model,
        last_status.as_u16(),
        &limit_headers,
        parsed.as_ref(),
        google.as_ref(),
        received,
        Transport::Http,
    ) {
        refusal.budget_revision = Some(account.budget_revision);
        let _ = state.accounts.record_refusal(&account.id, refusal).await;
        let reason = google_reason
            .or(diagnostic)
            .or_else(|| Some(summary.into()));
        let native = if !matches!(
            last_status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) && native
            && account.provider != SubscriptionProvider::Meta
        {
            body.and_then(|body| native_refusal(last_status, passed, body))
        } else {
            None
        };
        return Attempt::Retry(native, reason);
    }
    // A native refusal of the request itself (too long, invalid) is the
    // agent's to read and act on, compaction included; the account is fine.
    if account.provider == SubscriptionProvider::Meta {
        return Attempt::Finish(error(last_status, summary));
    }
    if let (true, Some(body)) = (native, body) {
        if let Some(refusal) = native_refusal(last_status, passed, body) {
            return Attempt::Finish(refusal);
        }
    } else {
        state.accounts.mark_error_for(account, summary).await;
    }
    Attempt::Finish(error(last_status, diagnostic.as_deref().unwrap_or(summary)))
}

/// Response headers an agent reads from its own provider: rate-limit state
/// (Claude's unified limits drive its fast-mode fallback and usage warnings,
/// Codex's drive its status line) and request ids. No cookie, no credential.
pub(crate) fn passthrough_headers(upstream: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in upstream {
        let name_text = name.as_str();
        if name_text.starts_with("anthropic-ratelimit-")
            || name_text.starts_with("x-codex-")
            || name_text.starts_with("x-ratelimit-")
            || matches!(name_text, "request-id" | "x-request-id" | "retry-after")
        {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// The provider's own JSON refusal with its status and limit headers, or
/// nothing when its body is not a JSON document.
pub(super) fn native_refusal(
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
) -> Option<Response> {
    serde_json::from_slice::<Value>(&body).ok()?;
    let mut refusal = (status, Body::from(body)).into_response();
    refusal.headers_mut().extend(headers);
    refusal.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    Some(refusal)
}

/// The upstream went quiet for longer than the request timeout.
pub(super) const STALLED: &str = "upstream stream stalled";
