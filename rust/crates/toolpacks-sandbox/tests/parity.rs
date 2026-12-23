//! ADR 0055 §2 parity tools on the fake backend: `sandbox_edit_file`
//! (unique match, missing, several, `replace_all`, permission bits kept, a
//! redelivery that never edits twice, a file changed between the read and
//! the write (`edit_stale`), refusals before any operation),
//! `sandbox_glob` (patterns, newest first, the 100 cap), `sandbox_grep`
//! (the three output modes, filters, `head_limit` and `offset`, a refused
//! pattern) and `sandbox_read_file` by lines. The fake matches search
//! patterns literally and models no context lines, multiline, ignore files
//! or links; those rows run against the guest (R2-1), not here.

mod support;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agentkit_testkit::FakeSandboxBackend;
use agentkit_toolpacks_sandbox::SandboxMode;
use agentkit_workspaces::{
    BackendDescriptor, BackendResource, ByteSource, DenialBatch, DispatchAck, EXIT_STALE,
    FileChunk, FileMode, FileRef, FindFiles, FoundFiles, Generation, ListEntries, Listing,
    MachineHandle, MachineSpec, NetworkPolicy, Observation, OpContext, OperationId, OperationKind,
    OperationRequest, OperationState, ReadFile, SandboxBackend, SandboxError, SearchFiles,
    SearchOutput, Sha256, StopProof, StorageUsage, WorkspaceId, WriteRequest,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use support::{World, call, chat_binding, data, not_started, rel, text};

const FOLDER: &str = "chats/c1";

/// Write raw bytes with a mode, as the owner, outside the tools.
async fn put_bytes(world: &World, path: &str, bytes: &[u8], mode: FileMode) {
    let binding = chat_binding(SandboxMode::CHAT);
    let op = OpContext::new(
        OperationId::new(format!("raw-{path}")),
        Sha256::of(bytes),
        "owner-run",
        binding.agent_id.clone(),
    );
    let request = WriteRequest {
        file: FileRef::workspace(rel(path)),
        bytes: bytes.to_vec(),
        mode,
    };
    let outcome = world
        .service
        .write_file(&op, &binding.binding, request)
        .await
        .expect("put");
    assert!(!outcome.settlement.is_uncertain());
    world.clock.advance(1);
}

async fn file(world: &World, path: &str) -> String {
    let binding = chat_binding(SandboxMode::CHAT);
    let workspace = world.service.lookup(&binding.binding).await.unwrap();
    let bytes = world
        .fake
        .volume_file(&workspace.expect("exists").id, &format!("{FOLDER}/{path}"))
        .expect("file");
    String::from_utf8(bytes).unwrap()
}

async fn edit(world: &World, execution: &str, input: Value) -> agentkit_core::ToolResult {
    let tools = world.stage().await;
    tools["sandbox_edit_file"]
        .execute(call(execution, Some(execution)), input)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_edit_replaces_one_unique_match() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world
        .put(&binding, "app.py", "DEBUG = True\nNAME = 'x'\n")
        .await;
    let input =
        json!({"file_path": "app.py", "old_string": "DEBUG = True", "new_string": "DEBUG = False"});
    let result = edit(&world, "e1", input).await;
    assert!(result.ok, "{}", text(&result));
    assert_eq!(
        text(&result),
        "Edited /workspace/chats/c1/app.py: 1 replacement; the file is now 25 bytes."
    );
    assert_eq!(data(&result)["replacements"], 1);
    let now = "DEBUG = False\nNAME = 'x'\n";
    assert_eq!(file(&world, "app.py").await, now);
    assert_eq!(data(&result)["sha256"], Sha256::of(now.as_bytes()).as_str());
}

#[tokio::test]
async fn a_missing_or_repeated_text_is_refused_before_any_operation() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world.put(&binding, "a.txt", "two two\n").await;
    let dispatched = world.fake.dispatch_calls_total();
    let missing = edit(
        &world,
        "e1",
        json!({"file_path": "a.txt", "old_string": "three", "new_string": "3"}),
    )
    .await;
    assert!(not_started(&missing), "{}", text(&missing));
    assert_eq!(data(&missing)["code"], "edit_not_found");
    let repeated = edit(
        &world,
        "e2",
        json!({"file_path": "a.txt", "old_string": "two", "new_string": "2"}),
    )
    .await;
    assert!(not_started(&repeated));
    assert_eq!(data(&repeated)["code"], "edit_not_unique");
    assert!(
        text(&repeated).contains("occurs 2 times"),
        "{}",
        text(&repeated)
    );
    assert_eq!(
        world.fake.dispatch_calls_total(),
        dispatched,
        "no write ran"
    );
    assert_eq!(file(&world, "a.txt").await, "two two\n");

    let all = edit(
        &world,
        "e3",
        json!({"file_path": "a.txt", "old_string": "two", "new_string": "2", "replace_all": true}),
    )
    .await;
    assert!(all.ok, "{}", text(&all));
    assert_eq!(data(&all)["replacements"], 2);
    assert_eq!(file(&world, "a.txt").await, "2 2\n");
}

