use serde_json::{Map, Value};

use super::*;

/// The upstream profile, byte for byte (see the module comment).
const UPSTREAM: &str = include_str!("moby-default-v0.3.0.json");

/// Syscalls no allow rule may name, whatever its conditions.
const DENIED: [&str; 11] = [
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "bpf",
    "userfaultfd",
    "perf_event_open",
    "keyctl",
    "add_key",
    "request_key",
    "unshare",
    "setns",
];
/// Namespace flags `clone` may not carry: the `CLONE_NEW*` mask of the
/// upstream rule.
const CLONE_NEW_MASK: u64 = 2_114_060_288;
const ENOSYS: u64 = 38;

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("the profile is JSON")
}

fn rules(profile: &Value) -> &Vec<Value> {
    profile["syscalls"].as_array().expect("a syscalls list")
}

fn names(rule: &Value) -> Vec<&str> {
    rule["names"]
        .as_array()
        .expect("a names list")
        .iter()
        .map(|name| name.as_str().expect("a syscall name"))
        .collect()
}

fn is_allow(rule: &Value) -> bool {
    rule["action"] == "SCMP_ACT_ALLOW"
}

fn caps_gated(rule: &Value) -> bool {
    rule["includes"]["caps"]
        .as_array()
        .is_some_and(|caps| !caps.is_empty())
}

/// The changes the module comment lists, applied to the upstream profile.
fn derive(upstream: &Value) -> Value {
    let mut profile = upstream.clone();
    let mut kept = Vec::new();
    for rule in rules(upstream) {
        let mut rule = rule.clone();
        let unfiltered_clone = caps_gated(&rule);
        if is_allow(&rule) {
            let remaining: Vec<Value> = names(&rule)
                .into_iter()
                .filter(|name| {
                    !DENIED.contains(name)
                        && !(unfiltered_clone && matches!(*name, "clone" | "clone3"))
                })
                .map(Value::from)
                .collect();
            if remaining.is_empty() {
                continue;
            }
            rule["names"] = Value::Array(remaining);
        }
        let only_clone = names(&rule)
            .iter()
            .all(|name| matches!(*name, "clone" | "clone3"));
        if only_clone && let Some(excludes) = rule.get_mut("excludes") {
            let excludes: &mut Map<String, Value> =
                excludes.as_object_mut().expect("excludes is an object");
            excludes.remove("caps");
            if excludes.is_empty() {
                rule.as_object_mut()
                    .expect("a rule is an object")
                    .remove("excludes");
            }
        }
        kept.push(rule);
    }
    profile["syscalls"] = Value::Array(kept);
    profile
}

/// The pinned profile is the upstream one with exactly the listed changes.
#[test]
fn profile_is_upstream_with_the_listed_removals() {
    assert_eq!(parse(PROFILE), derive(&parse(UPSTREAM)));
}

/// The upstream file is the one the module comment names: Docker's
/// default, which denies by default and has the cap-gated rules the
/// derivation removes.
#[test]
fn upstream_fixture_is_the_moby_default() {
    let upstream = parse(UPSTREAM);
    assert_eq!(upstream["defaultAction"], "SCMP_ACT_ERRNO");
    let gated: Vec<&str> = rules(&upstream)
        .iter()
        .filter(|rule| is_allow(rule) && caps_gated(rule))
        .flat_map(names)
        .collect();
    for name in [
        "bpf",
        "perf_event_open",
        "unshare",
        "setns",
        "clone",
        "clone3",
    ] {
        assert!(gated.contains(&name), "{name} not cap-gated upstream");
    }
}

#[test]
fn profile_denies_by_default() {
    let profile = parse(PROFILE);
    assert_eq!(profile["defaultAction"], "SCMP_ACT_ERRNO");
    // EPERM, as upstream.
    assert_eq!(profile["defaultErrnoRet"], 1);
    for rule in rules(&profile) {
        let action = rule["action"].as_str().unwrap();
        assert!(
            matches!(action, "SCMP_ACT_ALLOW" | "SCMP_ACT_ERRNO"),
            "unexpected action {action}"
        );
    }
}

#[test]
fn profile_allows_none_of_the_denied_syscalls() {
    let profile = parse(PROFILE);
    for rule in rules(&profile).iter().filter(|rule| is_allow(rule)) {
        for name in names(rule) {
            assert!(!DENIED.contains(&name), "{name} allowed by {rule}");
        }
    }
}

/// `clone` only without namespace flags, `clone3` only as `ENOSYS`, both
/// whatever the capabilities.
#[test]
fn profile_allows_no_namespace_creation() {
    let profile = parse(PROFILE);
    let rules = rules(&profile);
    let clone_rules: Vec<&Value> = rules
        .iter()
        .filter(|rule| names(rule).contains(&"clone"))
        .collect();
    assert!(!clone_rules.is_empty());
    for rule in clone_rules {
        assert_eq!(names(rule), ["clone"], "{rule}");
        assert!(is_allow(rule));
        let args = rule["args"].as_array().expect("clone is argument-filtered");
        assert_eq!(args.len(), 1, "{rule}");
        assert_eq!(args[0]["op"], "SCMP_CMP_MASKED_EQ");
        assert_eq!(args[0]["value"], CLONE_NEW_MASK);
        assert!(rule["excludes"].get("caps").is_none(), "{rule}");
        assert!(rule["includes"].get("caps").is_none(), "{rule}");
    }
    let clone3_rules: Vec<&Value> = rules
        .iter()
        .filter(|rule| names(rule).contains(&"clone3"))
        .collect();
    assert_eq!(clone3_rules.len(), 1);
    let rule = clone3_rules[0];
    assert_eq!(names(rule), ["clone3"]);
    assert_eq!(rule["action"], "SCMP_ACT_ERRNO");
    assert_eq!(rule["errnoRet"], ENOSYS);
    assert!(rule.get("includes").is_none() && rule.get("excludes").is_none());
}

#[test]
fn security_opt_carries_the_profile_inline() {
    let option = security_opt(&Delivery::Inline);
    let profile = option.strip_prefix("seccomp=").expect("the seccomp key");
    assert!(profile.trim_start().starts_with('{'));
    assert_eq!(parse(profile), parse(PROFILE));
}

#[test]
fn security_opt_carries_the_file_path() {
    let option = security_opt(&Delivery::File("/state/seccomp-profile.json".into()));
    assert_eq!(option, "seccomp=/state/seccomp-profile.json");
}

/// The file holds exactly the profile, is private to the launcher, and is
/// rewritten when someone changed it or put a link in its place.
#[test]
fn written_profile_is_the_pinned_one() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let state = std::fs::canonicalize(dir.path()).unwrap();
    let path = state.join(FILE_NAME);
    let delivery = write_profile(&state).unwrap();
    assert_eq!(delivery, Delivery::File(path.to_str().unwrap().into()));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PROFILE);
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

    std::fs::write(&path, "{}").unwrap();
    write_profile(&state).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PROFILE);

    let elsewhere = state.join("elsewhere.json");
    std::fs::write(&elsewhere, "{}").unwrap();
    std::fs::remove_file(&path).unwrap();
    symlink(&elsewhere, &path).unwrap();
    write_profile(&state).unwrap();
    assert!(!std::fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), PROFILE);
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "{}");
}
