//! The words that the text views print for a recorded state (#855).
//!
//! Each match names every variant, so renaming one in `verona-model` or
//! `verona-provider-anthropic` does not change what a person reads.

use verona_model::invocation::DispatchStatus;
use verona_model::scope::ClosureDisposition;
use verona_provider_anthropic::cache::CacheStatus;

/// How far a request got.
pub(super) const fn dispatch(status: DispatchStatus) -> &'static str {
    match status {
        DispatchStatus::Prepared => "Prepared",
        DispatchStatus::DispatchIntended => "DispatchIntended",
        DispatchStatus::DispatchAttempted => "DispatchAttempted",
        DispatchStatus::Acknowledged => "Acknowledged",
        DispatchStatus::Responded => "Responded",
        DispatchStatus::Failed => "Failed",
        DispatchStatus::Unknown => "Unknown",
    }
}

/// How an attempt ended.
pub(super) const fn closure(disposition: ClosureDisposition) -> &'static str {
    match disposition {
        ClosureDisposition::Completed => "Completed",
        ClosureDisposition::Failed => "Failed",
        ClosureDisposition::Abandoned => "Abandoned",
        ClosureDisposition::Unwound => "Unwound",
        ClosureDisposition::Superseded => "Superseded",
        ClosureDisposition::Continued => "Continued",
    }
}

/// What a request says about the cached prefix.
pub(super) const fn cache(status: CacheStatus) -> &'static str {
    match status {
        CacheStatus::Hit => "Hit",
        CacheStatus::Unmarked => "Unmarked",
        CacheStatus::Unreported => "Unreported",
        CacheStatus::NoKnownPrefix => "NoKnownPrefix",
        CacheStatus::PrefixChanged => "PrefixChanged",
        CacheStatus::ExpectedMiss => "ExpectedMiss",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_views_print_the_words_that_they_always_did() {
        use CacheStatus::{ExpectedMiss, Hit, NoKnownPrefix, PrefixChanged, Unmarked, Unreported};
        use ClosureDisposition as Closure;
        use DispatchStatus as Dispatch;

        let dispatched = [
            Dispatch::Prepared,
            Dispatch::DispatchIntended,
            Dispatch::DispatchAttempted,
            Dispatch::Acknowledged,
            Dispatch::Responded,
            Dispatch::Failed,
            Dispatch::Unknown,
        ];
        assert_eq!(
            dispatched.map(dispatch),
            [
                "Prepared",
                "DispatchIntended",
                "DispatchAttempted",
                "Acknowledged",
                "Responded",
                "Failed",
                "Unknown",
            ]
        );
        let closed = [
            Closure::Completed,
            Closure::Failed,
            Closure::Abandoned,
            Closure::Unwound,
            Closure::Superseded,
            Closure::Continued,
        ];
        assert_eq!(
            closed.map(closure),
            [
                "Completed",
                "Failed",
                "Abandoned",
                "Unwound",
                "Superseded",
                "Continued",
            ]
        );
        let cached = [
            Hit,
            Unmarked,
            Unreported,
            NoKnownPrefix,
            PrefixChanged,
            ExpectedMiss,
        ];
        assert_eq!(
            cached.map(cache),
            [
                "Hit",
                "Unmarked",
                "Unreported",
                "NoKnownPrefix",
                "PrefixChanged",
                "ExpectedMiss",
            ]
        );
    }
}
