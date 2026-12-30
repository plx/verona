//! Derive and borrowed-view behavior through the public facade (#1060).
#![cfg(test)]

use std::{cell::Cell, fmt, path::PathBuf};

use verona_log::{
    Context, CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, Visible,
    log_view,
    policy::{Fixed, Keep, Permits, Public, Request, Rules, WithReason},
    render, render_as,
};
use verona_types::secret::{REDACTED, Secret};

#[derive(Loggable)]
struct Failure<S> {
    attempt: u32,
    path: PathBuf,
    #[loggable(sensitive)]
    detail: String,
    #[loggable(skip)]
    credential: S,
}

#[test]
fn a_parent_override_does_not_descend_and_a_skipped_secret_needs_no_bound() {
    let failure = Failure {
        attempt: 2,
        path: PathBuf::from("src/lib.rs"),
        detail: "detail sentinel".to_owned(),
        credential: Secret::new("credential sentinel"),
    };
    assert!(!failure.credential.is_blank());
    let strict = Context::strict();
    let hidden = format!("Failure {{ attempt: 2, path: {REDACTED}, detail: {REDACTED} }}");
    assert_eq!(render(&strict, &failure), hidden);
    assert_eq!(render_as!(strict, public!(failure)), hidden);
    assert_eq!(render_as!(strict, private!(failure)), REDACTED);
    assert_eq!(render_as!(strict, sensitive!(failure)), REDACTED);

    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    {
        let dev = verona_log::TestContext::development();
        let visible = format!("Failure {{ attempt: 2, path: \"src/lib.rs\", detail: {REDACTED} }}");
        assert_eq!(render(&dev, &failure), visible);
        assert_eq!(render_as!(dev, public!(failure)), visible);
        assert_eq!(render_as!(dev, private!(failure)), visible);
        assert_eq!(render_as!(dev, sensitive!(failure)), REDACTED);
        assert_eq!(render(&dev, &failure.detail), "detail sentinel");
    }
}

#[derive(verona_log::Loggable)]
#[loggable(public)]
enum Phase<'a, S> {
    Before,
    Withheld(#[loggable(skip)] S),
    Retry(u32, #[loggable(skip)] S, #[loggable(private)] bool),
    Named {
        #[loggable(public, reason = "Only tcp or unix")]
        transport: &'a str,
        r#type: u32,
    },
}

#[derive(Loggable)]
#[loggable(private)]
struct Attempt<'a, S> {
    phase: Phase<'a, S>,
}

#[test]
fn enum_structure_reveals_only_the_variant_and_included_fields_in_order() {
    let strict = Context::strict();
    let secret = Secret::new("hidden");
    assert_eq!(render(&strict, &Phase::<Secret>::Before), "Before");
    assert_eq!(render(&strict, &Phase::Withheld(&secret)), "Withheld");
    let attempt = Attempt {
        phase: Phase::Retry(3, &secret, true),
    };
    assert_eq!(render(&strict, &attempt), REDACTED);
    assert_eq!(
        render_as!(
            strict,
            public!(attempt, "The retry count and phase are public")
        ),
        format!("Attempt {{ phase: Retry(3, {REDACTED}) }}")
    );
    let named = Phase::<Secret>::Named {
        transport: "tcp",
        r#type: 4,
    };
    assert_eq!(
        render(&strict, &Some(named)),
        "Some(Named { transport: \"tcp\", type: 4 })"
    );
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &attempt),
        "Attempt { phase: Retry(3, true) }"
    );
}

