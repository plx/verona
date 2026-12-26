//! Host boundary and mode-to-policy invariants for the shell sandbox (#215).

use super::*;
use proptest::prelude::*;
use std::{fs, os::unix::fs::symlink, sync::Arc};
use verona_exec::local::LocalEnvironment;
use verona_permissions::approval::{ApprovalDecision, ApprovalSource};
use verona_tools::context::test_operation_id;

#[test]
fn worker_must_be_absolute_and_separate_from_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    let local = root.join("worker");
    let alias = dir.path().join("alias");
    fs::create_dir(&root).unwrap();
    fs::write(&local, b"").unwrap();
    symlink(&local, &alias).unwrap();
    for path in [
        local,
        alias,
        dir.path().join("missing"),
        root.clone(),
        "relative".into(),
    ] {
        let error = Sandbox::new(&root, &path).unwrap_err();
        assert!(Settings::error_path(&error).unwrap().eq(["worker"]));
        if path == dir.path().join("missing") {
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
        }
    }
    let root_error = Sandbox::new(Path::new("/"), Path::new("/bin/sh")).unwrap_err();
    assert!(Settings::error_path(&root_error).is_none());
    assert!(Settings::default().configured(&root).unwrap().is_none());
}

proptest! {
    #[test]
    fn the_mode_never_expands_the_workspace(
        mode in proptest::sample::select(PermissionMode::ALL.to_vec()),
        name in "[a-zA-Z0-9 '$()_-]{1,28}",
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        let sandbox = Sandbox::new(&root, Path::new("/bin/sh")).unwrap();
        let env = Arc::new(LocalEnvironment::new(&root).unwrap());
        let binding = sandbox.bind(env, mode);
        let args = binding.shell.args;
        prop_assert_eq!(args.len(), 4);
        let canonical = root.canonicalize().unwrap();
        prop_assert_eq!(&args[1], canonical.as_os_str());
        prop_assert_eq!(&args[1], binding.root.as_os_str());
        let expected = if mode == PermissionMode::Plan { "--verona-nono-v2-read" } else { "--verona-nono-v2-write" };
        prop_assert_eq!(&args[0], expected);
    }
}

#[test]
fn only_exact_dns_names_can_be_configured() {
    let workspace = tempfile::tempdir().unwrap();
    for domain in [
        "",
        "localhost",
        ".org",
        "*",
        "*.example.org",
        "example.org.",
        "a..org",
        "docs.EXAMPLE",
        "-invalid.example",
        "invalid-.example",
        "docs.example:443",
        "https://docs.example",
        "docs.example/path",
        "127.0.0.1",
        "0x7f.0.0.0x1",
        "[::1]",
        "example.org@another.org",
        "é.example",
        "label_with_underscore.org",
        &format!("{}.org", "a".repeat(64)),
        &format!("{}org", "a.".repeat(126)),
    ] {
        let settings = Settings {
            enabled: true,
            worker: Some("/bin/sh".into()),
            network: BTreeMap::from([(domain.into(), NetworkRule::Allow)]),
            ..Settings::default()
        };
        let error = settings.configured(workspace.path()).unwrap_err();
        assert!(
            Settings::error_path(&error)
                .unwrap()
                .eq(["network", domain]),
            "{domain}"
        );
    }
}

