//! Competing callers during a blocked CLI warning (#1064).
#![cfg(all(test, debug_assertions, feature = "dev-disclosure"))]

use std::{sync::mpsc::sync_channel, thread};

use verona_log::{__private::install_for_cli, AlreadyInstalled, current, install_strict, render};
use verona_types::secret::REDACTED;

#[test]
fn only_the_winner_samples_the_environment_and_readers_stay_strict_until_warning() {
    let early = current();
    let sample = "synthetic private field";
    let (warn, warning) = sync_channel(0);
    let (release, released) = sync_channel(0);
    thread::scope(|scope| {
        let installer = scope.spawn(move || {
            install_for_cli::<AlreadyInstalled>(
                || Some("1".into()),
                || {
                    assert_eq!(render(current(), sample), REDACTED);
                    Ok(())
                },
                || {
                    warn.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(())
                },
            )
        });
        warning.recv().unwrap();
        let before = render(current(), sample);
        let other = scope.spawn(install_strict);
        release.send(()).unwrap();
        assert_eq!(before, REDACTED);
        installer.join().unwrap().unwrap();
        assert_eq!(other.join().unwrap(), Err(AlreadyInstalled));
    });
    assert_eq!(render(current(), sample), sample);
    assert_eq!(render(early, sample), REDACTED);
    assert_eq!(
        install_for_cli::<AlreadyInstalled>(
            || panic!("read changed environment"),
            || panic!("reinstalled subscriber"),
            || panic!("repeated warning"),
        ),
        Err(AlreadyInstalled)
    );
}
