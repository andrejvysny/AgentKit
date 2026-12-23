//! The OCI runtime choice, the runsc checks around a create and `describe`
//! (ADR 0057 §3, §5.1; C-22 against a fake engine).

use agentkit_sandbox_proto::launcher::{Boundary, Description, RecordedItem};

use super::*;
use crate::config::{OciRuntime, OciRuntimeChoice};
use crate::runtime::RuntimeArgs;

impl Harness {
    /// A harness whose launcher is configured with `choice`.
    fn with_runtime(choice: Option<OciRuntimeChoice>) -> Self {
        let mut h = Harness::new();
        h.reconfigure(|config| config.oci_runtime = choice);
        h
    }

    fn register_runsc(&self, args: RuntimeArgs) {
        self.fake.with(|s| {
            s.runtimes.insert("runsc".into(), args);
        });
    }

    fn unregister_runsc(&self) {
        self.fake.with(|s| {
            s.runtimes.remove("runsc");
        });
    }

    /// The `HostConfig.Runtime` the create of `name` sent.
    fn sent_runtime(&self, name: &str) -> Option<String> {
        self.fake.with(|s| {
            let c = s.containers.iter().find(|c| c.name == name).unwrap();
            c.body["HostConfig"]["Runtime"].as_str().map(str::to_owned)
        })
    }

    async fn describe(&self) -> Reply {
        self.simple(Request::Describe).await
    }
}

const RUNSC: Option<OciRuntimeChoice> = Some(OciRuntimeChoice::Fixed(OciRuntime::Runsc));
const AUTO: Option<OciRuntimeChoice> = Some(OciRuntimeChoice::Auto);

fn described(reply: Reply) -> Description {
    match reply {
        Reply::Described(description) => description,
        other => panic!("expected described, got {other:?}"),
    }
}

#[tokio::test]
async fn runsc_is_sent_recorded_and_inspected_before_the_start() {
    let h = Harness::with_runtime(RUNSC);
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    assert!(!h.launcher().state.runsc_created().await);
    let id = ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g1").as_deref(), Some("runsc"));
    assert!(h.launcher().state.runsc_created().await);
    let calls = h.fake.calls();
    let create = calls
        .iter()
        .position(|c| c.starts_with("create aks-"))
        .unwrap();
    assert_eq!(
        calls[create + 1],
        format!("inspect_runtime {id}"),
        "{calls:?}"
    );
    assert_eq!(calls[create + 2], format!("start {id}"), "{calls:?}");
    // `/info` is checked for each ensure, even when reusing a container.
    ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.fake.count("info"), 2);
}

/// C-22: a container whose inspect does not show runsc is removed before
/// it starts, and the generation is not reused.
#[tokio::test]
async fn a_container_not_under_runsc_is_removed_before_it_starts() {
    for inspected in [Some("runc".to_owned()), None] {
        let h = Harness::with_runtime(RUNSC);
        h.register_runsc(RuntimeArgs::Shown(vec![
            "--host-uds=open".into(),
            "--oci-seccomp".into(),
        ]));
        h.fake.with(|s| s.inspect_runtime = Some(inspected.clone()));
        let reply = h.ensure("ws-1", 1).await;
        assert_eq!(
            code(&reply),
            LauncherErrorCode::RuntimeFailed,
            "{inspected:?}"
        );
        assert_eq!(h.fake.count("create aks-"), 1);
        assert_eq!(h.fake.count("start "), 0, "never started");
        assert!(h.fake.with(|s| s.containers.is_empty()), "removed");
        assert_eq!(code(&h.ensure("ws-1", 1).await), LauncherErrorCode::Busy);
    }
}

/// C-22: a runsc that is not registered refuses every create, and
/// `describe` fails with `runtime_failed` (never `invalid_request`, which
/// the adapter would read as an old launcher).
#[tokio::test]
async fn runsc_not_registered_refuses_creates_and_describe() {
    let h = Harness::with_runtime(RUNSC);
    let refused = h.launcher().oci_runtime().await.unwrap_err();
    assert!(matches!(refused, ServiceError::OciRuntime(_)), "{refused}");
    assert_eq!(
        code(&h.ensure("ws-1", 1).await),
        LauncherErrorCode::RuntimeFailed
    );
    assert_eq!(h.fake.count("create aks-"), 0);
    assert_eq!(
        h.launcher()
            .state
            .get(&WorkspaceId::parse("ws-1").unwrap())
            .await
            .created_through,
        0
    );
    assert_eq!(code(&h.describe().await), LauncherErrorCode::RuntimeFailed);
    // A refusal is not kept: registering runsc is enough.
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g1").as_deref(), Some("runsc"));
}

#[tokio::test]
async fn runsc_registered_to_open_host_sockets_is_refused_under_auto_too() {
    for choice in [RUNSC, AUTO] {
        let h = Harness::with_runtime(choice);
        h.register_runsc(RuntimeArgs::Shown(vec!["--host-uds=all".into()]));
        assert!(matches!(
            h.launcher().oci_runtime().await,
            Err(ServiceError::OciRuntime(_))
        ));
        assert_eq!(
            code(&h.ensure("ws-1", 1).await),
            LauncherErrorCode::RuntimeFailed
        );
        assert_eq!(h.fake.count("create aks-"), 0, "{choice:?}");
    }
}

