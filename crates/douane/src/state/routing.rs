use super::*;

impl AppState {
    pub async fn candidates(
        &self,
        requested: &str,
        provider_hint: Option<&str>,
        session: Option<&str>,
    ) -> Result<(String, Vec<AccountCredential>), String> {
        self.candidates_for(requested, provider_hint, session, None)
            .await
    }

    /// The accounts `client` may use for `requested`, best first. A client
    /// sees only the accounts its access allows, and an account where the
    /// other holders' shares leave it nothing drops out like a reserve.
    pub async fn candidates_for(
        &self,
        requested: &str,
        provider_hint: Option<&str>,
        session: Option<&str>,
        client: Option<&crate::clients::Client>,
    ) -> Result<(String, Vec<AccountCredential>), String> {
        self.candidates_with_owner(
            requested,
            provider_hint,
            session,
            client,
            None,
            None,
            false,
            true,
        )
        .await
    }

    /// The candidates for a request, `gemini` when it came through the Gemini
    /// API. Only that route reaches Antigravity accounts: Google bans an
    /// account used outside Antigravity, so another dialect goes to another
    /// provider of the model or is refused with [`ANTIGRAVITY_GEMINI_ONLY`].
    /// An `owner` (the account that signed a Gemini history) goes first
    /// while it can serve; once it cannot, the history moves to the others.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn candidates_with_owner(
        &self,
        requested: &str,
        provider_hint: Option<&str>,
        session: Option<&str>,
        client: Option<&crate::clients::Client>,
        cache_holder: Option<&str>,
        owner: Option<&str>,
        gemini: bool,
        advance_rotation: bool,
    ) -> Result<(String, Vec<AccountCredential>), String> {
        let (model, accounts, _) = self
            .select_pool(
                requested,
                provider_hint,
                session,
                client,
                cache_holder,
                owner,
                gemini,
                advance_rotation,
            )
            .await?;
        Ok((
            model,
            accounts.into_iter().map(|(account, _)| account).collect(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn select_pool(
        &self,
        requested: &str,
        provider_hint: Option<&str>,
        session: Option<&str>,
        client: Option<&crate::clients::Client>,
        cache_holder: Option<&str>,
        owner: Option<&str>,
        gemini: bool,
        advance_rotation: bool,
    ) -> Result<(String, Vec<(AccountCredential, Candidate)>, bool), String> {
        let config = self.config.read().await.clone();
        if config.disabled_models.contains(requested) {
            return Err("model is disabled".into());
        }
        let (model, pools) = self
            .request_pools(requested, provider_hint, gemini, &config)
            .await?;
        let request = Eligibility {
            state: self,
            model,
            client,
            settings: &config.settings,
            now: time::OffsetDateTime::now_utc(),
        };
        let mut held_back = None;
        for (provider, route) in pools.iter().cloned() {
            let pool = route.as_deref().unwrap_or(provider.as_str());
            if owner.is_some() && provider != SubscriptionProvider::Antigravity
                || config.disabled_models.contains(&format!("{pool}/{model}"))
            {
                continue;
            }
            let (eligible, resting) = request
                .pool(provider, route.as_deref(), &mut held_back)
                .await;
            if eligible.is_empty() {
                continue;
            }
            let mut ordered = self.order_pool(
                provider,
                pool,
                session,
                cache_holder,
                &config.settings,
                eligible,
                request.now.unix_timestamp(),
                advance_rotation,
            );
            // A signed history stays where it was signed while it can: moving
            // it costs the reasoning its signatures carry.
            if !resting
                && let Some(at) = owner.and_then(|id| ordered.iter().position(|(a, _)| a.id == id))
            {
                ordered[..=at].rotate_right(1);
            }
            return Ok((model.into(), ordered, resting));
        }
        if let Some((pool, reset)) = held_back {
            return Err(share_refusal(&pool, reset));
        }
        Err(match request.limits_lift(&pools, &config).await {
            Some(until) => resting_refusal(until),
            None => "no available subscription for this model; connect an account or wait for its quota reset".into(),
        })
    }

    async fn request_pools<'a>(
        &self,
        requested: &'a str,
        provider_hint: Option<&str>,
        gemini: bool,
        config: &Config,
    ) -> Result<(&'a str, Vec<(SubscriptionProvider, Option<String>)>), String> {
        // A prefix names a provider or a custom endpoint route; anything else
        // is part of the model id (OpenRouter ids contain slashes).
        let routes = self.accounts.routes().await;
        let pool_of = |name: &str| -> Option<(SubscriptionProvider, Option<String>)> {
            SubscriptionProvider::parse(name)
                .map(|provider| (provider, None))
                .or_else(|| {
                    routes.contains(name).then(|| {
                        (
                            SubscriptionProvider::OpenaiCompatible,
                            Some(name.to_owned()),
                        )
                    })
                })
        };
        let (prefix, model) = requested
            .split_once('/')
            .and_then(|(p, m)| pool_of(p).map(|pool| (Some(pool), m)))
            .unwrap_or((None, requested));
        let explicit = match prefix {
            Some(pool) => Some(pool),
            // A misspelled or removed auto model must not reach the default pool.
            None if requested
                .split_once('/')
                .is_some_and(|(prefix, _)| prefix == crate::settings::AUTO_ROUTE) =>
            {
                return Err("unknown auto model".into());
            }
            // A saved Antigravity default names no pool outside the Gemini
            // API: a bare id there goes to whichever other pool serves it.
            None => {
                match provider_hint.or(config.settings.default_provider.as_deref().filter(|name| {
                    gemini
                        || SubscriptionProvider::parse(name)
                            != Some(SubscriptionProvider::Antigravity)
                })) {
                    Some(name) => Some(pool_of(name).ok_or("unknown provider")?),
                    None => None,
                }
            }
        };
        let pools: Vec<(SubscriptionProvider, Option<String>)> = if let Some(pool) = explicit {
            vec![pool]
        } else {
            let mut pools = vec![];
            for m in self
                .models
                .read()
                .await
                .iter()
                .filter(|m| m.upstream_id == model && m.enabled)
            {
                let pool = (m.provider, m.route.clone());
                if !pools.contains(&pool) {
                    pools.push(pool);
                }
            }
            // Native names select the matching native provider ahead of aggregators.
            pools.sort_by_key(|(p, _)| match (model, *p) {
                (m, SubscriptionProvider::Codex) if m.starts_with("gpt-") => 0,
                (m, SubscriptionProvider::Claude) if m.starts_with("claude-") => 0,
                (m, SubscriptionProvider::Xai) if m.starts_with("grok-") => 0,
                _ => 1,
            });
            pools
        };
        let pools = if gemini {
            pools
        } else {
            let served = !pools.is_empty();
            let pools: Vec<_> = pools
                .into_iter()
                .filter(|(provider, _)| *provider != SubscriptionProvider::Antigravity)
                .collect();
            if served && pools.is_empty() {
                return Err(ANTIGRAVITY_GEMINI_ONLY.into());
            }
            pools
        };
        Ok((model, pools))
    }

    #[allow(clippy::too_many_arguments)]
    fn order_pool(
        &self,
        provider: SubscriptionProvider,
        pool: &str,
        session: Option<&str>,
        cache_holder: Option<&str>,
        settings: &crate::settings::Settings,
        eligible: Vec<(AccountCredential, Candidate)>,
        now: i64,
        advance_rotation: bool,
    ) -> Vec<(AccountCredential, Candidate)> {
        let strategy = settings
            .provider_strategies
            .get(pool)
            .or_else(|| settings.provider_strategies.get(provider.as_str()))
            .copied()
            .unwrap_or(settings.strategy);
        let mut candidates: Vec<_> = eligible
            .iter()
            .map(|(_, candidate)| candidate.clone())
            .collect();
        let pinned = session.and_then(|key| {
            self.affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(pool, key)
        });
        let serves = |candidates: &[Candidate], id: &str| {
            candidates.iter().any(|c| {
                c.id == id && (!c.credits_only || candidates.iter().all(|c| c.credits_only))
            })
        };
        let closing = settings.free_before_reset_seconds();
        // A live cache is worth more than five hours of quota: only the weekly
        // reset may move its conversation, as where five hours do not count.
        if cache_holder.is_some_and(|id| serves(&candidates, id)) {
            for candidate in &mut candidates {
                candidate.five_hour_reset = None;
            }
        }
        let pinned = cache_holder
            .filter(|id| {
                serves(&candidates, id)
                    && Scheduler::cache_holds(strategy, &candidates, id, now, closing)
            })
            .map(str::to_owned)
            .or_else(|| {
                pinned.filter(|id| {
                    serves(&candidates, id) && Scheduler::pin_holds(strategy, &candidates, id, now)
                })
            });
        let mut sorted = self
            .scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .order_with_rotation(
                pool,
                strategy,
                &candidates,
                now,
                advance_rotation && pinned.is_none(),
            );
        if let Some(index) = pinned.and_then(|id| sorted.iter().position(|c| *c == id)) {
            sorted[..=index].rotate_right(1);
        }
        let mut by_id: std::collections::HashMap<_, _> = eligible
            .into_iter()
            .map(|(account, candidate)| (account.id.clone(), (account, candidate)))
            .collect();
        sorted
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect()
    }

    /// The sources of an auto model that can serve `client` now, best first,
    /// each with its accounts. The source that answered this conversation last
    /// comes first, since its prompt cache holds it; then the configured order.
    /// Accounts left with paid credits only come after every subscription, and
    /// a source whose accounts all rest after a refusal comes last, the one
    /// back soonest first. The time is the first moment a source left out for
    /// its limits is back.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn auto_routes(
        &self,
        requested: &str,
        sources: &[String],
        session: Option<&str>,
        client: Option<&crate::clients::Client>,
        advance_rotation: bool,
    ) -> Result<(Vec<AutoRoute>, Option<time::OffsetDateTime>), String> {
        if self.config.read().await.disabled_models.contains(requested) {
            return Err("model is disabled".into());
        }
        let last = session.and_then(|key| {
            self.affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(requested, key)
        });
        let mut ordered: Vec<&String> = sources.iter().collect();
        ordered.sort_by_key(|id| last.as_deref() != Some(id.as_str()));
        let routes = self.accounts.routes().await;
        let mut ready = Vec::new();
        let mut paid = Vec::new();
        let mut resting = Vec::new();
        let mut back = None;
        let mut refused = None;
        for id in ordered {
            // Without its route, the id would be looked up in every pool.
            if !id.split_once('/').is_some_and(|(pool, _)| {
                SubscriptionProvider::parse(pool).is_some() || routes.contains(pool)
            }) {
                continue;
            }
            // Only the source the request goes to advances its rotation.
            let picked = self
                .select_pool(
                    id,
                    None,
                    session,
                    client,
                    None,
                    None,
                    false,
                    advance_rotation && ready.is_empty(),
                )
                .await;
            match picked {
                Ok((model, accounts, rests)) => {
                    let (credits, quota): (Vec<_>, Vec<_>) = accounts
                        .into_iter()
                        .partition(|(_, candidate)| candidate.credits_only && !rests);
                    for (accounts, list) in [
                        (quota, if rests { &mut resting } else { &mut ready }),
                        (credits, &mut paid),
                    ] {
                        if !accounts.is_empty() {
                            list.push(AutoRoute {
                                id: id.clone(),
                                model: model.clone(),
                                accounts: accounts.into_iter().map(|(a, _)| a).collect(),
                            });
                        }
                    }
                }
                // The first source back is the wait of the whole model; one
                // that names no wait only matters when none does.
                Err(message) => {
                    let at =
                        share_refusal_reset(&message).or_else(|| resting_refusal_until(&message));
                    if refused.is_none() || at.is_some_and(|at| back.is_none_or(|old| at < old)) {
                        refused = Some(message);
                        back = at;
                    }
                }
            }
        }
        resting.sort_by_key(|route| route.accounts[0].retry_at(&route.model));
        ready.extend(paid);
        ready.extend(resting);
        if ready.is_empty() {
            return Err(refused.unwrap_or_else(|| "no source of this model is connected".into()));
        }
        Ok((ready, back))
    }

    /// Socket reuse uses the same offered pool and client rules as a new request.
    pub(crate) async fn can_reuse_socket(
        &self,
        id: &str,
        provider: SubscriptionProvider,
        model: &str,
        session: Option<&str>,
        client: Option<&crate::clients::Client>,
    ) -> bool {
        let Ok((_, candidates, resting)) = self
            .select_pool(
                model,
                Some(provider.as_str()),
                session,
                client,
                None,
                None,
                false,
                false,
            )
            .await
        else {
            return false;
        };
        let Some((_, candidate)) = candidates.iter().find(|(account, _)| account.id == id) else {
            return false;
        };
        if resting && !candidates.first().is_some_and(|(first, _)| first.id == id) {
            return false;
        }
        !candidate.credits_only
            || candidates
                .iter()
                .all(|(_, candidate)| candidate.credits_only)
    }

    /// The client may not use this account: its access refuses it, or the
    /// other holders' shares leave it nothing there.
    pub async fn client_excludes(
        &self,
        client: Option<&crate::clients::Client>,
        account: &AccountCredential,
        model: &str,
    ) -> bool {
        if client.is_some_and(|c| !c.may_use(account)) {
            return true;
        }
        let release = self.config.read().await.settings.release();
        if let Some(c) = client {
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            if !self.borrow_open(c, account, model, now, release).await {
                return true;
            }
        }
        let snapshot = self.quotas.get(&account.id).await;
        self.clients
            .share_blocks_for(
                client,
                account,
                snapshot.as_ref(),
                time::OffsetDateTime::now_utc().unix_timestamp(),
                release,
                model,
            )
            .is_some()
    }

    /// Whether `client` may call `model` on `account` as far as borrowing
    /// goes: always on an account its access allows; on a borrowed one only
    /// for a model family whose week its home account holds back, while the
    /// home account's own week still leaves it room.
    async fn borrow_open(
        &self,
        client: &crate::clients::Client,
        account: &AccountCredential,
        model: &str,
        now: i64,
        release: crate::clients::Release,
    ) -> bool {
        let Some(home) = client.borrowed_home(account) else {
            return true;
        };
        let Some(family) = crate::subscriptions::cooldown::claude_family(model)
            .or_else(|| matches!(model, "fable" | "opus" | "sonnet").then_some(model))
        else {
            return false;
        };
        let Some(home) = self.accounts.get(home).await else {
            return false;
        };
        if !client.access.allows(&home) {
            return false;
        }
        let Some(quota) = self.quotas.get(&home.id).await else {
            return false;
        };
        if crate::clients::account_week_spent(&quota, now)
            || self
                .clients
                .share_blocks_for(Some(client), &home, Some(&quota), now, release, "")
                .is_some()
        {
            return false;
        }
        quota.family_week_spent(family, now)
            || self
                .clients
                .share_blocks_for(Some(client), &home, Some(&quota), now, release, model)
                .is_some()
    }
}

const RESTING: &str = "no available subscription for this model until ";

/// Every account that could serve the model waits out a limit its provider
/// reported; the message names the first moment one of them is free again.
fn resting_refusal(until: time::OffsetDateTime) -> String {
    format!(
        "{RESTING}{}; its accounts wait for an upstream limit to lift",
        crate::subscriptions::timestamp(until)
    )
}

/// The moment a [`resting_refusal`] names, so its response can say when to retry.
pub(crate) fn resting_refusal_until(message: &str) -> Option<time::OffsetDateTime> {
    let rest = message.strip_prefix(RESTING)?;
    crate::subscriptions::parse_timestamp(rest.split(';').next()?)
}

/// One source of an auto model: its configured id, the model its provider
/// knows, and the accounts to try.
pub(crate) struct AutoRoute {
    pub id: String,
    pub model: String,
    pub accounts: Vec<AccountCredential>,
}

const SHARE_UNTIL: &str = " is used up until ";

/// The first opening a share refusal names, so its response can say when to retry.
pub(crate) fn share_refusal_reset(message: &str) -> Option<time::OffsetDateTime> {
    let rest = message.strip_prefix(crate::clients::SHARE_USED_UP)?;
    let (_, until) = rest.split_once(SHARE_UNTIL)?;
    crate::subscriptions::parse_timestamp(until.split(';').next()?)
}

fn share_refusal(pool: &str, reset: i64) -> String {
    let until = time::OffsetDateTime::from_unix_timestamp(reset)
        .ok()
        .map(crate::subscriptions::timestamp)
        .unwrap_or_default();
    format!(
        "{} {pool}{SHARE_UNTIL}{until}; its overbooked share cap is reached or quota is reserved for other clients",
        crate::clients::SHARE_USED_UP
    )
}

struct Eligibility<'a> {
    state: &'a AppState,
    model: &'a str,
    client: Option<&'a crate::clients::Client>,
    settings: &'a crate::settings::Settings,
    now: time::OffsetDateTime,
}