#[tokio::test]
async fn an_edit_keeps_the_permission_bits() {
    let world = World::new(Some(chat_binding(SandboxMode::CHAT)));
    put_bytes(&world, "run.sh", b"echo old\n", FileMode::EXECUTABLE).await;
    let result = edit(
        &world,
        "e1",
        json!({"file_path": "run.sh", "old_string": "old", "new_string": "new"}),
    )
    .await;
    assert!(result.ok, "{}", text(&result));
    let workspace = world
        .service
        .lookup(&chat_binding(SandboxMode::CHAT).binding)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        world
            .fake
            .volume_file_mode(&workspace.id, "chats/c1/run.sh"),
        Some(FileMode::EXECUTABLE)
    );
    assert_eq!(file(&world, "run.sh").await, "echo new\n");
}

/// INV-3: a delivery of an id that already has its row reads it back; the
/// file is not read and matched again, so the edit never lands twice.
#[tokio::test]
async fn a_redelivered_edit_is_read_back_and_never_applied_twice() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world.put(&binding, "n.txt", "x\n").await;
    let input = json!({"file_path": "n.txt", "old_string": "x", "new_string": "xx"});
    let first = edit(&world, "e1", input.clone()).await;
    assert!(first.ok, "{}", text(&first));
    let again = edit(&world, "e1", input).await;
    assert!(again.ok, "{}", text(&again));
    assert_eq!(data(&again)["replayed"], true);
    assert!(
        text(&again).contains("not edited again"),
        "{}",
        text(&again)
    );
    assert_eq!(file(&world, "n.txt").await, "xx\n");
}

#[tokio::test]
async fn non_text_unchanged_and_empty_edits_are_refused() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    put_bytes(&world, "latin1.txt", b"caf\xe9\n", FileMode::REGULAR).await;
    world.put(&binding, "a.txt", "a\n").await;
    let cases = [
        (
            json!({"file_path": "latin1.txt", "old_string": "caf", "new_string": "cafe"}),
            "encoding_unsupported",
        ),
        (
            json!({"file_path": "a.txt", "old_string": "a", "new_string": "a"}),
            "edit_no_change",
        ),
        (
            json!({"file_path": "a.txt", "old_string": "", "new_string": "b"}),
            "invalid_arguments",
        ),
        (
            json!({"file_path": "nope.txt", "old_string": "a", "new_string": "b"}),
            "sandbox_not_found",
        ),
        (
            json!({"file_path": "/etc/passwd", "old_string": "a", "new_string": "b"}),
            "path_outside_workspace",
        ),
    ];
    for (n, (input, code)) in cases.into_iter().enumerate() {
        let result = edit(&world, &format!("e{n}"), input).await;
        assert!(not_started(&result), "{code}: {}", text(&result));
        assert_eq!(data(&result)["code"], code, "{}", text(&result));
    }
    assert_eq!(file(&world, "a.txt").await, "a\n");
}

