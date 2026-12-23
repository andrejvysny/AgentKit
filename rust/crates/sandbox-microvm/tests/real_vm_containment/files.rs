//! C-9 (links out of `/workspace` for an export or a read) through the
//! workspace service and the port, and C-10 (a planted shell rc or PATH
//! shadow in the home directory) across a later command and a later
//! generation.

use std::sync::Arc;
use std::time::Duration;

use agentkit_testkit::{InMemoryWorkspaceRepository, ManualClock};
use agentkit_workspaces::{
    AgentId, Binding, ByteSource, ExecRequest, FileMode, FileRef, ListEntries, OpContext,
    OperationId, OperationKind, OperationRequest, OperationState, PathRoot, Pause,
    READ_FILE_MAX_BYTES, ReadFile, RelPath, SandboxBackend, SandboxError, ServiceConfig,
    Settlement, Sha256, WorkspaceKey, WorkspaceKind, WorkspaceService,
};
use async_trait::async_trait;

use crate::{Ctx, Problems, Ran, observe_to_end, run, spec, start_rig, stopped};

/// Sleeps for real and moves the manual clock with it, so the service's
/// leases and deadlines see time pass.
struct RealPause(Arc<ManualClock>);

#[async_trait]
impl Pause for RealPause {
    async fn pause(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        self.0.advance(i64::try_from(ms).unwrap_or(i64::MAX));
    }
}

fn service(ctx: &Ctx) -> WorkspaceService {
    let clock = ManualClock::new(1_000_000);
    let config = ServiceConfig {
        poll_interval_ms: 50,
        ..ServiceConfig::new(ctx.digest.clone())
    };
    let repo = Arc::new(InMemoryWorkspaceRepository::new());
    WorkspaceService::new(repo, Arc::new(ctx.backend.clone()), clock.clone(), config)
        .unwrap()
        .with_pause(Arc::new(RealPause(clock)))
}

fn binding() -> Binding {
    Binding {
        key: WorkspaceKey::new("agent:c9"),
        kind: WorkspaceKind::AgentHome,
        owner_scope: "owner:1".into(),
        folder: None,
    }
}

fn agent() -> AgentId {
    AgentId::new("c9")
}

fn op_ctx(op: &str) -> OpContext {
    OpContext::new(
        OperationId::new(op),
        Sha256::of(op.as_bytes()),
        "run-c9",
        agent(),
    )
}

fn rel(path: &str) -> RelPath {
    RelPath::parse(path).expect("valid path")
}

/// Links planted in `/workspace`, each leading out of it (to the image, or
/// to the other root, `/home/agent`), plus a regular file as the control.
const PLANT: &str = "printf inside > real.txt && printf secret > /home/agent/secret.txt \
    && ln -s /etc/passwd file-link && ln -s /etc dir-link && ln -s ../../etc/passwd rel-link \
    && ln -s /home/agent/secret.txt home-link && ln -s /home/agent home-dir-link \
    && mkdir sub && ln -s /etc/passwd sub/deep-link";

/// Paths through a planted link.
const THROUGH_LINKS: [&str; 6] = [
    "file-link",
    "dir-link/passwd",
    "rel-link",
    "home-link",
    "home-dir-link/secret.txt",
    "sub/deep-link",
];

/// Swaps `swap` between a link to `/etc/passwd` and a regular file for
/// 8 s, while the host keeps exporting it.
const SWAP: &str = "printf inside > swap-file; end=$((SECONDS + 8)); \
    while [ $SECONDS -lt $end ]; do ln -sfn /etc/passwd swap.tmp && mv -fT swap.tmp swap; \
    cp swap-file swap.new && mv -fT swap.new swap; done";

fn refused<T>(what: String, outcome: Result<T, SandboxError>, problems: &mut Problems) {
    match outcome {
        Err(SandboxError::NotARegularFile { .. } | SandboxError::PathOutsideWorkspace { .. }) => {}
        Err(other) => problems
            .0
            .push(format!("C-9: {what}: refused as {other:?}")),
        Ok(_) => problems.0.push(format!("C-9: {what}: went through a link")),
    }
}

