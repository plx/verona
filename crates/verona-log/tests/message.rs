//! Check public projections and literal message slots without a subscriber (#1059).

#![cfg(test)]

use verona_log::policy::{Fixed, Private, Rules};
use verona_log::{
    Context, CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, Visible,
    render_as,
};
use verona_types::secret::REDACTED;

#[cfg(feature = "test-support")]
#[path = "ui/extension.rs"]
mod extension;

struct Transport;

impl Loggable for Transport {
    type Policy = Rules<Private, Fixed>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text("udp")
    }
}

impl Placeholder for Transport {
    const PLACEHOLDER: &'static str = "<transport>";
}

impl CorrelationInput for Transport {
    const DOMAIN: &'static str = "test/transport/v1";

    fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
        panic!("no process key is available")
    }
}

#[test]
fn compact_modifiers_check_visibility_and_fallback_separately() {
    let ctx = Context::strict();
    let mode = Transport;
    assert_eq!(render_as!(ctx, mode), Transport::PLACEHOLDER);
    assert_eq!(render_as!(ctx, sensitive!(mode)), REDACTED);
    assert_eq!(render_as!(ctx, fallback!(mode, mask)), REDACTED);
    assert_eq!(
        render_as!(ctx, sensitive!(mode, placeholder)),
        Transport::PLACEHOLDER
    );
    assert_eq!(render_as!(ctx, public!(mode, mask, "Closed label")), "udp");
    assert_eq!(
        render_as!(ctx, private!(mode, correlate, "Link test transports")),
        REDACTED
    );
}

#[test]
fn qualified_macros_remain_ordinary_expressions() {
    mod other {
        macro_rules! public {
            ($value:expr) => {
                $value
            };
        }
        pub(super) use public;
    }
    let label = String::from("udp");
    let ctx = Context::strict();
    assert_eq!(render_as!(ctx, other::public!(label)), REDACTED);
    assert_eq!(render_as!(ctx, public!(label, "Closed label")), "udp");
    assert_eq!(label, "udp");
}

#[cfg(feature = "test-support")]
mod slots {
    use std::cell::Cell;

    use super::*;
    use verona_log::{Numeric, policy::Public, render_message};

    #[test]
    fn caller_methods_cannot_replace_a_hidden_value() {
        use super::extension::Extension;
        let n = ().integer();
        let f = ().float();
        assert_eq!(
            render_message!(
                Context::strict(),
                "{n:04X}/{f:.2}",
                sensitive!(n),
                sensitive!(f)
            ),
            format!("{REDACTED}/{REDACTED}")
        );
    }

    #[test]
    fn message_limit_preserves_whole_slots_and_escaped_literals() {
        let ctx = Context::strict();
        let part = "é".repeat(512);
        let full = render_message!(
            ctx,
            "{p}{p}{p}{p}{p}{p}{p}{p}",
            p = public!(part, "Synthetic test text")
        );
        assert_eq!(full, part.repeat(8));
        let short = "é".repeat(509);
        let cut = render_message!(
            ctx,
            "{p}{p}{p}{p}{p}{p}{p}{s}λ{n:#04x}after",
            p = public!(part, "Synthetic test text"),
            s = public!(short, "Synthetic test text"),
            n = sensitive!(42)
        );
        assert_eq!(cut, format!("{}{short}λ…", part.repeat(7)));
        assert_eq!(
            render_message!(ctx, "{{}}\n\t\u{202e}\0\r"),
            r"{}\n\t\u{202e}\0\r"
        );
    }

