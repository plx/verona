//! Rust still checks the type and every requested format on a disabled site (#1059).

mod extension;
use extension::Extension;
use renamed::policy::{Rules, Sensitive};
use renamed::{Context, Loggable, RenderResult, Visible, render_as, render_message};

struct Classified<T>(T);

impl<T> Loggable for Classified<T> {
    type Policy = Rules<Sensitive>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("no plaintext")
    }
}

impl<T> renamed::Placeholder for Classified<T> {
    const PLACEHOLDER: &'static str = "<classified>";
}

impl<T> std::fmt::LowerHex for Classified<T> {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("source formatting does not authorize numeric logging")
    }
}

type Alias<T> = Classified<T>;

#[derive(Debug)]
struct Unapproved;

fn disabled<T: Loggable>(ctx: &Context, value: &T) {
    if false {
        let _ = render_as!(ctx, sensitive!(value));
        let _ = render_as!(ctx, public!(value, "No bound")); //~ E0277 does not permit
    }
}

fn main() {
    let ctx = Context::strict();
    let private = String::from("udp");
    let alias: Alias<u8> = Classified(7);
    let n = 42_u16;
    let f = 1.25_f32;
    let _ = (f.integer(), n.float());
    disabled(&ctx, &alias);
    if false {
        let _ = render_message!(ctx, "{n} {n:04X}", sensitive!(n));
        let _ = render_message!(ctx, "{f:.2}", sensitive!(f));
        let _ = render_as!(ctx, public!(private, "Closed transport label"));
        let _ = render_as!(ctx, fallback!(alias, placeholder, "Show only the category"));
        let _ = render_as!(ctx, fallback!(alias, placeholder)); //~ E0277 does not permit
        let _ = render_as!(ctx, public!(private)); //~ E0277 does not permit
        let _ = render_as!(ctx, public!(&alias, "Forbidden")); //~ E0277 does not permit
        let _ = render_as!(ctx, private!(alias)); //~ E0277 does not permit
        let _ = render_as!(ctx, fallback!(n, placeholder, "No placeholder")); //~ E0277 does not permit
        let _ = render_as!(ctx, fallback!(n, correlate, "No domain")); //~ E0277 does not permit
        let _ = render_as!(ctx, Unapproved); //~ E0277 approved logging representation
        let _ = render_message!(ctx, "{n} {n:.2}", sensitive!(n)); //~ E0277 float
        let _ = render_message!(ctx, "{f:04X}", sensitive!(f)); //~ E0277 integer
        let _ = render_message!(ctx, "{private:08}", private); //~ E0277 numeric
        let _ = render_message!(ctx, "{a:04x}", a = sensitive!(alias)); //~ E0277 numeric
        let _ = renamed::public!(private, "No standalone modifier"); //~ E0433 `public`
    }
}
