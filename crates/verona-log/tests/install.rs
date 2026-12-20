//! Use this integration test's own process for the one installation race (#1056).

use std::sync::Barrier;
use std::thread;

use verona_log::policy::{Private, Rules};
use verona_log::{
    AlreadyInstalled, Loggable, RenderResult, Visible, current, install_strict, render,
};
use verona_types::secret::REDACTED;

struct Hidden;

impl Loggable for Hidden {
    type Policy = Rules<Private>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("a strict context must not read a private value")
    }
}

#[test]
fn early_rendering_leaves_one_installation_for_competing_hosts() {
    let early = current();
    assert_eq!(render(early, &Hidden), REDACTED);

    #[cfg(feature = "test-support")]
    assert_eq!(
        render(&verona_log::TestContext::strict(), &Hidden),
        REDACTED
    );

    #[cfg(all(feature = "test-support", feature = "dev-disclosure", debug_assertions))]
    {
        let local = verona_log::TestContext::development();
        assert_eq!(render(&local, "local only"), "local only");
        assert_eq!(render(current(), &Hidden), REDACTED);
    }

    let start = Barrier::new(2);
    let attempt = || {
        start.wait();
        install_strict()
    };
    let pair = thread::scope(|scope| {
        let other = scope.spawn(attempt);
        (attempt(), other.join().unwrap())
    });
    assert!(matches!(
        pair,
        (Ok(()), Err(AlreadyInstalled)) | (Err(AlreadyInstalled), Ok(()))
    ));

    let installed = current();
    assert_eq!(render(installed, &Hidden), REDACTED);
    assert_eq!(install_strict(), Err(AlreadyInstalled));
    // Strict-only builds can use a zero-sized context with no distinct address.
    if size_of_val(early) != 0 {
        assert!(!std::ptr::eq(early, installed));
        assert!(std::ptr::eq(current(), installed));
    }
    assert_eq!(render(early, &Hidden), REDACTED);
}
