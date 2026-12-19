use serde::de::DeserializeOwned;
use serde_json::json;

use super::*;
use crate::frame::{Frame, FrameDecoder, encode_control, parse_control};

/// Encode `value` as a control frame, decode it and parse it back.
fn through_wire<T: Serialize + DeserializeOwned>(value: &T) -> T {
    let mut decoder = FrameDecoder::new();
    decoder.push(&encode_control(value).unwrap());
    let Some(Frame::Control(json)) = decoder.next_frame().unwrap() else {
        panic!("expected one control frame");
    };
    parse_control(&json).unwrap()
}

fn digest() -> String {
    "ab".repeat(32)
}

fn exec_request() -> ExecRequest {
    ExecRequest {
        fence_epoch: 3,
        permit: 41,
        op: "op-1".into(),
        args_sha256: digest(),
        command: "echo \"hi\" | tr a-z A-Z\n".into(),
        cwd: "chats/c1".into(),
        timeout_ms: 120_000,
        output_limit: OutputLimit {
            max_bytes: 64 << 20,
            max_lines: None,
        },
        tz: Some("Europe/Bratislava".into()),
    }
}

fn requests() -> Vec<Request> {
    vec![
        Request::Hello {
            protocol: crate::MIN_PROTOCOL_VERSION,
            generation: u64::MAX,
            max_protocol: Some(crate::PROTOCOL_VERSION),
        },
        Request::Hello {
            protocol: 1,
            generation: 0,
            max_protocol: None,
        },
        Request::Exec(exec_request()),
        Request::Write(WriteRequest {
            fence_epoch: 3,
            permit: 42,
            op: "op-2".into(),
            args_sha256: digest(),
            root: PathRoot::Home,
            path: ".config/x.toml".into(),
            sha256: digest(),
            size: 5,
            mode: 0o755,
            expected_sha256: None,
        }),
        Request::Write(WriteRequest {
            fence_epoch: 3,
            permit: 43,
            op: "op-3".into(),
            args_sha256: digest(),
            root: PathRoot::Workspace,
            path: "src/main.rs".into(),
            sha256: digest(),
            size: 0,
            mode: 0o644,
            expected_sha256: Some(digest()),
        }),
        Request::Fence {
            fence_epoch: u64::MAX,
        },
        Request::Permit { fence_epoch: 3 },
        Request::Status { op: "op-1".into() },
        Request::Output {
            op: "op-1".into(),
            after_seq: 4096,
            max_bytes: 51_200,
        },
        Request::Cancel { op: "op-1".into() },
        Request::Read(ReadRequest {
            root: PathRoot::Workspace,
            path: "data.csv".into(),
            offset: 10,
            limit_bytes: 50,
            max_file_bytes: 10 << 20,
            raw: true,
        }),
        Request::List(ListRequest {
            root: PathRoot::Workspace,
            path: String::new(),
            depth: 4,
            max_entries: 500,
        }),
        Request::Usage,
        Request::Find(FindRequest {
            root: PathRoot::Workspace,
            path: "code/s1".into(),
            pattern: "**/*.{json,yaml}".into(),
            max_results: FIND_MAX_RESULTS,
        }),
        Request::Search(SearchRequest {
            root: PathRoot::Workspace,
            path: String::new(),
            pattern: "-z|--pre".into(),
            glob: Some("*.rs".into()),
            file_type: Some("rust".into()),
            mode: SearchMode::Content,
            case_insensitive: true,
            before_context: 2,
            after_context: 0,
            multiline: false,
            line_numbers: true,
            offset: 10,
            head_limit: Some(50),
            max_bytes: 51_200,
        }),
        Request::Unpack(UnpackRequest {
            op: "clone:ab".into(),
            args_sha256: digest(),
            fence_epoch: 7,
            permit: 3,
            root: PathRoot::Home,
            path: "code/s1".into(),
            sha256: digest(),
            size: 10_240,
        }),
        Request::Shutdown,
    ]
}

