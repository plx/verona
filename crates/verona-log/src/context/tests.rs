//! Fresh processes for real key creation and an injected entropy failure (#1057).

use std::{env, process::Command, thread};

use verona_types::secret::REDACTED;

use super::{AlreadyInstalled, current, install, install_strict, take_correlation_warning};
use crate::policy::{Correlate, Rules, Sensitive};
use crate::{CorrelationInput, CorrelationWriter, Loggable, RenderResult, Visible, render};

struct Id;

impl Loggable for Id {
    type Policy = Rules<Sensitive, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("the identifier is never visible")
    }
}

impl CorrelationInput for Id {
    const DOMAIN: &'static str = "test/process/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        assert!(current().key().is_some(), "encoded without a key");
        input.component(b"same-id-on-every-launch")
    }
}

#[expect(clippy::disallowed_methods, reason = "the test joins both threads")]
fn observe(fail: bool) -> String {
    let early = current();
    assert_eq!(render(early, &Id), REDACTED);
    assert_eq!(take_correlation_warning(), None);
    if fail {
        install(|bytes| {
            bytes[..8].fill(7);
            Err(getrandom::Error::UNSUPPORTED)
        })
        .unwrap();
    } else {
        install_strict().unwrap();
    }

    let first = render(current(), &Id);
    assert_eq!(install_strict(), Err(AlreadyInstalled));
    assert_eq!(
        install(|_| panic!("retried entropy")),
        Err(AlreadyInstalled)
    );
    assert_eq!(render(early, &Id), REDACTED);
    assert_eq!(render(current(), &Id), first);
    let other = thread::spawn(|| render(current(), &Id));
    assert_eq!(other.join().unwrap(), first);

    let concurrent = thread::spawn(take_correlation_warning);
    let warnings = [take_correlation_warning(), concurrent.join().unwrap()];
    let warnings: Vec<_> = warnings.into_iter().flatten().collect();
    if fail {
        assert_eq!(first, REDACTED);
        assert_eq!(
            warnings,
            ["Log correlation unavailable. Identifiers will be masked."]
        );
    } else {
        assert_eq!(warnings, Vec::<&str>::new());
        let hex = first.strip_prefix("tag:").unwrap();
        assert_eq!(hex.len(), 32);
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }
    assert_eq!(take_correlation_warning(), None);
    first
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "immutable installation requires a fresh test process with a private case selector"
)]
fn restart_changes_tags_and_failed_entropy_masks_for_the_entire_launch() {
    const CASE: &str = "VERONA_TEST_LOG_CORRELATION";
    if let Ok(case) = env::var(CASE) {
        assert!(matches!(case.as_str(), "fresh" | "failed"));
        println!("observation={}", observe(case == "failed"));
        return;
    }

    let launch = |case: &str| {
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env_clear()
            .env(CASE, case)
            .output()
            .unwrap();
        assert!(child.status.success(), "{case} {child:?}");
        let text = String::from_utf8(child.stdout).unwrap();
        assert!(text.contains("1 passed"));
        assert!(!text.contains("same-id-on-every-launch"));
        text.split_once("observation=")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(launch("failed"), REDACTED);
    assert_ne!(launch("fresh"), launch("fresh"));
}
