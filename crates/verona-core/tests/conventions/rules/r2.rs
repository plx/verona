//! R2 (#727): a name's unit matches its type.
//!
//! In production code, for a field or a parameter, also inside `Option`:
//!
//! - `R2.time`: a name that ends in a unit of time, `_ms`, `_millis`,
//!   `_secs` or `_seconds`, is not an integer. A name that reads as a point
//!   in time ([`is_instant`]) is a `Timestamp`, and any other is a
//!   `std::time::Duration`. A number in a wire or configuration format
//!   converts where it enters (GLOSSARY.md, "Time").
//! - `R2.tokens`: an integer named `tokens` or `*_tokens` is a `u64` or a
//!   `NonZeroU64`. A token count may also be a token type from the
//!   glossary's Types table: a row whose type's name ends in `Tokens`.
//!   Names such as `tokens: Vec<Token>` that do not hold an integer are not
//!   counts, so they are left alone.
//!
//! The subject is the file, and the key is the field's or parameter's
//! item-scoped name, such as `struct Settings.timeout_ms`.

use crate::rules::Finding;
use crate::rules::glossary::{Named, Row};
use crate::scan::{Binding, Binds, Facts, Ty};

/// Name suffixes that give a unit of time.
const TIME_SUFFIXES: &[&str] = &["_ms", "_millis", "_secs", "_seconds"];

/// Words that make a name read as a point in time, such as `started` in
/// `started_ms` or `at` in `expires_at_secs`.
const INSTANT_WORDS: &[&str] = &[
    "at",
    "created",
    "deadline",
    "end",
    "ended",
    "epoch",
    "expires",
    "expiry",
    "finished",
    "modified",
    "now",
    "since",
    "start",
    "started",
    "timestamp",
    "until",
    "updated",
];

/// The integer types.
const INTEGERS: &[&str] = &[
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "NonZeroU8",
    "NonZeroU16",
    "NonZeroU32",
    "NonZeroU64",
    "NonZeroU128",
    "NonZeroUsize",
    "NonZeroI8",
    "NonZeroI16",
    "NonZeroI32",
    "NonZeroI64",
    "NonZeroI128",
    "NonZeroIsize",
];

/// The integer types that hold a token count.
const TOKEN_INTEGERS: &[&str] = &["u64", "NonZeroU64"];

pub(crate) fn check(facts: &Facts, table: Option<&[Row]>, out: &mut Vec<Finding>) {
    let token_types: Vec<&str> = table
        .into_iter()
        .flatten()
        .filter_map(|row| match &row.named {
            Named::Type(name) if name.ends_with("Tokens") => Some(name.as_str()),
            _ => None,
        })
        .collect();
    for binding in &facts.bindings {
        if binding.test || binding.binds == Binds::TupleField {
            continue;
        }
        let ty = binding.ty.unwrap_option();
        if !is_integer(ty) {
            continue;
        }
        if TIME_SUFFIXES.iter().any(|s| binding.name.ends_with(s)) {
            out.push(time(binding));
        }
        let counts_tokens = binding.name == "tokens" || binding.name.ends_with("_tokens");
        if counts_tokens && !TOKEN_INTEGERS.iter().any(|t| ty.is(t)) {
            out.push(tokens(binding, &token_types));
        }
    }
}

fn is_integer(ty: &Ty) -> bool {
    INTEGERS.iter().any(|name| ty.is(name))
}

/// Whether a name reads as a point in time: a word of it before its unit
/// is on [`INSTANT_WORDS`].
pub(crate) fn is_instant(name: &str) -> bool {
    let stem = TIME_SUFFIXES
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(name);
    stem.split('_').any(|word| INSTANT_WORDS.contains(&word))
}

fn time(binding: &Binding) -> Finding {
    let (what, hint) = if is_instant(&binding.name) {
        (
            "a point in time",
            "hold a Timestamp (GLOSSARY.md, Time), and convert a number in a wire or \
             configuration format where it enters",
        )
    } else {
        (
            "a duration",
            "hold a std::time::Duration, and convert a number in a wire or configuration \
             format where it enters",
        )
    };
    finding(
        "R2.time",
        binding,
        &format!("reads as {what} but is an integer"),
        hint.to_owned(),
    )
}

fn tokens(binding: &Binding, token_types: &[&str]) -> Finding {
    let types = if token_types.is_empty() {
        String::new()
    } else {
        format!(" or {}", token_types.join(" or "))
    };
    finding(
        "R2.tokens",
        binding,
        "counts tokens but is not a u64",
        format!(
            "hold a u64{types} (GLOSSARY.md, Tokens), and convert a narrower wire field where \
             it enters"
        ),
    )
}

