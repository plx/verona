//! A resumed session tries a provider again before a cooldown ends, rather
//! than have none (#1458).
//!
//! A person who resumes a session after a network failure may just have fixed
//! the network. If cooldowns leave a role of that session without a provider,
//! the session calls the one whose cooldown ends first. If that provider fails
//! too, the session waits as after any failure.

use verona_model::refs::Timestamp;
use verona_roles::resolve::{Resolution, ResolveError, Resolver, ResolverInput};
use verona_types::RoleId;

use super::{HealthFailure, ProviderCooldown, RemainingProviders, RoleProviders};

/// When the session was resumed. `None` for a new session, and once a call
/// before the end of a cooldown has failed.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Resumed(Option<Timestamp>);

impl Resumed {
    pub(super) const fn at(now: Timestamp) -> Self {
        Self(Some(now))
    }

    /// Whether a network failure before the resume started `outage`.
    fn follows(self, outage: &ProviderCooldown) -> bool {
        outage.cause == HealthFailure::Network
            && self.0.is_some_and(|resumed| outage.observed_at < resumed)
    }
}

impl RoleProviders {
    /// Whether the session may call the provider at `now`, before `outage`
    /// ends. Only Verona asked for the wait after a network failure, because
    /// [`ProviderError::retry_after`] never has one for it. The wait
    /// after another failure can overlap this one, and is kept.
    ///
    /// [`ProviderError::retry_after`]: verona_provider::error::ProviderError::retry_after
    pub(super) fn may_cut(&self, outage: &ProviderCooldown, now: Timestamp) -> bool {
        let provider = self.providers.get(&outage.provider);
        self.resumed.follows(outage) && provider.is_some_and(|(_, health)| !health.must_wait(now))
    }

    /// Keeps each cooldown in full from now on, because a call before the end
    /// of one failed.
    pub(crate) fn keep_cooldowns(&mut self) {
        self.resumed = Resumed::default();
    }
}