fn states() -> Vec<OperationState> {
    vec![
        OperationState::Accepted,
        OperationState::Running,
        OperationState::Succeeded { exit: 0 },
        OperationState::Failed {
            exit: Some(2),
            signal: None,
        },
        OperationState::Failed {
            exit: None,
            signal: Some(9),
        },
        OperationState::TimedOut,
        OperationState::Cancelled,
        OperationState::OutputLimit,
        OperationState::Unknown,
    ]
}

fn error_codes() -> Vec<GuestErrorCode> {
    vec![
        GuestErrorCode::NotFound,
        GuestErrorCode::NotADirectory,
        GuestErrorCode::NotARegularFile,
        GuestErrorCode::FileTooLarge { size: u64::MAX },
        GuestErrorCode::DigestMismatch,
        GuestErrorCode::SizeMismatch,
        GuestErrorCode::InvalidPath,
        GuestErrorCode::InvalidRequest,
        GuestErrorCode::ProtocolMismatch,
        GuestErrorCode::GenerationMismatch,
        GuestErrorCode::StaleEpoch { current: u64::MAX },
        GuestErrorCode::NoSpace,
        GuestErrorCode::Busy,
        GuestErrorCode::Stale,
        GuestErrorCode::Internal,
    ]
}

fn entries() -> Vec<Entry> {
    let entry = |path: &str, kind, size| Entry {
        path: path.into(),
        kind,
        size,
    };
    vec![
        entry("a", EntryKind::Directory, None),
        entry("a/b.txt", EntryKind::File, Some(12)),
        entry("a/l", EntryKind::Symlink, None),
        entry("a/p", EntryKind::Other, None),
    ]
}

fn replies() -> Vec<Reply> {
    let mut replies = vec![
        Reply::Hello {
            protocol: crate::PROTOCOL_VERSION,
            generation: 3,
            image_digest: format!("sha256:{}", digest()),
            channel_token: "t0k3n".into(),
        },
        Reply::Fenced { fence_epoch: 3 },
        Reply::Permit { permit: u64::MAX },
        Reply::Conflict,
        Reply::Unknown,
        Reply::FileData(FileData {
            size: 9,
            mtime_ms: -1,
            binary: true,
            eof: false,
            len: 0,
            mode: None,
        }),
        Reply::FileData(FileData {
            size: 9,
            mtime_ms: 1,
            binary: false,
            eof: true,
            len: 9,
            mode: Some(0o755),
        }),
        Reply::Found {
            status: SearchStatus::Matched,
            paths: vec!["code/s1/b.rs".into(), "code/s1/a.rs".into()],
            truncated: true,
        },
        Reply::Searched(SearchData {
            status: SearchStatus::Matched,
            truncated: false,
            len: 12,
        }),
        Reply::Searched(SearchData {
            status: SearchStatus::InvalidPattern,
            truncated: false,
            len: 40,
        }),
        Reply::Searched(SearchData {
            status: SearchStatus::NoMatch,
            truncated: false,
            len: 0,
        }),
        Reply::Searched(SearchData {
            status: SearchStatus::TimedOut,
            truncated: true,
            len: 3,
        }),
        Reply::Entries {
            entries: entries(),
            truncated: true,
        },
        Reply::Usage {
            workspace_bytes: u64::MAX,
            home_bytes: 0,
            complete: false,
        },
        Reply::Bye,
    ];
    for state in states() {
        replies.push(Reply::Accepted {
            state,
            existing: true,
        });
        replies.push(Reply::State { state });
        replies.push(Reply::OutputData(OutputData {
            state,
            next_seq: 8192,
            truncated: false,
            eof: true,
            len: 17,
        }));
    }
    for code in error_codes() {
        replies.push(Reply::Error(GuestError {
            code,
            message: "why".into(),
        }));
    }
    replies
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
        let envelope = ReplyEnvelope::new(u64::MAX, body);
        assert_eq!(through_wire(&envelope), envelope);
    }
}

