//! What a provider answered when it refused to renew an account's session,
//! kept in the ledger and the log, and sent once as an alert.

use crate::{
    ledger::{Ledger, SessionRefusal},
    subscriptions::{AccountCredential, timestamp},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The answer to a refused renewal: only its status, its error code and the
/// provider's own sentence about it, without the token that was sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Refusal {
    pub status: u16,
    pub code: String,
    pub detail: String,
    /// Asking again cannot bring this session back.
    pub revoked: bool,
}

impl Refusal {
    pub fn read(status: u16, body: &[u8], token: &str) -> Self {
        let body = serde_json::from_slice::<Value>(body).unwrap_or_default();
        let error = &body["error"];
        let code = error.as_str().or_else(|| error["code"].as_str());
        let detail = body["error_description"]
            .as_str()
            .or_else(|| error["message"].as_str());
        Self {
            status,
            code: printable(code.or_else(|| error["type"].as_str()), token, 80),
            detail: printable(detail, token, 200),
            revoked: matches!(status, 400 | 401)
                && matches!(
                    code,
                    Some(
                        "invalid_grant"
                            | "refresh_token_reused"
                            | "refresh_token_expired"
                            | "refresh_token_invalidated"
                    )
                ),
        }
    }
}

fn printable(text: Option<&str>, token: &str, limit: usize) -> String {
    let mut text = text.unwrap_or_default().to_owned();
    if !token.is_empty() {
        text = text.replace(token, "[token]");
    }
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(limit)
        .collect()
}

/// Where alerts go: a JSON `title`, `message`, `priority` and `source`, with
/// the key in `X-API-Key`.
#[derive(Clone)]
pub(crate) struct Alert {
    pub url: String,
    pub key: Option<String>,
}

pub(crate) struct SessionLog {
    ledger: Arc<Ledger>,
    client: reqwest::Client,
    alert: Option<Alert>,
}

impl SessionLog {
    pub fn new(ledger: Arc<Ledger>, alert: Option<Alert>) -> Self {
        Self {
            ledger,
            // A redirect would carry the key to another host.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .expect("alert HTTP client"),
            alert,
        }
    }

    /// Alerts go to `DOUANE_ALERT_URL`, with the key `DOUANE_ALERT_KEY`.
    pub fn from_env(ledger: Arc<Ledger>) -> Self {
        let value = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let alert = value("DOUANE_ALERT_URL").map(|url| Alert {
            url,
            key: value("DOUANE_ALERT_KEY"),
        });
        Self::new(ledger, alert)
    }

    pub async fn refused(&self, account: &AccountCredential, refusal: Refusal) {
        let at = timestamp(time::OffsetDateTime::now_utc());
        let provider = account.provider.as_str();
        let expires = account.expires_at.clone().unwrap_or_default();
        let Refusal {
            status,
            code,
            detail,
            revoked,
        } = refusal;
        // The name can be an email address: the log names the account by id.
        tracing::warn!(
            account = %account.id, provider, status, %code, %detail, revoked,
            token_expires_at = %expires, "the provider refused to renew a session"
        );
        let kept = SessionRefusal {
            at: at.clone(),
            account_id: account.id.clone(),
            provider: provider.into(),
            status,
            code: code.clone(),
            detail: detail.clone(),
            token_expires_at: expires.clone(),
        };
        let alerted = self.ledger.record_refusal(kept.clone()).await;
        let Some(alert) = self.alert.clone().filter(|_| revoked && !alerted) else {
            return;
        };
        let mut message = format!("Renewal refused at {at}: HTTP {status} {code}.");
        if !detail.is_empty() {
            message += &format!(" The provider says: {detail}");
        }
        if !expires.is_empty() {
            message += &format!("\nIts access token ran until {expires}.");
        }
        message += "\nReconnect the account in the dashboard.";
        let body = json!({
            "title": format!("Douane: {provider} ended the session of {}", account.name),
            "message": message,
            "priority": "normal",
            "source": "douane",
        });
        let (client, ledger) = (self.client.clone(), self.ledger.clone());
        tokio::spawn(async move {
            if send(client, alert, body).await {
                ledger.refusal_alerted(kept);
            }
        });
    }
}

/// Ten tries over four hours, so a relay that is down does not lose the alert.
async fn send(client: reqwest::Client, alert: Alert, body: Value) -> bool {
    for attempt in 1..=10 {
        if attempt > 1 {
            tokio::time::sleep(Duration::from_secs(15 << (attempt - 1))).await;
        }
        let mut request = client.post(&alert.url).json(&body);
        if let Some(key) = &alert.key {
            request = request.header("X-API-Key", key);
        }
        match request.send().await {
            Ok(response) if response.status().is_success() => return true,
            Ok(response) => {
                tracing::warn!(attempt, status = %response.status(), "session alert refused")
            }
            Err(_) => tracing::warn!(attempt, "session alert could not be sent"),
        }
    }
    false
}
