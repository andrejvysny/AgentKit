//! Image attachments (ADR 0048): launch shape untouched, stdin frame
//! carries the blocks, and every unresolved path refuses.

use std::path::PathBuf;

use agentkit_native::{
    CapabilityState, CodingPermissionMode, ImageInput, McpEndpointSpec, NativeBackend,
    NativeExecutionTarget, NativeProfile, ResolvedImage, TurnInput, TurnResume, sha256_hex,
};
use serde_json::Value;

use super::build_launch_plan;
use super::coding_tests::{broker, coding_target};
use super::tests_exports::{MCP_TARGET_FLAGS, plain_target, snap, turn_input};
use crate::backend::ClaudeCodeBackend;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage";

fn image() -> ImageInput {
    ImageInput {
        reference: "file-1".into(),
        media_type: "image/png".into(),
        content_identity: sha256_hex(PNG),
    }
}

fn resolved() -> ResolvedImage {
    ResolvedImage {
        media_type: "image/png".into(),
        bytes: PNG.to_vec(),
    }
}

fn enable_images(target: &NativeExecutionTarget) -> NativeExecutionTarget {
    let mut target = target.clone();
    target.content.images = true;
    target.capabilities.flags.insert(
        "image-input".into(),
        CapabilityState::Capable {
            reason: "floor met".into(),
        },
    );
    target
}

fn exact() -> TurnInput {
    turn_input(TurnResume::Exact {
        vendor_session_id: "sess-1".into(),
    })
}

fn with_image(mut input: TurnInput) -> TurnInput {
    input.images.push(image());
    input
}

fn owned_mcp() -> (NativeExecutionTarget, McpEndpointSpec) {
    let mut target = plain_target("/usr/local/bin/claude");
    target.profile = NativeProfile::OwnedMcpChat;
    target.capabilities = snap(MCP_TARGET_FLAGS);
    let endpoint = McpEndpointSpec {
        server_name: "onemind".into(),
        broker_tool_names: vec!["mcp__onemind__search".into()],
        stdio_command: Some(vec!["/bin/bridge".into()]),
        http_url: None,
        auth_token: None,
        permission_prompt_tool: None,
    };
    (target, endpoint)
}

/// Images never reach argv, env or `config_identity`: the text-only plan on
/// the original target, the text-only plan on an image-enabled target and
/// the image plan are identical.
#[test]
fn images_leave_argv_and_config_identity_unchanged() {
    let (mcp_target, mcp_endpoint) = owned_mcp();
    let coding_endpoint = broker();
    let cases: [(NativeExecutionTarget, Option<&McpEndpointSpec>); 3] = [
        (plain_target("/usr/local/bin/claude"), None),
        (mcp_target, Some(&mcp_endpoint)),
        (
            coding_target(CodingPermissionMode::Ask),
            Some(&coding_endpoint),
        ),
    ];
    for (target, mcp) in cases {
        let run_dir = PathBuf::from("/run/x");
        let baseline = build_launch_plan(&target, &exact(), mcp, run_dir.clone()).unwrap();
        let enabled = enable_images(&target);
        for input in [exact(), with_image(exact())] {
            let plan = build_launch_plan(&enabled, &input, mcp, run_dir.clone()).unwrap();
            assert_eq!(plan.argv, baseline.argv, "{:?}", target.profile);
            assert_eq!(plan.env, baseline.env, "{:?}", target.profile);
            assert_eq!(
                plan.fingerprint, baseline.fingerprint,
                "{:?}",
                target.profile
            );
        }
    }
}

/// A screenshot sent without text is admissible; empty text with no images
/// and no context still refuses.
#[test]
fn image_only_turns_plan_and_empty_turns_refuse() {
    let target = enable_images(&plain_target("/usr/local/bin/claude"));
    let mut input = with_image(exact());
    input.text = "  ".into();
    build_launch_plan(&target, &input, None, "/run/x".into()).expect("image-only turn plans");
    input.images.clear();
    let refusal =
        build_launch_plan(&target, &input, None, "/run/x".into()).expect_err("nothing to send");
    assert_eq!(refusal.code, "empty_input");
}

#[test]
fn plan_refuses_images_the_target_does_not_admit() {
    let target = plain_target("/usr/local/bin/claude");
    let refusal = build_launch_plan(&target, &with_image(exact()), None, "/run/x".into())
        .expect_err("text-only policy");
    assert_eq!(refusal.code, "image_input_not_enabled");

    let mut unsupported = enable_images(&target);
    unsupported.capabilities.flags.insert(
        "image-input".into(),
        CapabilityState::Unsupported {
            reason: "outside this delivery".into(),
        },
    );
    let refusal = build_launch_plan(&unsupported, &with_image(exact()), None, "/run/x".into())
        .expect_err("unsupported capability");
    assert_eq!(refusal.code, "capability_unsupported");
}

#[test]
fn encoded_frame_carries_the_image_block_and_the_rendered_prompt() {
    let backend = ClaudeCodeBackend::new("/tmp/unused");
    let mut input = with_image(exact());
    input.context_blocks.push(agentkit_native::ContextBlock {
        kind: "attachment".into(),
        content_identity: "file:2@r1".into(),
        text: "CTX".into(),
    });
    let bytes = backend
        .encode_input_with_images(&input, &[resolved()])
        .unwrap();
    let frame: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
    let content = frame["message"]["content"].as_array().expect("block array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["source"]["type"], "base64");
    assert_eq!(content[0]["source"]["media_type"], "image/png");
    assert_eq!(content[0]["source"]["data"], "iVBORw0KGgppbWFnZQ==");
    assert_eq!(content[1]["type"], "text");
    let text = content[1]["text"].as_str().unwrap();
    assert!(text.contains("identity=\"file:2@r1\"") && text.ends_with("hello"));
}

#[test]
fn text_only_encoding_is_unchanged_and_unresolved_images_refuse() {
    let backend = ClaudeCodeBackend::new("/tmp/unused");
    assert_eq!(
        backend.encode_input_with_images(&exact(), &[]).unwrap(),
        backend.encode_input(&exact()).unwrap()
    );
    assert_eq!(
        backend.encode_input(&exact()).unwrap(),
        b"{\"type\":\"user\",\"client_composed\":true,\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n"
    );
    let input = with_image(exact());
    for refusal in [
        backend.encode_input(&input).unwrap_err(),
        backend.encode_input_with_images(&input, &[]).unwrap_err(),
        backend
            .encode_input_with_images(&exact(), &[resolved()])
            .unwrap_err(),
    ] {
        assert_eq!(refusal.code, "image_input_unresolved");
    }
}
