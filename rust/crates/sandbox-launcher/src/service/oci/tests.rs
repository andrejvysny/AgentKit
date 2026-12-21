use std::collections::BTreeMap;

use super::*;

fn info(runsc: Option<RuntimeArgs>) -> RuntimeInfo {
    let mut runtimes = BTreeMap::from([("runc".to_owned(), RuntimeArgs::NotShown)]);
    if let Some(args) = runsc {
        runtimes.insert(RUNSC.to_owned(), args);
    }
    RuntimeInfo {
        runtimes,
        default_runtime: Some("runc".to_owned()),
    }
}

fn shown(args: &[&str]) -> RuntimeArgs {
    RuntimeArgs::Shown(args.iter().map(|arg| (*arg).to_owned()).collect())
}

const RUNSC_FIXED: OciRuntimeChoice = OciRuntimeChoice::Fixed(OciRuntime::Runsc);

#[test]
fn runsc_is_chosen_only_when_listed() {
    for choice in [RUNSC_FIXED, OciRuntimeChoice::Auto] {
        for created in [false, true] {
            let listed = info(Some(shown(&["--host-uds=open", "--oci-seccomp"])));
            assert_eq!(
                choose(choice, &listed, created),
                Ok(Some(OciRuntime::Runsc))
            );
        }
    }
    let problem = choose(RUNSC_FIXED, &info(None), false).unwrap_err();
    assert!(
        problem.contains("lists no runtime named runsc"),
        "{problem}"
    );
    // An answer that lists no runtimes at all is "not listed" too.
    let problem = choose(RUNSC_FIXED, &RuntimeInfo::default(), false).unwrap_err();
    assert!(
        problem.contains("lists no runtime named runsc"),
        "{problem}"
    );
}

#[test]
fn auto_falls_back_only_before_runsc_was_used() {
    assert_eq!(choose(OciRuntimeChoice::Auto, &info(None), false), Ok(None));
    let problem = choose(OciRuntimeChoice::Auto, &info(None), true).unwrap_err();
    assert!(problem.contains("no longer lists runsc"), "{problem}");
    assert!(problem.contains("\"runc\""), "{problem}");
}

#[test]
fn runsc_arguments_that_open_host_sockets_are_refused_not_passed_over() {
    for args in [
        shown(&["--host-uds=create"]),
        shown(&["--host-uds=all"]),
        shown(&["-host-uds=all"]),
        shown(&["--host-uds", "create"]),
        shown(&["-host-uds", "all"]),
        shown(&["--host-uds="]),
        shown(&["--host-uds=open", "--host-uds=all"]),
        shown(&["--host-uds=OPEN"]),
        shown(&["--host-uds", "--oci-seccomp"]),
        shown(&["--host-uds"]),
        shown(&["--host-uds=open"]),
        shown(&["--host-uds=open", "--ignore-cgroups", "--oci-seccomp"]),
        shown(&["--oci-seccomp"]),
        shown(&[]),
        RuntimeArgs::NotShown,
        RuntimeArgs::Unreadable,
    ] {
        for choice in [RUNSC_FIXED, OciRuntimeChoice::Auto] {
            let refused = choose(choice, &info(Some(args.clone())), false);
            assert!(refused.is_err(), "{args:?} under {choice:?}: {refused:?}");
        }
    }
}

#[test]
fn runsc_arguments_that_keep_host_sockets_out_are_accepted() {
    for args in [
        shown(&["--host-uds=open", "--oci-seccomp"]),
        shown(&["--oci-seccomp", "--host-uds=open"]),
    ] {
        assert_eq!(
            choose(RUNSC_FIXED, &info(Some(args.clone())), false),
            Ok(Some(OciRuntime::Runsc)),
            "{args:?}"
        );
    }
}

#[test]
fn banner_names_are_plain_and_bounded() {
    assert!(plain_name("runc"));
    assert!(plain_name("io.containerd.runc.v2"));
    assert!(!plain_name(""));
    assert!(!plain_name("run c"));
    assert!(!plain_name("/usr/bin/runc"));
    assert!(!plain_name(&"r".repeat(DESCRIBE_TEXT_MAX_BYTES + 1)));
}

#[test]
fn the_unmet_lists_are_sorted_and_bounded() {
    for list in [SHARED_KERNEL_UNMET, USER_SPACE_KERNEL_UNMET] {
        assert!(list.len() <= agentkit_sandbox_proto::launcher::DESCRIBE_UNMET_MAX);
        assert!(
            !list.contains(&RecordedItem::R1),
            "R-1 holds for containers"
        );
        assert!(
            !list.contains(&RecordedItem::R4),
            "R-4 holds for containers"
        );
    }
    assert!(USER_SPACE_KERNEL_UNMET.contains(&RecordedItem::R8));
    assert!(!SHARED_KERNEL_UNMET.contains(&RecordedItem::R8));
}