#[test]
fn recursive_enums_and_independent_borrows_keep_child_policies() {
    #[derive(Loggable)]
    enum Tree {
        End,
        Branch(Box<Self>),
    }

    #[derive(Loggable)]
    struct Pair<'a, 'b> {
        one: &'a str,
        two: &'b str,
    }

    #[derive(Loggable)]
    struct Packet<'a, 'b, T: ?Sized> {
        a: Option<&'a T>,
        b: Option<&'b T>,
    }

    let ctx = Context::strict();
    assert_eq!(
        render(&ctx, &Tree::Branch(Box::new(Tree::End))),
        "Branch(End)"
    );
    let pair = Pair { one: "a", two: "b" };
    assert_eq!(
        render(&ctx, &pair),
        format!("Pair {{ one: {REDACTED}, two: {REDACTED} }}")
    );
    let packet = Packet {
        a: Some("private"),
        b: None,
    };
    assert_eq!(
        render(&ctx, &packet),
        format!("Packet {{ a: Some({REDACTED}), b: None }}")
    );
}

#[derive(Loggable)]
struct Wrapped<T>(T);

#[derive(Loggable)]
#[loggable(
    transparent,
    public,
    reason = "The constructor permits only protocol edition labels"
)]
struct ProtocolEdition(String);

#[derive(Loggable)]
#[loggable(transparent)]
struct Borrowed<'a, T: ?Sized> {
    value: &'a T,
}

#[derive(Loggable)]
#[loggable(structural)]
struct Count(u32);

#[derive(Loggable)]
struct Named {
    edition: ProtocolEdition,
}

#[test]
fn transparent_promotions_are_applied_once_and_generic_borrows_preserve_policy() {
    fn via_generic<T: Loggable + ?Sized>(value: &T) -> String {
        let strict = Context::strict();
        assert_eq!(render(&strict, &Masked(value)), REDACTED);
        let wrapper = Wrapped(Borrowed { value });
        assert_eq!(render_as!(strict, sensitive!(wrapper)), REDACTED);
        render(&strict, &wrapper)
    }
    let edition = ProtocolEdition("2024".to_owned());
    assert_eq!(via_generic(edition.0.as_str()), REDACTED);
    assert_eq!(via_generic(&edition), "2024");
    let named = Named { edition };
    assert_eq!(via_generic(&named), "Named { edition: \"2024\" }");
    assert_eq!(via_generic(&Count(2)), "Count(2)");
    assert_eq!(via_generic(&Wrapped(2_u32)), "2");
}

#[derive(Loggable)]
#[loggable(private)]
struct Unit(u16);

#[test]
fn sequence_treatment_survives_transparency_and_reclassification() {
    let ctx = Context::strict();
    assert_eq!(render(&ctx, &Wrapped(65_u8)), "65");
    assert_eq!(render(&ctx, &[Wrapped(65_u8)]), REDACTED);
    assert_eq!(render(&ctx, &Vec::<Wrapped<char>>::new()), REDACTED);
    assert_eq!(
        render(&ctx, &[Wrapped(Borrowed { value: &-1_i8 })]),
        REDACTED
    );
    assert_eq!(render(&ctx, &[Wrapped(1_u32)]), "[1]");
    let units = [Wrapped(Unit(65))];
    assert_eq!(render(&ctx, &units), REDACTED);
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &units),
        REDACTED
    );
}

#[cfg(feature = "test-support")]
#[test]
fn a_numeric_opt_in_keeps_the_signed_width_through_a_generic_reference() {
    #[derive(Loggable)]
    struct Code(i8);
    impl verona_log::Numeric for Code {
        type Primitive = i8;
    }
    let code = &Code(-1);
    let ctx = Context::strict();
    assert_eq!(
        verona_log::render_message!(ctx, "{code} ({code:#04x})", code),
        "-1 (0xff)"
    );
    assert_eq!(
        verona_log::render_message!(ctx, "{code:08x}", sensitive!(code)),
        REDACTED
    );
}

#[derive(Loggable)]
#[loggable(
    transparent,
    sensitive,
    correlate,
    reason = "Link repeated sign-in failures for one account in this process"
)]
struct UserId(String);

impl CorrelationInput for UserId {
    const DOMAIN: &'static str = "verona/user-id/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        input.component(self.0.as_bytes())
    }
}

impl Placeholder for UserId {
    const PLACEHOLDER: &'static str = "<user-id>";
}

#[derive(Loggable)]
struct Account(UserId);

