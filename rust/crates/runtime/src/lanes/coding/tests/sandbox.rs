//! ADR 0044: the shell analyzer runs only on a lane whose commands run under
//! the sandbox. Its proof that a command reads nothing sensitive leans on
//! Seatbelt's file denies; with `sandbox: "off"` nothing backs it.

use super::*;
use crate::workspace::tests::{add_session, open_store, scratch};

/// The lane guard's verdict for an `ask`-mode `run_command` that only the
/// analyzer can let through without a prompt.
async fn read_only_command_verdict(sandbox: &str) -> String {
    let store = open_store();
    let root = scratch("coding-analyzer");
    add_session(&store, "a", root.to_str()).await;
    let authority = Arc::new(crate::authority::BindingAuthority::new());
    let lane = Arc::new(CodingLane::new(authority, store));
    let options = serde_json::json!({
        "workspaceRoot": root, "sandbox": sandbox, "configuredMode": "ask",
        "coordinationDir": scratch("locks"), "environment": {"PATH": "/usr/bin:/bin"},
    });
    lane.register(&options.to_string()).await.expect("register");
    let mut context = guard_context("a");
    context.tool.name = "run_command".into();
    context.tool.capability = "process.exec".into();
    context.arguments = Some(serde_json::json!({ "command": "cd . && cat README.md" }));
    let verdict = CodingLaneGuard::new(Arc::clone(&lane))
        .can_execute(&context)
        .await
        .unwrap();
    lane.dispose().await;
    match verdict {
        ToolGuardVerdict::Allowed => "allowed".to_owned(),
        ToolGuardVerdict::Refused(reason) => reason,
        ToolGuardVerdict::AwaitingHuman(ask) => ask.reason,
    }
}

#[tokio::test]
async fn the_shell_analyzer_is_off_without_the_sandbox() {
    assert_eq!(read_only_command_verdict("required").await, "allowed");
    assert_eq!(
        read_only_command_verdict("off").await,
        "approval_required: run_command"
    );
}