/// The fake with a hook between an edit's read and its write. When armed
/// with `change`, the next raw read is answered and then another write
/// replaces the file on the guest, as a command running beside the call
/// would. With `strip_mode`, reads report no permission bits.
struct Racing {
    inner: FakeSandboxBackend,
    change: Mutex<Option<Vec<u8>>>,
    strip_mode: AtomicBool,
    epoch: AtomicU64,
}

impl Racing {
    fn new(inner: FakeSandboxBackend) -> Arc<Self> {
        Arc::new(Self {
            inner,
            change: Mutex::new(None),
            strip_mode: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
        })
    }

    /// Write `bytes` to the file `req` read, outside the service, and
    /// wait until the guest settled it.
    async fn intrude(&self, m: &MachineHandle, req: &ReadFile, bytes: Vec<u8>) {
        let id = OperationId::new("intruder");
        let op = OperationRequest {
            id: id.clone(),
            workspace_id: m.workspace_id.clone(),
            generation: m.generation,
            fence_epoch: self.epoch.load(Ordering::SeqCst),
            lease_expires_at: i64::MAX,
            args_sha256: Sha256::of(&bytes),
            kind: OperationKind::WriteFile {
                root: req.root,
                path: req.path.clone(),
                sha256: Sha256::of(&bytes),
                bytes: ByteSource::Inline(bytes),
                mode: FileMode::REGULAR,
                expected_sha256: None,
            },
        };
        self.inner
            .dispatch(m, &op)
            .await
            .expect("intruder dispatched");
        for _ in 0..100 {
            let seen = self.inner.observe(m, &id, 0).await.expect("observe");
            if seen.state.is_terminal() {
                assert!(
                    matches!(seen.state, OperationState::Succeeded { .. }),
                    "{:?}",
                    seen.state
                );
                return;
            }
            self.inner.advance(10);
        }
        panic!("the intruding write never settled");
    }
}

#[async_trait]
impl SandboxBackend for Racing {
    fn describe(&self) -> BackendDescriptor {
        self.inner.describe()
    }
    async fn ensure_machine(&self, spec: &MachineSpec) -> Result<MachineHandle, SandboxError> {
        let machine = self.inner.ensure_machine(spec).await?;
        self.epoch.fetch_max(spec.fence_epoch, Ordering::SeqCst);
        Ok(machine)
    }
    async fn fence(&self, ws: &WorkspaceId, fence_epoch: u64) -> Result<(), SandboxError> {
        self.inner.fence(ws, fence_epoch).await?;
        self.epoch.fetch_max(fence_epoch, Ordering::SeqCst);
        Ok(())
    }
    async fn guest_protocol(&self, m: &MachineHandle) -> Result<u32, SandboxError> {
        self.inner.guest_protocol(m).await
    }
    async fn dispatch(
        &self,
        m: &MachineHandle,
        op: &OperationRequest,
    ) -> Result<DispatchAck, SandboxError> {
        self.inner.dispatch(m, op).await
    }
    async fn observe(
        &self,
        m: &MachineHandle,
        id: &OperationId,
        after_seq: u64,
    ) -> Result<Observation, SandboxError> {
        self.inner.observe(m, id, after_seq).await
    }
    async fn cancel(&self, m: &MachineHandle, id: &OperationId) -> Result<(), SandboxError> {
        self.inner.cancel(m, id).await
    }
    async fn read_file(
        &self,
        m: &MachineHandle,
        req: &ReadFile,
    ) -> Result<FileChunk, SandboxError> {
        let mut chunk = self.inner.read_file(m, req).await?;
        let change = if req.raw {
            self.change.lock().unwrap().take()
        } else {
            None
        };
        if let Some(bytes) = change {
            self.intrude(m, req, bytes).await;
        }
        if self.strip_mode.load(Ordering::SeqCst) {
            chunk.mode = None;
        }
        Ok(chunk)
    }
    async fn list(&self, m: &MachineHandle, req: &ListEntries) -> Result<Listing, SandboxError> {
        self.inner.list(m, req).await
    }
    async fn find(&self, m: &MachineHandle, req: &FindFiles) -> Result<FoundFiles, SandboxError> {
        self.inner.find(m, req).await
    }
    async fn search(
        &self,
        m: &MachineHandle,
        req: &SearchFiles,
    ) -> Result<SearchOutput, SandboxError> {
        self.inner.search(m, req).await
    }
    async fn stop_machine(
        &self,
        ws: &WorkspaceId,
        generation: Generation,
    ) -> Result<StopProof, SandboxError> {
        self.inner.stop_machine(ws, generation).await
    }
    async fn apply_network_policy(
        &self,
        m: &MachineHandle,
        p: &NetworkPolicy,
    ) -> Result<(), SandboxError> {
        self.inner.apply_network_policy(m, p).await
    }
    async fn drain_denials(
        &self,
        m: &MachineHandle,
        cursor: u64,
    ) -> Result<DenialBatch, SandboxError> {
        self.inner.drain_denials(m, cursor).await
    }
    async fn storage_usage(&self, ws: &WorkspaceId) -> Result<StorageUsage, SandboxError> {
        self.inner.storage_usage(ws).await
    }
    async fn reset_home(&self, ws: &WorkspaceId) -> Result<(), SandboxError> {
        self.inner.reset_home(ws).await
    }
    async fn destroy_storage(&self, ws: &WorkspaceId) -> Result<(), SandboxError> {
        self.inner.destroy_storage(ws).await
    }
    async fn inventory(&self) -> Result<Vec<BackendResource>, SandboxError> {
        self.inner.inventory().await
    }
}