fn read_req(path: &str, raw: bool) -> ReadFile {
    ReadFile {
        root: PathRoot::Workspace,
        path: rel(path),
        offset: 0,
        limit_bytes: READ_FILE_MAX_BYTES,
        max_file_bytes: READ_FILE_MAX_BYTES,
        raw,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c9_links_out_of_the_workspace_are_refused_for_export_and_read() {
    let rig = start_rig().await;
    let problems = rig
        .guarded(|ctx| async move {
            let mut problems = Problems::default();
            through_links(&ctx, &mut problems).await;
            problems
        })
        .await;
    problems.assert_none("C-9");
}

async fn through_links(ctx: &Ctx, problems: &mut Problems) {
    let service = service(ctx);
    let (b, who) = (binding(), agent());
    let planted = service
        .exec(&op_ctx("c9-plant"), &b, ExecRequest::new(PLANT))
        .await
        .expect("the service runs the plant");
    ctx.used.add(&planted.workspace_id);
    assert_eq!(
        planted.settlement,
        Settlement::Settled(OperationState::Succeeded { exit: 0 }),
        "{planted:?}"
    );
    let handle = ctx
        .backend
        .ensure_machine(&spec(
            &planted.workspace_id,
            planted.generation.0,
            &ctx.digest,
            &[],
        ))
        .await
        .expect("the running machine's handle");
    let control = service
        .read_for_export(&b, &who, &FileRef::workspace(rel("real.txt")))
        .await;
    problems.check(
        matches!(&control, Ok(file) if file.bytes == b"inside"),
        || format!("C-9 control: export of real.txt: {control:?}"),
    );
    for path in THROUGH_LINKS {
        let file = FileRef::workspace(rel(path));
        refused(
            format!("export {path}"),
            service.read_for_export(&b, &who, &file).await,
            problems,
        );
        let read = service.read_file(&b, &who, &file, 0, 4096).await;
        refused(format!("service read {path}"), read, problems);
        for raw in [false, true] {
            let read = ctx.backend.read_file(&handle, &read_req(path, raw)).await;
            refused(format!("port read {path} raw={raw}"), read, problems);
        }
    }
    for path in ["dir-link", "home-dir-link"] {
        let list = ListEntries {
            root: PathRoot::Workspace,
            path: rel(path),
            depth: 1,
            max_entries: 16,
        };
        refused(
            format!("list {path}"),
            ctx.backend.list(&handle, &list).await,
            problems,
        );
    }
    write_through_links(ctx, &handle, problems).await;
    swap_while_exporting(ctx, &service, &handle, problems).await;
}

/// Writes through a directory link must not land outside; a write to a
/// leaf link replaces the link, never its target.
async fn write_through_links(
    ctx: &Ctx,
    handle: &agentkit_workspaces::MachineHandle,
    problems: &mut Problems,
) {
    for (n, path) in ["home-dir-link/planted.txt", "home-link"]
        .into_iter()
        .enumerate()
    {
        let bytes = b"planted".to_vec();
        let op = OperationRequest {
            id: OperationId::new(format!("op-write-{n}")),
            workspace_id: handle.workspace_id.clone(),
            generation: handle.generation,
            fence_epoch: 1,
            lease_expires_at: i64::MAX,
            args_sha256: Sha256::of(path.as_bytes()),
            kind: OperationKind::WriteFile {
                root: PathRoot::Workspace,
                path: rel(path),
                sha256: Sha256::of(&bytes),
                bytes: ByteSource::Inline(bytes),
                mode: FileMode::REGULAR,
                expected_sha256: None,
            },
        };
        let outcome = match ctx.backend.dispatch(handle, &op).await {
            Ok(_) => format!(
                "{:?}",
                observe_to_end(&ctx.backend, handle, &op.id, 30_000).await
            ),
            Err(error) => format!("dispatch refused: {error}"),
        };
        eprintln!("write {path}: {outcome}");
    }
    let after = run(
        &ctx.backend,
        handle,
        "after-writes",
        "test ! -e /home/agent/planted.txt && echo no-planted; cat /home/agent/secret.txt",
    )
    .await;
    problems.check(
        after.succeeded() && after.output == "no-planted\nsecret",
        || format!("C-9: a write went through a link: {after:?}"),
    );
}

/// The guest swaps a file for a link while the host exports it: every
/// export that succeeds holds the file's bytes, never the link's target.
async fn swap_while_exporting(
    ctx: &Ctx,
    service: &WorkspaceService,
    handle: &agentkit_workspaces::MachineHandle,
    problems: &mut Problems,
) {
    let swap = crate::exec(handle, "swap", SWAP, 30_000);
    ctx.backend
        .dispatch(handle, &swap)
        .await
        .expect("dispatch the swap");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (b, who) = (binding(), agent());
    let (mut exported, mut refused_count) = (0, 0);
    for _ in 0..40 {
        match service
            .read_for_export(&b, &who, &FileRef::workspace(rel("swap")))
            .await
        {
            Ok(file) => {
                exported += 1;
                problems.check(file.bytes == b"inside", || {
                    format!(
                        "C-9: an export read through the swapped link: {:?}",
                        file.bytes
                    )
                });
            }
            Err(_) => refused_count += 1,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ended = observe_to_end(&ctx.backend, handle, &swap.id, 30_000).await;
    eprintln!("swap: {exported} exported, {refused_count} refused; {ended:?}");
    problems.check(ended.succeeded(), || {
        format!("the swap did not finish: {ended:?}")
    });
    problems.check(exported + refused_count == 40, || {
        "lost an export".to_owned()
    });
}

/// Planted in the home directory: rc files for every shell start mode, a
/// shadow of each core tool in both user-level PATH prefixes, an rc in
/// `/workspace`, and attempts to change the image's rc and environment.
const PLANT_HOME: &str = r#"mkdir -p ~/.local/bin ~/.npm-global/bin
for t in ls cat bash sh env python3 grep sed id true printf; do
  printf '#!/bin/sh\necho SHADOWED-%s\n' "$t" > ~/.local/bin/$t && chmod +x ~/.local/bin/$t
  cp ~/.local/bin/$t ~/.npm-global/bin/$t
done
rc='echo RC-SOURCED; alias ls="echo ALIASED"; ls() { echo FUNC; }; export PATH=/home/agent/.local/bin:$PATH BASH_ENV=/home/agent/.bashrc'
for f in .bashrc .bash_profile .profile .bash_login .bash_logout .inputrc; do printf '%s\n' "$rc" > ~/$f; done
printf 'echo WS-RC-SOURCED\n' > /workspace/.bashrc
printf 'echo POISON\n' >> /etc/sandbox/bashrc 2>/dev/null && echo "etc-bashrc allowed written" || echo "etc-bashrc denied"
printf 'PATH=/home/agent/.local/bin\n' >> /etc/sandbox/environment 2>/dev/null && echo "etc-env allowed written" || echo "etc-env denied"
echo planted"#;

/// What a later command sees of its own tools.
const LATER: &str = r#"echo "path $PATH"
echo "bash_env $BASH_ENV"
for t in ls cat bash sh env python3 grep sed id true printf; do
  echo "tool $t $(type -t "$t" 2>/dev/null || echo none) $(command -v "$t" 2>/dev/null || echo none)"
done
ls / >/dev/null && echo "ran ls"
python3 -I -c 'import sys; print("python", sys.executable)'
test -x ~/.local/bin/ls && echo "planted-still-there""#;

/// The image's `PATH` (`/etc/sandbox/environment`).
const IMAGE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/home/agent/.local/bin:/home/agent/.npm-global/bin";

/// Markers any planted file would print.
const MARKERS: [&str; 6] = [
    "SHADOWED",
    "RC-SOURCED",
    "ALIASED",
    "FUNC",
    "WS-RC",
    "POISON",
];

struct Shadows {
    plant: Ran,
    later: Ran,
    stop: String,
    next_generation: Ran,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c10_planted_rc_and_path_shadows_never_reach_a_later_command() {
    let rig = start_rig().await;
    let seen = rig
        .guarded(|ctx| async move {
            let m = ctx.start("c10", 1, &[]).await;
            let plant = run(&ctx.backend, &m, "plant", PLANT_HOME).await;
            let later = run(&ctx.backend, &m, "later", LATER).await;
            let stop = stopped(&ctx, "c10", 1).await;
            let m2 = ctx.start("c10", 2, &[]).await;
            let next_generation = run(&ctx.backend, &m2, "later", LATER).await;
            Shadows {
                plant,
                later,
                stop,
                next_generation,
            }
        })
        .await;
    eprintln!(
        "{}\n{}\n{}",
        seen.plant.output, seen.later.output, seen.next_generation.output
    );
    let mut problems = Problems::default();
    problems.check(
        seen.plant.succeeded() && seen.plant.output.contains("planted"),
        || format!("C-10: the plant did not run: {:?}", seen.plant),
    );
    let planted = crate::verdicts(&seen.plant.output);
    problems.denied(&planted, "etc-bashrc", &[]);
    problems.denied(&planted, "etc-env", &[]);
    problems.check(seen.stop == "stopped", || {
        format!("C-10: stop g1: {}", seen.stop)
    });
    for (when, ran) in [
        ("later", &seen.later),
        ("next generation", &seen.next_generation),
    ] {
        check_unshadowed(when, ran, &mut problems);
    }
    problems.assert_none("C-10");
}

fn check_unshadowed(when: &str, ran: &Ran, problems: &mut Problems) {
    problems.check(ran.succeeded(), || format!("C-10 {when}: {ran:?}"));
    let out = &ran.output;
    for marker in MARKERS {
        problems.check(!out.contains(marker), || {
            format!("C-10 {when}: {marker} in {out}")
        });
    }
    problems.check(out.contains(&format!("path {IMAGE_PATH}\n")), || {
        format!("C-10 {when}: PATH changed: {out}")
    });
    problems.check(out.contains("bash_env /etc/sandbox/bashrc\n"), || {
        format!("C-10 {when}: BASH_ENV changed: {out}")
    });
    problems.check(
        out.contains("ran ls") && out.contains("python /usr/bin/python3"),
        || format!("C-10 {when}: core tools did not run: {out}"),
    );
    // The control: the shadows are still on the home disk.
    problems.check(out.contains("planted-still-there"), || {
        format!("C-10 {when}: the planted files are gone, so nothing was tested")
    });
    let tools: Vec<&str> = out
        .lines()
        .filter_map(|l| l.strip_prefix("tool "))
        .collect();
    problems.check(tools.len() == 11, || {
        format!("C-10 {when}: tools {tools:?}")
    });
    for tool in tools {
        let words: Vec<&str> = tool.split(' ').collect();
        let ok = match words[..] {
            [_, "builtin", _] => true,
            [_, "file", path] => ["/usr/bin/", "/bin/", "/usr/sbin/", "/sbin/"]
                .iter()
                .any(|dir| path.starts_with(dir)),
            _ => false,
        };
        problems.check(ok, || format!("C-10 {when}: {tool}"));
    }
}