#[test]
fn repeating_a_strategy_keeps_its_implementation_across_a_new_constant() {
    #[derive(Loggable)]
    #[loggable(sensitive, correlate)]
    struct Same(UserId);

    #[derive(Loggable)]
    #[loggable(placeholder, reason = "Only disclose the category")]
    struct Covered(Same);

    impl Placeholder for Covered {
        const PLACEHOLDER: &'static str = "<covered>";
    }

    #[derive(Loggable)]
    #[loggable(placeholder)]
    struct Again(Covered);

    let outer = Again(Covered(Same(UserId("fixture".to_owned()))));
    let covered = &outer.0;
    let same = &covered.0;
    let strict = Context::strict();
    assert_eq!(render(&strict, same), REDACTED);
    assert_eq!(render(&strict, covered), Covered::PLACEHOLDER);
    assert_eq!(render(&strict, &outer), Covered::PLACEHOLDER);
    assert_eq!(render_as!(strict, sensitive!(outer)), REDACTED);
    #[cfg(feature = "test-support")]
    {
        let keyed = verona_log::TestContext::strict_with_key([3; 32]);
        let original = render(&keyed, &same.0);
        assert!(original.starts_with("tag:"));
        assert_eq!(render(&keyed, same), original);
        assert_eq!(
            render_as!(keyed, fallback!(outer, correlate, "Link retries")),
            original
        );
    }
}

#[derive(Loggable)]
#[loggable(sensitive)]
struct Masked<T>(T);

#[test]
fn inherited_capabilities_preserve_the_inner_domain_and_static_placeholder() {
    fn supported<T: Loggable>(value: &T)
    where
        T::Policy: Permits<T, Request<Keep, Fixed, WithReason>>,
    {
        let strict = Context::strict();
        assert_eq!(render(&strict, value), REDACTED);
        assert_eq!(
            render_as!(
                strict,
                fallback!(value, placeholder, "Only the ID category")
            ),
            UserId::PLACEHOLDER
        );
    }

    #[derive(Loggable)]
    struct Accounts<'a> {
        #[loggable(placeholder, reason = "Only the ID category")]
        category: &'a Account,
        #[loggable(sensitive)]
        anonymous: &'a Account,
        link: &'a Account,
    }

    let masked = Masked(Account(UserId("fixture".to_owned())));
    supported(&masked);
    let account = &masked.0;
    supported(account);
    supported(&Wrapped(account));

    let accounts = Accounts {
        category: account,
        anonymous: account,
        link: account,
    };
    assert_eq!(
        render(&Context::strict(), &accounts),
        format!("Accounts {{ category: <user-id>, anonymous: {REDACTED}, link: {REDACTED} }}")
    );

    #[cfg(feature = "test-support")]
    {
        let keyed = verona_log::TestContext::strict_with_key([7; 32]);
        let tag = render(&keyed, &account.0);
        assert!(tag.starts_with("tag:"));
        assert_eq!(render(&keyed, account), tag);
        assert_eq!(
            render(&keyed, &accounts),
            format!("Accounts {{ category: <user-id>, anonymous: {REDACTED}, link: {tag} }}")
        );
        assert_eq!(render(&keyed, &Wrapped(account)), tag);
        assert_eq!(render_as!(keyed, fallback!(account, mask)), REDACTED);
        #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
        assert_eq!(
            render(
                &verona_log::TestContext::development_with_key([7; 32]),
                account
            ),
            tag
        );
        assert_eq!(render(&keyed, &masked), REDACTED);
        assert_eq!(
            render_as!(
                keyed,
                fallback!(masked, correlate, "Match the approved account tag")
            ),
            tag
        );
    }
}

#[test]
fn a_transparent_placeholder_keeps_private_development_disclosure() {
    #[derive(Loggable)]
    #[loggable(placeholder, reason = "Show only the category in production")]
    struct Label(String);
    impl Placeholder for Label {
        const PLACEHOLDER: &'static str = "<label>";
    }
    let label = Wrapped(Label("tcp".to_owned()));
    let ctx = Context::strict();
    assert_eq!(render(&ctx, &label), Label::PLACEHOLDER);
    assert_eq!(render_as!(ctx, sensitive!(label)), REDACTED);
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &label),
        "tcp"
    );
}

