use super::{AppState, Json, Path, State, StatusCode, error, json};
use crate::settings::{AUTO_ROUTE, AutoModel, Config};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc};

const MAX_DISPLAY_NAME: usize = 80;

fn row(id: &str, auto: &AutoModel) -> Value {
    json!({"id":id,"name":auto.name,"models":auto.models})
}

pub async fn auto_models(State(state): State<Arc<AppState>>) -> Json<Value> {
    let config = state.config.read().await;
    let rows: Vec<_> = config
        .auto_models
        .iter()
        .map(|(id, auto)| row(id, auto))
        .collect();
    Json(json!({"auto_models":rows}))
}

/// Creates the auto model `auto/<id>`, or replaces its name and its sources.
pub async fn set_auto_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let auto = match decode(&id, body) {
        Ok(auto) => auto,
        Err(reason) => return error(StatusCode::BAD_REQUEST, &reason),
    };
    let _write = state.config_write.lock().await;
    let mut config = state.config.read().await.clone();
    config.auto_models.insert(id.clone(), auto.clone());
    if let Err(reason) = config.validate_auto_models() {
        return error(StatusCode::BAD_REQUEST, &reason.to_string());
    }
    match apply(&state, config).await {
        Some(refusal) => refusal,
        None => Json(json!({"auto_model":row(&id, &auto)})).into_response(),
    }
}

/// Deletes the auto model only: its sources stay listed under their own ids.
pub async fn delete_auto_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let _write = state.config_write.lock().await;
    let mut config = state.config.read().await.clone();
    if config.auto_models.remove(&id).is_none() {
        return error(StatusCode::NOT_FOUND, "auto model not found");
    }
    // One created later under this id must not start switched off.
    config.disabled_models.remove(&format!("{AUTO_ROUTE}/{id}"));
    match apply(&state, config).await {
        Some(refusal) => refusal,
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

fn decode(id: &str, body: Value) -> Result<AutoModel, String> {
    let mut auto: AutoModel = serde_json::from_value(body).map_err(|reason| {
        format!("auto model {id} takes a \"name\" and a list of \"models\": {reason}")
    })?;
    auto.name = auto
        .name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if auto.name.as_deref().is_some_and(|name| {
        name.chars().count() > MAX_DISPLAY_NAME || name.chars().any(char::is_control)
    }) {
        return Err(format!(
            "auto model {id}: the displayed name takes at most {MAX_DISPLAY_NAME} characters, on one line"
        ));
    }
    let mut seen = BTreeSet::new();
    if let Some(twice) = auto.models.iter().find(|source| !seen.insert(*source)) {
        return Err(format!("auto model {id} lists {twice:?} twice"));
    }
    Ok(auto)
}

/// Saves the change and serves it from the next request on, or returns the
/// refusal to send. The caller holds `config_write`.
async fn apply(state: &AppState, config: Config) -> Option<Response> {
    if let Some(path) = &state.config_path
        && config.save(path).await.is_err()
    {
        return Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot save configuration",
        ));
    }
    *state.config.write().await = config;
    state.republish_auto_models().await;
    None
}
