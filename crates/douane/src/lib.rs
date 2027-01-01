//! Subscription routing, OAuth, quota accounting, and native streaming transports.
pub mod affinity;
mod api_credits;
mod cache_markers;
mod chat_images;
pub mod clients;
pub mod endpoint_metadata;
mod gemini_signatures;
pub mod ledger;
pub mod management;
pub mod models_dev;
mod openai_reasoning;
mod openrouter;
mod prompt_cache;
pub mod quota_history;
pub mod quota_logo;
pub mod quota_view;
mod refusal;
pub mod relay;
pub mod scheduler;
mod session_log;
pub mod settings;
pub mod socket;
mod socket_compat;
pub mod state;
pub mod subscriptions;
pub mod translate;
pub mod wire;

use axum::{
    Router, middleware,
    routing::{get, patch, post, put},
};
use state::AppState;
use std::sync::Arc;

/// The largest request body any route accepts.
pub const MAX_REQUEST_BODY: usize = 64 * 1024 * 1024;

/// Serves `state` on `listener` until `signal` resolves, then stops
/// accepting connections and lets the requests, streams and socket turns in
/// flight finish for up to `[server] shutdown_grace_seconds`. Whatever still
/// runs then ends with [`relay::STOPPED`] and records its call, so the
/// caller can save quotas and the ledger before the supervisor's SIGKILL.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: Arc<AppState>,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    use std::future::IntoFuture;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    let (signalled, on_signal) = tokio::sync::oneshot::channel();
    let server = axum::serve(listener, router(state.clone()))
        .with_graceful_shutdown(async move {
            signal.await;
            let _ = signalled.send(());
        })
        .into_future();
    tokio::pin!(server);
    // The listener may finish in the same poll that delivers the signal.
    // Even then upgraded sockets can still have calls to drain.
    let mut served = tokio::select! {
        result = &mut server => Some(result),
        _ = on_signal => None,
    };
    let grace = Duration::from_secs(state.config.read().await.server.shutdown_grace_seconds);
    let in_flight = || state.ledger.in_flight.load(Ordering::Relaxed);
    tracing::info!(
        in_flight = in_flight(),
        grace_seconds = grace.as_secs(),
        "stopping: no new connection, finishing the requests in flight"
    );
    // Upgraded sockets leave axum's count. Block new turns and wait for
    // those still connecting to their provider before checking the ledger.
    let drained = tokio::time::timeout(grace, async {
        let (sockets, ()) = tokio::join!(state.socket_turns.write(), async {
            if served.is_none() {
                served = Some((&mut server).await);
            }
        });
        while in_flight() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        sockets
    })
    .await;
    if drained.is_err() {
        tracing::warn!(
            in_flight = in_flight(),
            "stopping: grace period over, ending the requests still running"
        );
    }
    // Idle sockets close too: their clients reconnect to the next instance.
    state.stop();
    if drained.is_err() {
        // Each ended request answers and records its call in a moment.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            if served.is_none() {
                served = Some((&mut server).await);
            }
            while in_flight() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }
    served.unwrap_or(Ok(()))
}

pub fn router(state: Arc<AppState>) -> Router {
    let management = Router::new()
        .route("/accounts", get(management::accounts))
        .route("/accounts/import", post(management::import))
        .route("/export", get(management::export))
        .route("/restore", post(management::restore))
        .route(
            "/accounts/{id}/verification",
            get(management::account_verification),
        )
        .route(
            "/accounts/{id}",
            patch(management::update_account).delete(management::delete_account),
        )
        .route("/quotas", get(management::quotas))
        .route("/quotas/history", get(management::quota_history))
        .route("/accounts/{id}/resets", get(management::account_resets))
        .route(
            "/accounts/{id}/resets/redeem",
            post(management::redeem_reset),
        )
        .route("/quotas/refresh", post(management::refresh_quotas))
        .route(
            "/models",
            get(management::models).patch(management::set_models),
        )
        .route("/models/refresh", post(management::refresh_models))
        .route("/models/{*id}", patch(management::set_model))
        .route("/auto-models", get(management::auto_models))
        .route(
            "/auto-models/{id}",
            put(management::set_auto_model).delete(management::delete_auto_model),
        )
        .route("/calls", get(management::calls))
        .route("/requests", get(management::requests))
        .route(
            "/clients",
            get(management::clients).post(management::create_client),
        )
        .route("/clients/stats", get(management::client_stats))
        .route("/clients/models", get(management::client_models))
        .route(
            "/clients/{id}",
            patch(management::update_client).delete(management::delete_client),
        )
        .route("/summary", get(management::summary))
        .route("/status", get(management::summary))
        .route(
            "/settings",
            get(management::settings)
                .patch(management::update_settings)
                .put(management::update_settings),
        )
        .route("/providers", get(management::providers))
        .route("/oauth/start", post(management::oauth_start))
        .route("/oauth/callback", post(management::oauth_callback))
        .route("/oauth/{id}", get(management::oauth_status))
        .route(
            "/oauth/{id}/verification",
            get(management::oauth_verification),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            management::guard,
        ));
    let compatible = Router::new()
        .route(
            "/auth-files",
            get(management::auth_files)
                .post(management::import)
                .delete(management::delete_auth_file),
        )
        .route("/auth-files/status", patch(management::patch_auth_file))
        .route("/auth-files/models", get(management::auth_file_models))
        .route("/config", get(management::compatible_config))
        .route("/usage", get(management::summary))
        .route("/logs", get(management::calls))
        .route("/models", get(management::management_models))
        .route("/latest-version", get(management::version))
        .route("/version", get(management::version))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            management::guard,
        ));
    Router::new()
        .route(
            "/",
            get(|| async { axum::response::Redirect::temporary("/admin") }),
        )
        .route("/health", get(management::health))
        .route("/v1/models", get(management::public_models))
        .route("/v1/codex/models", get(management::codex_models))
        .route("/muse-code/models", get(management::muse_models))
        .route("/v1beta/models", get(management::gemini_models))
        .route("/v1beta/models/{*call}", post(relay::forward))
        .route("/muse-code/responses", post(relay::forward))
        .route("/v1/quotas", get(management::public_quotas))
        .route("/v1/messages", post(relay::forward))
        .route("/v1/messages/count_tokens", post(relay::forward))
        .route("/v1/chat/completions", post(relay::forward))
        .route("/v1/responses", post(relay::forward).get(socket::upgrade))
        .route("/v1/responses/compact", post(relay::forward))
        .route("/admin", get(management::page))
        .route("/admin/", get(management::page))
        .route(
            "/management.html",
            get(|| async { axum::response::Redirect::temporary("/admin") }),
        )
        .route("/admin/_app/{*path}", get(management::asset))
        .nest("/admin/api", management)
        .nest("/v0/management", compatible.clone())
        .nest("/v8/management", compatible)
        // Axum's extractors stop at 2 MiB unless told otherwise, which
        // rejected Claude Code requests carrying a few screenshots before
        // this 64 MiB limit was ever reached.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            MAX_REQUEST_BODY,
        ))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}