fn finding(rule: &'static str, binding: &Binding, problem: &str, hint: String) -> Finding {
    Finding {
        rule,
        path: binding.path.clone(),
        line: binding.line,
        test: false,
        subject: binding.path.clone(),
        key: binding.key(),
        message: format!(
            "{} `{}: {}` in `{}` {problem}",
            binding.what(),
            binding.name,
            binding.text,
            binding.scope
        ),
        hint,
        allowed: None,
    }
}

#[cfg(test)]
mod tests {
    use super::is_instant;
    use crate::rules::glossary::parse;
    use crate::rules::{Finding, assert_none, enforced_in, run};
    use crate::scan::Facts;

    fn shown(findings: &[Finding]) -> Vec<(&str, &str)> {
        findings.iter().map(|f| (f.rule, f.key.as_str())).collect()
    }

    #[test]
    fn a_time_held_as_an_integer_is_reported() {
        let code = "pub struct Settings {\n    pub timeout_ms: u64,\n    pub started_at_millis: Option<i64>,\n}\npub enum Event {\n    Run { ended_secs: u32 },\n}\npub fn wait(delay_seconds: usize) {}\n";
        let found = enforced_in(&[("verona-a", "crates/verona-a/src/lib.rs", code)]);
        assert_eq!(
            shown(&found),
            [
                ("R2.time", "struct Settings.timeout_ms"),
                ("R2.time", "struct Settings.started_at_millis"),
                ("R2.time", "enum Event::Run.ended_secs"),
                ("R2.time", "fn wait.delay_seconds"),
            ]
        );
        assert_eq!(
            found[0].message,
            "field `timeout_ms: u64` in `struct Settings` reads as a duration but is an integer"
        );
        assert!(found[0].hint.starts_with("hold a std::time::Duration"));
        assert!(found[1].message.contains("reads as a point in time"));
        assert!(found[1].hint.starts_with("hold a Timestamp"));
        assert!(found[2].message.contains("reads as a point in time"));
        assert!(found[3].message.contains("reads as a duration"));
    }

    #[test]
    fn a_time_held_in_a_duration_is_not_reported() {
        let code = "use std::time::Duration;\npub struct Settings {\n    pub timeout_ms: Duration,\n    pub started_at_millis: Option<Timestamp>,\n    pub duration_ms_text: u64,\n    pub ratio_secs: f64,\n}\n#[cfg(test)]\nmod tests {\n    fn wait(delay_ms: u64) {}\n}\n";
        assert_none(&enforced_in(&[(
            "verona-a",
            "crates/verona-a/src/lib.rs",
            code,
        )]));
    }

    #[test]
    fn a_token_count_narrower_than_u64_is_reported() {
        let code = "pub struct Usage {\n    pub input_tokens: u32,\n    pub tokens: Option<usize>,\n}\npub fn cap(max_tokens: i64) {}\n";
        let found = enforced_in(&[("verona-a", "crates/verona-a/src/lib.rs", code)]);
        assert_eq!(
            shown(&found),
            [
                ("R2.tokens", "struct Usage.input_tokens"),
                ("R2.tokens", "struct Usage.tokens"),
                ("R2.tokens", "fn cap.max_tokens"),
            ]
        );
        assert_eq!(
            found[0].message,
            "field `input_tokens: u32` in `struct Usage` counts tokens but is not a u64"
        );
    }

    #[test]
    fn a_u64_or_a_glossary_token_type_is_not_reported() {
        let code = "pub struct Usage {\n    pub input_tokens: u64,\n    pub output_tokens: Option<NonZeroU64>,\n    pub billed_tokens: BilledTokens,\n    pub tokens: Vec<u32>,\n    pub max_tokens: Option<u64>,\n}\n";
        assert_none(&enforced_in(&[(
            "verona-a",
            "crates/verona-a/src/lib.rs",
            code,
        )]));

        let table = "## Types\n\n| Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |\n| --- | --- | --- | --- | --- | --- |\n| Billed token count | `BilledTokens` | `crates/verona-types/src/tokens.rs` |  |  |  |\n";
        let rows = parse(table).expect("table parses");
        let narrow = "pub struct Usage {\n    pub input_tokens: u32,\n}\n";
        let facts = Facts::from_sources(&[("verona-a", "crates/verona-a/src/lib.rs", narrow)]);
        let found = run(&facts, Some(&rows));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].hint.starts_with("hold a u64 or BilledTokens"),
            "{}",
            found[0]
        );
    }

    #[test]
    fn a_name_reads_as_a_point_in_time_by_its_words() {
        for instant in [
            "started_ms",
            "recorded_at_ms",
            "expires_at_secs",
            "start_millis",
            "deadline_ms",
            "since_epoch_seconds",
        ] {
            assert!(is_instant(instant), "{instant}");
        }
        for duration in [
            "timeout_ms",
            "elapsed_ms",
            "ttl_secs",
            "quiet_ms",
            "after_ms",
        ] {
            assert!(!is_instant(duration), "{duration}");
        }
    }
}
