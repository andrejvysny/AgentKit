//! Byte-identity goldens for the host launch shapes (ADR 0055 acceptance
//! 4): the bound Coding branch must leave every host-mode Coding and Chat
//! launch exactly as it was. The digests below were captured on the tree
//! before the bound branch existed, then re-captured after its merge with
//! caa5c77, which deliberately pins `plansDirectory` in every launch and
//! asks before Bash in plan mode. Argv, env and fingerprints did not change.

use std::path::PathBuf;

use agentkit_native::{CodingPermissionMode, NativeProfile, TurnResume, canonical_digest};
use serde_json::json;

use super::coding_tests::{broker as coding_broker, coding_target};
use super::tests_exports::{MCP_TARGET_FLAGS, plain_target, snap, turn_input};
use super::{build_launch_plan, pinned_settings_json};

fn exact() -> agentkit_native::TurnInput {
    turn_input(TurnResume::Exact {
        vendor_session_id: "8d0c5c3e-1f7a-4a53-9a43-6f0a1f2b3c4d".into(),
    })
}

fn mcp_broker() -> agentkit_native::McpEndpointSpec {
    let mut spec = coding_broker();
    spec.permission_prompt_tool = None;
    spec
}

/// Everything a launch hands the CLI, reduced to one digest.
fn shape(
    target: &agentkit_native::NativeExecutionTarget,
    mcp: Option<&agentkit_native::McpEndpointSpec>,
) -> (String, String) {
    let plan = build_launch_plan(target, &exact(), mcp, PathBuf::from("/run/c/attempt")).unwrap();
    let whole = json!({
        "argv": plan.argv,
        "env": plan.env,
        "cwd": plan.cwd.display().to_string(),
        "settings": pinned_settings_json(target),
        "fingerprint": plan.fingerprint,
        "policy": format!("{:?}", plan.permission_policy),
        "turns": plan.max_vendor_turns,
        "session": plan.native_session_id,
    });
    (canonical_digest(&whole), plan.fingerprint)
}

fn cases() -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    let plain = plain_target("/usr/local/bin/claude");
    let (whole, fp) = shape(&plain, None);
    out.push(("plainChat", whole, fp));

    let mut mcp = plain_target("/usr/local/bin/claude");
    mcp.profile = NativeProfile::OwnedMcpChat;
    mcp.capabilities = snap(MCP_TARGET_FLAGS);
    let (whole, fp) = shape(&mcp, Some(&mcp_broker()));
    out.push(("ownedMcpChat", whole, fp));

    for (name, mode) in [
        ("coding.ask", CodingPermissionMode::Ask),
        ("coding.autoEdit", CodingPermissionMode::AutoEdit),
        ("coding.fullAuto", CodingPermissionMode::FullAuto),
        ("coding.plan", CodingPermissionMode::Plan),
    ] {
        let (whole, fp) = shape(&coding_target(mode), Some(&coding_broker()));
        out.push((name, whole, fp));
    }
    let mut denied = coding_target(CodingPermissionMode::AutoEdit);
    denied.coding.as_mut().unwrap().deny = vec!["Read(./.env)".into()];
    let (whole, fp) = shape(&denied, Some(&coding_broker()));
    out.push(("coding.deny", whole, fp));
    out
}

#[test]
fn host_launch_shapes_are_byte_identical_to_before_the_bound_branch() {
    let expected: &[(&str, &str, &str)] = &[
        (
            "plainChat",
            "078df9d4bb45f3f9fa2e709b2bdd75f0ed2fdb05117c24af301c4f4a23c0da4e",
            "710f9c96e91319c582503c27df1bb106822006386f3a97502c491943f5534fee",
        ),
        (
            "ownedMcpChat",
            "2aeb8520f559d1002841a749bfe96109b161d9c34140c8d0d1d33a0b44de9691",
            "7b1d14a403ced353f99389607685c0447e98098457abb58f8dfcd0add8baede5",
        ),
        (
            "coding.ask",
            "7c989d6e91f919ab1f8a1b0afe9c216fb969e2d603f202fe59f9f69d6d5c21c2",
            "e02104088a0c96092edda8951742dbda5184c5d02cdd515a1c19f65a7d5759c3",
        ),
        (
            "coding.autoEdit",
            "920bebe9f855b1cd014eac5132debc7830fdabde24045030e33fb8628429b77a",
            "6223bc2e7fca980722f4a7e8d7fc25f177d2a39f7b46b3489b57595b2235acad",
        ),
        (
            "coding.fullAuto",
            "f1a881c0e6707c5057bf8d47c2722ed101cbb2c1124adcbd2d90f12acb57074f",
            "3b10d777472730e17f4331bc3822984b3a7251a1ea909ce080d097bdd6bfe0cb",
        ),
        (
            "coding.plan",
            "79d3304e21f050d38e55fee5861bb01810a1b135785f271f71cc732839acfa36",
            "5986eec468227fe5ea403e9b95146f12542adcc2d091a42f33e0c0596a7b0999",
        ),
        (
            "coding.deny",
            "053fff6d262f62b8e0034d0b975b6718ae3de4dc13908632ab3ed156851cafaa",
            "6223bc2e7fca980722f4a7e8d7fc25f177d2a39f7b46b3489b57595b2235acad",
        ),
    ];
    let got = cases();
    assert_eq!(got.len(), expected.len());
    for ((name, whole, fp), (e_name, e_whole, e_fp)) in got.iter().zip(expected) {
        assert_eq!(name, e_name);
        assert_eq!(whole, e_whole, "{name}: launch shape changed");
        assert_eq!(fp, e_fp, "{name}: config identity changed");
    }
}
