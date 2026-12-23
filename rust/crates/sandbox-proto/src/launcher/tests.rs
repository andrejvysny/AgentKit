use std::io::Cursor;

use serde_json::json;

use super::*;
use crate::frame::{Frame, parse_control, read_frame, write_frame};

fn through_wire<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
    let mut wire = Vec::new();
    let frame = Frame::Control(serde_json::to_string(value).unwrap());
    write_frame(&mut wire, &frame).unwrap();
    let Some(Frame::Control(json)) = read_frame(&mut Cursor::new(wire)).unwrap() else {
        panic!("expected one control frame");
    };
    parse_control(&json).unwrap()
}

fn requests() -> Vec<Request> {
    let ws = || "019a7c3e-ws".to_string();
    vec![
        Request::Ensure {
            workspace_id: ws(),
            generation: 2,
            fence_epoch: 7,
            image_digest: "sha256:00".into(),
            tier: Tier {
                cpus_milli: 2000,
                memory_bytes: 2 << 30,
                pids: 512,
            },
        },
        Request::Fence {
            workspace_id: ws(),
            fence_epoch: u64::MAX,
        },
        Request::Stop {
            workspace_id: ws(),
            generation: u64::MAX,
            grace_ms: 5000,
            if_epoch: None,
        },
        Request::Stop {
            workspace_id: ws(),
            generation: 1,
            grace_ms: 0,
            if_epoch: Some(7),
        },
        Request::Inspect { workspace_id: ws() },
        Request::Usage { workspace_id: ws() },
        Request::ResetHome { workspace_id: ws() },
        Request::Destroy { workspace_id: ws() },
        Request::Inventory,
        Request::Describe,
    ]
}

fn replies() -> Vec<Reply> {
    let mut replies = vec![
        Reply::Ensured {
            container_id: "c0ffee".into(),
            channel_token: "t0k3n".into(),
        },
        Reply::Fenced { current: u64::MAX },
        Reply::Stopped {
            proven: true,
            reason: None,
        },
        Reply::Stopped {
            proven: false,
            reason: Some("runtime unreachable".into()),
        },
        Reply::Inspected {
            running: Some(3),
            stopped_through: Some(2),
        },
        Reply::Inspected {
            running: None,
            stopped_through: None,
        },
        Reply::Usage {
            workspace_bytes: 1,
            home_bytes: u64::MAX,
        },
        Reply::Inventory {
            workspaces: vec![
                HeldWorkspace {
                    workspace_id: "019a7c3e-ws".into(),
                    running: Some(3),
                    has_storage: true,
                },
                HeldWorkspace {
                    workspace_id: "019a7c3e-old".into(),
                    running: None,
                    has_storage: true,
                },
            ],
        },
        Reply::Inventory { workspaces: vec![] },
        Reply::Described(Description {
            boundary: Boundary::UserSpaceKernel,
            runtime: "runsc".into(),
            runtime_version: "release-20251201.0".into(),
            image_digest: "sha256:00".into(),
            unmet: vec![RecordedItem::R2, RecordedItem::R3, RecordedItem::R5],
        }),
        Reply::Done,
    ];
    for code in [
        LauncherErrorCode::StaleGeneration { current: u64::MAX },
        LauncherErrorCode::Busy,
        LauncherErrorCode::NotFound,
        LauncherErrorCode::InvalidRequest,
        LauncherErrorCode::RuntimeFailed,
        LauncherErrorCode::ImageMismatch,
    ] {
        replies.push(Reply::Error(LauncherError {
            code,
            message: "m".into(),
        }));
    }
    replies
}

#[test]
fn launcher_tags_are_versioned_and_legacy_tags_do_not_parse() {
    let v3 = serde_json::to_value(Request::Stop {
        workspace_id: "ws-1".into(),
        generation: 1,
        grace_ms: 0,
        if_epoch: None,
    })
    .unwrap();
    assert_eq!(v3["type"], "v3_stop");
    assert!(
        serde_json::from_value::<Request>(json!({
            "type": "stop",
            "workspace_id": "ws-1",
            "generation": 1,
            "grace_ms": 0
        }))
        .is_err()
    );

    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum LegacyRequest {
        Stop {
            workspace_id: String,
            generation: u64,
            grace_ms: u64,
            #[serde(default)]
            if_epoch: Option<u64>,
        },
    }
    assert!(serde_json::from_value::<LegacyRequest>(v3).is_err());
}