#[test]
fn only_an_explicit_answer_can_satisfy_ask() {
    let workspace = tempfile::tempdir().unwrap();
    let settings = Settings {
        enabled: true,
        worker: Some("/bin/sh".into()),
        network: BTreeMap::from([
            ("review.example".into(), NetworkRule::Ask),
            ("offline.example".into(), NetworkRule::Deny),
            ("reader.example".into(), NetworkRule::Allow),
        ]),
        ..Settings::default()
    };
    let sandbox = settings.configured(workspace.path()).unwrap().unwrap();
    let env = Arc::new(LocalEnvironment::new(workspace.path()).unwrap());
    let review = test_operation_id(1);
    for mode in PermissionMode::ALL {
        let grant = |domain, approval| {
            sandbox
                .bind_egress(
                    Arc::<LocalEnvironment>::clone(&env),
                    mode,
                    domain,
                    review,
                    approval,
                )
                .egress
                .is_some()
        };
        let answer = ApprovalOutcome {
            id: review.into(),
            decision: ApprovalDecision::AllowOnce,
            source: ApprovalSource::Approver,
            remembered: None,
        };
        let fallback = ApprovalOutcome {
            source: ApprovalSource::Headless,
            ..answer.clone()
        };
        let denied = ApprovalOutcome {
            decision: ApprovalDecision::deny("No"),
            ..answer.clone()
        };
        assert!(!grant("offline.example", Some(&answer)));
        assert!(!grant("other.example", Some(&answer)));
        assert!(!grant("reader.example", Some(&denied)));
        assert_eq!(grant("reader.example", None), mode != PermissionMode::Plan);
        assert!(!grant("review.example", None));
        assert!(!grant("review.example", Some(&denied)));
        assert!(!grant("review.example", Some(&fallback)));
        let durable = ApprovalOutcome {
            decision: ApprovalDecision::AllowAndRemember {
                scope: verona_permissions::approval::RememberScope::Session,
            },
            ..answer.clone()
        };
        assert!(!grant("review.example", Some(&durable)));
        let wrong = ApprovalOutcome {
            id: "other".into(),
            ..answer.clone()
        };
        assert!(!grant("review.example", Some(&wrong)));
        assert_eq!(
            grant("review.example", Some(&answer)),
            mode != PermissionMode::Plan
        );
    }
}

#[test]
fn an_approval_for_another_operation_grants_no_egress() {
    let workspace = tempfile::tempdir().unwrap();
    let settings = Settings {
        enabled: true,
        worker: Some("/bin/sh".into()),
        network: BTreeMap::from([
            ("review.example".into(), NetworkRule::Ask),
            ("reader.example".into(), NetworkRule::Allow),
        ]),
        ..Settings::default()
    };
    let sandbox = settings.configured(workspace.path()).unwrap().unwrap();
    let env = Arc::new(LocalEnvironment::new(workspace.path()).unwrap());
    let (approved, other) = (test_operation_id(1), test_operation_id(2));
    let answer = ApprovalOutcome {
        id: approved.into(),
        decision: ApprovalDecision::AllowOnce,
        source: ApprovalSource::Approver,
        remembered: None,
    };
    for domain in ["review.example", "reader.example"] {
        let grant = |operation| {
            sandbox
                .bind_egress(
                    Arc::<LocalEnvironment>::clone(&env),
                    PermissionMode::Default,
                    domain,
                    operation,
                    Some(&answer),
                )
                .egress
                .is_some()
        };
        assert!(grant(approved), "{domain}");
        assert!(!grant(other), "{domain}");
    }
}

proptest! {
    #[test]
    fn network_rules_never_expand_to_subdomains_or_lookalikes(
        first in "[a-z][a-z0-9]{0,26}",
        suffix in "[a-z][a-z0-9]{0,26}"
    ) {
        let allowed = format!("{first}.example");
        let workspace = tempfile::tempdir().unwrap();
        let mut sandbox = Sandbox::new(workspace.path(), Path::new("/bin/sh")).unwrap();
        sandbox.network.insert(allowed.clone(), NetworkRule::Allow);
        prop_assert!(proxy::valid_domain(&allowed));
        prop_assert_eq!(sandbox.network_rule(&allowed), NetworkRule::Allow);
        for other in [format!("{suffix}.{allowed}"), format!("{allowed}.{suffix}"),
            format!("{suffix}{allowed}"), format!("{allowed}:{suffix}")] {
            prop_assert_eq!(sandbox.network_rule(&other), NetworkRule::Deny);
        }
    }
}

#[test]
fn write_retries_require_an_offline_original() {
    let workspace = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let sandbox = Settings {
        enabled: true,
        worker: Some("/bin/sh".into()),
        retry_write_root: Some(scratch.path().into()),
        network: BTreeMap::from([("docs.example".into(), NetworkRule::Allow)]),
    }
    .configured(workspace.path())
    .unwrap()
    .unwrap();
    let env = Arc::new(LocalEnvironment::new(workspace.path()).unwrap());
    let ordinary = sandbox.bind(
        Arc::<LocalEnvironment>::clone(&env),
        PermissionMode::Default,
    );
    assert!(
        sandbox
            .write_offer(&ordinary, PermissionMode::Default)
            .is_some()
    );
    let online = sandbox.bind_egress(
        env,
        PermissionMode::Default,
        "docs.example",
        test_operation_id(1),
        None,
    );
    assert!(online.egress.is_some());
    assert!(
        sandbox
            .write_offer(&online, PermissionMode::Default)
            .is_none()
    );
}
