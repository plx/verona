//! Why no provider can serve a role, in the words that a person reads (#1337).
//!
//! The host says why it could not register a provider. The command line and
//! the clients of an engine then get the same reasons for the same failure.

use std::collections::BTreeSet;
use std::fmt;

use verona_roles::resolve::{ResolveError, Resolver, ResolverInput, SkipReason, Trace, TraceStep};
use verona_types::error::ErrorChain;
use verona_types::escape::Escaped;
use verona_types::{ProviderId, RoleId};

use super::{RoleError, RoleProviders, resolver_input};
use crate::session::Session;

/// Each provider that was tried for a role, or for a role it falls back to,
/// with the reason it was skipped. `Display` gives all of them on one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unserved {
    role: RoleId,
    /// Each provider with the role it was tried for, in the order tried.
    skipped: Vec<(RoleId, ProviderId, SkipReason)>,
}

impl Unserved {
    /// Whether no provider was tried, because the priority order is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skipped.is_empty()
    }

    /// Each provider with the reason, in the order that they were tried.
    pub fn reasons(&self) -> impl Iterator<Item = (&ProviderId, &SkipReason)> {
        let skipped = self.skipped.iter();
        skipped.map(|(_, provider, reason)| (provider, reason))
    }
}

impl fmt::Display for Unserved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reasons: Vec<_> = self
            .skipped
            .iter()
            .map(|(role, provider, reason)| {
                if *role == self.role {
                    format!("{provider}: {reason}")
                } else {
                    format!("{provider} for role `{role}`: {reason}")
                }
            })
            .collect();
        write!(
            f,
            "no provider can serve role `{}` or its fallbacks: {}",
            Escaped::line(&self.role),
            Escaped::line(reasons.join("; "))
        )
    }
}

impl RoleProviders {
    /// Says why each provider was skipped when nothing could serve `role`.
    /// `trace` records that resolution of `input`.
    #[must_use]
    pub fn unserved(&self, input: &ResolverInput, role: &RoleId, trace: &Trace) -> Unserved {
        let mut skipped: Vec<(RoleId, ProviderId, SkipReason)> = Vec::new();
        for step in trace.steps() {
            // A policy that ruled out the preferred model is why its
            // substitute was tried, so its reason comes first.
            let (TraceStep::Skip {
                role: tried,
                provider,
                reason,
            }
            | TraceStep::Substitute {
                role: tried,
                provider,
                reason,
                ..
            }) = step
            else {
                continue;
            };
            let reason = self
                .skip_with_credentials(input, role, tried, provider)
                .unwrap_or_else(|| reason.clone());
            // A role and its fallback often share a reason, such as a missing
            // key, so give it once.
            if !skipped
                .iter()
                .any(|(_, p, seen)| p == provider && *seen == reason)
            {
                skipped.push((tried.clone(), provider.clone(), reason));
            }
        }
        Unserved {
            role: role.clone(),
            skipped,
        }
    }

    /// Why an unavailable `provider` would be skipped for `tried`, which is
    /// `requested` or one of its fallbacks, even if it were available.
    ///
    /// The resolver checks availability first, so a missing key hides a
    /// missing preference or an unsuitable model, which a key would not fix.
    fn skip_with_credentials(
        &self,
        input: &ResolverInput,
        requested: &RoleId,
        tried: &RoleId,
        provider: &ProviderId,
    ) -> Option<SkipReason> {
        self.unavailable(provider)?;
        let only = BTreeSet::from([provider.clone()]);
        let outcome = Resolver::new(input, &only, self).resolve(requested);
        let trace = match &outcome {
            Ok(choice) => &choice.trace,
            Err(error) => error.trace(),
        };
        trace
            .skipped()
            .find(|&(role, skipped, _)| role == tried && skipped == provider)
            .map(|(_, _, reason)| reason.clone())
    }

    /// `reason` as a client gets it. If the host gave it for `provider`, it can
    /// hold the path of a key file or of a helper.
    fn for_client(&self, provider: &ProviderId, reason: &SkipReason) -> SkipReason {
        match (reason, self.unavailable.get(provider)) {
            (SkipReason::Unavailable { detail }, Some(why)) if *detail == why.reason => {
                SkipReason::Unavailable {
                    detail: why.client.clone(),
                }
            }
            _ => reason.clone(),
        }
    }

    /// Why each provider was skipped, if `error`, which a turn or a command of
    /// `session` met, says that none can serve a role. The reasons are whole, so
    /// one can hold the path of a key file or of a helper.
    pub(crate) fn why_unserved(&self, session: &Session, error: &RoleError) -> Option<Unserved> {
        let RoleError::Resolve(ResolveError::Unresolved { role, trace }) = error else {
            return None;
        };
        // The resolution that failed read these settings, so they load. If they
        // ever do not, `error` still says what failed.
        let settings = session.settings().ok()?;
        let input = resolver_input(&settings).ok()?;
        let unserved = self.unserved(&input, role, trace);
        (!unserved.is_empty()).then_some(unserved)
    }

    /// The message of `error`, which a turn or a command of `session` met, for
    /// a client. It gives the reason for each provider without paths, and the
    /// host's [advice](Self::advise_unavailable) if one of them is unavailable.
    pub(crate) fn describe(&self, session: &Session, error: &RoleError) -> String {
        let (message, unavailable) = match error {
            RoleError::Resolve(ResolveError::Unresolved { .. }) => {
                match self.why_unserved(session, error) {
                    Some(mut unserved) => {
                        let mut unavailable = false;
                        for (_, provider, reason) in &mut unserved.skipped {
                            unavailable |= matches!(reason, SkipReason::Unavailable { .. })
                                && self.unavailable(provider).is_some();
                            *reason = self.for_client(provider, reason);
                        }
                        (unserved.to_string(), unavailable)
                    }
                    None => (ErrorChain::new(error).to_string(), false),
                }
            }
            RoleError::Resolve(ResolveError::OverrideRejected {
                role,
                provider,
                reason,
                ..
            }) => {
                let error = ResolveError::OverrideRejected {
                    role: role.clone(),
                    provider: provider.clone(),
                    reason: self.for_client(provider, reason),
                    // The message does not use it.
                    trace: Trace::default(),
                };
                (
                    ErrorChain::new(&error).to_string(),
                    self.unavailable(provider).is_some(),
                )
            }
            RoleError::Resolve(
                ResolveError::UnknownRole { .. } | ResolveError::FallbackCycle { .. },
            )
            | RoleError::Catalog(_)
            | RoleError::Defaults(_)
            | RoleError::Settings(_)
            | RoleError::Config(_)
            | RoleError::Definitions(_)
            | RoleError::Parameter { .. } => (ErrorChain::new(error).to_string(), false),
        };
        match &self.advice {
            Some(advice) if unavailable => format!("{message}; {advice}"),
            _ => message,
        }
    }
}
