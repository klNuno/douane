use crate::{
    ledger::{Call, Ledger},
    prompt_cache::Prefix,
    state::AppState,
    subscriptions::{AccountCredential, SubscriptionProvider, antigravity_user_agent},
    translate::{self, Bridge, Dialect, Frames},
};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// 429 when shares hold the client back, or when every account waits for
/// a limit with a known end, so it waits; 400 for an Antigravity model
/// outside the Gemini API, which no retry changes; 503 otherwise.
pub(crate) fn refusal_status(message: &str) -> StatusCode {
    if message.starts_with(crate::clients::SHARE_USED_UP)
        || crate::state::resting_refusal_until(message).is_some()
    {
        StatusCode::TOO_MANY_REQUESTS
    } else if message == crate::state::ANTIGRAVITY_GEMINI_ONLY {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// A refused choice as a response. A spent client share stays spent until
/// its window resets: `retry-after` names that wait and `x-should-retry:
/// false` tells the Anthropic and OpenAI SDKs (Claude Code, Codex) to stop
/// now instead of retrying for minutes. Accounts resting after an upstream
/// limit answer the same way with the first moment one of them is free.
pub(crate) fn refusal(message: &str) -> Response {
    let mut response = error(refusal_status(message), message);
    if let Some(reset) = crate::state::share_refusal_reset(message) {
        wait_until(&mut response, reset, true);
    } else if let Some(lifted) = crate::state::resting_refusal_until(message) {
        wait_until(&mut response, lifted, false);
    }
    response
}

/// The SDKs follow a `retry-after` of a minute or less and otherwise retry
/// on their own short backoff, which only spends attempts against a limit
/// that lasts longer: past a minute, `x-should-retry: false` stops them.
pub(crate) const LONGEST_FOLLOWED_WAIT: i64 = 60;

/// Names a real wait on a refusal: `retry-after` in whole seconds until
/// `until`, and `x-should-retry: false` when `stop` or the wait is longer
/// than SDKs follow.
pub(crate) fn wait_until(response: &mut Response, until: time::OffsetDateTime, stop: bool) {
    let wait = (until - time::OffsetDateTime::now_utc())
        .whole_seconds()
        .max(1);
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, header::HeaderValue::from(wait));
    if stop || wait > LONGEST_FOLLOWED_WAIT {
        headers.insert("x-should-retry", header::HeaderValue::from_static("false"));
    }
}

/// What a request still running when douane stops gets, as its answer or
/// its stream's last event, and the error of its recorded call.
pub(crate) const STOPPED: &str = "douane stopped before the answer finished; retry the request";

pub fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"type":"proxy_error","message":message}})),
    )
        .into_response()
}
/// GitHub Copilot's API. Enterprise accounts carry their own base URL.
mod attempt;
mod keepalive;
mod ledger;
mod request;
mod sse;
#[cfg(test)]
mod tests;

pub use attempt::forward;
use attempt::*;
pub(crate) use ledger::{CallGuard, selection_refused};
use request::*;
pub use request::{
    ANTIGRAVITY_API, COPILOT_API, COPILOT_API_VERSION, COPILOT_USER_AGENT, endpoint,
};
pub(crate) use request::{
    CLAUDE_USER_AGENT, CODEX_USER_AGENT, GEMINI_USER_AGENT, auto_model, choose, upstream,
    upstream_headers, uses_codex_catalog,
};
pub(crate) use sse::read_bounded;
use sse::*;
