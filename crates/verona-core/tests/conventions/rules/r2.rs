//! R2 (#727): a name's unit matches its type.
//!
//! In production code, for a field or a parameter, also inside `Option`:
//!
//! - `R2.time`: a name that ends in a unit of time, `_ms`, `_millis`,
//!   `_secs` or `_seconds`, is not an integer. A name that reads as a point
//!   in time ([`is_instant`]) is a `Timestamp`, and any other is a
//!   `std::time::Duration`. A number in a wire or configuration format
//!   converts where it enters (GLOSSARY.md, "Time").
//! - `R2.token_unit` (#1032): the estimate, request and catalog fields in
//!   [`TOKEN_FIELDS`] hold `BaselineTokens` before calibration or `BilledTokens`
//!   in provider units. Each field keeps its declared optionality. A test
//!   requires every target to exist in production code.
//! - `R2.tokens`: for other integers named `tokens` or `*_tokens`, check only
//!   width (`u64` or `NonZeroU64`). The name alone cannot distinguish a wire
//!   count from an estimate. Token collections are left alone.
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

/// The widths accepted by the general rule for integer token counts.
const TOKEN_INTEGERS: &[&str] = &["u64", "NonZeroU64"];

const ESTIMATOR: &str = "crates/verona-tokens/src/estimator.rs";
const ENDPOINT: &str = "crates/verona-tokens/src/endpoint.rs";
const REQUEST: &str = "crates/verona-provider/src/request.rs";
const MODEL: &str = "crates/verona-catalog/src/model.rs";

#[derive(Clone, Copy)]
enum TokenType {
    Baseline,
    Billed,
    OptionalBilled,
}

/// Exact production bindings. Extend only after a migration has landed.
const TOKEN_FIELDS: &[(&str, &str, TokenType)] = {
    use TokenType::{Baseline, Billed, OptionalBilled};
    &[
        (ESTIMATOR, "struct TokenEstimate.tokens", Baseline),
        (ENDPOINT, "struct InputEstimate.baseline", Baseline),
        (ENDPOINT, "struct InputEstimate.estimated", Billed),
        (
            REQUEST,
            "struct OutputLimits.max_output_tokens",
            OptionalBilled,
        ),
        (
            REQUEST,
            "struct ReasoningControls.budget_tokens",
            OptionalBilled,
        ),
        (MODEL, "struct Model.context_window", Billed),
        (MODEL, "struct Model.input_limit", OptionalBilled),
        (MODEL, "struct Model.output_limit", Billed),
    ]
};

fn matches_field(binding: &Binding, path: &str, key: &str) -> bool {
    !binding.test && binding.binds == Binds::Field && binding.path == path && binding.key() == key
}