#[test]
fn wire_shapes_are_tagged_snake_case() {
    let exec = requests()
        .into_iter()
        .find(|r| matches!(r, Request::Exec(_)))
        .unwrap();
    let exec = serde_json::to_value(RequestEnvelope::new(1, exec)).unwrap();
    assert_eq!(exec["body"]["type"], "exec");
    assert_eq!(exec["body"]["fence_epoch"], 3);
    assert_eq!(exec["body"]["permit"], 41);
    assert_eq!(exec["body"]["output_limit"]["max_lines"], json!(null));
    assert_eq!(exec["body"]["timeout_ms"], 120_000);
    let usage = serde_json::to_value(Request::Usage).unwrap();
    assert_eq!(usage, json!({"type": "usage"}));
    let state = Reply::State {
        state: OperationState::Failed {
            exit: None,
            signal: Some(9),
        },
    };
    assert_eq!(
        serde_json::to_value(state).unwrap(),
        json!({"type": "state", "state": {"kind": "failed", "exit": null, "signal": 9}})
    );
    let read = Request::Read(ReadRequest {
        root: PathRoot::Home,
        path: "a".into(),
        offset: 0,
        limit_bytes: 1,
        max_file_bytes: 2,
        raw: false,
    });
    assert_eq!(serde_json::to_value(read).unwrap()["root"], "home");
}

#[test]
fn mutating_requests_require_both_fence_fields() {
    for request in requests()
        .into_iter()
        .filter(|request| matches!(request, Request::Exec(_) | Request::Write(_)))
    {
        for field in ["fence_epoch", "permit"] {
            let mut json = serde_json::to_value(&request).unwrap();
            json.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Request>(json).is_err());
        }
    }
}

#[test]
fn error_codes_sit_beside_the_message() {
    let error = Reply::Error(GuestError {
        code: GuestErrorCode::FileTooLarge { size: 11 },
        message: "big".into(),
    });
    assert_eq!(
        serde_json::to_value(error).unwrap(),
        json!({"type": "error", "code": "file_too_large", "size": 11, "message": "big"})
    );
    let stale = Reply::Error(GuestError {
        code: GuestErrorCode::StaleEpoch { current: 3 },
        message: "old permit".into(),
    });
    assert_eq!(
        serde_json::to_value(stale).unwrap(),
        json!({"type": "error", "code": "stale_epoch", "current": 3, "message": "old permit"})
    );
    let busy: Reply =
        serde_json::from_value(json!({"type": "error", "code": "busy", "message": ""})).unwrap();
    assert_eq!(
        busy,
        Reply::Error(GuestError {
            code: GuestErrorCode::Busy,
            message: String::new()
        })
    );
}