fn racing_world() -> (World, Arc<Racing>) {
    let mut racing = None;
    let world = World::with_backend(Some(chat_binding(SandboxMode::CHAT)), |fake| {
        let backend = Racing::new(fake);
        racing = Some(backend.clone());
        backend
    });
    (world, racing.expect("wrapped"))
}

/// ADR 0055 §2: a file that changed between the edit's read and its write
/// is refused by the guest's compare-and-swap (`edit_stale`, exit 116);
/// the other write stays and the edit's receipt is a failure.
#[tokio::test]
async fn an_edit_of_a_file_changed_after_its_read_is_stale() {
    let binding = chat_binding(SandboxMode::CHAT);
    let (world, racing) = racing_world();
    world.put(&binding, "a.txt", "old\n").await;
    *racing.change.lock().unwrap() = Some(b"old but changed\n".to_vec());
    let result = edit(
        &world,
        "e1",
        json!({"file_path": "a.txt", "old_string": "old", "new_string": "new"}),
    )
    .await;
    assert!(!result.ok, "{}", text(&result));
    assert!(!not_started(&result), "the write was dispatched");
    assert_eq!(
        data(&result)["errorCode"],
        "edit_stale",
        "{}",
        text(&result)
    );
    assert_eq!(data(&result)["state"], "failed");
    assert!(
        text(&result).contains("changed after this call read it"),
        "{}",
        text(&result)
    );
    assert_eq!(file(&world, "a.txt").await, "old but changed\n");
    let machines = world.fake.live_machines();
    let [(ws, generation)] = machines.as_slice() else {
        panic!("one machine: {machines:?}");
    };
    let state = world
        .fake
        .operation_state(ws, *generation, &OperationId::new("e1"));
    assert!(
        matches!(
            state,
            Some(OperationState::Failed {
                exit: Some(EXIT_STALE),
                ..
            })
        ),
        "{state:?}"
    );
}