#[tokio::test]
async fn auto_without_runsc_sends_no_runtime_and_claims_the_host_kernel() {
    let h = Harness::with_runtime(AUTO);
    ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g1"), None);
    assert!(!h.launcher().state.runsc_created().await);
    assert_eq!(h.fake.count("inspect_runtime"), 0);
    let description = described(h.describe().await);
    assert_eq!(description.boundary, Boundary::SharedKernel);
    assert_eq!(description.runtime, "runc");
    assert!(!description.unmet.contains(&RecordedItem::R8));
}

#[tokio::test]
async fn auto_picks_runsc_when_registered() {
    let h = Harness::with_runtime(AUTO);
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g1").as_deref(), Some("runsc"));
    let description = described(h.describe().await);
    assert_eq!(description.boundary, Boundary::UserSpaceKernel);
    assert_eq!(description.runtime, "runsc");
    assert_eq!(description.image_digest, DIGEST);
    assert_eq!(
        description.unmet,
        [
            RecordedItem::R2,
            RecordedItem::R3,
            RecordedItem::R5,
            RecordedItem::R6,
            RecordedItem::R8
        ]
    );
}

/// C-22: once a container ran under runsc, `auto` without runsc refuses
/// after a restart instead of falling back; an explicit `runc` is the
/// owner's way to accept the weaker boundary.
#[tokio::test]
async fn auto_never_falls_back_after_runsc_was_used() {
    let mut h = Harness::with_runtime(AUTO);
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    ensured(h.ensure("ws-1", 1).await);
    assert!(proven(&h.stop("ws-1", 1).await));
    h.unregister_runsc();
    h.restart();
    assert!(
        h.launcher().state.runsc_created().await,
        "the record survives"
    );
    assert!(matches!(
        h.launcher().oci_runtime().await,
        Err(ServiceError::OciRuntime(_))
    ));
    assert_eq!(
        code(&h.ensure("ws-1", 2).await),
        LauncherErrorCode::RuntimeFailed
    );
    assert_eq!(h.fake.count("create aks-"), 1);
    h.reconfigure(|config| {
        config.oci_runtime = Some(OciRuntimeChoice::Fixed(OciRuntime::Runc));
    });
    ensured(h.ensure("ws-1", 2).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g2").as_deref(), Some("runc"));
    assert_eq!(
        described(h.describe().await).boundary,
        Boundary::SharedKernel
    );
}

/// A failed `/info` is not "runsc absent": nothing is created and nothing
/// is chosen, so the next create asks again.
#[tokio::test]
async fn an_info_failure_does_not_downgrade() {
    let h = Harness::with_runtime(AUTO);
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    h.fake.with(|s| s.fail_info = true);
    let failed = h.launcher().oci_runtime().await.unwrap_err();
    assert!(matches!(failed, ServiceError::Runtime(_)), "{failed}");
    assert_eq!(
        code(&h.ensure("ws-1", 1).await),
        LauncherErrorCode::RuntimeFailed
    );
    assert_eq!(code(&h.describe().await), LauncherErrorCode::RuntimeFailed);
    assert_eq!(h.fake.count("create aks-"), 0);
    h.fake.with(|s| s.fail_info = false);
    ensured(h.ensure("ws-1", 1).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g1").as_deref(), Some("runsc"));
}

/// Under runsc a running container of another runtime is not reused: the
/// service stops it and starts the next generation under runsc.
#[tokio::test]
async fn under_runsc_a_running_container_of_another_runtime_is_busy() {
    let mut h = Harness::new();
    ensured(h.ensure("ws-1", 1).await);
    h.reconfigure(|config| config.oci_runtime = RUNSC);
    h.register_runsc(RuntimeArgs::Shown(vec![
        "--host-uds=open".into(),
        "--oci-seccomp".into(),
    ]));
    assert_eq!(code(&h.ensure("ws-1", 1).await), LauncherErrorCode::Busy);
    assert!(proven(&h.stop("ws-1", 1).await));
    ensured(h.ensure("ws-1", 2).await);
    assert_eq!(h.sent_runtime("aks-ws-1-g2").as_deref(), Some("runsc"));
    ensured(h.ensure("ws-1", 2).await);
}

#[tokio::test]
async fn runc_crun_and_unset_are_used_without_asking_info() {
    for choice in [
        None,
        Some(OciRuntimeChoice::Fixed(OciRuntime::Runc)),
        Some(OciRuntimeChoice::Fixed(OciRuntime::Crun)),
    ] {
        let h = Harness::with_runtime(choice);
        h.fake.with(|s| s.fail_info = true);
        ensured(h.ensure("ws-1", 1).await);
        assert_eq!(h.fake.count("inspect_runtime"), 0);
        let description = described(h.describe().await);
        assert_eq!(description.boundary, Boundary::SharedKernel);
        let expected = match choice {
            Some(OciRuntimeChoice::Fixed(runtime)) => runtime.name(),
            // `/info` is down: the default is not named.
            _ => "default",
        };
        assert_eq!(description.runtime, expected);
        assert!(description.runtime_version.is_empty());
    }
}

/// The unset runtime names the container runtime's default, but never
/// claims more than the host kernel, even when that default is runsc.
#[tokio::test]
async fn unset_describes_the_default_runtime_as_the_host_kernel() {
    let h = Harness::new();
    assert_eq!(described(h.describe().await).runtime, "runc");
    h.register_runsc(RuntimeArgs::NotShown);
    h.fake.with(|s| s.default_runtime = Some("runsc".into()));
    let description = described(h.describe().await);
    assert_eq!(description.runtime, "runsc");
    assert_eq!(description.boundary, Boundary::SharedKernel);
    assert_eq!(h.fake.count("inspect_runtime"), 0);
}