#[test]
fn refuses_unknown_types_codes_and_bad_numbers() {
    for bad in [
        json!({"type": "format_disk"}),
        json!({"type": "status"}),
        json!({"type": "hello", "protocol": -1, "generation": 1}),
        json!({"type": "hello", "protocol": 1, "generation": 1, "max_protocol": -2}),
        json!({"type": "search", "root": "workspace", "path": "", "pattern": "x",
               "glob": null, "file_type": null, "mode": "regex", "case_insensitive": false,
               "before_context": 0, "after_context": 0, "multiline": false,
               "line_numbers": true, "offset": 0, "head_limit": null, "max_bytes": 1}),
        json!({"type": "hello", "protocol": 1, "generation": 1.5}),
        json!({"type": "write", "op": "o", "args_sha256": "", "root": "etc",
               "path": "p", "sha256": "", "size": 1, "mode": 420}),
    ] {
        assert!(
            serde_json::from_value::<Request>(bad.clone()).is_err(),
            "{bad}"
        );
    }
    for bad in [
        json!({"type": "error", "code": "teapot", "message": ""}),
        json!({"type": "error", "code": "file_too_large", "message": ""}),
        json!({"type": "state", "state": {"kind": "exploded"}}),
    ] {
        assert!(
            serde_json::from_value::<Reply>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

/// Protocol 1 peers must keep working: a v1 host's messages parse, and a
/// v2 host's messages to a v1 guest carry nothing a v1 guest would
/// misread (ADR 0055 §2, "No version fallback").
#[test]
fn legacy_hello_and_reads_decode_but_unfenced_writes_are_refused() {
    // What a protocol 1 host sends: no `max_protocol`, no `expected_sha256`.
    let hello: Request =
        serde_json::from_value(json!({"type": "hello", "protocol": 1, "generation": 4})).unwrap();
    assert_eq!(
        hello,
        Request::Hello {
            protocol: 1,
            generation: 4,
            max_protocol: None
        }
    );
    let v1_write = json!({"type": "write", "op": "o", "args_sha256": digest(),
        "root": "workspace", "path": "p", "sha256": digest(), "size": 1, "mode": 420});
    assert!(serde_json::from_value::<Request>(v1_write.clone()).is_err());
    let mut fenced = v1_write;
    fenced["fence_epoch"] = json!(1);
    assert!(serde_json::from_value::<Request>(fenced.clone()).is_err());
    fenced["permit"] = json!(42);
    let write: Request = serde_json::from_value(fenced.clone()).unwrap();
    let Request::Write(parsed) = &write else {
        panic!("a write");
    };
    assert_eq!(parsed.expected_sha256, None);
    assert_eq!(serde_json::to_value(&write).unwrap(), fenced);
    // What a protocol 1 guest answers: `file_data` without `mode`.
    let data: Reply = serde_json::from_value(json!({"type": "file_data", "size": 1,
        "mtime_ms": 0, "binary": false, "eof": true, "len": 1}))
    .unwrap();
    assert!(matches!(data, Reply::FileData(FileData { mode: None, .. })));
    // A v1 reader ignores the ceiling but must see a floor it cannot accept.
    let offer = Request::Hello {
        protocol: crate::MIN_PROTOCOL_VERSION,
        generation: 4,
        max_protocol: Some(crate::PROTOCOL_VERSION),
    };
    assert_eq!(
        serde_json::to_value(&offer).unwrap(),
        json!({"type": "hello", "protocol": 3, "generation": 4, "max_protocol": 3})
    );
    #[derive(serde::Deserialize, Debug, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum V1Request {
        Hello { protocol: u32, generation: u64 },
    }
    let as_v1: V1Request = serde_json::from_value(serde_json::to_value(&offer).unwrap()).unwrap();
    assert_eq!(
        as_v1,
        V1Request::Hello {
            protocol: 3,
            generation: 4
        },
        "a v1 guest's type ignores the ceiling"
    );
}

#[test]
fn new_requests_and_replies_are_tagged_snake_case() {
    let all = requests();
    let find = all.iter().find(|r| matches!(r, Request::Find(_))).unwrap();
    assert_eq!(serde_json::to_value(find).unwrap()["type"], "find");
    let search = all
        .iter()
        .find(|r| matches!(r, Request::Search(_)))
        .unwrap();
    let search = serde_json::to_value(search).unwrap();
    assert_eq!(search["type"], "search");
    assert_eq!(search["mode"], "content");
    let unpack = all
        .iter()
        .find(|r| matches!(r, Request::Unpack(_)))
        .unwrap();
    assert_eq!(serde_json::to_value(unpack).unwrap()["type"], "unpack");
    let stale = Reply::Error(GuestError {
        code: GuestErrorCode::Stale,
        message: String::new(),
    });
    assert_eq!(serde_json::to_value(stale).unwrap()["code"], "stale");
    let searched = Reply::Searched(SearchData {
        status: SearchStatus::InvalidPattern,
        truncated: false,
        len: 1,
    });
    assert_eq!(
        serde_json::to_value(searched).unwrap(),
        json!({"type": "searched", "status": "invalid_pattern", "truncated": false, "len": 1})
    );
}