    #[test]
    fn decoded_literal_slots_bind_raw_identifiers() {
        let r#type = 7_u32;
        assert_eq!(
            render_message!(Context::strict(), "\u{7b}type:03\u{7d}", r#type),
            "007"
        );
    }

    #[test]
    fn one_status_in_two_formats_or_two_unmodified_replacements() {
        let ctx = Context::strict();
        let n = 42_u16;
        assert_eq!(render_message!(ctx, "{n} ({n:04X})", n), "42 (002A)");
        assert_eq!(
            render_message!(ctx, "{n} ({n:04X})", sensitive!(n)),
            format!("{REDACTED} ({REDACTED})")
        );
        assert_eq!(render_message!(ctx, "{n:#064x}", private!(n)), REDACTED);
        assert_eq!(
            render_message!(ctx, "{x:064.16}", x = sensitive!(1.25_f32)),
            REDACTED
        );
    }

    #[test]
    fn compact_and_explicit_names_have_identical_policies() {
        let ctx = Context::strict();
        let mode = Transport;
        let n = 7_i32;
        let compact = render_message!(
            ctx,
            r#"{{{mode}}} {n:03} / {mode}"#,
            public!(mode, r"Only reviewed labels"),
            private!(n)
        );
        let explicit = render_message!(
            ctx,
            "{{{label}}} {code:03} / {label}",
            label = public!(mode, "Only reviewed labels"),
            code = private!(n)
        );
        assert_eq!(compact, explicit);
        assert_eq!(compact, format!("{{udp}} {REDACTED} / udp"));
        assert_eq!(
            render_message!(ctx, "{mode}", fallback!(mode, mask)),
            REDACTED
        );
        assert_eq!(
            render_message!(ctx, "{mode}", sensitive!(mode, placeholder)),
            Transport::PLACEHOLDER
        );
    }

    #[test]
    fn formatting_uses_the_original_numeric_width() {
        let ctx = Context::strict();
        let n = -1_i8;
        let bits = &n;
        assert_eq!(
            render_message!(ctx, "{n:1} {n:x} {bits:#o} {n:b} {n:04X}", n, bits),
            "-1 ff 0o377 11111111 00FF"
        );
        let flags = 42_u16;
        let f = -1.236_f32;
        let d = 3.5_f64;
        assert_eq!(
            render_message!(
                ctx,
                "{flags:#06x} {flags:64} {f:08.2} {d:.0} {f:.16}",
                flags,
                f,
                d
            ),
            format!("{flags:#06x} {flags:64} {f:08.2} {d:.0} {f:.16}")
        );
    }

    struct Status<'a> {
        number: Option<i8>,
        writes: &'a Cell<u8>,
    }

    impl Loggable for Status<'_> {
        type Policy = Rules<Public, Fixed>;

        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            self.writes.set(self.writes.get() + 1);
            match self.number {
                Some(number) => number.write_visible(out),
                // Deliberately violate the numeric contract with another width.
                None => 42_i16.write_visible(out),
            }
        }
    }

    impl Placeholder for Status<'_> {
        const PLACEHOLDER: &'static str = "<status>";
    }

    impl Numeric for Status<'_> {
        type Primitive = i8;
    }

    #[test]
    fn every_slot_uses_the_same_approved_scalar_or_replacement() {
        let ctx = Context::strict();
        let writes = Cell::new(0);
        let status = &Status {
            number: Some(-1),
            writes: &writes,
        };
        assert_eq!(render_message!(ctx, "{status} {status:x}", status), "-1 ff");
        assert_eq!(writes.replace(0), 1);
        assert_eq!(
            render_message!(ctx, "{status} {status:#064X}", private!(status)),
            "<status> <status>"
        );
        assert_eq!(writes.get(), 0);
        let invalid = Status {
            number: None,
            writes: &writes,
        };
        assert_eq!(
            render_message!(ctx, "{invalid} {invalid:04X}", invalid),
            format!("{REDACTED} {REDACTED}")
        );
        assert_eq!(writes.get(), 1);
    }

    #[test]
    fn bindings_are_evaluated_and_projected_once_in_source_order() {
        struct Label<'a>(&'a Cell<u8>);
        impl Loggable for Label<'_> {
            type Policy = Rules<Public>;

            fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
                self.0.set(self.0.get() + 1);
                out.text("ok")
            }
        }
        let calls = Cell::new(0);
        let writes = Cell::new(0);
        let next = || {
            calls.set(calls.get() + 1);
            calls.get()
        };
        let rendered = render_message!(
            Context::strict(),
            "{b:03} {a:x} {b} {label}/{label} {name}",
            a = next(),
            b = next(),
            label = Label(&writes),
            name = public!(String::from("udp").as_str(), "Closed label")
        );
        assert_eq!(rendered, "002 1 2 ok/ok udp");
        assert_eq!(calls.get(), 2);
        assert_eq!(writes.get(), 1);
    }

    #[cfg(all(debug_assertions, feature = "dev-disclosure"))]
    #[test]
    fn private_slots_can_reveal_but_sensitive_slots_stay_hidden() {
        let ctx = verona_log::TestContext::development();
        let n = 42_u16;
        assert_eq!(
            render_message!(
                ctx,
                "{n:04X} {hidden:04X}",
                private!(n),
                hidden = sensitive!(n)
            ),
            format!("002A {REDACTED}")
        );
        assert_eq!(render_as!(ctx, fallback!(Transport, mask)), "udp");
    }
}
