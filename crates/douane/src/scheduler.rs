//! Account selection within one provider. Unknown quotas never become invented limits.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    RoundRobin,
    FillFirst,
    ResetFirst,
    /// The order chosen in `account_order`; the next account serves only
    /// when the one before is unavailable.
    Manual,
    #[default]
    Smart,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub id: String,
    pub remaining_percent: Option<f64>,
    /// The least left in any window, the five-hour one included.
    pub lowest_percent: Option<f64>,
    pub weekly_reset: Option<i64>,
    /// The running five-hour window's reset, on the providers that count it.
    pub five_hour_reset: Option<i64>,
    /// Subscription windows are empty but the provider bills usage credits.
    pub credits_only: bool,
    /// Place in the pool's chosen order (`Strategy::Manual`); unlisted accounts follow.
    pub rank: Option<usize>,
    /// Goes before the others whatever the strategy: `keep_fable` sends other
    /// models to the accounts whose Fable week is used up, and an API key
    /// spends its last day of credits.
    pub preferred: bool,
}

#[derive(Default)]
pub struct Scheduler {
    positions: HashMap<String, usize>,
    credits: HashMap<(String, String), f64>,
}

/// Less than this left on an account about to reset does not pay for writing
/// the running conversations again.
const WORTH_MOVING_PERCENT: f64 = 5.0;

fn reset_rank(account: &Candidate, now: i64) -> i64 {
    account
        .weekly_reset
        .filter(|t| *t > now)
        .unwrap_or(i64::MAX)
}

/// The reset `reset-first` and `smart` look at: the weekly one, or the running
/// five-hour window's where that is counted and comes first.
fn next_reset(account: &Candidate, now: i64) -> Option<i64> {
    [account.weekly_reset, account.five_hour_reset]
        .into_iter()
        .flatten()
        .filter(|t| *t > now)
        .min()
}

impl Scheduler {
    /// Reset-first spends the nearest reset before any other account: a
    /// conversation pinned elsewhere, by an earlier strategy or a failover,
    /// returns to it as soon as it is eligible, and only an equal reset keeps
    /// the pin. The chosen order does the same for its first account. Every
    /// other strategy keeps a pin while its account is eligible, unless a
    /// preferred account is waiting and the pinned one is not preferred.
    pub fn pin_holds(strategy: Strategy, candidates: &[Candidate], pinned: &str, now: i64) -> bool {
        // Which accounts lead never depends on scheduler state.
        let order = Self::default().order("", strategy, candidates, now);
        let Some(top) = order.first() else {
            return true;
        };
        if top == pinned {
            return true;
        }
        let find = |id: &str| candidates.iter().find(|c| c.id == id);
        if find(top).is_some_and(|c| c.preferred && !c.credits_only)
            && find(pinned).is_some_and(|c| !c.preferred)
        {
            return false;
        }
        if !matches!(strategy, Strategy::ResetFirst | Strategy::Manual) {
            return true;
        }
        order.iter().any(|id| id == pinned)
            && match (find(top), find(pinned)) {
                (Some(top), Some(pinned)) => {
                    strategy == Strategy::ResetFirst
                        && !top.credits_only
                        && !pinned.credits_only
                        && next_reset(top, now) == next_reset(pinned, now)
                }
                _ => false,
            }
    }

    /// Whether a conversation stays with the account that holds its prompt
    /// cache: elsewhere its whole context is written again. Only a leading
    /// account that resets within `closing` seconds is worth that, for what it
    /// would otherwise lose, and only under the strategies that take running
    /// conversations back. Five hours never are: the caller leaves
    /// `five_hour_reset` out.
    pub fn cache_holds(
        strategy: Strategy,
        candidates: &[Candidate],
        holder: &str,
        now: i64,
        closing: i64,
    ) -> bool {
        if !matches!(strategy, Strategy::ResetFirst | Strategy::Manual) {
            return true;
        }
        let order = Self::default().order("", strategy, candidates, now);
        let find = |id: &str| candidates.iter().find(|c| c.id == id);
        let Some(top) = order.first().and_then(|id| find(id)) else {
            return true;
        };
        let reset = reset_rank(top, now);
        reset > now.saturating_add(closing)
            || top
                .lowest_percent
                .is_some_and(|left| left < WORTH_MOVING_PERCENT)
            || find(holder).is_some_and(|holder| reset_rank(holder, now) <= reset)
    }

