use std::path::PathBuf;

use agentkit_sandbox_proto::launcher::{
    Boundary, DESCRIBE_TEXT_MAX_BYTES, DESCRIBE_UNMET_MAX, Description, RecordedItem as WireItem,
};
use agentkit_workspaces::{RecordedItem, SandboxBoundary, SandboxError};

use super::checked;
use crate::config::ContainerBackendConfig;

fn config(digest: Option<&str>) -> ContainerBackendConfig {
    let mut config = ContainerBackendConfig::new(
        PathBuf::from("/run/launcher.sock"),
        PathBuf::from("/run/machines"),
    );
    config.image_digest = digest.map(str::to_owned);
    config.retained_image_digests = vec!["sha256:old".to_owned()];
    config
}

fn description(boundary: Boundary, unmet: Vec<WireItem>) -> Description {
    Description {
        boundary,
        runtime: "runsc".to_owned(),
        runtime_version: "20261101".to_owned(),
        image_digest: "sha256:new".to_owned(),
        unmet,
    }
}

#[test]
fn a_known_answer_fills_the_boundary_and_the_unmet_items_in_order() {
    let described = checked(
        &config(Some("sha256:new")),
        &description(
            Boundary::UserSpaceKernel,
            vec![WireItem::R9, WireItem::R4, WireItem::R9],
        ),
    )
    .unwrap();
    assert_eq!(described.boundary, SandboxBoundary::UserSpaceKernel);
    assert!(described.boundary_verified);
    assert_eq!(described.unmet, vec![RecordedItem::R4, RecordedItem::R9]);
    assert!(!described.enforces_disk_quota);
}

#[test]
fn an_unknown_boundary_is_refused() {
    // ADR 0052 C-24: an unknown boundary keeps the sandbox off.
    let error = checked(&config(None), &description(Boundary::Unknown, Vec::new())).unwrap_err();
    assert!(
        matches!(&error, SandboxError::Unavailable { reason } if reason.contains("boundary")),
        "{error:?}"
    );
}

#[test]
fn an_unknown_item_reads_as_the_weakest_boundary_unverified() {
    let answer = description(Boundary::MicroVm, vec![WireItem::Unknown, WireItem::R2]);
    let described = checked(&config(None), &answer).unwrap();
    assert_eq!(described.boundary, SandboxBoundary::SharedKernel);
    assert!(!described.boundary_verified);
}

#[test]
fn an_image_the_configuration_does_not_accept_is_refused() {
    let mut answer = description(Boundary::MicroVm, Vec::new());
    answer.image_digest = "sha256:other".to_owned();
    let error = checked(&config(Some("sha256:new")), &answer).unwrap_err();
    assert!(
        matches!(&error, SandboxError::Unavailable { reason }
            if reason.contains("sha256:other") && reason.contains("sha256:new")),
        "{error:?}"
    );
    answer.image_digest = "sha256:old".to_owned();
    assert!(checked(&config(Some("sha256:new")), &answer).is_ok());
    answer.image_digest = "sha256:other".to_owned();
    assert!(checked(&config(None), &answer).is_ok());
}

#[test]
fn oversized_answers_are_refused() {
    let mut answer = description(Boundary::MicroVm, Vec::new());
    answer.runtime = "x".repeat(DESCRIBE_TEXT_MAX_BYTES + 1);
    assert!(checked(&config(None), &answer).is_err());
    let answer = description(
        Boundary::MicroVm,
        vec![WireItem::R1; DESCRIBE_UNMET_MAX + 1],
    );
    assert!(checked(&config(None), &answer).is_err());
}
