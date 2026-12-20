//! Renamed crate, no prelude and borrowed temporaries (#1059).
#![no_implicit_prelude]

extern crate core;
extern crate renamed;
extern crate std;
use ::std::convert::From;

fn masked<T: ::renamed::Loggable>(ctx: &::renamed::Context, value: &T) -> ::std::string::String {
    ::renamed::render_as!(ctx, sensitive!(value))
}

fn main() {
    let ctx = ::renamed::Context::strict();
    let code = 42_u16;
    let __verona_context = 2_u16;
    let __verona_slot_0 = 3_u16;
    ::std::assert_eq!(
        ::renamed::render_message!(
            ctx,
            "{a}{b}{c}",
            a = code,
            b = __verona_context,
            c = __verona_slot_0
        ),
        "4223"
    );
    let message = ::renamed::render_message!(
        ctx,
        r#"{{{code}}} ({code:04X}) {mode}"#,
        code,
        mode = public!(
            ::std::string::String::from("udp"),
            "Only reviewed synthetic transport labels reach this branch"
        )
    );
    ::std::assert_eq!(message, "{42} (002A) udp");
    let hidden = masked(&ctx, &code);
    ::std::assert_eq!(hidden, "[REDACTED]");
    ::std::assert_eq!(
        ::renamed::render_message!(ctx, "{code} ({code:04X})", sensitive!(code)),
        ::std::format!("{hidden} ({hidden})")
    );
}