enum Exclusion {
    Unavailable,
    ClientShare(i64),
}

impl Eligibility<'_> {
    async fn pool(
        &self,
        provider: SubscriptionProvider,
        route: Option<&str>,
        held_back: &mut Option<(String, i64)>,
    ) -> (Vec<(AccountCredential, Candidate)>, bool) {
        let accounts = self.state.accounts.accounts_for_pool(provider, route).await;
        let mut available = Vec::new();
        let mut resting = Vec::new();
        for account in accounts {
            if !self.offers(&account) {
                continue;
            }
            match self.evaluate(&account).await {
                Ok(candidate) => {
                    let pool = if account.resting_for(self.model, self.now) {
                        &mut resting
                    } else {
                        &mut available
                    };
                    pool.push((account, candidate));
                }
                Err(Exclusion::ClientShare(reset))
                    if held_back.as_ref().is_none_or(|(_, old)| reset < *old) =>
                {
                    *held_back = Some((account.pool().into(), reset));
                }
                _ => {}
            }
        }
        if available.is_empty() {
            resting.sort_by_key(|(account, _)| account.retry_at(self.model));
            (resting, true)
        } else {
            (available, false)
        }
    }

    /// The first moment an account of these pools that the client may use
    /// is free of the limits keeping it out, when every such account waits
    /// for a known moment. Accounts kept out for another reason (a reserve,
    /// a refused login, an unknown reset, the client's access) give no time.
    async fn limits_lift(
        &self,
        pools: &[(SubscriptionProvider, Option<String>)],
        config: &Config,
    ) -> Option<time::OffsetDateTime> {
        let mut first: Option<time::OffsetDateTime> = None;
        for (provider, route) in pools {
            let pool = route.as_deref().unwrap_or(provider.as_str());
            if config
                .disabled_models
                .contains(&format!("{pool}/{}", self.model))
            {
                continue;
            }
            for account in self
                .state
                .accounts
                .accounts_for_pool(*provider, route.as_deref())
                .await
            {
                if let Some(at) = self.lifted_at(&account).await
                    && at > self.now
                {
                    first = Some(first.map_or(at, |first| first.min(at)));
                }
            }
        }
        first
    }

    async fn lifted_at(&self, account: &AccountCredential) -> Option<time::OffsetDateTime> {
        if !account.enabled
            || !account.offers_model(self.model)
            || self.client.is_some_and(|c| !c.may_use(account))
            || !self.state.serves(&account.id, self.model, account.provider)
        {
            return None;
        }
        let now = self.now.unix_timestamp();
        if let Some(client) = self.client
            && !self
                .state
                .borrow_open(client, account, self.model, now, self.settings.release())
                .await
        {
            return None;
        }
        let mut lifted = account.limits_lift_at(self.model, self.now)?;
        let quota = self.state.quotas.for_account(account).await;
        if account.unmetered(self.model) {
            return Some(lifted);
        }
        let use_snapshot_exhaustion = account.provider != SubscriptionProvider::Codex
            || account.quota.last_observation_at.is_none();
        if let Some(quota) = &quota
            && use_snapshot_exhaustion
            && quota.window_exhausted(self.now)
            && !quota.usable_credits()
        {
            lifted = lifted.max(quota.exhausted_until(self.now)?);
        }
        if self.state.reserve_excludes_with(
            account,
            quota.as_ref(),
            self.now,
            self.settings.free_before_reset_seconds(),
        ) {
            return None;
        }
        Some(lifted)
    }

    fn offers(&self, account: &AccountCredential) -> bool {
        account.serves_at(self.model, self.now)
            && (matches!(account.status_for(self.model, self.now), "ready" | "error")
                || account.resting_for(self.model, self.now))
    }

    async fn evaluate(&self, account: &AccountCredential) -> Result<Candidate, Exclusion> {
        use Exclusion::*;
        if self.client.is_some_and(|c| !c.may_use(account))
            || !self.state.serves(&account.id, self.model, account.provider)
        {
            return Err(Unavailable);
        }
        let now = self.now.unix_timestamp();
        let release = self.settings.release();
        if let Some(client) = self.client
            && !self
                .state
                .borrow_open(client, account, self.model, now, release)
                .await
        {
            return Err(Unavailable);
        }
        let quota = self.state.quotas.for_account(account).await;
        // An unmetered model spends no window, reserve or client share.
        if account.unmetered(self.model) {
            return Ok(self.rank(account, quota.as_ref()));
        }
        // Observed Codex windows use the exhaustion checked in `offers`.
        // A successful response can report zero before credits are known.
        let use_snapshot_exhaustion = account.provider != SubscriptionProvider::Codex
            || account.quota.last_observation_at.is_none();
        if use_snapshot_exhaustion
            && quota
                .as_ref()
                .is_some_and(|q| q.window_exhausted(self.now) && !q.usable_credits())
            || self.state.reserve_excludes_with(
                account,
                quota.as_ref(),
                self.now,
                self.settings.free_before_reset_seconds(),
            )
        {
            return Err(Unavailable);
        }
        if let Some(reset) = self.state.clients.share_blocks_for(
            self.client,
            account,
            quota.as_ref(),
            now,
            release,
            self.model,
        ) {
            return Err(ClientShare(reset));
        }
        Ok(self.rank(account, quota.as_ref()))
    }

    fn rank(
        &self,
        account: &AccountCredential,
        quota: Option<&crate::subscriptions::QuotaSnapshot>,
    ) -> Candidate {
        let now = self.now.unix_timestamp();
        let credit_end = crate::api_credits::expiry(account, quota);
        let configured_order = self
            .settings
            .account_order
            .get(account.pool())
            .or_else(|| self.settings.account_order.get(account.provider.as_str()));
        let preferred = self.settings.keep_fable
            && account.provider == SubscriptionProvider::Claude
            && crate::subscriptions::cooldown::claude_family(self.model) != Some("fable")
            && quota.is_some_and(|q| {
                q.family_week_spent("fable", now)
                    || self
                        .state
                        .clients
                        .share_blocks_for(
                            self.client,
                            account,
                            Some(q),
                            now,
                            self.settings.release(),
                            "fable",
                        )
                        .is_some()
            });
        // No five-hour window paces an API key: its last day goes first.
        let ending = credit_end
            .is_some_and(|end| end > now && end - now <= crate::api_credits::LAST_STRETCH);
        Candidate {
            id: account.id.clone(),
            remaining_percent: quota.and_then(|q| {
                q.weekly_remaining_percent()
                    .or_else(|| q.remaining_percent())
            }),
            lowest_percent: quota.and_then(|q| q.remaining_percent()),
            weekly_reset: quota
                .and_then(|q| q.weekly_reset())
                .and_then(crate::subscriptions::parse_timestamp)
                .map(|t| t.unix_timestamp())
                .or(credit_end),
            five_hour_reset: quota
                .filter(|_| {
                    self.settings
                        .counts_five_hour(account.pool(), account.provider)
                })
                .and_then(|q| q.five_hour_reset())
                .map(|t| t.unix_timestamp()),
            credits_only: quota.is_some_and(|q| q.credits_only(self.now)),
            rank: configured_order.and_then(|ids| ids.iter().position(|id| id == &account.id)),
            preferred: preferred || ending,
        }
    }
}
