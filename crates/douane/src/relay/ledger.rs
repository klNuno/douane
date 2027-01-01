use super::*;

/// A selection failure has no trusted account or upstream model. Never
/// persist a caller-supplied identifier or a provider's free-form message.
pub(crate) fn selection_refused(
    state: &AppState,
    client: Option<&crate::clients::Client>,
    message: &str,
) {
    let status = refusal_status(message);
    let cause = match message {
        "model is disabled" => "model is disabled",
        "model is required" => "model is required",
        "unknown provider" => "unknown provider",
        crate::state::ANTIGRAVITY_GEMINI_ONLY => crate::state::ANTIGRAVITY_GEMINI_ONLY,
        _ if message.starts_with(crate::clients::SHARE_USED_UP) => "client share exhausted",
        _ => "no available subscription for this model",
    };
    local_refusal(state, client, status, cause);
}

pub(super) fn local_refusal(
    state: &AppState,
    client: Option<&crate::clients::Client>,
    status: StatusCode,
    cause: &'static str,
) {
    let Some(client) = client else { return };
    state.ledger.record(Call {
        id: format!("{:032x}", rand::random::<u128>()),
        started_at: crate::subscriptions::now(),
        client_id: Some(client.id.clone()),
        status: status.as_u16(),
        error: Some(cause.into()),
        ..Call::default()
    });
}

pub(crate) struct CallGuard {
    pub call: Call,
    pub complete: bool,
    pub start: Instant,
    ledger: Arc<Ledger>,
    uncached_input: Option<u64>,
    /// The cache writes kept for an hour, which cost more than the others.
    hour_writes: u64,
    clients: Option<(Arc<crate::clients::Clients>, u64)>,
    /// What an API key's call costs; a subscription's call has no price.
    price: Option<crate::models_dev::Price>,
    /// Whether the call spends the account's allowance, and so the shares.
    metered: bool,
}
impl CallGuard {
    pub fn new(ledger: Arc<Ledger>, account: &AccountCredential, model: &str) -> Self {
        ledger.in_flight.fetch_add(1, Ordering::Relaxed);
        let id = format!("{:032x}", rand::random::<u128>());
        Self {
            call: Call {
                request_id: id.clone(),
                id,
                started_at: crate::subscriptions::now(),
                provider: account.pool().into(),
                account_id: account.id.clone(),
                model: model.into(),
                status: 200,
                ..Call::default()
            },
            complete: false,
            start: Instant::now(),
            ledger,
            uncached_input: None,
            hour_writes: 0,
            clients: None,
            price: None,
            metered: !account.unmetered(model),
        }
    }
    /// Only mark a refusal as intermediate once its successor exists.
    /// If selection fails or the caller disconnects, it stays final.
    pub fn after(mut self, previous: Option<Self>) -> Self {
        if let Some(mut previous) = previous {
            previous.call.is_retry = true;
            self.call.request_id.clone_from(&previous.call.request_id);
        }
        self
    }

    /// Charges the call to the credits of an API key.
    pub fn priced(mut self, price: Option<crate::models_dev::Price>) -> Self {
        self.price = price;
        self
    }

    /// Records the call under its client and counts a metered call in the
    /// client usage of its account.
    pub fn for_client(
        mut self,
        clients: &Arc<crate::clients::Clients>,
        client: Option<&crate::clients::Client>,
    ) -> Self {
        self.call.client_id = client.map(|c| c.id.clone());
        if !self.metered {
            return self;
        }
        let ticket = clients.call_started_on(
            &self.call.account_id,
            self.call.client_id.as_deref(),
            &self.call.model,
        );
        self.clients = Some((clients.clone(), ticket));
        self
    }
    pub fn fail(&mut self, error: &str) {
        self.call.error = Some(error.to_owned());
        self.complete = true;
    }
    pub fn observe(&mut self, value: &Value) {
        let usage = value
            .get("usage")
            .or_else(|| value.pointer("/message/usage"))
            .or_else(|| value.pointer("/response/usage"))
            .or_else(|| value.get("usageMetadata"))
            .or_else(|| value.pointer("/response/usageMetadata"));
        if let Some(u) = usage {
            self.call.input_tokens = u["input_tokens"]
                .as_u64()
                .or_else(|| u["prompt_tokens"].as_u64())
                .or_else(|| u["promptTokenCount"].as_u64())
                .unwrap_or(self.call.input_tokens);
            self.call.output_tokens = u["output_tokens"]
                .as_u64()
                .or_else(|| u["completion_tokens"].as_u64())
                .or_else(|| u["candidatesTokenCount"].as_u64())
                .unwrap_or(self.call.output_tokens);
            self.call.cache_read_tokens = u["cache_read_input_tokens"]
                .as_u64()
                .or_else(|| {
                    u.pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                })
                .or_else(|| {
                    u.pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(Value::as_u64)
                })
                .or_else(|| u["cachedContentTokenCount"].as_u64())
                .unwrap_or(self.call.cache_read_tokens);
            self.call.cache_write_tokens = u["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or(self.call.cache_write_tokens);
            self.hour_writes = u
                .pointer("/cache_creation/ephemeral_1h_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(self.hour_writes);
            // Anthropic input_tokens excludes cache reads/writes; other dialects include them.
            if u.get("cache_read_input_tokens").is_some()
                || u.get("cache_creation_input_tokens").is_some()
            {
                self.uncached_input = u["input_tokens"].as_u64().or(self.uncached_input);
            }
            if let Some(uncached) = self.uncached_input {
                self.call.input_tokens =
                    uncached + self.call.cache_read_tokens + self.call.cache_write_tokens;
            }
        }
        if matches!(
            value["type"].as_str(),
            Some(
                "message_stop"
                    | "response.completed"
                    | "response.incomplete"
                    | "__douane_stream_done"
            )
        ) {
            self.complete = true;
        }
        if value["type"] == "error"
            || value["type"] == "response.failed"
            || value.get("error").is_some_and(|v| !v.is_null())
        {
            self.fail("upstream reported an error in its stream");
        }
    }
}
impl Drop for CallGuard {
    fn drop(&mut self) {
        self.ledger.in_flight.fetch_sub(1, Ordering::Relaxed);
        if !self.complete {
            self.call.error = Some(if self.ledger.stopping.load(Ordering::Relaxed) {
                super::STOPPED.into()
            } else {
                "client disconnected or upstream response was interrupted".into()
            });
        }
        self.call.latency_ms = self.start.elapsed().as_millis() as u64;
        if let Some((clients, ticket)) = &self.clients {
            clients.call_finished(
                *ticket,
                crate::clients::call_weight(&self.call, self.hour_writes),
            );
        }
        if let Some(price) = &self.price {
            self.ledger.record_spend(
                &self.call.account_id,
                price.cost(&self.call, self.hour_writes),
            );
        }
        self.ledger.record(std::mem::take(&mut self.call));
    }
}
