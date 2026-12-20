//! Message rendering is test support, even for a downstream debug build (#1059).

fn main() {
    let ctx = renamed::Context::strict();
    let _ = renamed::render_as!(ctx, 42);
    let _ = renamed::render_message!(ctx, "ok"); //~ E0433 `render_message`
}
