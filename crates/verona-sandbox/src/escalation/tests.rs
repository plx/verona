//! Retry invitations are advisory and every wider binding is explicit (#240).

use super::*;
use crate::Settings;
use proptest::prelude::*;
use verona_exec::local::LocalEnvironment;
use verona_permissions::approval::ApprovalSource;
use verona_tools::context::test_operation_id;

fn settings(root: PathBuf) -> Settings {
    Settings {
        enabled: true,
        worker: Some("/bin/sh".into()),
        retry_write_root: Some(root),
        ..Settings::default()
    }
}

#[test]
fn a_retry_must_be_separate_from_the_worker_and_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let nested = workspace.join("nested");
    fs::create_dir_all(&nested).unwrap();
    for bad in [
        PathBuf::from("relative"),
        workspace.clone(),
        nested,
        temp.path().to_owned(),
        temp.path().join("missing"),
        PathBuf::from("/bin"),
        PathBuf::from("/"),
    ] {
        assert!(settings(bad).configured(&workspace).is_err());
    }
    let mut disabled = settings(temp.path().to_owned());
    disabled.enabled = false;
    assert!(disabled.configured(&workspace).is_err());
}

fn answer(operation: OperationId, source: ApprovalSource) -> ApprovalOutcome {
    ApprovalOutcome {
        id: operation.into(),
        decision: ApprovalDecision::AllowOnce,
        source,
        remembered: None,
    }
}

#[test]
fn reject_fallbacks_mismatched_questions_retries_and_replaced_directories() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let outside = temp.path().join("other");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&outside).unwrap();
    let sandbox = settings(outside.clone())
        .configured(&workspace)
        .unwrap()
        .unwrap();
    let env = Arc::new(LocalEnvironment::new(&workspace).unwrap());
    let (operation, other) = (test_operation_id(1), test_operation_id(2));
    let approved = answer(operation, ApprovalSource::Approver);
    for mode in PermissionMode::ALL {
        let initial = sandbox.bind(Arc::<LocalEnvironment>::clone(&env), mode);
        assert_eq!(initial.shell.args.len(), 4);
        let grant = sandbox.approved_retry(&initial, mode, operation, &approved);
        if mode == PermissionMode::Plan {
            assert!(grant.is_none());
            continue;
        }
        let retry = grant.unwrap();
        assert_eq!(&retry.shell.args[..4], &initial.shell.args);
        assert_eq!(retry.shell.args[4], "--retry-write");
        assert_eq!(retry.shell.args[5], outside.canonicalize().unwrap());
        assert!(sandbox.write_offer(&retry, mode).is_none());
        assert!(
            sandbox
                .approved_retry(&initial, mode, other, &approved)
                .is_none()
        );
        for source in [
            ApprovalSource::Headless,
            ApprovalSource::TimedOut {
                after: std::time::Duration::ZERO,
            },
            ApprovalSource::Unavailable {
                reason: "closed".into(),
            },
        ] {
            assert!(
                sandbox
                    .approved_retry(&initial, mode, operation, &answer(operation, source))
                    .is_none()
            );
        }
    }

    let original = sandbox.bind(env, PermissionMode::Default);
    assert!(
        sandbox
            .write_offer(&original, PermissionMode::Default)
            .is_some()
    );
    fs::rename(&outside, temp.path().join("moved")).unwrap();
    fs::create_dir(&outside).unwrap();
    assert!(
        sandbox
            .approved_retry(&original, PermissionMode::Default, operation, &approved)
            .is_none()
    );
}

proptest! {
    #[test]
    fn only_failed_commands_with_denial_diagnostics_can_prompt(
        status in -1i64..=260,
        suffix in prop::sample::select(vec!["Permission denied","Operation not permitted","invalid input"]),
    ) {
        let text = format!("/bin/sh: cannot write file: {suffix}\n");
        let eligible = (1..=255).contains(&status) && status != 125 && suffix != "invalid input";
        prop_assert_eq!(likely_denial(status, &text), eligible);
    }
}
