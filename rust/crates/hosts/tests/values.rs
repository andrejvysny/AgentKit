//! Construction rules of the context's values: what a path, a target or
//! an id may be.

use agentkit_hosts::{HostError, HostId, HostTarget, OperationId, RelPath, RemoteRoot, Sha256};

#[test]
fn roots_are_absolute_normalized_and_never_slash() {
    assert_eq!(RemoteRoot::parse("/srv/app/").unwrap().as_str(), "/srv/app");
    for bad in [
        "",
        "srv",
        "/",
        "//",
        "/srv/../etc",
        "/srv/./app",
        "/srv//app",
        "/srv/\napp",
    ] {
        assert!(RemoteRoot::parse(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn roots_overlap_by_whole_segments() {
    let root = |p: &str| RemoteRoot::parse(p).unwrap();
    assert!(root("/srv/app").overlaps(&root("/srv/app")));
    assert!(root("/srv/app").overlaps(&root("/srv/app/sub")));
    assert!(root("/srv/app/sub").overlaps(&root("/srv")));
    assert!(!root("/srv/app").overlaps(&root("/srv/application")));
    assert!(!root("/srv/a").overlaps(&root("/srv/b")));
}

#[test]
fn relative_paths_have_one_spelling() {
    assert!(RelPath::parse("").unwrap().is_root());
    assert_eq!(
        RelPath::parse("src/main.rs").unwrap().as_str(),
        "src/main.rs"
    );
    for bad in ["/etc", "../x", "a/../b", "./a", "a/", "a//b", "a/\0"] {
        assert!(RelPath::parse(bad).is_err(), "{bad:?}");
    }
    let root = RemoteRoot::parse("/srv/app").unwrap();
    assert_eq!(root.join(&RelPath::root()), "/srv/app");
    assert_eq!(root.join(&RelPath::parse("a/b").unwrap()), "/srv/app/a/b");
    assert_eq!(
        RelPath::parse("a").unwrap().child("b").unwrap().as_str(),
        "a/b"
    );
    assert!(RelPath::root().child("x/y").is_err());
}

#[test]
fn targets_refuse_option_like_and_malformed_values() {
    let host = HostId::parse("h1").unwrap();
    assert!(HostTarget::new(host.clone(), "build.example", 22, "agent").is_ok());
    for (hostname, port, user) in [
        ("-oProxyCommand=x", 22, "agent"),
        ("build.example", 22, "-agent"),
        ("build example", 22, "agent"),
        ("build.example", 0, "agent"),
        ("", 22, "agent"),
        ("build.example", 22, "a@b"),
    ] {
        assert!(
            HostTarget::new(host.clone(), hostname, port, user).is_err(),
            "{hostname:?} {port} {user:?}"
        );
    }
}

#[test]
fn ids_and_digests_are_validated() {
    assert!(OperationId::parse("exec_01").is_ok());
    assert!(OperationId::parse("").is_err());
    assert!(OperationId::parse("a b").is_err());
    let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(
        OperationId::parse(digest).is_ok(),
        "a governance execution id"
    );
    assert!(HostId::parse("01937a6e-0000-7000-8000-000000000000").is_ok());
    for bad in [
        "../x", "..", ".", "a/b", "-rf", ".hidden", "a\\b", "a:b", "é",
    ] {
        assert!(OperationId::parse(bad).is_err(), "{bad:?}");
        assert!(HostId::parse(bad).is_err(), "{bad:?}");
    }
    assert!(HostId::parse("x".repeat(129)).is_err());
    assert!(Sha256::parse("A".repeat(64)).is_err());
    assert!(Sha256::parse("a".repeat(63)).is_err());
    assert_eq!(
        Sha256::of(b"abc").as_str(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn failure_codes_are_stable() {
    let id = OperationId::parse("op").unwrap();
    assert_eq!(
        HostError::Uncertain(id.clone()).code(),
        "remote_operation_uncertain"
    );
    assert_eq!(
        HostError::OutsideRoot(RelPath::parse("x").unwrap()).code(),
        "remote_outside_root"
    );
    assert!(!HostError::Uncertain(id).nothing_sent());
}

#[test]
fn a_credential_never_prints_its_key() {
    let credential = agentkit_hosts::HostCredential::ed25519(b"secret-key-bytes".to_vec());
    let printed = format!("{credential:?}");
    assert!(!printed.contains("secret"), "{printed}");
}