struct Tripwire;

impl Loggable for Tripwire {
    type Policy = Rules<Public>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("a hidden parent visited a child")
    }
}

#[derive(Loggable)]
#[loggable(sensitive, placeholder)]
struct Hidden {
    value: Tripwire,
}

impl Placeholder for Hidden {
    const PLACEHOLDER: &'static str = "<hidden>";
}

#[test]
fn a_hidden_parent_never_visits_a_child() {
    let ctx = Context::strict();
    let value = Hidden { value: Tripwire };
    assert_eq!(render(&ctx, &value), Hidden::PLACEHOLDER);
    assert_eq!(render_as!(ctx, sensitive!(value)), REDACTED);
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &value),
        Hidden::PLACEHOLDER
    );
}

#[test]
fn a_custom_writer_keeps_child_privacy_and_failure_discards_the_aggregate() {
    struct Status<'a>(&'a str, bool);
    impl Loggable for Status<'_> {
        type Policy = Rules<Public>;
        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            out.text("retry ")?;
            out.child(self.0)?;
            if self.1 {
                return Err(fmt::Error);
            }
            Ok(())
        }
    }

    #[derive(Loggable)]
    struct Reply<'a>(u16, Status<'a>);
    let ctx = Context::strict();
    assert_eq!(
        render(&ctx, &Reply(503, Status("private", false))),
        format!("Reply(503, retry {REDACTED})")
    );
    assert_eq!(render(&ctx, &Reply(503, Status("private", true))), REDACTED);
}

mod foreign {
    use super::{Cell, Secret};

    pub(super) struct Response {
        pub(super) headers: Secret,
        pub(super) version: super::Version,
        pub(super) reads: Cell<usize>,
    }

    impl Response {
        pub(super) fn status(&self) -> u16 {
            self.reads.set(self.reads.get() + 1);
            200
        }
    }
}

#[derive(Loggable)]
enum Version {
    Http11,
}

log_view! {
    struct ResponseSummary<'a>(&'a foreign::Response);
    fields(response) {
        status = response.status(),
        version = response.version,
    }
}

#[test]
fn a_borrowed_view_extracts_only_named_fields_and_stops_at_the_depth_limit() {
    let response = foreign::Response {
        headers: Secret::new("header sentinel"),
        reads: Cell::new(0),
        version: Version::Http11,
    };
    let view = ResponseSummary::new(&response);
    let ctx = Context::strict();
    assert_eq!(render_as!(ctx, sensitive!(view)), REDACTED);
    let deep = Some(Some(Some(Some(Some(&view)))));
    assert!(render(&ctx, &deep).contains('…'));
    assert_eq!(response.reads.get(), 0);
    assert_eq!(
        render(&ctx, &view),
        "ResponseSummary { status: 200, version: Http11 }"
    );
    assert_eq!(response.reads.get(), 1);
    assert!(!response.headers.is_blank());
}

#[test]
fn extractions_share_the_sixteen_child_limit() {
    log_view! {
        struct Lots<'a>(&'a foreign::Response);
        fields(r) {
            a = r.status(), b = r.status(), c = r.status(), d = r.status(),
            e = r.status(), f = r.status(), g = r.status(), h = r.status(),
            i = r.status(), j = r.status(), k = r.status(), l = r.status(),
            m = r.status(), n = r.status(), o = r.status(), p = r.status(),
            overflow = r.status(),
        }
    }
    let response = foreign::Response {
        headers: Secret::new("omitted"),
        reads: Cell::new(0),
        version: Version::Http11,
    };
    let output = render(&Context::strict(), &Lots::new(&response));
    assert_eq!(response.reads.get(), 16);
    assert_eq!(output.matches("200").count(), 16);
    assert!(!output.contains("overflow"));
    assert!(output.contains('…'));
}