/// A guest that speaks protocol 2 but reports no permission bits is
/// refused before any operation, never written back as `0644`.
#[tokio::test]
async fn an_edit_without_reported_permission_bits_is_refused() {
    let (world, racing) = racing_world();
    put_bytes(&world, "run.sh", b"echo old\n", FileMode::EXECUTABLE).await;
    racing.strip_mode.store(true, Ordering::SeqCst);
    let dispatched = world.fake.dispatch_calls_total();
    let result = edit(
        &world,
        "e1",
        json!({"file_path": "run.sh", "old_string": "old", "new_string": "new"}),
    )
    .await;
    assert!(not_started(&result), "{}", text(&result));
    assert!(
        text(&result).contains("reported no permission bits"),
        "{}",
        text(&result)
    );
    assert_eq!(world.fake.dispatch_calls_total(), dispatched);
    assert_eq!(file(&world, "run.sh").await, "echo old\n");
}

/// A guest older than protocol 2 has no compare-and-swap write, find or
/// search: refused with `sandbox_image_outdated`, never a plain write.
#[tokio::test]
async fn an_old_guest_refuses_edit_glob_and_grep() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world.put(&binding, "a.txt", "old\n").await;
    world.fake.set_guest_protocol(1);
    let dispatched = world.fake.dispatch_calls_total();
    let edited = edit(
        &world,
        "e1",
        json!({"file_path": "a.txt", "old_string": "old", "new_string": "new"}),
    )
    .await;
    assert!(not_started(&edited));
    assert_eq!(data(&edited)["code"], "sandbox_image_outdated");
    assert_eq!(world.fake.dispatch_calls_total(), dispatched);
    assert_eq!(file(&world, "a.txt").await, "old\n");
    let tools = world.stage().await;
    for (name, input) in [
        ("sandbox_glob", json!({"pattern": "*.txt"})),
        ("sandbox_grep", json!({"pattern": "old"})),
    ] {
        let result = tools[name].execute(call(name, None), input).await.unwrap();
        assert!(!result.ok, "{name}");
        assert_eq!(
            data(&result)["errorCode"],
            "sandbox_image_outdated",
            "{name}"
        );
    }
}

fn lines(result: &agentkit_core::ToolResult) -> Vec<String> {
    text(result).lines().map(str::to_owned).collect()
}

#[tokio::test]
async fn glob_lists_matching_paths_newest_first() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    for path in ["src/a.rs", "src/b/c.rs", "src/d.ts", "e.rs", "f.json"] {
        world.put(&binding, path, "x\n").await;
    }
    let tools = world.stage().await;
    let glob = |input: Value| tools["sandbox_glob"].execute(call("g", None), input);
    let all_rust = glob(json!({"pattern": "**/*.rs"})).await.unwrap();
    assert!(all_rust.ok, "{}", text(&all_rust));
    assert_eq!(
        lines(&all_rust),
        [
            "/workspace/chats/c1/e.rs",
            "/workspace/chats/c1/src/b/c.rs",
            "/workspace/chats/c1/src/a.rs",
        ],
        "newest first"
    );
    let ts = glob(json!({"pattern": "src/**/*.ts"})).await.unwrap();
    assert_eq!(lines(&ts), ["/workspace/chats/c1/src/d.ts"]);
    let below = glob(json!({"pattern": "*.rs", "path": "src"}))
        .await
        .unwrap();
    assert_eq!(
        lines(&below),
        [
            "/workspace/chats/c1/src/b/c.rs",
            "/workspace/chats/c1/src/a.rs"
        ]
    );
    let none = glob(json!({"pattern": "*.go"})).await.unwrap();
    assert!(none.ok);
    assert_eq!(text(&none), "No files match *.go in /workspace/chats/c1.");
    let invalid = glob(json!({"pattern": "[abc"})).await.unwrap();
    assert_eq!(data(&invalid)["errorCode"], "invalid_glob");
    let outside = glob(json!({"pattern": "*", "path": "/etc"})).await.unwrap();
    assert_eq!(data(&outside)["errorCode"], "path_outside_workspace");
}