#[test]
fn every_request_round_trips() {
    for (id, body) in requests().into_iter().enumerate() {
        let envelope = RequestEnvelope::new(id as u64, body);
        assert_eq!(through_wire(&envelope), envelope);
    }
}

#[test]
fn every_reply_round_trips() {
    for body in replies() {
        let envelope = ReplyEnvelope::new(7, body);
        assert_eq!(through_wire(&envelope), envelope);
    }
}

#[test]
fn wire_shapes_are_tagged_snake_case() {
    let reset = Request::ResetHome {
        workspace_id: "019a7c3e-ws".into(),
    };
    assert_eq!(
        serde_json::to_value(RequestEnvelope::new(4, reset)).unwrap(),
        json!({"id": 4, "body": {"type": "v3_reset_home", "workspace_id": "019a7c3e-ws"}})
    );
    let fence = Request::Fence {
        workspace_id: "019a7c3e-ws".into(),
        fence_epoch: 9,
    };
    assert_eq!(
        serde_json::to_value(RequestEnvelope::new(4, fence)).unwrap(),
        json!({"id": 4, "body": {"type": "v3_fence", "workspace_id": "019a7c3e-ws", "fence_epoch": 9}})
    );
    assert_eq!(
        serde_json::to_value(Reply::Fenced { current: 9 }).unwrap(),
        json!({"type": "fenced", "current": 9})
    );
    let stale = Reply::Error(LauncherError {
        code: LauncherErrorCode::StaleGeneration { current: 4 },
        message: "old".into(),
    });
    assert_eq!(
        serde_json::to_value(stale).unwrap(),
        json!({"type": "error", "code": "stale_generation", "current": 4, "message": "old"})
    );
}

#[test]
fn refuses_requests_outside_the_closed_api() {
    for bad in [
        json!({"type": "run", "image": "evil"}),
        json!({"type": "v3_ensure", "workspace_id": "w", "generation": 1, "image_digest": "d"}),
        json!({"type": "v3_ensure", "workspace_id": "w", "generation": 1, "image_digest": "d", "tier": {"cpus_milli": 1, "memory_bytes": 1, "pids": 1}}),
        json!({"type": "v3_fence", "workspace_id": "w"}),
        json!({"type": "v3_stop", "workspace_id": "w", "generation": -1, "grace_ms": 0}),
    ] {
        assert!(
            serde_json::from_value::<Request>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn inventory_is_a_bare_tagged_request() {
    let inventory = serde_json::to_value(RequestEnvelope::new(9, Request::Inventory)).unwrap();
    assert_eq!(
        inventory,
        json!({"id": 9, "body": {"type": "v3_inventory"}})
    );
}

#[test]
fn an_unconditional_stop_omits_the_epoch_condition() {
    let stop = json!({"type": "v3_stop", "workspace_id": "w", "generation": 1, "grace_ms": 0});
    let decoded: Request = serde_json::from_value(stop.clone()).unwrap();
    assert!(matches!(decoded, Request::Stop { if_epoch: None, .. }));
    assert_eq!(serde_json::to_value(decoded).unwrap(), stop);
}

#[test]
fn describe_is_bare_and_its_answer_tolerates_newer_values() {
    let describe = serde_json::to_value(RequestEnvelope::new(1, Request::Describe)).unwrap();
    assert_eq!(describe, json!({"id": 1, "body": {"type": "describe"}}));
    let answer = json!({"type": "described", "boundary": "quantum_enclave",
        "runtime": "x", "runtime_version": "1", "image_digest": "sha256:00",
        "unmet": ["r1", "r10"]});
    let Reply::Described(description) = serde_json::from_value(answer).unwrap() else {
        panic!("a description");
    };
    assert_eq!(description.boundary, Boundary::Unknown);
    assert_eq!(
        description.unmet,
        vec![RecordedItem::R1, RecordedItem::Unknown]
    );
    for (boundary, wire) in [
        (Boundary::SharedKernel, "shared_kernel"),
        (Boundary::UserSpaceKernel, "user_space_kernel"),
        (Boundary::VendorMicroVm, "vendor_microvm"),
        (Boundary::MicroVm, "microvm"),
    ] {
        assert_eq!(serde_json::to_value(boundary).unwrap(), json!(wire));
    }
}