impl RemainingProviders<'_> {
    /// Resolves `role` again after `error`, with the providers whose cooldowns
    /// a resumed session may cut short. The cooldown that ends first goes
    /// first, until the role has a provider. `None` if it gets none this way
    /// either. Then `error` still says why.
    pub(super) fn cut_short(
        mut self,
        input: &ResolverInput,
        role: &RoleId,
        now: Timestamp,
        error: &ResolveError,
    ) -> Option<Resolution> {
        let mut waits: Vec<_> = self
            .unhealthy
            .iter()
            .filter(|(_, outage)| self.registry.may_cut(outage, now))
            .map(|(id, outage)| (outage.retry_at, id.clone()))
            .collect();
        waits.sort_unstable();
        // If several end at the same time, the role's own order decides.
        for together in waits.chunk_by(|(one, _), (other, _)| one == other) {
            for (_, id) in together {
                self.unhealthy.remove(id);
            }
            if let Ok(choice) = Resolver::new(input, &self, self.registry).resolve(role) {
                return Some(choice.after(error));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use verona_catalog::model::Catalog;
    use verona_model::id::{IdGen, Seq, SequentialIdGen};
    use verona_provider::adapter::Credentials;
    use verona_testkit::scripted::{Script, ScriptedProvider};
    use verona_types::ProviderId;

    use super::*;
    use crate::controls::SessionSettings;
    use crate::roles::HealthChange;

    /// When the session was resumed, and the time of the resolution.
    const RESUMED: i64 = 50_000;
    const NOW: i64 = 60_000;

    fn settings() -> SessionSettings {
        let mut settings = SessionSettings::default();
        // The names are not in alphabetical order. `other` has no model.
        settings.ambient = toml::toml! {
            [roles.main]
            [providers.priority]
            global = ["one", "two", "three", "other"]
            [providers.one.roles.main]
            model = "alpha"
            [providers.two.roles.main]
            model = "beta"
            [providers.three.roles.main]
            model = "gamma"
        };
        settings
    }

    /// The providers that are cooling down, and since when and until when.
    type Waits<'a> = &'a [(&'a str, HealthFailure, i64, i64)];

    /// A resumed session's providers. Those without a cooldown have no key.
    fn resumed(waits: Waits<'_>) -> RoleProviders {
        let ids = SequentialIdGen::new();
        let mut providers = RoleProviders::new(Catalog::default());
        for (name, ..) in waits {
            let adapter = Arc::new(ScriptedProvider::new(Script::new()));
            providers.register(*name, adapter, Credentials::None);
        }
        for (name, cause, began, ends) in waits {
            providers.observe_health(&HealthChange::CoolingDown(ProviderCooldown {
                provider: ProviderId::from(*name),
                registration: None,
                session: ids.next_id(),
                invocation: ids.next_id(),
                cause: *cause,
                observed_through: Seq::new(5),
                observed_at: Timestamp::from_millis(*began),
                retry_at: Timestamp::from_millis(*ends),
            }));
        }
        providers.resumed = Resumed::at(Timestamp::from_millis(RESUMED));
        providers
    }

    /// The providers that `main` can have now, the first one first.
    fn served_by(providers: &RoleProviders) -> Vec<String> {
        let now = Timestamp::from_millis(NOW);
        providers
            .candidates_at(&settings(), &"main".into(), now)
            .map_or_else(
                |_| Vec::new(),
                |found| {
                    std::iter::once(found.primary)
                        .chain(found.fallbacks)
                        .map(|choice| choice.provider.to_string())
                        .collect()
                },
            )
    }

    #[test]
    fn the_network_failure_whose_cooldown_ends_first_is_cut_short() {
        use HealthFailure::{Network, Overloaded};
        let cases: [(Waits<'_>, &[&str]); 6] = [
            (
                &[
                    ("one", Network, 10_000, 90_000),
                    ("two", Network, 40_000, 70_000),
                    ("three", Network, 30_000, 80_000),
                ],
                &["two"],
            ),
            // The role's order decides between two that end together.
            (
                &[
                    ("one", Network, 30_000, 80_000),
                    ("two", Network, 20_000, 70_000),
                    ("three", Network, 10_000, 70_000),
                ],
                &["two"],
            ),
            // `other` has no model for the role.
            (
                &[
                    ("other", Network, 10_000, 70_000),
                    ("three", Network, 20_000, 80_000),
                ],
                &["three"],
            ),
            // The wait of an overloaded provider is kept, even if it ends first.
            (
                &[
                    ("one", Overloaded, 10_000, 70_000),
                    ("two", Network, 20_000, 80_000),
                ],
                &["two"],
            ),
            // A provider that works goes first, and is the only one: `three`
            // failed before, but its cooldown is over.
            (
                &[
                    ("one", Network, 40_000, 70_000),
                    ("three", Network, 10_000, 55_000),
                ],
                &["three"],
            ),
            // These failed at the time of the resume and after it.
            (
                &[
                    ("one", Network, RESUMED, 80_000),
                    ("two", Network, 55_000, 85_000),
                ],
                &[],
            ),
        ];
        for (waits, expected) in cases {
            assert_eq!(served_by(&resumed(waits)), expected, "{waits:?}");
        }
    }

    #[test]
    fn a_wait_after_any_other_failure_is_kept_in_full() {
        use HealthFailure::{AccountQuota, Network, Overloaded, RateLimited, Server};
        for cause in [RateLimited, AccountQuota, Overloaded, Network, Server] {
            // With a change here, add the new cause above.
            let cut = match cause {
                Network => true,
                RateLimited | AccountQuota | Overloaded | Server => false,
            };
            let served = served_by(&resumed(&[("one", cause, 40_000, 70_000)]));
            assert_eq!(!served.is_empty(), cut, "{cause:?}");
        }
    }

    #[test]
    fn a_network_failure_does_not_shorten_a_wait_that_the_provider_asked_for() {
        use HealthFailure::{Network, RateLimited};
        // Another session's request was on its way when the provider asked for
        // the wait. Its failure starts a cooldown that ends later.
        for (asked, expected) in [(75_000, &[][..]), (NOW, &["one"])] {
            let limited = ("one", RateLimited, 10_000, asked);
            let failed = ("one", Network, 40_000, 80_000);
            assert_eq!(served_by(&resumed(&[limited, failed])), expected);
        }
    }

    #[test]
    fn a_session_that_was_not_resumed_or_failed_again_waits() {
        let waits: Waits<'_> = &[("one", HealthFailure::Network, 40_000, 70_000)];
        let mut providers = resumed(waits);
        assert_eq!(served_by(&providers), ["one"]);
        providers.keep_cooldowns();
        assert_eq!(served_by(&providers), [""; 0]);
    }
}