#[tokio::test]
async fn glob_stops_at_one_hundred_and_says_so() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    for n in 0..101 {
        world.put(&binding, &format!("many/f{n:03}.txt"), "x").await;
    }
    let tools = world.stage().await;
    let found = tools["sandbox_glob"]
        .execute(call("g", None), json!({"pattern": "*.txt"}))
        .await
        .unwrap();
    assert!(found.ok);
    assert!(found.truncated);
    assert_eq!(data(&found)["paths"].as_array().unwrap().len(), 100);
    assert_eq!(
        data(&found)["paths"][0],
        "/workspace/chats/c1/many/f100.txt"
    );
    assert!(
        text(&found).ends_with("[more than 100 files match; narrow the pattern or the folder]")
    );
}

async fn grep_world() -> World {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world
        .put(
            &binding,
            "src/main.rs",
            "fn main() {\n    todo!()\n}\n// TODO later\n",
        )
        .await;
    world.put(&binding, "notes.md", "todo: write docs\n").await;
    world.put(&binding, "app.py", "# nothing here\n").await;
    world
}

#[tokio::test]
async fn grep_answers_files_content_and_counts() {
    let world = grep_world().await;
    let tools = world.stage().await;
    let grep = |input: Value| tools["sandbox_grep"].execute(call("s", None), input);
    let files = grep(json!({"pattern": "todo"})).await.unwrap();
    assert!(files.ok, "{}", text(&files));
    assert_eq!(
        lines(&files),
        [
            "/workspace/chats/c1/notes.md",
            "/workspace/chats/c1/src/main.rs"
        ]
    );
    let content = grep(json!({"pattern": "todo", "output_mode": "content"}))
        .await
        .unwrap();
    assert_eq!(
        lines(&content),
        [
            "/workspace/chats/c1/notes.md:1:todo: write docs",
            "/workspace/chats/c1/src/main.rs:2:    todo!()",
        ]
    );
    let counts = grep(json!({"pattern": "todo", "output_mode": "count", "case_insensitive": true}))
        .await
        .unwrap();
    assert_eq!(
        lines(&counts),
        [
            "/workspace/chats/c1/notes.md:1",
            "/workspace/chats/c1/src/main.rs:2"
        ]
    );
    let bare = grep(json!({"pattern": "TODO", "output_mode": "content", "line_numbers": false}))
        .await
        .unwrap();
    assert_eq!(
        lines(&bare),
        ["/workspace/chats/c1/src/main.rs:// TODO later"]
    );
    let none = grep(json!({"pattern": "absent"})).await.unwrap();
    assert!(none.ok);
    assert_eq!(text(&none), "No matches for absent in /workspace/chats/c1.");
}

#[tokio::test]
async fn grep_filters_by_glob_and_type_and_pages_with_offset() {
    let world = grep_world().await;
    let tools = world.stage().await;
    let grep = |input: Value| tools["sandbox_grep"].execute(call("s", None), input);
    let by_glob = grep(json!({"pattern": "todo", "glob": "*.md"}))
        .await
        .unwrap();
    assert_eq!(lines(&by_glob), ["/workspace/chats/c1/notes.md"]);
    let by_type = grep(json!({"pattern": "todo", "file_type": "rust"}))
        .await
        .unwrap();
    assert_eq!(lines(&by_type), ["/workspace/chats/c1/src/main.rs"]);
    let first = grep(json!({"pattern": "o", "head_limit": 2}))
        .await
        .unwrap();
    assert!(first.truncated);
    assert_eq!(data(&first)["nextOffset"], 2);
    assert!(text(&first).ends_with("[more output was left out; continue with offset 2]"));
    let rest = grep(json!({"pattern": "o", "offset": 2})).await.unwrap();
    assert_eq!(lines(&rest), ["/workspace/chats/c1/src/main.rs"]);
    assert!(!rest.truncated);
}

