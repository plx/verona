//! Each rejected form must point to its own call site (#1059).

use renamed::{Context, render_as, render_message};

fn main() {
    let ctx = Context::strict();
    let n = 7_u32;
    let template = "{n}";
    const LABEL: &str = "Approved literal labels";
    let _ = (&ctx, n, template, LABEL);

    let _ = render_message!(ctx, template, n); //~ - string literal
    let _ = render_message!(ctx, LABEL); //~ - string literal
    let _ = render_message!(ctx, concat!("{", "n}"), n); //~ - string literal
    let _ = render_message!(ctx, include_str!("syntax.rs")); //~ - string literal
    let _ = render_message!(ctx, ("{n}"), n); //~ - string literal
    let _ = render_message!(ctx, "{n}"); //~ - missing binding
    let _ = render_message!(ctx, "{n}", n, n = 8); //~ - duplicate binding
    let _ = render_message!(ctx, "{{n}}", n); //~ - unused binding
    let _ = render_message!(ctx, "{message}", message = n); //~ - reserved
    let _ = render_message!(ctx, "{}"); //~ - named slot
    let _ = render_message!(ctx, "{0}"); //~ - named slot
    let _ = render_message!(ctx, "{n + 1}", n); //~ - named slot
    let _ = render_message!(ctx, "{n.field}", n); //~ - named slot
    let _ = render_message!(ctx, "{n", n); //~ - unmatched
    let _ = render_message!(ctx, r"{{broken}"); //~ - unmatched
    let _ = render_message!(ctx, "{n}", n + 1); //~ - explicit name
    let _ = render_message!(ctx, "{n}", private!(n + 1)); //~ - explicit name
    let _ = render_message!(ctx, "{n}", other::public!(n)); //~ - explicit name
    let _ = render_message!(ctx, "{n}", n = ?n); //~ - raw value adapters
    let _ = render_message!(ctx, "{n}", n = %n); //~ - raw value adapters

    let _ = render_message!(ctx, "{n:0}", n); //~ - literal width
    let _ = render_message!(ctx, "{n:65}", n); //~ - literal width
    let _ = render_message!(ctx, "{n:065x}", n); //~ - literal width
    let _ = render_message!(ctx, "{n:.17}", n); //~ - literal precision
    let _ = render_message!(ctx, "{n:.}", n); //~ - literal precision
    let _ = render_message!(ctx, "{n:width$}", n); //~ - literal width
    let _ = render_message!(ctx, "{n:.*}", n); //~ - literal precision
    let _ = render_message!(ctx, "{n:.digits$}", n); //~ - literal precision
    let _ = render_message!(ctx, "{n:?}", n); //~ - unsupported format
    let _ = render_message!(ctx, "{n:p}", n); //~ - unsupported format
    let _ = render_message!(ctx, "{n:*>8}", n); //~ - literal width
    let _ = render_message!(ctx, "{n:upper}", n); //~ - unsupported format
    let _ = render_message!(ctx, "{n:#02}", n); //~ - unsupported format
    let _ = render_message!(ctx, "{n:.1x}", n); //~ - unsupported format

    let _ = render_as!(ctx, public!(private!(n), "No inner modifiers")); //~ - nest
    let _ = render_message!(ctx, "{n}", sensitive!(fallback!(n, mask))); //~ - nest
    let _ = render_as!(ctx, fallback!(n)); //~ - strategy
    let _ = render_as!(ctx, fallback!(n, hash)); //~ - strategy
    let _ = render_as!(ctx, public!(template, "")); //~ - nonblank
    let _ = render_as!(ctx, public!(template, "  \t")); //~ - nonblank
    let _ = render_as!(ctx, public!(template, mask, LABEL)); //~ - string literal
    let _ = render_as!(ctx, public!(template, mask, concat!("a", "b"))); //~ - string literal
}