fn token_unit(binding: &Binding, expected: TokenType) -> Option<Finding> {
    let (name, optional) = match expected {
        TokenType::Baseline => ("BaselineTokens", false),
        TokenType::Billed => ("BilledTokens", false),
        TokenType::OptionalBilled => ("BilledTokens", true),
    };
    let inner = binding.ty.unwrap_option();
    let is_optional = inner != &binding.ty;
    if inner.is(name) && is_optional == optional {
        return None;
    }
    let required = if optional {
        format!("Option<verona_types::{name}>")
    } else {
        format!("verona_types::{name}")
    };
    Some(finding(
        "R2.token_unit",
        binding,
        "has the wrong token type",
        format!("use {required} (GLOSSARY.md, Tokens), converting raw counts at the boundary"),
    ))
}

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
        if let Some(&(_, _, unit)) = TOKEN_FIELDS
            .iter()
            .find(|(path, key, _)| matches_field(binding, path, key))
        {
            out.extend(token_unit(binding, unit));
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
        format!("use {} for normalized counts. ", token_types.join(" or "))
    };
    finding(
        "R2.tokens",
        binding,
        "counts tokens but is not a u64",
        format!(
            "{types}Use u64 or NonZeroU64 for raw counts unless a wire field or wide sum \
             requires another width (GLOSSARY.md, Tokens)"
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
    use super::{ENDPOINT, ESTIMATOR, MODEL, REQUEST, TOKEN_FIELDS, is_instant, matches_field};
    use crate::rules::glossary::parse;
    use crate::rules::{Finding, assert_none, enforced_in, run};
    use crate::scan::Facts;

    fn shown(findings: &[Finding]) -> Vec<(&str, &str)> {
        findings.iter().map(|f| (f.rule, f.key.as_str())).collect()
    }

    fn missing_token_fields(facts: &Facts) -> Vec<String> {
        TOKEN_FIELDS
            .iter()
            .filter(|(path, key, _)| !facts.bindings.iter().any(|b| matches_field(b, path, key)))
            .map(|(path, key, _)| {
                format!(
                    "R2.token_unit {path}: {key} is missing. Review TOKEN_FIELDS in rules/r2.rs"
                )
            })
            .collect()
    }

    #[test]
    fn every_token_field_still_exists_in_production() {
        let missing = missing_token_fields(&crate::workspace().facts);
        assert!(missing.is_empty(), "{}", missing.join("\n"));
    }

    #[test]
    fn a_raw_token_estimate_is_rejected() {
        for raw in ["u64", "u32", "NonZeroU64"] {
            let code = format!("pub struct TokenEstimate {{ pub tokens: {raw} }}");
            let found = enforced_in(&[("verona-tokens", ESTIMATOR, &code)]);
            assert_eq!(
                shown(&found),
                [("R2.token_unit", "struct TokenEstimate.tokens")]
            );
            assert_eq!(found[0].path, ESTIMATOR);
            assert!(found[0].message.contains(&format!("tokens: {raw}")));
            assert!(found[0].hint.contains("verona_types::BaselineTokens"));
        }
    }

    #[test]
    fn token_units_and_optionality_are_checked_together() {
        let mut sources = [
            (
                "verona-tokens",
                ESTIMATOR,
                "struct TokenEstimate { tokens: verona_types::BaselineTokens }",
            ),
            (
                "verona-tokens",
                ENDPOINT,
                "struct InputEstimate { baseline: BaselineTokens, estimated: BilledTokens }",
            ),
            (
                "verona-provider",
                REQUEST,
                "struct OutputLimits { max_output_tokens: Option<BilledTokens> }
                struct ReasoningControls { budget_tokens: Option<verona_types::BilledTokens> }",
            ),
            (
                "verona-catalog",
                MODEL,
                "struct Model { context_window: BilledTokens, input_limit: Option<BilledTokens>, output_limit: BilledTokens }",
            ),
        ];
        let facts = Facts::from_sources(&sources);
        assert_none(&run(&facts, None));
        assert_eq!(missing_token_fields(&facts), Vec::<String>::new());

        sources[1].2 = "struct InputEstimate { baseline: BilledTokens, estimated: BaselineTokens }";
        sources[2].2 = "struct OutputLimits { max_output_tokens: Option<u64> }
            struct ReasoningControls { budget_tokens: Option<BaselineTokens> }";
        sources[3].2 = "struct Model { context_window: Option<BilledTokens>, input_limit: BilledTokens, output_limit: NonZeroU64 }";
        let found = enforced_in(&sources);
        let billed = "verona_types::BilledTokens";
        let optional = "Option<verona_types::BilledTokens>";
        let expected = [
            (
                "struct InputEstimate.baseline",
                "verona_types::BaselineTokens",
            ),
            ("struct InputEstimate.estimated", billed),
            ("struct OutputLimits.max_output_tokens", optional),
            ("struct ReasoningControls.budget_tokens", optional),
            ("struct Model.context_window", billed),
            ("struct Model.input_limit", optional),
            ("struct Model.output_limit", billed),
        ];
        assert_eq!(found.len(), expected.len(), "{found:?}");
        for (key, ty) in expected {
            let finding = found.iter().find(|f| f.key == key).expect(key);
            assert_eq!(finding.rule, "R2.token_unit");
            assert!(finding.hint.starts_with(&format!("use {ty} ")), "{finding}");
        }
    }

    #[test]
    fn a_renamed_field_cannot_be_replaced_by_a_test_or_a_namesake() {
        let facts = Facts::from_sources(&[
            (
                "verona-tokens",
                ESTIMATOR,
                "#[cfg(not(test))] struct TokenEstimate { count: BaselineTokens }
                #[cfg(test)] struct TokenEstimate { tokens: u64 }
                mod raw { struct TokenEstimate { tokens: Vec<Token> } }",
            ),
            (
                "verona-other",
                "crates/verona-other/src/lib.rs",
                "struct TokenEstimate { tokens: u64 }",
            ),
        ]);
        assert_none(&run(&facts, None));
        let missing = missing_token_fields(&facts).join("\n");
        assert!(
            missing.contains(&format!(
                "{ESTIMATOR}: struct TokenEstimate.tokens is missing"
            )),
            "{missing}"
        );
        assert!(missing.contains("Review TOKEN_FIELDS"), "{missing}");
    }

    #[test]
    fn wire_counts_and_wide_sums_keep_only_the_existing_width_check() {
        let found = enforced_in(&[
            (
                "verona-provider-openai",
                "crates/verona-provider-openai/src/wire.rs",
                "struct Body { max_output_tokens: Option<u32> }",
            ),
            (
                "verona-catalog",
                "crates/verona-catalog/src/usage.rs",
                "struct UsageTotals { input_tokens: u128 }",
            ),
            (
                "verona-model",
                "crates/verona-model/src/pressure.rs",
                "struct Measurement { estimated_tokens: u64, budget_tokens: u64 }",
            ),
            (
                "verona-provider",
                "crates/verona-provider/src/wire.rs",
                "struct OutputLimits { max_output_tokens: Option<u64> }",
            ),
        ]);
        assert_eq!(
            shown(&found),
            [
                ("R2.tokens", "struct UsageTotals.input_tokens"),
                ("R2.tokens", "struct Body.max_output_tokens"),
            ]
        );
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
            found[0]
                .hint
                .starts_with("use BilledTokens for normalized counts"),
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