    pub fn order(
        &mut self,
        provider: &str,
        strategy: Strategy,
        candidates: &[Candidate],
        now: i64,
    ) -> Vec<String> {
        self.order_with_rotation(provider, strategy, candidates, now, true)
    }

    /// A pinned session and a socket check may inspect the next turn without taking it.
    pub(crate) fn order_with_rotation(
        &mut self,
        provider: &str,
        strategy: Strategy,
        candidates: &[Candidate],
        now: i64,
        advance: bool,
    ) -> Vec<String> {
        // Usage credits cost money: they serve only after every account with
        // subscription quota, in a stable order that drains one balance first.
        let mut paid: Vec<&Candidate> = candidates.iter().filter(|a| a.credits_only).collect();
        paid.sort_by(|a, b| a.id.cmp(&b.id));
        let mut available: Vec<&Candidate> =
            candidates.iter().filter(|a| !a.credits_only).collect();
        available.sort_by(|a, b| a.id.cmp(&b.id));
        let paid = paid.into_iter().map(|a| a.id.clone());
        if available.is_empty() {
            return paid.collect();
        }
        match strategy {
            Strategy::FillFirst => {}
            Strategy::RoundRobin => {
                let cursor = self.positions.get(provider).copied().unwrap_or_default();
                let offset = cursor % available.len();
                available.rotate_left(offset);
                if advance {
                    self.positions
                        .insert(provider.to_owned(), cursor.wrapping_add(1));
                }
            }
            Strategy::ResetFirst => {
                available.sort_by_key(|a| next_reset(a, now).unwrap_or(i64::MAX))
            }
            Strategy::Manual => available.sort_by_key(|a| a.rank.unwrap_or(usize::MAX)),
            Strategy::Smart => {
                // The nearest reset owns 90% of new assignments during its last
                // 48 hours, including its final allowance. Outside that window,
                // use quota/time weighting with 20% equal rotation.
                let draining = available
                    .iter()
                    .filter_map(|a| {
                        next_reset(a, now)
                            .filter(|t| t.saturating_sub(now) < 48 * 3600)
                            .map(|reset| (reset, a.id.as_str()))
                    })
                    .min()
                    .map(|(_, id)| id);
                let raw: Vec<f64> = available
                    .iter()
                    .map(|a| {
                        let hours = next_reset(a, now)
                            .map(|t| ((t - now) as f64 / 3600.0).max(1.0))
                            .unwrap_or(168.0);
                        a.remaining_percent.unwrap_or(50.0).clamp(1.0, 100.0) / hours
                    })
                    .collect();
                let total: f64 = raw.iter().sum();
                let floor = 0.2 / available.len() as f64;
                let mut scores = HashMap::new();
                if advance {
                    self.credits.retain(|(p, id), _| {
                        p != provider || available.iter().any(|a| a.id == *id)
                    });
                }
                for (account, weight) in available.iter().zip(raw) {
                    let key = (provider.to_owned(), account.id.clone());
                    let mut credit = self.credits.get(&key).copied().unwrap_or_default();
                    credit += match draining {
                        Some(_) if available.len() == 1 => 1.0,
                        Some(id) if id == account.id => 0.9,
                        Some(_) => 0.1 / (available.len() - 1) as f64,
                        None => 0.8 * weight / total + floor,
                    };
                    if advance {
                        self.credits.insert(key, credit);
                    }
                    scores.insert(account.id.clone(), credit);
                }
                available.sort_by(|a, b| {
                    scores[&b.id]
                        .total_cmp(&scores[&a.id])
                        .then_with(|| a.id.cmp(&b.id))
                });
            }
        }
        available.sort_by_key(|a| !a.preferred);
        if advance && strategy == Strategy::Smart {
            if let Some(credit) = self
                .credits
                .get_mut(&(provider.to_owned(), available[0].id.clone()))
            {
                *credit -= 1.0;
            }
        }
        available
            .into_iter()
            .map(|a| a.id.clone())
            .chain(paid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn account(id: &str, remaining: Option<f64>, reset: Option<i64>) -> Candidate {
        Candidate {
            id: id.into(),
            remaining_percent: remaining,
            lowest_percent: remaining,
            weekly_reset: reset,
            five_hour_reset: None,
            credits_only: false,
            rank: None,
            preferred: false,
        }
    }
    fn paid(id: &str, reset: Option<i64>) -> Candidate {
        Candidate {
            credits_only: true,
            ..account(id, Some(0.0), reset)
        }
    }
    #[test]
    fn the_chosen_order_leads_and_takes_conversations_back() {
        let ranked = |id: &str, rank| Candidate {
            rank,
            ..account(id, Some(50.0), Some(900))
        };
        let a = vec![
            ranked("a", None),
            ranked("b", Some(1)),
            ranked("c", Some(0)),
        ];
        assert_eq!(
            Scheduler::default().order("claude", Strategy::Manual, &a, 0),
            vec!["c", "b", "a"]
        );
        assert!(Scheduler::pin_holds(Strategy::Manual, &a, "c", 0));
        assert!(!Scheduler::pin_holds(Strategy::Manual, &a, "b", 0));
    }
    #[test]
    fn a_cache_is_left_only_for_quota_a_reset_would_lose() {
        let holds = |strategy, leader| {
            let holder = account("holder", Some(50.0), Some(900));
            Scheduler::cache_holds(strategy, &[holder, leader], "holder", 0, 100)
        };
        let closing = || account("leader", Some(50.0), Some(90));
        assert!(!holds(Strategy::ResetFirst, closing()));
        assert!(holds(
            Strategy::ResetFirst,
            account("leader", Some(50.0), Some(110))
        ));
        let resting = Candidate {
            lowest_percent: Some(1.0),
            ..closing()
        };
        assert!(
            holds(Strategy::ResetFirst, resting),
            "its five hours are spent"
        );
        for strategy in [Strategy::Smart, Strategy::FillFirst, Strategy::RoundRobin] {
            assert!(holds(strategy, closing()), "{strategy:?}");
        }
    }
    #[test]
    fn preferred_accounts_lead_every_strategy_and_release_other_pins() {
        let a = vec![
            account("a", Some(90.0), Some(300)),
            Candidate {
                preferred: true,
                ..account("b", Some(40.0), Some(900))
            },
            Candidate {
                preferred: true,
                ..account("c", Some(40.0), Some(600))
            },
        ];
        for strategy in [
            Strategy::RoundRobin,
            Strategy::FillFirst,
            Strategy::ResetFirst,
            Strategy::Manual,
            Strategy::Smart,
        ] {
            let order = Scheduler::default().order("claude", strategy, &a, 0);
            assert_eq!(order[2], "a", "{strategy:?}");
            assert!(!Scheduler::pin_holds(strategy, &a, "a", 0), "{strategy:?}");
        }
        assert_eq!(
            Scheduler::default().order("claude", Strategy::ResetFirst, &a, 0),
            vec!["c", "b", "a"]
        );
        // A pin between two preferred accounts follows the strategy's own rule.
        assert!(Scheduler::pin_holds(Strategy::FillFirst, &a, "c", 0));
        assert!(!Scheduler::pin_holds(Strategy::ResetFirst, &a, "b", 0));
    }
    #[test]
    fn rotation_and_fill_first_are_distinct() {
        let mut s = Scheduler::default();
        let a = vec![account("a", None, None), account("b", None, None)];
        assert_eq!(
            s.order("claude", Strategy::RoundRobin, &a, 0),
            vec!["a", "b"]
        );
        assert_eq!(
            s.order("claude", Strategy::RoundRobin, &a, 0),
            vec!["b", "a"]
        );
        assert_eq!(
            s.order("claude", Strategy::FillFirst, &a, 0),
            vec!["a", "b"]
        );
    }
    #[test]
    fn reset_first_orders_eligible_accounts_by_weekly_expiry() {
        let a = vec![
            account("later", Some(90.0), Some(900)),
            account("soon", Some(30.0), Some(300)),
        ];
        assert_eq!(
            Scheduler::default().order("claude", Strategy::ResetFirst, &a, 0),
            vec!["soon", "later"]
        );
    }
    #[test]
    fn reset_first_returns_pins_to_the_nearest_reset() {
        let a = vec![
            account("later", Some(90.0), Some(900)),
            account("soon", Some(30.0), Some(300)),
            account("tied", Some(50.0), Some(300)),
        ];
        let holds = |strategy, pinned| Scheduler::pin_holds(strategy, &a, pinned, 0);
        assert!(holds(Strategy::ResetFirst, "soon"));
        assert!(
            holds(Strategy::ResetFirst, "tied"),
            "an equal reset keeps the cache"
        );
        assert!(!holds(Strategy::ResetFirst, "later"));
        assert!(!holds(Strategy::ResetFirst, "empty"));
        for strategy in [Strategy::FillFirst, Strategy::RoundRobin, Strategy::Smart] {
            assert!(holds(strategy, "later"), "{strategy:?}");
        }
        // Once the top account is unavailable, the failover pin holds.
        let rest = &a[..1];
        assert!(Scheduler::pin_holds(Strategy::ResetFirst, rest, "later", 0));
        // The quota account outranks a pin that would spend usage credits.
        let b = vec![
            paid("credits", Some(100)),
            account("quota", Some(5.0), Some(900)),
        ];
        assert!(!Scheduler::pin_holds(
            Strategy::ResetFirst,
            &b,
            "credits",
            0
        ));
    }
    #[test]
    fn a_counted_five_hour_reset_leads_the_strategies_that_follow_resets() {
        let five = |id: &str, five_hour_reset, weekly| Candidate {
            five_hour_reset,
            ..account(id, Some(50.0), Some(weekly))
        };
        let hour = 3600;
        let a = vec![
            five("week-soon", Some(4 * hour), 60 * hour),
            five("hours-soon", Some(hour), 150 * hour),
            five("not-started", None, 70 * hour),
            five("week-ends", Some(3 * hour), 2 * hour),
            five("already-reset", Some(-hour), 160 * hour),
        ];
        assert_eq!(
            Scheduler::default().order("claude", Strategy::ResetFirst, &a, 0),
            [
                "hours-soon",
                "week-ends",
                "week-soon",
                "not-started",
                "already-reset"
            ]
        );
        assert!(!Scheduler::pin_holds(
            Strategy::ResetFirst,
            &a,
            "week-soon",
            0
        ));
        let mut s = Scheduler::default();
        let led = (0..100)
            .filter(|_| s.order("claude", Strategy::Smart, &a, 0)[0] == "hours-soon")
            .count();
        assert_eq!(led, 90);
        for strategy in [Strategy::FillFirst, Strategy::RoundRobin] {
            assert_eq!(
                Scheduler::default().order("claude", strategy, &a, 0)[0],
                "already-reset",
                "{strategy:?}"
            );
        }
    }
    #[test]
    fn smart_consumes_every_account_and_favors_the_next_reset() {
        let mut s = Scheduler::default();
        let a = vec![
            account("soon", Some(100.0), Some(86400)),
            account("later", Some(100.0), Some(6 * 86400)),
        ];
        let count = (0..100)
            .filter(|_| s.order("claude", Strategy::Smart, &a, 0)[0] == "soon")
            .count();
        assert_eq!(count, 90, "next reset must receive 90/100 assignments");
    }
    #[test]
    fn smart_drains_the_last_percent_before_an_imminent_reset() {
        let mut s = Scheduler::default();
        let a = vec![
            account("soon", Some(1.0), Some(86400)),
            account("later", Some(100.0), Some(6 * 86400)),
        ];
        let later = (0..100)
            .filter(|_| s.order("claude", Strategy::Smart, &a, 0)[0] == "later")
            .count();
        assert_eq!(later, 10, "the final percent must keep its 90% priority");
    }
    #[test]
    fn smart_favors_the_next_eligible_reset() {
        let mut s = Scheduler::default();
        let a = vec![
            account("second", Some(2.0), Some(86400)),
            account("later", Some(100.0), Some(6 * 86400)),
        ];
        let mut second = 0;
        for _ in 0..100 {
            let order = s.order("claude", Strategy::Smart, &a, 0);
            second += usize::from(order[0] == "second");
        }
        assert_eq!(second, 90);
    }
    #[test]
    fn smart_selects_the_earliest_of_several_imminent_resets() {
        let mut s = Scheduler::default();
        let a = vec![
            account("first", Some(2.0), Some(3600)),
            account("second", Some(100.0), Some(86400)),
            account("later", Some(100.0), Some(6 * 86400)),
        ];
        let mut counts = HashMap::new();
        for _ in 0..1000 {
            *counts
                .entry(s.order("claude", Strategy::Smart, &a, 0)[0].clone())
                .or_insert(0) += 1;
        }
        assert_eq!(counts["first"], 900);
        assert!(counts["second"] > 0 && counts["later"] > 0);
    }
    #[test]
    fn smart_enters_the_drain_window_as_time_advances() {
        let mut s = Scheduler::default();
        let a = vec![
            account("soon", Some(2.0), Some(3 * 86400)),
            account("later", Some(100.0), Some(6 * 86400)),
        ];
        let before = (0..100)
            .filter(|_| s.order("claude", Strategy::Smart, &a, 0)[0] == "soon")
            .count();
        let after = (0..100)
            .filter(|_| s.order("claude", Strategy::Smart, &a, 86401)[0] == "soon")
            .count();
        assert!(before < 20);
        assert!((89..=91).contains(&after));
    }
    #[test]
    fn unknown_quotas_rotate_without_fabricating_exhaustion() {
        let mut s = Scheduler::default();
        let a = vec![account("a", None, None), account("b", None, None)];
        let count = (0..100)
            .filter(|_| s.order("codex", Strategy::Smart, &a, 0)[0] == "a")
            .count();
        assert_eq!(count, 50);
    }
    #[test]
    fn expired_zero_quota_can_be_retried_after_reset() {
        let a = vec![account("a", Some(0.0), Some(10))];
        assert_eq!(
            Scheduler::default().order("codex", Strategy::Smart, &a, 11),
            vec!["a"]
        );
    }
    #[test]
    fn usage_credits_serve_only_after_subscription_quota() {
        for strategy in [
            Strategy::RoundRobin,
            Strategy::FillFirst,
            Strategy::ResetFirst,
            Strategy::Smart,
        ] {
            let mut s = Scheduler::default();
            let a = vec![
                paid("credits-b", Some(3600)),
                account("quota", Some(5.0), Some(6 * 86400)),
                paid("credits-a", Some(3600)),
            ];
            for _ in 0..10 {
                assert_eq!(
                    s.order("codex", strategy, &a, 0),
                    vec!["quota", "credits-a", "credits-b"],
                    "{strategy:?}"
                );
            }
            let only_paid = vec![paid("credits", Some(3600))];
            assert_eq!(s.order("codex", strategy, &only_paid, 0), vec!["credits"]);
        }
    }
}
