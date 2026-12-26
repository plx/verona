//! Public rendering, privacy and shared work limits (#1056).

#![cfg(test)]

use std::cell::Cell;
use std::fmt;

use verona_log::policy::{Correlate, Fixed, Private, Public, Rules, Sensitive};
use verona_log::{
    Context, CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, Visible,
    render,
};
use verona_types::secret::REDACTED;

/// A visible fixture whose children still pass through the public writer.
fn visible(write: impl Fn(&mut Visible<'_>) -> RenderResult) -> impl Loggable {
    struct Fixture<F>(F);

    impl<F: Fn(&mut Visible<'_>) -> RenderResult> Loggable for Fixture<F> {
        type Policy = Rules<Public>;

        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            (self.0)(out)
        }
    }

    Fixture(write)
}

struct Hidden<T>(T);

impl<T: Loggable> Loggable for Hidden<T> {
    type Policy = Rules<Sensitive>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.child(&self.0)
    }
}

struct Ticket(&'static str);

impl Loggable for Ticket {
    type Policy = Rules<Private, Fixed>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        out.text(self.0)
    }
}

impl Placeholder for Ticket {
    const PLACEHOLDER: &'static str = "<ticket>";
}

struct Link;

impl Loggable for Link {
    type Policy = Rules<Sensitive, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("an identifier must never be revealed")
    }
}

impl CorrelationInput for Link {
    const DOMAIN: &'static str = "test/link/v1";

    fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
        panic!("no correlation key is installed")
    }
}

#[test]
fn hidden_and_empty_values_have_the_same_marker_without_traversal() {
    let strict = Context::strict();
    let hidden = Hidden(visible(|_| panic!("entered a hidden parent")));
    assert_eq!(render(&strict, &hidden), REDACTED);
    assert_eq!(render(&strict, ""), REDACTED);
    assert_eq!(render(&strict, &String::from("nonempty")), REDACTED);
    assert_eq!(render(&strict, &'x'), REDACTED);
}

#[test]
fn borrowed_aliases_keep_their_fixed_or_unkeyed_replacement() {
    type Borrowed<'a, T> = &'a mut T;
    let strict = Context::strict();
    for name in ["", "first", "second"] {
        let ticket: Borrowed<'_, Ticket> = &mut Ticket(name);
        assert_eq!(render(&strict, &&ticket), Ticket::PLACEHOLDER);
    }
    let link: Borrowed<'_, Link> = &mut Link;
    assert_eq!(render(&strict, &&link), REDACTED);
}

#[test]
fn visible_structure_preserves_each_child_policy() {
    let record = visible(|out| {
        out.child(&42_u16)?;
        out.text("/")?;
        out.child(&Ticket("private"))?;
        out.text("/")?;
        out.child(&Hidden(visible(|_| panic!("inspected a sensitive child"))))
    });
    assert_eq!(
        render(&Context::strict(), &record),
        format!("42/{}/{REDACTED}", Ticket::PLACEHOLDER)
    );
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    {
        let development = verona_log::TestContext::development();
        assert_eq!(
            render(&development, &record),
            format!("42/private/{REDACTED}")
        );
        assert_eq!(render(&development, &Link), REDACTED);
    }
}

#[test]
#[expect(
    clippy::let_underscore_must_use,
    reason = "the hook under test ignores its failed writes"
)]
fn a_failed_child_discards_even_an_ignored_partial_write() {
    let broken = visible(|out| {
        out.text("partial")?;
        Err(fmt::Error)
    });
    let record = visible(|out| {
        out.text("before")?;
        // Simulate a hook that ignores a failed write and keeps trying.
        let _ = out.child(&broken);
        let _ = out.text("after");
        let _ = out.child(&visible(|_| panic!("visited after failure")));
        Ok(())
    });
    assert_eq!(render(&Context::strict(), &broken), REDACTED);
    assert_eq!(render(&Context::strict(), &record), REDACTED);
}

#[test]
fn text_limit_counts_escaped_bytes_and_keeps_complete_characters() {
    let strict = Context::strict();
    let show = |text: &str| render(&strict, &visible(|out| out.text(text)));
    let controls = show("a\n\r\t\0\u{1b}\u{85}b");
    assert!(!controls.chars().any(char::is_control));
    assert!(controls.starts_with(r"a\n\r\t") && controls.ends_with('b'));

    for (unit, escaped) in [("🦀", "🦀"), ("\n", r"\n")] {
        let exact = unit.repeat(1024 / escaped.len());
        assert_eq!(show(&exact), escaped.repeat(1024 / escaped.len()));
        let truncated = show(&format!("{exact}x"));
        assert_eq!(
            truncated,
            format!(
                "{}…",
                escaped.repeat((1024 - '…'.len_utf8()) / escaped.len())
            )
        );
    }
}

#[test]
fn fragments_share_a_text_limit_and_stop_before_the_next_child() {
    let value = visible(|out| {
        out.text(&"x".repeat(1020))?;
        out.text("\u{1b}")?;
        out.child(&visible(|_| panic!("continued after truncation")))
    });
    assert_eq!(
        render(&Context::strict(), &value),
        format!("{}…", "x".repeat(1020))
    );
}

