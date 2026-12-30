//! Framing and the gates before a borrow or encoder runs (#1057, #1058).

use std::fmt;

use verona_types::secret::REDACTED;

use super::{ExecutionKey, INPUT_BYTES, valid_domain};
use crate::policy::{
    Correlate, Fixed, Inherit, Keep, Private, Public, Request, Rules, Sensitive, SensitiveMask,
    WithReason,
};
use crate::render::{Projected, project};
use crate::{
    Context, CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, TestContext,
    Visible, render,
};

enum Input<'a> {
    Parts(&'a [&'a [u8]]),
    Fail,
    IgnoreFailure,
    Forbidden,
}

struct Id<'a, const VERSION: u8>(Input<'a>);

impl<const VERSION: u8> Loggable for Id<'_, VERSION> {
    type Policy = Rules<Sensitive, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("a sensitive ID cannot be visible")
    }
}

impl<const VERSION: u8> Placeholder for Id<'_, VERSION> {
    const PLACEHOLDER: &'static str = "<request>";
}

impl<const VERSION: u8> CorrelationInput for Id<'_, VERSION> {
    const DOMAIN: &'static str = match VERSION {
        1 => "test/request/v1",
        2 => "test/request/v2",
        _ => "",
    };

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        match self.0 {
            Input::Parts(parts) => parts.iter().try_for_each(|part| input.component(part)),
            Input::Fail => {
                input.component(b"prefix")?;
                Err(fmt::Error)
            }
            Input::IgnoreFailure => {
                input.component(b"prefix")?;
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the input under test ignores a failed write"
                )]
                let _ = input.component(&[0; INPUT_BYTES]);
                Ok(())
            }
            Input::Forbidden => panic!("the encoder must not run"),
        }
    }
}

const ID: &[&[u8]] = &[b"provider-a", b"fixture-id-718"];
// Calculated independently with one-shot keyed BLAKE3 over a big-endian
// u64 length and bytes for the purpose, domain, issuer and ID, in that order.
const TAG: &str = "tag:063b656b03766e2740071c43ce5ede9e";

#[test]
fn framing_preserves_issuer_domain_and_component_boundaries() {
    let ctx = TestContext::strict_with_key([7; 32]);
    let tag = |parts: &[&[u8]]| {
        let result = render(&ctx, &Id::<1>(Input::Parts(parts)));
        assert!(result.starts_with("tag:"));
        result
    };
    assert_eq!(tag(ID), TAG);
    assert_ne!(tag(&[b"provider-b", ID[1]]), TAG);
    assert_ne!(tag(&[ID[0], b"Fixture-id-718"]), TAG);
    assert_ne!(tag(&[b"ab", b"c"]), tag(&[b"a", b"bc"]));
    assert_ne!(tag(&[b""]), tag(&[b"", b""]));
    let other = TestContext::strict_with_key([8; 32]);
    for distinct in [
        render(&ctx, &Id::<2>(Input::Parts(ID))),
        render(&other, &Id::<1>(Input::Parts(ID))),
    ] {
        assert!(distinct.starts_with("tag:"));
        assert_ne!(distinct, TAG);
    }
    assert_eq!(format!("{ctx:?}"), "Context { disclosure: Strict, .. }");
}

#[test]
fn a_tag_stays_a_replacement_through_borrowing_and_nesting() {
    struct Parent;
    impl Loggable for Parent {
        type Policy = Rules<Public>;
        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            out.child(&Id::<1>(Input::Parts(ID)))
        }
    }

    let ctx = TestContext::strict_with_key([7; 32]);
    let mut id = Id::<1>(Input::Parts(ID));
    assert!(
        matches!(project::<_, Inherit>(&ctx, &&&mut id), Projected::Replacement(tag) if tag == TAG)
    );
    assert_eq!(render(&ctx, &Parent), TAG);
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    assert_eq!(
        render(&TestContext::development_with_key([7; 32]), &id),
        TAG
    );
}

#[test]
fn bad_domains_missing_keys_and_other_strategies_skip_the_encoder() {
    type Substitute = Request<Keep, Fixed, WithReason>;
    let ctx = TestContext::strict_with_key([7; 32]);
    let id = Id::<1>(Input::Forbidden);
    assert_eq!(render(&Context::strict(), &id), REDACTED);
    assert_eq!(project::<_, SensitiveMask>(&ctx, &id).into_text(), REDACTED);
    assert_eq!(project::<_, Substitute>(&ctx, &id).into_text(), "<request>");
    assert_eq!(render(&ctx, &Id::<0>(Input::Forbidden)), REDACTED);
    let mut inherited = ExecutionKey::fixed([7; 32]);
    assert!(inherited.access(Id::<0>::DOMAIN).is_none());
    assert!(inherited.access(Id::<1>::DOMAIN).is_some());
    assert_eq!(
        inherited
            .access("test/other/v1")
            .and_then(|access| access.tag(&id)),
        None
    );
    inherited.process_id = inherited.process_id.wrapping_add(1);
    assert!(inherited.access(Id::<1>::DOMAIN).is_none());
    for domain in ["", "abc", "/v1", " /v1", "x/v", "x/v0", "x/v1\n"] {
        assert!(!valid_domain(domain));
    }
    let longest = "a".repeat(INPUT_BYTES - 3) + "/v1";
    assert!(valid_domain(&longest));
    assert!(!valid_domain(&("a".to_owned() + &longest)));
}

#[test]
fn failed_or_incomplete_encoders_never_return_a_prefix_tag() {
    let ctx = TestContext::strict_with_key([7; 32]);
    for input in [
        Input::Parts(&[]),
        Input::Parts(&[&[0; INPUT_BYTES - 7]]),
        Input::Fail,
        Input::IgnoreFailure,
    ] {
        assert_eq!(render(&ctx, &Id::<1>(input)), REDACTED);
    }
    let exact = Id::<1>(Input::Parts(&[&[0; INPUT_BYTES - 8]]));
    assert!(render(&ctx, &exact).starts_with("tag:"));
}

#[test]
fn visible_values_skip_even_an_approved_tag() {
    struct Label;
    impl Loggable for Label {
        type Policy = Rules<Private, Correlate>;
        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            out.text("label")
        }
    }
    impl CorrelationInput for Label {
        const DOMAIN: &'static str = "test/label/v1";
        fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
            panic!("the value is visible")
        }
    }

    type Promote = Request<Public, Keep, WithReason>;
    let ctx = TestContext::strict_with_key([7; 32]);
    assert_eq!(project::<_, Promote>(&ctx, &Label).into_text(), "label");
    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    assert_eq!(
        render(&TestContext::development_with_key([7; 32]), &Label),
        "label"
    );
}