/// A pattern ripgrep refuses and a type name outside the allowed form are
/// errors, never flags; no type name can carry a ripgrep option.
#[tokio::test]
async fn grep_refuses_a_bad_pattern_and_a_flag_shaped_type() {
    let world = grep_world().await;
    let tools = world.stage().await;
    let grep = |input: Value| tools["sandbox_grep"].execute(call("s", None), input);
    let bad = grep(json!({"pattern": "fn (main"})).await.unwrap();
    assert!(!bad.ok);
    assert_eq!(data(&bad)["errorCode"], "invalid_arguments");
    assert!(text(&bad).contains("regex parse error"), "{}", text(&bad));
    let flag = grep(json!({"pattern": "x", "file_type": "x --type-add"}))
        .await
        .unwrap();
    assert_eq!(data(&flag)["errorCode"], "invalid_arguments");
    let literal = grep(json!({"pattern": "--pre=/workspace/x.sh"}))
        .await
        .unwrap();
    assert!(literal.ok, "a pattern that looks like a flag is a pattern");
    assert_eq!(
        text(&literal),
        "No matches for --pre=/workspace/x.sh in /workspace/chats/c1."
    );
}

#[tokio::test]
async fn a_read_by_lines_numbers_lines_and_says_where_to_continue() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    world.put(&binding, "ten.txt", &body).await;
    let tools = world.stage().await;
    let read = |input: Value| tools["sandbox_read_file"].execute(call("r", None), input);
    let middle = read(json!({"file_path": "ten.txt", "start_line": 3, "line_count": 2}))
        .await
        .unwrap();
    assert!(middle.ok, "{}", text(&middle));
    assert_eq!(
        lines(&middle),
        [
            "     3\tline 3",
            "     4\tline 4",
            "[lines 3 to 4; continue with start_line 5]",
        ]
    );
    assert_eq!(data(&middle)["nextStartLine"], 5);
    let tail = read(json!({"file_path": "ten.txt", "start_line": 9}))
        .await
        .unwrap();
    assert_eq!(lines(&tail), ["     9\tline 9", "    10\tline 10"]);
    assert_eq!(data(&tail)["totalLines"], 10);
    assert!(!tail.truncated);
    let past = read(json!({"file_path": "ten.txt", "start_line": 50}))
        .await
        .unwrap();
    assert_eq!(
        text(&past),
        "[end of file: /workspace/chats/c1/ten.txt has 10 lines]"
    );
    let mixed = read(json!({"file_path": "ten.txt", "start_line": 1, "offset": 0}))
        .await
        .unwrap();
    assert_eq!(data(&mixed)["errorCode"], "invalid_arguments");
    let bytes = read(json!({"file_path": "ten.txt", "limit": 7}))
        .await
        .unwrap();
    assert_eq!(
        text(&bytes).lines().next(),
        Some("line 1"),
        "byte mode unchanged"
    );
}

#[tokio::test]
async fn a_read_by_lines_of_a_file_without_a_final_newline_shows_its_last_line() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    world.put(&binding, "short.txt", "a\nb").await;
    let tools = world.stage().await;
    let read = tools["sandbox_read_file"]
        .execute(
            call("r", None),
            json!({"file_path": "short.txt", "line_count": 5}),
        )
        .await
        .unwrap();
    assert_eq!(lines(&read), ["     1\ta", "     2\tb"]);
}

/// A match whose output line alone is over the 50 KB output cap is a
/// search limit, never "no matches".
#[tokio::test]
async fn grep_never_reports_no_matches_for_a_line_over_the_output_cap() {
    let binding = chat_binding(SandboxMode::CHAT);
    let world = World::new(Some(binding.clone()));
    let long = format!("needle {}\n", "x".repeat(60 * 1024));
    world.put(&binding, "wide.txt", &long).await;
    let tools = world.stage().await;
    let grep = |input: Value| tools["sandbox_grep"].execute(call("s", None), input);
    let content = grep(json!({"pattern": "needle", "output_mode": "content"}))
        .await
        .unwrap();
    assert!(!content.ok);
    assert_eq!(data(&content)["errorCode"], "search_limit");
    assert!(
        text(&content).contains("files_with_matches"),
        "{}",
        text(&content)
    );
    let files = grep(json!({"pattern": "needle"})).await.unwrap();
    assert_eq!(lines(&files), ["/workspace/chats/c1/wide.txt"]);
}