#[test]
fn recursion_stops_at_six_levels() {
    struct Cycle(Cell<usize>);

    impl Loggable for Cycle {
        type Policy = Rules<Public>;

        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            self.0.set(self.0.get() + 1);
            assert!(self.0.get() <= 6, "unbounded recursion");
            out.text("x")?;
            out.child(self)
        }
    }

    let cycle = Cycle(Cell::new(0));
    assert_eq!(render(&Context::strict(), &cycle), "xxxxxx…");
    assert_eq!(cycle.0.get(), 6);
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "repeated attempts after exhaustion must not re-enter a hook"
)]
fn repeat(child: &impl Loggable, count: usize, visits: &Cell<usize>) -> impl Loggable {
    visible(move |out| {
        visits.set(visits.get() + 1);
        for _ in 0..count {
            // Repeated attempts after exhaustion must not re-enter a hook.
            let _ = out.child(child);
        }
        Ok(())
    })
}

#[test]
fn empty_children_count_towards_local_and_shared_limits() {
    let strict = Context::strict();
    let visits = Cell::new(0);
    let empty = visible(|_| {
        visits.set(visits.get() + 1);
        Ok(())
    });
    let row = repeat(&empty, 16, &visits);
    let group = repeat(&row, 16, &visits);
    assert_eq!(render(&strict, &repeat(&empty, 18, &visits)), "…");
    assert_eq!(visits.replace(0), 1 + 16);
    assert_eq!(render(&strict, &group), "");
    assert_eq!(visits.replace(0), 1 + 16 + 256);
    assert_eq!(render(&strict, &repeat(&group, 16, &visits)), "…");
    assert_eq!(visits.get(), 1024);
}

#[test]
fn hidden_children_share_the_visit_limit_with_visible_parents() {
    let visits = Cell::new(0);
    let row = repeat(&Ticket("private"), 16, &visits);
    let group = repeat(&row, 16, &visits);
    let root = repeat(&group, 4, &visits);
    let text = render(&Context::strict(), &root);
    let hidden = text.matches(Ticket::PLACEHOLDER).count();
    assert_eq!(visits.get() + hidden, 1024);
    assert_eq!(text, format!("{}…", Ticket::PLACEHOLDER.repeat(hidden)));
}

#[test]
fn nested_text_shares_one_message_limit_and_stops_before_the_next_hook() {
    let visits = Cell::new(0);
    let text = "x".repeat(1024);
    let leaf = visible(|out| {
        visits.set(visits.get() + 1);
        out.text(&text)
    });
    let group = visible(|out| {
        for _ in 0..4 {
            out.child(&leaf)?;
        }
        Ok(())
    });
    let exact = visible(|out| {
        out.child(&group)?;
        out.child(&group)
    });
    let strict = Context::strict();
    assert_eq!(render(&strict, &exact), "x".repeat(8192));
    assert_eq!(visits.replace(0), 8);

    let overflow = visible(|out| {
        out.child(&exact)?;
        out.child(&visible(|_| panic!("message budget exhausted")))
    });
    assert_eq!(render(&strict, &overflow), format!("{}…", "x".repeat(8189)));
    assert_eq!(visits.get(), 8);
}

fn after_padding(value: &impl Loggable, available: usize) -> String {
    let padding = "x".repeat(1024);
    let record = visible(|out| {
        for _ in 0..7 {
            out.child(&visible(|out| out.text(&padding)))?;
        }
        out.text(&padding[available..])?;
        out.child(value)
    });
    render(&Context::strict(), &record)
}

#[test]
fn replacements_and_numeric_children_fit_whole_or_are_omitted() {
    fn check(value: &impl Loggable, expected: &str) {
        let available = expected.len();
        assert_eq!(
            after_padding(value, available),
            format!("{}{expected}", "x".repeat(8192 - available))
        );
        // A later byte can also force a just-written value to make way for the ellipsis.
        let extended = visible(|out| {
            out.child(value)?;
            out.text("!")
        });
        assert_eq!(
            after_padding(value, available - 1),
            format!("{}…", "x".repeat(8193 - available))
        );
        assert_eq!(
            after_padding(&extended, available),
            format!("{}…", "x".repeat(8192 - available))
        );
    }

    check(&Hidden(1_u8), REDACTED);
    check(&Ticket("private"), Ticket::PLACEHOLDER);
    check(&i128::MIN, &i128::MIN.to_string());
    check(&visible(|out| out.text("\u{1b}")), r"\u{1b}");
}

#[test]
fn oversized_placeholders_fall_back_to_a_complete_mask() {
    struct Oversized;

    impl Loggable for Oversized {
        type Policy = Rules<Sensitive, Fixed>;

        fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
            panic!("a placeholder must not inspect the value")
        }
    }

    impl Placeholder for Oversized {
        const PLACEHOLDER: &'static str = match str::from_utf8(&[b'x'; 1025]) {
            Ok(text) => text,
            Err(_) => panic!("ASCII fixture"),
        };
    }

    assert_eq!(render(&Context::strict(), &Oversized), REDACTED);
}

#[test]
fn message_exhaustion_on_a_collection_item_or_closing_bracket_stops_all_siblings() {
    fn check(value: &impl Loggable, item: &str) {
        let full = format!("[{item}]");
        assert_eq!(
            after_padding(value, full.len()),
            format!("{}{full}", "x".repeat(8192 - full.len()))
        );
        let followed = visible(|out| {
            out.child(value)?;
            out.child(&visible(|_| panic!("visited after message truncation")))
        });
        // If even the closing bracket would overflow, the ellipsis must
        // replace the entire last atom. No siblings follow a global cut.
        for available in 4..full.len() {
            assert_eq!(
                after_padding(&followed, available),
                format!("{}[…", "x".repeat(8192 - available))
            );
        }
    }
    check(&[u64::MAX], &u64::MAX.to_string());
    check(&["private"], REDACTED);
    check(&[Ticket("private")], Ticket::PLACEHOLDER);
}
