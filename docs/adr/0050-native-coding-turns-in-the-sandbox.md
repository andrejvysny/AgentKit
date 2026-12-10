# ADR 0050: Native Coding turns bound to a sandbox, clean-clone copy-in and git export

Status: Proposed (2026-12-10). Builds on ADR 0038 (workspaces, tool pack),
ADR 0039 (server backend), ADR 0040 (macOS microVM backend), ADR 0041
(images and inventory) and ADR 0043 (Claude Code `Coding` profile). OneMind
records its own side (Code sessions, proposals, UI) in a OneMind ADR that
follows this one and its ADR-0018.

Owner decisions this ADR implements (2026-12-10):

- **D1: host CLI, guest tools.**
- **Full Claude Code support** means the CLI stays on the host. In a bound
  turn its built-in `Bash`, `Read`, `Edit`, `Write`, `Glob` and `Grep` are
  turned off. Broker tools that act in the workspace machine replace them,
  with the same capability.
- **The subscription login never enters the guest.**
- **The source of truth for code** is the sandbox clone, which comes back
  through git export.

## Context

A native Coding turn today runs the user's Claude Code CLI with its
built-in tools on the host:

- **Working directory.** The target freezes a `CodingPolicy` (workspace
  path, built-in tool list, deny rules; `native/src/target.rs:110-123`).
  The driver runs the CLI with that workspace as its working directory
  (`claude/src/launch.rs:266-268`).
- **Tools.** The driver passes the tool list to `--tools`
  (`claude/src/launch/coding.rs:116`).
- **Permissions.** Every permission decision goes to the broker's prompt
  tool (`launch/coding.rs:117-121`). The only pinned deny rule is
  `Bash(rm -rf *)` (`launch/coding.rs:31`).
- **What OneMind grants.** OneMind grants `Read`, `Edit`, `Write`, `Glob`,
  `Grep` and `Bash` (`onemind-backend/src/native_chat/coding.rs:45-48`).
  Its broker stanza offers no governed tool (`"tools": []`,
  `native_chat/coding.rs:251-265`).

So an approved command runs on the host with no OS confinement. This is the
bypass the sandbox gap analysis ranks first.

Native **Chat** turns already reach the sandbox. OneMind stages the sandbox
contributor into the native catalog (`onemind-backend/src/agentkit_engine.rs:489-497,
534-539`) and adds the sandbox guard last (`agentkit_engine.rs:553-558`).
The staged broker test `native_chat/broker/tests/staged_sandbox.rs` runs the
real pack through the broker. The Chat launch already turns every built-in
off (`--tools ""`, `launch.rs:103-105`) and preapproves only broker tools
(`launch.rs:125-137`).

The sandbox pack has six tools (`toolpacks-sandbox/src/defs.rs:13-18`). That
is not parity with Claude Code's built-ins:

- **Read.** `sandbox_read_file` reads by byte offset (`defs.rs:175-195`).
  Claude Code's Read returns content with line numbers and reads images,
  PDFs and notebooks.
- **Edit.** No tool edits by string replacement. Claude Code's Edit does
  exact string replacement and refuses an `old_string` that is missing or
  not unique, unless `replace_all` is set.
- **Glob and Grep.** No tool searches by name pattern or by content.
  - Claude Code's Glob sorts by modification time, caps at 100 files and
    ignores `.gitignore` by default.
  - Its Grep is built on ripgrep, skips gitignored files, and has three
    output modes and a `multiline` option.
- **Shell.** `sandbox_run` is write-effect (`defs.rs:66-71`), so the mode
  table refuses it in Plan and Read-only (`toolpacks-sandbox/src/mode.rs:53-80`).
  Searching through the shell would therefore not work in Plan.

The Claude Code behaviours above come from the tools reference,
<https://code.claude.com/docs/en/tools-reference> (sections "Read tool
behavior", "Edit tool behavior", "Glob tool behavior", "Grep tool behavior"
and "Bash tool behavior"), read on 2026-12-10. That page also says that on
macOS and Linux, Glob and Grep are left out of the default tool set unless
named in `--tools`. OneMind names them, so they are present in today's
Coding turns.

Copy-in today is per file, into `<folder>/input/`. Each file is at most
256 MiB, and the workspace is marked as holding user files before the bytes
land (`workspaces/src/service/run.rs:113-133, 210-223`). Export is per file,
behind an approval card bound to the file's SHA-256 (ADR 0038 decision 14).
No path brings a repository in or a change set out.

OneMind has three precedents:

- **Claude teammate runs.** They work in a private host Git worktree of the
  folder's last commit. Their changes come back as a proposal the user
  accepts (`services/modules/code/teammate_worktree.rs:1-28`).
- **Accepting a proposal.** It writes files after checks file by file. It
  does not use `git apply` (`teammate_worktree_apply.rs:1-16`).
- **Thread turns.** A Code Thread turn becomes a patch that the host applies
  to a private index (`GIT_INDEX_FILE`, `read-tree`, `apply --check
  --cached`, `apply --cached`, `write-tree`, `commit-tree`;
  `services/modules/code/thread_git_turn.rs:150-158, 207-224`). Every
  such git call first neutralizes the repository's filter drivers: it
  lists `filter.*.clean|smudge|process` and overrides each with an empty
  value and `required=false` (`thread_git.rs:161-194`,
  `workspaces.rs:318-342`), and pins diff and quoting config
  (`thread_git.rs:74-80`). Unlike this ADR, Threads run that git in a
  worktree the agent can write.

Claude teammate runs refuse a sandbox today
(`teammate_claude.rs:117-119`).

## Decision

### 1. Binding: a field on `CodingPolicy`, not a new profile

`CodingPolicy` gains one optional field:

```rust
/// Present when the turn's tools run in a sandbox workspace (ADR 0050).
#[serde(default, skip_serializing_if = "Option::is_none")]
pub sandbox: Option<CodingSandbox>,

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodingSandbox {
    /// Identity of the consumer-pinned workspace binding (key, kind,
    /// owner scope, folder): the lowercase hex sha256 the consumer computes
    /// over its canonical form. Validated as exactly 64 hex characters.
    /// Never a host path.
    pub binding_identity: String,
}
```

**Why not a new profile.** A new `NativeProfile` variant would need a new
row in `FeatureClass::fits` (`target.rs:229-242`), a second qualification
flag and a second launch arm. All of these would duplicate `Coding`: the
same feature class, Code session continuation, turn deadline and `LEGAL-01`
class. The field follows the advisor pattern:

- **Additive.** It is optional and skipped when absent, like `advisor_model`
  (`target.rs:186-191`). Persisted host-mode targets parse unchanged.
- **Same schema version.** `EXECUTION_TARGET_SCHEMA_VERSION` stays 1
  (`target.rs:18`).
- **Older builds refuse cleanly.** An older build refuses a bound target
  through `deny_unknown_fields` (`target.rs:113`) instead of running it
  on the host.
- **No host fallback.** A bound turn that is refused or fails (for example
  `sandbox_image_outdated`, a missing backend, a tool surface mismatch) is
  never retried as a host-mode turn. A consumer that offers host mode
  again does so only as a new owner choice, and the identity rule below
  keeps the two vendor sessions apart.
- **Binding checked at execution.** The consumer resolves the turn's
  workspace binding from its own frozen record when the broker is staged,
  hashes it the same way, and refuses with
  `coding_sandbox_binding_changed` when the digest differs from
  `binding_identity`. The guest working folder must be the bound folder.
  So a binding changed between admission and execution never runs the
  turn against another workspace.

**Meaning of the other fields when `sandbox` is present:**

- **`workspace`** is the guest working folder, an absolute path under
  `/workspace/` with no `.` or `..` segment, for example
  `/workspace/code/<session>`. The host never opens it as a host path. The
  check in `native/src/capability.rs:203-208` gains this rule for bound
  policies. OneMind code that reads `FROZEN_WORKSPACE_POINTER`
  (`native_chat/coding.rs:550`) as a host folder must branch on `sandbox`.
- **`tools`** must be empty. `coding_tools_empty`
  (`capability.rs:209-214`, `launch/coding.rs:63-68`) applies to host mode
  only. A bound policy with any tool is refused with the new code
  `coding_sandbox_tools_present`.
- **`deny`** must be empty. Its rules name built-ins, which a bound turn
  does not load. It is refused with `coding_sandbox_rule_present` rather
  than ignored, so nobody believes a rule is in force.
- **`permission_mode`** keeps its four values. Section 3 maps them to the
  sandbox mode table.

**Working directory.** A bound turn runs in the same stable private
directory Chat uses, `<run_root>/cwd` (`launch.rs:269-272`). That directory
is outside every repository and empty of user files. It stays stable across
attempts because the CLI keys its session store by working directory
(`launch.rs:260-265`). Exact resume therefore keeps working.

**Identity.** The binding identity and the bound flag enter OneMind's
`coding_identity` (`native_chat/coding.rs:225-249`). Today the identity
leaves the permission mode out on purpose; that stays. A host-mode session
is therefore never resumed exactly as a bound one, or the reverse. Changing
the binding starts a fresh, seeded vendor session
(`native_chat/coding.rs:341-368`).

**CLAUDE.md.** In a bound turn the code lives in the guest, so the host
does not call `read_workspace_claude_md` (`launch/coding.rs:189-212`):

- **Where it is read from.** The consumer reads `CLAUDE.md` at the guest
  working folder through the workspace service's read.
- **Limits.** The same rules apply: at most 64 KiB (`launch/coding.rs:37`),
  UTF-8, a regular file. The guest's path rules refuse links. Only fresh
  sessions read it, as today (`native_chat/coding.rs:386-390`).
- **Trust.** It travels as the same untrusted user-turn context block
  (ADR 0043 decision 3). In a bound turn the file is guest-controlled: the
  agent can rewrite it, and the next fresh session reads the new text. It
  is therefore treated like a tool result, not like an owner file.
- **No host file expansion.** The CLI may expand `@path` references in
  user-turn text (unverified). A bound turn must not let guest text name
  host files. Guest-influenced text reaches the CLI as user-turn text in
  two places: the CLAUDE.md block, and the seed history of a fresh
  session (`native_chat/coding.rs:341-368`), which holds earlier tool
  results. No escaping mechanism is known, so the rule fails closed: the
  `sandboxed-coding` flag is set for a CLI version only when the live
  check (acceptance 5) shows no `@` expansion in either place. Until then
  no bound turn runs on that version.
- **Not loaded.** Nested `CLAUDE.md` files, `.claude/` skills, commands,
  settings and hooks are not loaded. This is the same as host Coding v1.

**Launch shape.** A bound turn uses the broker-only shape that
`OwnedMcpChat` already uses:

- **Built-ins off.** `--tools ""` stays from the base argv (`launch.rs:103-105`).
- **No prompt host.** `--permission-prompts none` stays from the base argv.
  No `--permission-prompt-tool` is passed, so the check in
  `launch/coding.rs:86-92` applies to host mode only.
- **Preapproved tools.** `--allowedTools` is exactly the broker's tool names.
- **No permission mode flag.** No `--permission-mode` is passed (the CLI
  default). The pinned `ask: ["Bash"]` rule (`launch/coding.rs:176-181`) is
  not written.
- **Deny every built-in, as a second wall.** The pinned settings file
  denies every built-in tool name in the tools reference's table as of
  the qualified CLI version (read 2026-12-10, at least `Bash`, `Read`,
  `Edit`, `Write`, `NotebookEdit`, `Glob`, `Grep`, `WebFetch` and
  `WebSearch`), in addition to `--tools ""`. The list is recorded with the
  `sandboxed-coding` qualification and refreshed with it. If a future CLI
  ignored `--tools ""`, the deny rules still hold, and the init check
  below still fails the turn. Host-mode settings stay byte-identical.

Every approval happens inside the broker's governed tools, as it does for
Chat. The mode is enforced by the sandbox guard and the tool bodies
(section 3), not by the CLI's plan mode. Whether CLI plan mode would block
MCP tools is unverified and is not relied on.

**Tool surface check, fail closed.** Nothing today checks the `tools`
array of the init frame (`claude/src/protocol.rs:26`). The decision:

1. **Record.** `NativeEvent::Init` gains an additive `observed_tools`
   field, next to `observed_auth` (`native/src/events.rs:55-69`).
2. **Check.** For a bound turn, the executor fails the attempt when the
   list holds any name that is not one of the broker's exact
   `broker_tool_names` (a prefix match on `mcp__<server>__` is not
   enough). `broker_tool_names` is what the broker serves
   (`native-broker/src/lib.rs:1152`); the permission prompt tool is never
   part of it (`native/src/ports.rs:59-61`) and is served only when the
   stanza configures a permission host (`native-broker/src/lib.rs:1156`).
   The bound stanza configures none, so the served list and the allowed
   list are the same. The new failure class is `ToolSurfaceMismatch`
   (`tool_surface_mismatch`), modelled on `AuthModeMismatch`
   (`events.rs:310`, `native-exec/src/lib.rs:1432, 1769`): the evidence is
   made durable, then the child is interrupted with
   `InterruptPolicy::Quarantine`, as for an auth mismatch
   (`native-exec/src/lib.rs:1308-1316`). The init frame comes before the
   first model request, so in practice no tool has run. The check is
   detection, though, not prevention: prevention is `--tools ""` plus the
   pinned deny rules above.
3. **On resume too.** The check runs on every attempt, resumed ones
   included.
4. **Missing list.** An init frame with no `tools` array fails the same
   way.

A bound turn needs its own capability flag, `sandboxed-coding`, qualified
per CLI version (section 6).

### 2. Tool set for parity with Claude Code's built-ins

**Which tools.** The bound broker stanza offers the sandbox pack only. The
consumer stages it through the same contributors and guards as Chat
(`agentkit_engine.rs:534-558`), filtered to namespace `sandbox`. OneMind's
`coding_broker` therefore stops sending `"tools": []` for bound turns. The
pack holds the six existing tools plus three new ones:

| Built-in | Sandbox tool | Effect | Where it runs |
|---|---|---|---|
| `Bash` | `sandbox_run` (exists) | write | guest `Exec`, ledgered |
| `Read` | `sandbox_read_file` (exists, gains line mode) | read | guest `Read`, composed on the host |
| `Write` | `sandbox_write_file` (exists) | write | guest `Write`, ledgered |
| `Edit` | **`sandbox_edit_file`** (new) | write | composed on the host: guest `Read`, then guest `Write` with compare-and-swap |
| `Glob` | **`sandbox_glob`** (new) | read | **new guest request `Find`** |
| `Grep` | **`sandbox_grep`** (new) | read | **new guest request `Search`** |
| — | `sandbox_list_files`, `sandbox_get_status`, `sandbox_export_file` (exist) | read / read / write | unchanged |

**Broker limits for a bound turn.** Every tool call now crosses the
broker, and its default limits were sized for Chat
(`native/src/broker.rs:42-51`): 64 calls per turn, 256 KiB of arguments
per call, and an effect timeout of 120 s (`call_timeout_ms`), after which
the broker reports the call as `effect_uncertain`
(`native-broker/src/lib.rs:538-549`). A coding turn of up to 50 vendor
turns (`launch/coding.rs:34`) routinely makes more than 64 calls. The
bound broker stanza therefore carries its own limits, chosen by the
consumer and frozen with the turn:

- **Calls.** At least 1,000 per turn (initial value).
- **Arguments.** At least `WRITE_FILE_MAX_BYTES` plus envelope, so that
  `sandbox_write_file` of a 5 MiB file is not cut by the broker.
- **Effect timeout and run deadline.** The bound pack clamps
  `sandbox_run`'s `timeout_ms` to `call_timeout_ms − LEASE_WAIT_MS − 60 s`,
  so the sandbox, not the broker, ends a long command and the result is a
  real timeout, never an uncertain effect. To match Claude Code's Bash
  ceiling of ten minutes (tools reference, "Timeout and output limits"),
  a bound turn freezes `call_timeout_ms` = 680 s, which gives a 600 s run
  clamp.
- **Vendor budget follows.** The broker's installed deadline grows with
  it (`native-broker/src/lib.rs:176-185`), and the vendor MCP request
  budget must stay above the whole chain (`launch.rs:52-61`). That budget
  is passed per launch as `MCP_TOOL_TIMEOUT` (`launch.rs:246`), so a bound
  launch sets it from its frozen limits: 360 s approval + 680 s effect +
  60 s margin = 1,100 s, below the 30 min Code turn deadline
  (OneMind `native_chat/coding.rs:52`). Host-mode and Chat launches keep
  540 s. Whether the CLI honours a value above 540 s is unverified; until
  the live check (acceptance 5) records it, the bound clamp falls back to
  the default 120 s effect timeout, that is, a 40 s run.
- **Executor idle timeout.** The CLI prints nothing while a tool runs, and
  the executor's idle timeout defaults to 120 s (`native/src/ports.rs:216`,
  used at `native-exec/src/lib.rs:1162`). The broker keeps an in-flight
  gauge so the host can tell tool silence from inference silence
  (`native-broker/src/lib.rs:245-250`). The executor does not let the idle
  or startup budget preempt a turn while any broker call is live, effect
  or approval (`native-exec/src/lib.rs:1355-1367`), so a long
  `sandbox_run` is not cut as idle. Effect time, unlike approval time,
  still counts against the 30 min turn deadline
  (`native-exec/src/lib.rs:1171-1190`).

**`sandbox_read_file` line mode.** Additive, optional `start_line` and
`line_count` arguments. They cannot be combined with `offset` or `limit`.
In line mode the result carries a line number on each line. The host
composes it from raw reads of at most `READ_FILE_MAX_BYTES` (10 MiB,
`workspaces/src/limits.rs:75`). It returns at most 2,000 lines or 50 KB,
the existing model caps (`defs.rs:20-23`). The byte mode is unchanged.

**`sandbox_edit_file`** takes `file_path`, `old_string`, `new_string` and
`replace_all` (default false). Edits run in this order:

1. **Read.** The host reads the file raw. It must be a regular UTF-8 text
   file of at most `WRITE_FILE_MAX_BYTES` (5 MiB, `limits.rs:73`).
2. **Match.** `edit_not_found` when `old_string` is absent.
   `edit_not_unique` when it occurs more than once and `replace_all` is not
   set.
3. **Replace.** The host computes the new text.
4. **Write.** One `Write` operation carries a new optional field,
   `expected_sha256`, the digest of the bytes read. The guest refuses with
   a new `GuestErrorCode::Stale` when the file changed in between. The tool
   answers `edit_stale`, and the model reads again.

`WriteRequest` has no such field today (`sandbox-proto/src/guest/request.rs:78-95`).

Further rules:

- **Permission bits.** The edit keeps the file's permission bits.
  `FileData` and `Entry` carry no mode today (`guest/reply.rs:76-88`,
  `guest.rs:101-108`), so `FileData` gains an additive `mode`.
- **Ledger.** The argument hash covers the edit arguments. A redelivery
  replays the row and never edits twice (INV-3).
- **No read-before-edit rule.** Claude Code requires a prior Read for
  older models; newer models may edit an unread file when reading it
  would need no prompt, and an edit of a changed file is allowed when
  `old_string` still matches exactly once (tools reference,
  "Read-before-edit"). The compare-and-swap gives the same safety against
  stale edits, so this ADR adds no such rule.
- **What the swap protects.** The guest checks the digest before its
  rename. A process of the workload that writes the file in between can
  still race it. That is acceptable: the file is in the agent's own
  machine, and the next export shows whatever landed.

**`sandbox_glob`** takes `pattern` and an optional `path`. The new guest
request `Find` answers paths sorted by modification time, newest first
(the tools reference says "sorted by modification time" without naming
the direction; newest first is this ADR's choice).

- **Cap.** At most 100 results, with a truncation flag. This matches
  Claude Code's Glob.
- **Gitignored files.** They are included by default, as in Claude Code.
- **Links.** Never followed.

**`sandbox_grep`** takes `pattern` (ripgrep syntax), an optional `path`,
`glob`, `type`, `output_mode` (`files_with_matches` as default, `content`,
`count`), `-i`, context lines, `multiline`, `head_limit` and `offset`. These
match Claude Code's Grep. The new guest request `Search` answers it.

**How `Find` and `Search` run in the guest.** `agentkit-sandboxd` runs the
image's ripgrep (`sandbox-image/apt-packages.txt:21`):

- **Fixed command.** The absolute path of the binary is called with a fixed
  argv built from typed fields: `--no-config`, never `--pre`, never
  `--follow`, and modification-time sorting for `Find`. These are
  ripgrep's flags as generally documented, but its manual was not read for
  this ADR (unverified). The implementation pins them against the image's
  `rg --help`.
- **No argument injection.** The model's fields never become flags.
  These are read requests allowed in Plan, and some ripgrep flags start
  processes (`--pre`, `--search-zip`), so a smuggled flag would turn a
  Plan-mode read into a command. The rules:
  - the pattern is passed as one argv element after `-e` (or after `--`),
    so a pattern that starts with `-` is a pattern
  - `glob` is passed as one `--glob=<value>` element
  - `type` must match `^[a-z0-9_+-]{1,32}$` and be a name in the image's
    `rg --type-list`; `--type-add` is never passed
  - the search path follows `--` as the last element
  - `--pre`, `--pre-glob`, `--search-zip`, `--follow` and `--type-add`
    are never passed (flag names unverified, as above)
- **Search root.** `path` resolves under the request's root by the same
  per-component no-follow rules as `Read` (`RelPath`, containment row
  C-9). A root that is, or passes through, a link is refused and never
  handed to ripgrep, because ripgrep may follow a link named on its
  command line even without `--follow` (unverified).
- **Environment.** Cleared, with uid 1000, a working directory under the
  root, and the machine's limits.
- **No shell.**
- **Deadline.** 30 s.
- **Output.** At most 2,000 lines or 50 KB answer the model. The guest
  stops reading output at `OBSERVE_CHUNK_MAX_BYTES` (`limits.rs:97`).

The root disk is read-only and is pinned by the image digest, so a workload
cannot replace the binary.

These are read requests. They take no workspace lease, like `Read` and
`List` (ADR 0038 decision 10). They are allowed in every mode, Plan
included, and pass the ledger only as read-effect calls.

**Rejected alternatives for search:**

- Searching through `sandbox_run` would be write-effect and refused in Plan.
- Composing search from `List` on the host is bounded at depth 4 and 500
  entries (`limits.rs:81-85`).
- Linking the coding pack's own walker and search
  (`toolpacks-coding/src/search.rs`) into sandboxd. It differs from
  Claude Code's Grep (RE2 `regex`, its own glob compiler; `search.rs:11-26`)
  and would pull a layer-4 crate with governance dependencies into the
  guest binary.

**Cost.** The new requests (`Find`, `Search`, the `Write.expected_sha256`
field, `Unpack` from section 4) and `FileData.mode` change the guest
protocol:

- **Version bump.** `PROTOCOL_VERSION` goes from 1 to 2
  (`sandbox-proto/src/frame.rs:23`).
- **Image rebuild.** sandboxd changes. Its hash is pinned in the image
  build (ADR 0040 §5), so the image is rebuilt and recorded again under the
  ADR 0041 rules.
- **No version fallback.** In the `hello` handshake the guest answers or
  closes on a version mismatch (`sandbox-proto/src/guest/request.rs:11-19`),
  and the control channel is used once per machine (ADR 0040 §3, "Exactly
  one control connection per VM lifetime"). A host cannot
  try version 2 and fall back to 1 on the same machine. The host therefore
  speaks the version recorded for the workspace's image.
- **Old images.** A bound Coding turn refuses a workspace whose image
  predates protocol 2, with `sandbox_image_outdated`. The owner updates the
  workspace image (ADR 0041) first.
- **Open check.** Whether the image inventory records the guest protocol
  today was not checked. If it does not, it gains that field.

**Port.** `SandboxBackend` gains `find` and `search`. It also carries the
new write field and the `Unpack` operation kind. The in-memory fake in
`agentkit-testkit` and the backend conformance suite gain the same, so the
fake, the container backend and the VM backend run one suite.

**Gaps that remain, stated:**

- Read does not render images, PDFs or notebooks.
- There is no `run_in_background`, and a bound `sandbox_run` is clamped
  under the broker's effect timeout (600 s, or 40 s until qualified; see
  "Broker limits" above), not the pack's 3,600 s (`limits.rs:71`).
- `sandbox_edit_file` refuses non-UTF-8 files, as Claude Code's Edit
  does (tools reference, "Non-UTF-8 files").
- `NotebookEdit`, `MultiEdit`, `WebFetch`, `WebSearch`, `Task` and
  `ExitPlanMode` are not offered.
- Nested `CLAUDE.md` loading on file reads is not done.

### 3. Permission modes in a bound turn

**Where the mode comes from.** It comes from the turn's frozen
`CodingPolicy.permission_mode`. The consumer passes it to the sandbox
guard, either as the binding's mode or through a `CodingPermissionAuthority`.

**Mapping.** The native `CodingPermissionMode` (`target.rs:99-108`) maps to
core's `CodingMode` by name. `SandboxMode::from_coding_mode`
(`mode.rs:36-44`) then applies:

| Coding mode | Sandbox mode | run / write / edit | read / list / glob / grep | `sandbox_export_file` | New network host | Git export proposal (section 5) |
|---|---|---|---|---|---|---|
| `Ask` | `AskBeforeChanges` | run, no prompt | run | asks | asks | owner accepts |
| `AutoEdit` | `EditAutomatically` | run, no prompt | run | asks | asks | owner accepts |
| `FullAuto` | `FullAccess` | run, no prompt | run | no ask (D-29) | asks | owner accepts |
| `Plan` | `Plan` | refused, final (`plan_mode`) | run | refused | n/a | none produced |

**Ask behaves differently in a bound turn.** In a host Coding turn, Ask
sends every command and edit to the host (`launch/coding.rs:11-16`). In a
bound turn, commands and edits run without a prompt, because the machine is
the boundary (ADR 0038 decision 14, "Mode table"; spec D-13). Only boundary
crossings ask:

- network hosts
- file exports
- accepting a patch

The consumer's UI says so wherever the mode is chosen.

**Plan.** In host mode, leaving Plan means approving a plan through the
CLI's `ExitPlanMode`. In a bound turn, Plan is a read-only turn. The user
changes the mode for the next turn.

**Approvals.** Every approval in a bound turn is a governance approval
inside a broker tool, as in Chat. The `sandbox` namespace stays in
`NO_STANDING_NAMESPACES` (`governance/src/staging.rs:25`), so no remembered
yes covers a sandbox call.

### 4. Clean-clone copy-in

**Base commit.** A bound Coding session starts from a host Git repository
that the consumer grants. The rules are those of Claude teammate folders:
the top of a repository with at least one commit
(`teammate_worktree.rs:6-10`). The base is a commit the consumer pins at
admission, HEAD by default. Uncommitted changes are not included.

**How the host reads the repository.** The host builds the clone from the
object database at the base commit, never from the working tree:

- **Object reads only.** `git ls-tree -r -z --full-tree <base>` and
  `git cat-file --batch`. Nothing is checked out, so no smudge filter runs.
  The gitattributes documentation ties filters to checkout, add and commit,
  <https://git-scm.com/docs/gitattributes>.
- **Hardened git.** Every host git call uses the options OneMind already
  uses (`services/modules/code/thread_git_safe.rs:335-367`):
  - `-c core.hooksPath=/dev/null`
  - `-c core.fsmonitor=false`
  - `-c core.attributesFile=/dev/null`
  - a cleared environment with `GIT_TERMINAL_PROMPT=0`,
    `GIT_OPTIONAL_LOCKS=0` and `GIT_ATTR_NOSYSTEM=1`
  - a null stdin, a 30 s timeout (`thread_git_safe.rs:371`), and kill on
    drop
  - the filter neutralization and pinned diff config of `config_for`
    (`thread_git.rs:161-194`, `74-80`): every filter driver the repository
    config names is overridden with empty `clean`, `smudge` and `process`
    and `required=false`

  This ADR adds:
  - `GIT_CONFIG_NOSYSTEM=1` and `GIT_CONFIG_GLOBAL=/dev/null`
    (<https://git-scm.com/docs/git-config>, "ENVIRONMENT")
  - `GIT_NO_REPLACE_OBJECTS=1` and `-c core.untrackedCache=false`
    (unverified: the documentation for these two was not read for this
    ADR)

  The host resolves `git` once, to an absolute path. The git documentation
  for `core.hooksPath` and `core.fsmonitor` was not re-read for this ADR.
  The claim that these options stop hooks and fsmonitor commands rests on
  OneMind already using them (`thread_git_safe.rs:343-351`) and on
  acceptance row C-15. No existing test was found that checks it.

  **Where this code lives.** It sits behind a new host port,
  `SandboxRepoSource`. The port yields the tree listing and the blob bytes
  at a base commit. AgentKit ships a reference implementation in
  `agentkit-toolpacks-sandbox` (layer 4), the same crate as the reference
  patch applier (section 5). A consumer may use it or its own hardened git.
  The workspace service in layer 3 sees only entries and bytes; it never
  sees git.

**What enters the guest:**

| Tree entry | In the guest |
|---|---|
| `100644`, `100755` blob | regular file, mode 0644 / 0755 |
| `120000` symlink | symlink with its target verbatim. It has meaning only inside the guest; guest path rules refuse links for reads and exports (C-9). |
| `160000` gitlink (submodule) | left out, listed in the copy-in report |
| LFS pointer | the pointer file as stored; no smudge runs |

**What never enters the guest:**

- untracked files
- ignored files (so no untracked `.env`)
- the host's `.git` directory: no hooks, config, remotes with credentials
  in their URLs, refs, reflog or history

**Host tree entries are checked too.** A crafted repository can store
names git would not create, such as `.GIT/hooks/x` or `sub/.git/config`.
The host applies the path rules of section 5 (the `.git` component rule
with its normalizations, no `..`, no absolute path, UTF-8, length) to
every listed entry before anything is sent. A copy-in with such an entry
is refused with `clone_refused`; it is not silently filtered, because the
tree check below would then fail anyway.

**Tracked secrets.** A tracked secret is copied, because it is part of the
tree. The copy-in report names tracked files that match the credential
patterns of the coding pack. The copy-in marks the workspace as holding
user files before the bytes can land, as `copy_in` does
(`run.rs:210-223`). From then on, web and MCP calls ask (OneMind ADR-0018 §5).

**Transport: the new guest request `Unpack`.**

- **Data.** It carries a tar stream (ustar subset), its length and its
  SHA-256, the way `Write` carries a file: the bytes follow as data
  frames of at most 1 MiB (`DATA_MAX_BYTES`, `sandbox-proto/src/frame.rs:35`),
  and the guest checks the digest before its rename.
- **Streamed, never buffered.** At up to 1 GiB the clone cannot take the
  shape of `copy_in`, which takes the whole file as a `Vec<u8>`
  (`run.rs:117-123`). The port's unpack call takes a byte stream. The host
  either produces the tar twice from the object database (once to hash,
  once to send) or spools it to a private temp file; it never holds it in
  memory.
- **Checks in the guest, per entry:**
  - relative paths under the target folder only (the `RelPath` rules), with
    no `..`, no absolute paths and no hardlinks
  - no device, FIFO or socket entries
  - modes masked to 0644 / 0755
  - a symlink is written only as a link, never followed
  - no entry is written below a link: parents are created and opened per
    component with no-follow, so an entry `link/x` after a link `link` is
    refused
  - a path that appears twice is refused
- **Atomic.** The guest unpacks into `.sandbox/staging/<op>` and renames it
  to the working folder. The working folder must not exist yet.
- **Ledger.** It is one ledgered operation (`OperationKind::Unpack`).

Per-file `copy_in` is not used. It writes into `input/` with numbered names
and one operation per file (`run.rs:113-133`). For a tree of ten thousand
files that is the wrong shape.

**Limits (initial values).**

| Limit | Value | Refusal |
|---|---|---|
| Entries | 50,000 | `clone_too_large` |
| Total bytes | 1 GiB | `clone_too_large` |
| One file | 256 MiB (`COPY_IN_MAX_BYTES`, `limits.rs:77`) | `clone_too_large` |
| Path length | 4,096 bytes | — |

The total is also checked against the disk quota before dispatch
(ADR 0038 decision 10).

**Base commit in the guest.** After `Unpack`, the host runs one fixed
command as a ledgered `Exec`. The model never supplies it:

```
git init -q && git add -A -f && git -c user.name=agentkit -c user.email=sandbox@agentkit.invalid commit -q --no-verify -m base
```

The command also passes `-c core.autocrlf=false` and
`-c core.hooksPath=/dev/null`, and `git init` passes
`--object-format=<format>` with the host repository's object format
(`sha1` or `sha256`, read from the host's `extensions.objectFormat`).
Otherwise a SHA-256 host repository could never match the tree check.
The option and config key are stated from general knowledge of git, not
from a manual read for this ADR (unverified); the clean clone row tests a
SHA-256 repository. `-f` is needed because
the folder holds only tracked files, and some of them may match ignore rules
(force-added on the host). The command then prints `HEAD` and `HEAD^{tree}`.

**Tree check.** Git tree ids are content addresses. The host computes the
**expected base tree** in Rust, a pure function in `agentkit-workspaces`.
It takes the `ls-tree` listing with the gitlink entries removed, because
those never enter the guest. The guest's base tree id must equal it;
otherwise the session is refused with `clone_tree_mismatch`.

The check also fails closed when in-tree `.gitattributes` text or eol rules
make the guest's `git add` store different blobs than the host holds. How
often that happens in practice is unverified.

A lying guest gains nothing from this check: section 5 validates everything
on the host, against the host's own base.

**History.** v1 copies a snapshot. History (for `git log` and `blame` in
the guest) is not decided.

**Where the clone lives.** In an existing workspace kind, under a folder of
the binding, for example the agent's home at `code/<session>`.
`WorkspaceKind` has no clone kind. `HostFolder` is reserved and not built
(`workspaces/src/workspace.rs:15-28`). The store checks `kind` against a
fixed list (`store/src/schema.rs:580`). This ADR adds no kind.

**Clone record.** The workspace context records one clone record per
(workspace, folder):

- host base commit and base tree id
- guest base commit
- export base tree (section 5)
- copy-in digest
- state

It is a new table behind `WorkspaceRepository`, written under the workspace
lease. It gets an in-memory twin and runs the repository suite on both.
This is a `SCHEMA_VERSION` bump from 25 (`store/src/schema.rs:27`), with
the downgrade tests. The number is assigned when the change lands, after
whatever ADR 0051 and 0052 take.

**Operation ids for host-driven operations.** Copy-in and export run
without a model call, so no ledger hands them an execution id. The
consumer derives a stable id, as OneMind already does for run sources
(`onemind-runtime/src/sandbox/agent_sources.rs:29-33`):

- clone: `clone:<sha256(session, base commit)>`
- export: `export:<sha256(session, turn, sequence)>`

The workspace service still never derives one itself (INV-2). A
redelivered copy-in or export replays its row.

### 5. Git export

**When.** The export runs at the end of each completed bound turn, and when
the owner asks for it. The model never triggers it, and no model tool
exists for it in v1. A model therefore cannot skip it or flood the owner
with proposals. This mirrors `settle_completed` for teammate worktrees
(`teammate_worktree.rs:13-15`).

**Production in the guest** is a fixed, host-composed, ledgered `Exec`:

```
G="git -c core.hooksPath=/dev/null -c core.quotePath=true -c diff.noprefix=false -c diff.mnemonicPrefix=false -c diff.relative=false"
$G add -A && t=$($G write-tree) && echo "$t" && $G diff --binary --full-index --no-renames --no-ext-diff --no-textconv --no-color --src-prefix=a/ --dst-prefix=b/ <export base tree> "$t" > /workspace/.sandbox/export/<op>.patch
```

The host fills in only `<export base tree>` (hex it holds) and `<op>`
(a plain segment). The new tree id is the guest's printed output. The
`Exec` has a fixed deadline of 120 s and the normal output limit. The
`-c` options make an honest guest produce the form the validator expects;
a guest that ignores them only produces a patch the validator refuses.

**Keeping the export base in the guest.** The export base tree must stay
in the guest's object database. After each produced patch, a second
fixed `Exec` (`git commit-tree` of the new tree, then `git update-ref`)
records it as a commit under `refs/agentkit/exports/<n>`, so that an
ordinary `git gc` keeps it. The
agent can still delete it (or `.git`). The export then fails with
`clone_base_missing`; it never falls back to a diff against something
else.

**No `-f` here.** Unlike the base commit, the export stages without `-f`:

- **Excluded.** New files that the repository's ignore rules match, such as
  `node_modules/`, `target/` or a `.env` that a build created, stay out of
  the patch.
- **Still staged.** Files that are already tracked stay in. The gitignore
  manual says ignore rules do not affect tracked files
  (<https://git-scm.com/docs/gitignore>; that sentence was not re-read for
  this ADR, so this is unverified).
- **Visible.** The agent can change `.gitignore` itself, but that change is
  part of the patch and shows on the card.

**Where the output goes.** The patch file and the unpack staging directory
are under `/workspace/.sandbox/`, at the workspace root. The clone lives in
a folder below it (`code/<session>`), so neither is staged.

The host then reads the patch with a raw `Read` of at most 64 MiB
(`EXPORT_FILE_MAX_BYTES`, `limits.rs:79`). The guest's git, its config and
its hooks are under the guest's control. That is acceptable, because
everything they produce is untrusted data that the host validates.

**The host never runs git in a tree the guest controls, or with config the
guest supplied.** No guest file, guest `.git` or guest config is ever
materialized on the host. Only the validated patch bytes cross.

**Validation on the host.** A new pure module, `agentkit-workspaces::patch`,
parses the patch in Rust. It runs no git, no process and no file system
call. It accepts a closed grammar: `diff --git` sections with `index`,
`new file mode`, `deleted file mode`, `old mode` / `new mode`, text hunks
and `GIT binary patch` literal or delta blocks. It refuses everything else.

**Refused headers:**

- `rename`, `copy` and `similarity` headers (the producer passes
  `--no-renames`)
- combined diffs (`diff --cc`)
- `Binary files … differ` without data
- a section whose names disagree: after unquoting, the `diff --git a/X
  b/Y` names, the `---` name and the `+++` name must all be the same path
  (or `/dev/null` on the side of an added or deleted file), and every name
  must carry the `a/` or `b/` prefix. Otherwise the validator could check
  one name while `git apply` uses another.
- an `index` line whose ids are not full-length hex for the host's object
  format

**Refused modes:**

- every mode other than `100644` and `100755`
- `120000` (symlink), whether the symlink is added, changed or reached by a
  mode change
- `160000` (gitlink)

**Refused paths.** Each path is C-unquoted first, so an escape cannot hide a
refused name. A path is refused when:

- it is absolute, empty, or contains a NUL or a backslash
- it has an empty, `.` or `..` component
- it is not valid UTF-8 (v1)
- it is longer than 4,096 bytes, or has a component longer than 255 bytes
- any component equals `.git` after case folding, Unicode NFC/NFD
  normalization, removal of the code points HFS+ ignores (zero-width
  joiners and similar, as git's own `.git` check does), and removal of
  trailing dots and spaces. `.GIT`, `.git.`, `.Git ` and `.g<U+200C>it` are
  refused on every host. The NTFS short name `git~1` is refused too. The
  reason is that default macOS and Windows file systems can resolve these
  spellings to `.git`. That is stated from general knowledge, not from a
  source read for this ADR (unverified).
- one path is a directory prefix of another file path in the same patch
- two paths of the patch, or a path the patch adds and a different path
  of the export base tree, are equal after the same case folding and
  normalization. On a case-insensitive checkout `README.md` and
  `readme.md` are one file, so working-tree accept would overwrite one
  with the other.
- **one of its ancestors is a symlink in the export base tree**, for example
  `link/x` where `link` is a tracked symlink, or it equals or lies below a
  gitlink path of the host base. The validator receives the base tree's
  symlink and gitlink paths from the host's own listing (section 4). It
  does not rely on git: the git-apply manual says nothing about symlinks
  (<https://git-scm.com/docs/git-apply>), and working-tree accept would
  otherwise write through the link.

**Refused contents:**

- patches over 64 MiB, or with more than 10,000 files
- a binary block whose stated result exceeds 64 MiB

**Flagged, not refused.** These paths are allowed but flagged on the card:

- `.gitmodules` and `.gitattributes`
- `.github/`, `.husky/` and `.claude/`
- `CLAUDE.md` and `.envrc`
- any file that becomes executable

These can change what later runs on the host when the owner uses the
repository.

A refused patch answers `patch_refused`, with a closed reason enum
(`git_dir`, `symlink`, `gitlink`, `path_escape`, `path_collision`, `mode`,
`too_large`, `grammar`) and the offending path escaped.

**The proposal card.** A valid patch becomes a proposal. The consumer shows
it as a diff card. AgentKit hands it over through a new host port,
`SandboxPatchSink`, the sibling of `SandboxExportSink`
(`toolpacks-sandbox/src/ports.rs:116-124`). The sink receives:

- the patch bytes and their SHA-256
- the host base commit, the export base tree and the new tree id
- the parsed file list
- the operation id, to deduplicate

The card shows:

- each file with its added and removed line counts
- mode changes
- the old and new sizes of binary files
- the flags listed above
- the text hunks, with control, bidirectional and invisible characters
  escaped by the same rules as the export card (ADR 0038 decision 14, F-14)

**Accepting.** Acceptance is bound to the patch SHA-256 and the export base
tree. It can be used once.

- **Every mode asks.** The proposal needs the owner's accept in every mode,
  FullAccess included. FullAccess skips the card for file exports
  (`mode.rs:58-60`; D-29). A patch is different: it changes the owner's
  repository, so it always asks.
- **Supersession.** A newer proposal of the same session replaces an
  undecided older one. This is safe because every patch is cumulative
  against the export base tree, which only an accept moves.
- **Base movement.** Accepting moves the clone record's export base tree to
  the accepted tree. Rejecting leaves it where it was.

**Applying the patch, in the host's own repository.** No checkout is
touched while the patch is applied:

1. **Index.** `GIT_INDEX_FILE=<private> git read-tree <host base commit>`.
   The host base commit is the base the export base corresponds to. After
   an accept, it is the commit of the last accepted proposal.
2. **Apply.** `git apply --cached --whitespace=nowarn <patch>`. The patch
   applies only to the index, and `--unsafe-paths` has no effect with
   `--cached` (<https://git-scm.com/docs/git-apply>). The host never passes
   `--unsafe-paths`, `--reject` or `--3way`.
3. **Tree check.** `git write-tree` gives the result tree. The host lists
   it, removes the gitlink entries, and computes the tree id in Rust (the
   same function as in section 4). That id must equal the guest's new tree
   id. Otherwise the result is `patch_tree_mismatch` and no ref is made.
   Objects already written stay as unreachable objects.
4. **Commit.** `git commit-tree` with a fixed author, `-c
   commit.gpgSign=false`, and the parent set to the host base.

Every call uses the hardened git of section 4.

**Keeping the host base alive.** With the working-tree result (below) the
commit of step 4 has no ref, and a later `git gc` in the owner's repository
could prune it, so the next `read-tree` would fail (git's pruning of
unreachable objects is stated from general knowledge, unverified). The
host therefore pins the session's current host base with
`refs/agentkit/sessions/<session>/base`. Copy-in creates it at the pinned
base commit; each accept moves it; it is deleted when the session ends.
This is the one ref a session writes into the owner's repository besides
an owner-chosen branch. A base that is gone anyway (the owner pruned it)
fails the export with `clone_base_missing`. The session id used in any ref
name is host-derived, never guest-supplied, and is restricted to
`[a-z0-9-]{1,64}` so that it is a valid ref component without relying on
`git check-ref-format`'s rules (not read for this ADR).

**Open question about attributes.** The git-apply manual does not say
whether `apply --cached` consults in-tree `.gitattributes`. The
gitattributes manual names only the whitespace attribute for apply. Filters
are tied to checkout, add and commit. Acceptance row C-15 tests a patch
that adds a `.gitattributes` with a filter defined in the host repository's
config. Until that row passes, the claim that no filter runs is unverified.

**Result.** The owner chooses one of two:

- **Branch.** The host creates `refs/heads/agentkit/<session>/<n>` at the
  new commit with `git update-ref <ref> <commit> ""`. The empty old value is
  meant to refuse a ref that already exists; that reading of `update-ref`
  is unverified.
- **Working-tree changes.** The consumer writes the commit's files into the
  owner's checkout through its existing accept path. It checks each file
  first: every touched file must still hold the pre-image, and an added path
  must be free. Each file is checked again just before it is written
  (`teammate_worktree_apply.rs:1-16`). The bytes come from the commit's
  blobs, not from a worktree. The validator only knows the base tree, not
  the owner's checkout, which can hold untracked links. So the accept
  opens every parent directory per component without following links,
  inside the checkout root, and refuses a file whose parent is a link or
  not a directory. It writes with modes 0644 or 0755 only.

**Where the code lives.** The apply is behind the port. AgentKit ships a
reference applier in `agentkit-toolpacks-sandbox` (layer 4, which may run
processes), so that C-15 can run in AgentKit. A consumer may use it or its
own hardened git. The validator stays in layer 3 (`agentkit-workspaces`),
pure, and under the 1,000-line limit (split into `patch/` modules).

**Claude teammate runs.** A Claude teammate run that asks for a sandbox
becomes a bound turn under this ADR, instead of `SANDBOX_UNSUPPORTED`
(`teammate_claude.rs:117-119`). Its host worktree path stays for runs
without a sandbox. That is OneMind's change to record.

### 6. Wire, contract and schema changes

| Change | Where | Kind |
|---|---|---|
| `CodingPolicy.sandbox`, `CodingSandbox` | `agentkit-native` `target.rs` | additive serde field; schema version stays 1 |
| `coding_sandbox_tools_present`, `coding_sandbox_rule_present`, bound `coding_workspace_invalid` rule | `native/src/capability.rs` | new validation codes |
| `coding_sandbox_binding_changed` | consumer broker staging (section 1) | new refusal code |
| Bound broker limits (calls, argument bytes, run-deadline clamp) | consumer broker stanza, `toolpacks-sandbox` | frozen per turn; host-mode and Chat limits unchanged |
| `NativeEvent::Init.observed_tools`, `FailureClass::ToolSurfaceMismatch` | `native/src/events.rs`, `native-exec` | additive event field, new failure class |
| `sandboxed-coding` capability flag | `ClaudeSupportMatrix` | new flag; qualification record per CLI version |
| Bound launch shape | `claude/src/launch.rs`, `launch/coding.rs` | new argv branch; bound settings file denies every built-in; bound `MCP_TOOL_TIMEOUT` from the frozen limits; `config_identity` changes only for bound targets |
| `refs/agentkit/sessions/<session>/base`, `refs/heads/agentkit/<session>/<n>` (host); `refs/agentkit/exports/<n>` (guest) | reference applier, consumer | new ref namespaces written by the host |
| `Find`, `Search`, `Unpack`, `WriteRequest.expected_sha256`, `FileData.mode`, `GuestErrorCode::Stale`; `PROTOCOL_VERSION` 2 | `agentkit-sandbox-proto`, `agentkit-sandboxd` | guest protocol change; image rebuilt and recorded again |
| `SandboxBackend::find`, `search`, `Unpack` kind | `agentkit-workspaces` port, testkit fake, conformance suite, container adapter | port change |
| Clone record table | `WorkspaceRepository`, `agentkit-store` | `SCHEMA_VERSION` bump with downgrade tests |
| `sandbox_edit_file`, `sandbox_glob`, `sandbox_grep`; line mode on `sandbox_read_file` | `toolpacks-sandbox/src/defs.rs` | new tool names; additive arguments |
| `SandboxPatchSink`, `SandboxRepoSource`, `patch` validator, tree-id function | `toolpacks-sandbox/src/ports.rs`, `workspaces` | new ports, new modules |
| New codes, listed below | `core/src/failure_table_sandbox.rs`, `docs/contracts.md` "Sandbox tool codes" | rows in both, checked by `core/tests/failure_catalog.rs` |

The new codes are `edit_not_found`, `edit_not_unique`, `edit_stale`,
`search_limit`, `clone_too_large`, `clone_refused`, `clone_tree_mismatch`,
`clone_base_missing`, `patch_refused`, `patch_tree_mismatch` and
`sandbox_image_outdated`. `search_limit` already exists as a coding-pack
code (`toolpacks-coding/src/search.rs:813`); the sandbox row reuses the
name with the same meaning.

**Three-edit rule.** As far as this read found, neither
`NativeExecutionTarget` nor the sandbox tool results are a contracts DTO:

- A search of `rust/crates/contracts`, `schema_bundle.json` and
  `packages/*/src` for `plainChat`, `permissionPromptTool` and
  `authModeMismatch` finds nothing.
- ADR 0038 decision 15 states that the sandbox pack changed no DTO.

The three-edit rule (DTO, `schema_bundle.json`, TypeBox) and
`contracts:check` are therefore not triggered by this ADR. ADR 0043
"Consequences" says they apply to native changes; this read did not find
where. Two things would trigger the rule: surfacing proposals or the tool
surface failure as a `run.*` event, or a new `run.warning` code (which also
needs its row in `docs/contracts.md`).

**Public API.** The public API of `agentkit-native`,
`agentkit-sandbox-proto`, `agentkit-workspaces` and
`agentkit-toolpacks-sandbox` changes. Its baselines are reviewed and
updated with `bun run update:rust-api`.

**OneMind.** The new tool names are wire contracts for OneMind (NG-15). They
are additions only; nothing is renamed.

## Consequences

- **Containment.** A bound Coding turn runs no agent effect on the host.
  The only effects on the host are host-side git object reads at copy-in,
  the session base ref (`refs/agentkit/sessions/<session>/base`, section
  5), and the owner-accepted application of a validated patch (a branch
  or working-tree changes).
- **Credentials.** The subscription login, the CLI's session store and
  every host file stay outside the guest. C-2 already checks the guest for
  host credentials; it gains the bound case.
- **Split state.** The CLI's view of the code comes entirely through tools,
  so its own file cache, checkpoints and `/rewind` (vendor features) see
  nothing.
  - Code checkpoints for bound sessions are not decided.
  - The vendor session store on the host holds tool results, that is,
    guest file contents. ADR 0043 already records that Coding sessions live
    in the user's vendor store.
- **Image updates.** A protocol 2 image is required. Existing workspaces
  keep working for Chat and agent runs on their image. Bound Coding refuses
  them until the image is updated.
- **Tool timeouts.** The broker ends an effect after `call_timeout_ms`
  (120 s by default, `native/src/broker.rs:48`) and reports it as
  `effect_uncertain` (`native-broker/src/lib.rs:538-549`); the vendor MCP
  request budget above it is 540 s (`launch.rs:61`). Both are far below
  the longest `sandbox_run` deadline, 3,600 s plus the lease wait
  (`defs.rs:93-99`). A bound turn raises its own broker limits and clamps
  the run deadline under them (section 2): 600 s once the CLI is shown to
  honour the larger `MCP_TOOL_TIMEOUT`, 40 s until then. Commands longer
  than ten minutes do not fit, as on the host without background mode.
  Native Chat turns that use `sandbox_run` appear to carry the unclamped
  gap: OneMind's broker stanza uses the default 120 s effect timeout
  (OneMind `native_chat/tools.rs:236-243`), and the pack's default command
  deadline is also 120 s (`limits.rs:69`) before lease wait and start.
  Whether that path ends a long command as an uncertain effect was not
  checked end to end; this ADR records it and does not fix it.
- **Ask in bound turns.** Ask means something different from host Ask
  (section 3). Users who expect a prompt for every command will not get one.
- **Host mode stays.** Host-mode Coding is unchanged and remains available
  where no sandbox backend exists, for example the Linux desktop
  (OneMind `src-tauri/src/sandbox_host/launcher.rs:112-121` refuses it).

## Acceptance

Nothing below has run. Each item names its evidence.

1. **C-15: malicious patches refused.** Runs on a real backend (container
   on Linux; VM where a Mac is available), plus pure validator tests that
   run everywhere.
   - **Each of these is refused before any host git call other than the
     read-only listing of the export base, and nothing in the host
     repository changes (refs, index, objects counted before and
     after):**
     - paths: `.git/config`, `sub/.git/hooks/post-checkout`, `.GIT/config`,
       `.git./x`, `.Git /x`, `git~1/config`, an NFD `.git` spelling,
       `../x`, `a/../../x`, `/etc/passwd`, `a\b`, a NUL in a path, and a
       C-quoted escape that decodes to any of these
     - modes: an added symlink, a mode change to `120000`, a gitlink, mode
       `100777`
     - a file below a tracked symlink of the base (`link/x`, where `link`
       points outside the repository), and a file at or below a submodule
       path
     - headers: `rename from`/`rename to`, `diff --cc`, a binary block
       without data, a section whose `diff --git` name differs from its
       `+++` name (`b/ok.txt` against `b/.git/config`), a name without
       the `a/`/`b/` prefix
     - spellings: `.g<U+200C>it/config` (an HFS+-ignored code point)
     - collisions: a patch adding `README.md` and `readme.md`, and one
       adding `Readme.md` next to a base `README.md`
     - size: a patch of 64 MiB + 1 byte, and one with 10,001 files
   - **A patch that passes validation but does not match the host base** is
     refused by `git apply --cached`. No ref is created.
   - **A patch that adds `* filter=x` to `.gitattributes`**, where the host
     repository's config defines `filter.x.clean` and `filter.x.smudge` as
     commands that create a marker file: no marker exists after apply,
     commit, branch creation and working-tree accept.
   - **Guest planting:** the guest's repository has hooks, a
     `core.fsmonitor` command and a `core.pager`. The test runs host git
     through a wrapper that records every invocation and checks that no
     host process ran in any directory except the host repository and the
     private index.
   - **Owner checkout link:** the owner's checkout holds an untracked link
     `out -> /tmp/elsewhere`; a valid patch adds `out/x`. Working-tree
     accept refuses it and nothing is written below `/tmp/elsewhere`.
   - **Base kept:** after a working-tree accept and `git gc --prune=now`
     in the host repository, the next export still applies (the session
     base ref holds it). After the ref is deleted by hand, the export
     fails with `clone_base_missing`.
2. **Clean clone row** (number assigned after C-15 when the rows merge). A
   host repository with an untracked `.env`, an ignored `secrets/` folder,
   a hook in `.git/hooks`, a remote URL with a token in `.git/config`, a
   submodule and an LFS pointer. In the guest:
   - none of the first four exist, and no `.git` content of the host does
   - the submodule is listed as left out
   - the pointer file is present
   - the guest base tree id equals the host's expected tree (base tree with
     gitlinks removed)
   - after the agent runs a build that creates an ignored `node_modules/`
     and an ignored `.env`, the export patch contains neither
   - a crafted host repository whose tree holds `.GIT/hooks/post-commit`
     is refused with `clone_refused`, and nothing reaches the guest
   - a SHA-256 host repository passes the tree check
   - a repository config that defines a filter driver and a tracked
     `.gitattributes` that uses it: no filter command runs on the host
     during copy-in
3. **Parity tests** on the fake backend and on the container backend:
   - `sandbox_edit_file`: unique match, missing match, multiple matches,
     `replace_all`, an edit after a concurrent change (`edit_stale`), and
     permission bits kept
   - `sandbox_glob`: `**/*.rs`, `src/**/*.ts`, `*.{json,yaml}`, order by
     modification time, the 100 cap with its flag, gitignored files present,
     a link not followed
   - `sandbox_grep`: the three output modes, `-i`, context lines, `glob`
     and `type` filters, `multiline`, `head_limit` and `offset`, gitignored
     files skipped, a ripgrep syntax error reported as an error, the
     deadline and output caps
   - Read in line mode, Write and Run as today
   - Plan: glob, grep and read run; run, write, edit and export are refused
     final
   - argument injection, in Plan: a grep `pattern` of
     `--pre=/workspace/x.sh` (with `x.sh` writing a marker), a `glob` of
     `--pre=...`, a `type` of `x --type-add`, and a compressed file with
     `-z` in the pattern. No marker exists, no process other than ripgrep
     ran, and the pattern is searched literally as a regex.
   - a grep or glob `path` that is a link to `/home/agent` or `/etc` is
     refused
   - broker limits: a bound turn that makes 200 tool calls completes; a
     `sandbox_write_file` of 4 MiB passes the broker; a `sandbox_run` with
     `timeout_ms` above the clamp runs with the clamp and ends as a
     timeout, never as `effect_uncertain`
4. **Launch tests** (`claude`):
   - A bound target's argv has `--tools ""`, `--permission-prompts none`,
     `--allowedTools` equal to the broker names, no `--permission-prompt-tool`
     and no `--permission-mode`.
   - Its working directory is `<run_root>/cwd`, never the `workspace` string.
   - Host-mode argv and `config_identity` are byte-identical to today.
   - A bound policy with tools or deny rules is refused.
   - The bound settings file denies every built-in name listed in
     section 1; the bound environment carries the larger
     `MCP_TOOL_TIMEOUT` from the frozen limits.
   - A binding whose digest no longer matches `binding_identity` is
     refused with `coding_sandbox_binding_changed`, and no tool runs.
   - A refused or failed bound turn is never retried in host mode (an
     executor test with a failing backend).
   - An init frame listing an `mcp__agentkit__` name that is not in
     `broker_tool_names` fails like one listing `Bash`.
   - An init frame listing `Bash` fails with `tool_surface_mismatch` at
     init, with a quarantine interrupt and no tool call, on a fresh attempt
     and on a resumed one. An init frame
     without `tools` fails the same way.
5. **Live CLI check** (needs the owner's go-ahead, spends tokens; recorded
   against an exact CLI version like ADR 0043's Q rows, and sets the
   `sandboxed-coding` qualification):
   - The init frame lists only `mcp__agentkit__*` tools.
   - A prompt that asks for the Bash tool produces no built-in call.
   - The model completes an edit, test and fix loop using only sandbox
     tools.
   - Whether `ExitPlanMode` appears under `--tools ""` is recorded.
   - Whether the CLI expands `@path` references inside the CLAUDE.md
     context block and inside seed history is recorded, with both a relative and an absolute host
     path (`@/etc/hostname`). A bound turn must not read host files that
     way; the flag is not set while it does (section 1).
   - Whether a `MCP_TOOL_TIMEOUT` of 1,100 s lets a 590 s `sandbox_run`
     finish is recorded; the 600 s clamp is enabled only when it does.
   - C-2 still passes in the guest during the run.
6. **Gates.** `bun run check:arch`, the `agentkit-workspaces` repository
   suite on both twins, the backend conformance suite with the new
   requests, the store downgrade tests, `core/tests/failure_catalog.rs`,
   and `bun run check:rust-api` after the baseline review.

## Not decided

- **Repository history in the guest.** A shallow or full bundle would allow
  `git log` and `blame` but discloses history to the guest, including
  secrets removed later. v1 copies a snapshot.
- **Submodules.** Whether and how to clone them.
- **Moving the base.** Rebasing or refreshing a session's clone when the
  host repository moves on. Today the clone stays at its base, and
  working-tree accept checks every file.
- **Branch commit identity.** The author and committer of branch commits,
  and whether to sign them. v1 uses a fixed author and no signing.
- **Long commands.** A per-command ask option for bound `Ask`, for users who
  want the host-mode behaviour. The same timeout fix for native Chat turns
  that use `sandbox_run`. Background commands (`run_in_background`) and
  long-running services (gap-analysis item 3.4).
- **More tool parity.** Images, PDFs and notebooks in Read. `NotebookEdit`,
  `MultiEdit`, `WebFetch`, `WebSearch`, `Task` and `ExitPlanMode`. Nested
  `CLAUDE.md` and `.claude/` content.
- **Default placement.** Whether host-mode Coding should be turned off where
  a sandbox backend exists. That is consumer policy.
- **Other OneMind tools.** Whether a bound turn's broker also offers OneMind
  tools beyond the sandbox pack (memory, web). v1 offers the pack only.
- **Patch sizes.** Proposals larger than 64 MiB or 10,000 files, for
  example by splitting them.
- **Ignored but useful files.** A user-chosen allowlist that adds
  untracked or ignored files to the clone, such as local fixtures.
- **Inventory field.** Whether the image inventory already records the guest
  protocol version (not checked).
- **Protocol 1 coexistence.** Whether the host keeps speaking protocol 1 to
  older images for Chat and agent runs, or forces the image update on all
  workspaces at once.

## Implementation notes (2026-12-10, guest protocol v2)

Where the first implementation of section 2 and section 4 differs from the
text above. The decision text is unchanged; these notes record what the
code does and why.

- **Version negotiation instead of a recorded version.** `Hello` carries an
  optional `max_protocol`. The host offers `MIN_PROTOCOL_VERSION` (1) up to
  `PROTOCOL_VERSION` (2); a version 2 guest answers the highest version
  both speak, and a version 1 guest ignores the field and answers 1. This
  is still one handshake on the one control connection, so "no version
  fallback" holds: nothing is retried. The adapter keeps the agreed
  version per machine and refuses `find`, `search`, `unpack` and a
  compare-and-swap write on a version 1 guest with
  `sandbox_image_outdated` before anything is sent; `WorkspaceService`
  checks before it inserts the operation row. The "Open check" on the
  inventory field is therefore not needed for refusal.
- **Unpack staging.** The guest stages in a sibling directory
  `.sandboxd-unpack-<random>` (mode 0700 while it fills, 0755 when
  published) beside the target, not in `.sandbox/staging/<op>`, so the
  final rename stays within one directory descriptor and one file system.
  A staging directory left by a supervisor that dies mid-unpack is not
  swept yet.
- **Unpack limits.** At most 50,000 paths, counting the parent directories
  entries imply but do not list, 256 MiB per file, 1 GiB of content and a
  1.5 GiB stream. Refusals record `failed` with exit 22 (refused), 27 (too
  large) or 28 (no space); digest, size and existing-target failures
  record exit 1.
- **Ledger tag.** `OperationKind::Unpack` is stored under the `write_file`
  tag, so the store's kind check and `SCHEMA_VERSION` are unchanged.
- **Stale writes.** A compare-and-swap write whose target changed answers
  `Error(Stale)` and records `failed` with exit 116; the host observes that
  receipt rather than marking the operation uncertain.
- **Find and search.** `Found` carries a status (`matched`, `no_match`,
  `invalid_pattern`, `timed_out`) like `Searched`. Find includes hidden
  and ignored files, excludes `.git` and sorts newest first; search sorts
  by path for stable pagination.

## Implementation notes (2026-12-10, parity tools)

Where the first implementation of the section 2 tools in
`agentkit-toolpacks-sandbox` differs from the text above.

- **Edit composed in the service.** The read, match, replace and
  compare-and-swap write of `sandbox_edit_file` run inside
  `WorkspaceService::edit_file`, under the workspace lease and after the
  replay check, not as host-side composition in the pack. A redelivered
  execution id therefore replays its row instead of reading the already
  edited file again and answering `edit_not_found` (INV-3). Missing or
  repeated text, a non-UTF-8 file and a result over 5 MiB are refused
  before any row. A guest that reports no permission bits on protocol 2 is
  refused rather than written back as `0644`; special bits are dropped.
- **Grep argument names.** The runtime tool-schema lint requires
  snake_case names and forbids a free-string `type`, so the Claude Code
  names are renamed: `-i` is `case_insensitive`, `-A`/`-B`/`-C` are
  `context_after`/`context_before`/`context`, `-n` is `line_numbers`
  (default true) and `type` is `file_type`. Behaviour is unchanged.
- **Reused codes.** A non-UTF-8 file is `encoding_unsupported`, equal
  `old_string` and `new_string` is `edit_no_change`, an empty
  `old_string` is `invalid_arguments`, a glob ripgrep refuses is
  `invalid_glob`, and a grep pattern, glob or type ripgrep refuses is
  `invalid_arguments` with ripgrep's message. `search_limit` is shared
  with the coding pack's row and also covers a search the guest ended at
  its 30 s deadline (partial lines kept) and a single matching line over
  the output cap.
- **Caps.** Grep answers at most 2,000 lines or 50 KB, with `head_limit`
  capped at 2,000. Glob answers at most 100 paths, newest first, with a
  truncation note. The service waits 40 s for `find` and `search`, longer
  than the guest's 30 s deadline.
- **Line mode.** `sandbox_read_file` takes `start_line` and `line_count`
  and reads text (not raw) chunks of 1 MiB from files up to 10 MiB, with
  lines numbered as Claude Code's Read numbers them. Mixing line mode with
  `offset`/`limit` is `invalid_arguments`.

## Implementation notes (2026-12-10, clean clone and git export)

Where the first implementation of sections 4 and 5 differs from the text
above or settles a point it left open. The host side is
`agentkit_toolpacks_sandbox::git` (`HardenedGit`, `GitRepoSource`,
`GitPatchApplier`, `GitFlow`). The pure parts are in `agentkit-workspaces`:
`patch` (the validator), `git` (path rules, `expected_tree_id`,
`blob_id`) and `clone` (the record).

- **Link targets.** The guest's tar reader refuses a link whose target is
  absolute or climbs out of the archive root. So copy-in refuses such a
  link with `clone_refused` before anything is sent. The text above keeps
  the target verbatim.
- **More hardening.** Each host git call also passes:
  - `-c core.sshCommand=false`
  - `-c core.askPass=false`
  - `-c core.pager=cat`
  - `-c core.autocrlf=false`
  - `-c diff.external=`
  - `-c protocol.allow=never` and `-c protocol.<name>.allow=never` for
    `file`, `git`, `ssh`, `http`, `https` and `ext`, meant to stop a
    partial clone's lazy fetch (unverified: no test uses a blobless
    clone)
  - `-c gc.auto=0` and `-c maintenance.auto=false`
  - `-c commit.gpgSign=false`

  The environment is cleared and then set to the listed variables plus
  `GIT_NO_LAZY_FETCH=1`, `LC_ALL=C` and `GIT_CEILING_DIRECTORIES=<parent
  of the repository>`. It has no `PATH` and no `HOME`. `GIT_NO_LAZY_FETCH`
  is believed to need git 2.44 or later; the tests ran on git 2.43, where
  it has no effect.
- **Filter drivers.** The host lists filter names with `git config --null
  --name-only --get-regexp '^filter\.'`. This covers local, worktree and
  included files; system and global config are off. A name containing `=`,
  a newline or NUL cannot be overridden with `-c`, so it fails closed with
  `git_config_unreadable`. With git 2.43, empty `clean`, `smudge` and
  `process` overrides stopped a `required` process filter.
- **Stdin and deadlines.** `cat-file --batch` reads object ids on stdin,
  so its stdin is a pipe that carries only the ids the host wrote. Every
  other call has a null stdin. The 30 s deadline applies to each call.
  Blobs are read in batches of at most 64 MiB, one call per batch. Each
  blob must hash to its listed id (`blob_id`), so the tar holds exactly
  the listed objects.
- **Guest ids come from files.** The base-commit step writes `HEAD` and
  its tree to `/workspace/.sandbox/clone/<op>.ids`. The export step writes
  its tree to `/workspace/.sandbox/export/<op>.tree`. The host reads these
  files, not the command output, so a replayed step still yields them.
  Each file must hold exactly one full-length id per line. The base commit
  adds `--allow-empty`. The export exits 97 when the export base tree is
  missing from the guest, which gives `clone_base_missing`.
- **Operation-id segment.** File and ref names use the operation id
  verbatim when it matches `[A-Za-z0-9_-]{1,128}`, and its SHA-256
  otherwise. Each ledgered step takes its own id from the consumer:
  unpack, base commit, export production and export pin.
- **Applier checks beyond the tree id.**
  - The applier validates the patch again against the host base's own
    listing before `git apply` runs.
  - After `write-tree`, the changed paths and modes must equal the
    validated file list.
  - No changed path may become a link or a gitlink.
  - No result blob may exceed 256 MiB. This is a backstop only: git has
    already written the blob by then.

  Each of these checks fails with `patch_tree_mismatch`. Unit tests feed
  `check_result` results the validator never lets through.
- **Binary delta results.** A `delta <n>` block's `n` is the size of the
  inflated delta, not of the result. The result size is the second varint
  of the delta header inside the zlib data, and git allocates and writes a
  result of that size. The validator therefore base85-decodes every data
  line (refusing a group over `u32::MAX`, as git does) and inflates each
  delta block only as far as its header, at most 20 output bytes. A header
  result over 64 MiB is `too_large`; data that is not zlib, or a header
  that does not complete, is `grammar`. Without this, a 191-byte patch
  made host git write a 513 MiB object; a test with that patch shape is
  now refused before git runs. `PatchContent::Binary` reports the header
  result size for delta blocks. The guest's claimed
  tree id is compared in Rust only and is never passed to host git.
- **Attributes question answered for git 2.43.** C-15 adds `* filter=…`
  through a patch, and the host config defines that filter as `required`
  and writing a marker. `apply --cached` ran no filter and no hook, and the
  commit holds the patch's bytes. A probe without the overrides also ran no
  filter.
- **`update-ref <ref> <new> ""`** refuses a ref that already exists; a
  test checks it. `gc --prune=now` keeps a commit pinned by the session's
  base ref. Once the ref is deleted, the same commit is pruned and the
  applier answers `clone_base_missing`.
- **Accept.** `GitFlow::accept_branch` binds to the patch SHA-256 and to
  the clone's current export base and host base. Before the branch is
  created, it re-applies the patch and checks that the session's base pin
  is still at the host base (or, on a retry, at the applied commit). Then
  it moves the pin and the record. Accepts through one `GitFlow` run one
  at a time, so a concurrent second accept of a proposal is refused
  before it makes a branch. Two drivers of one repository are kept apart
  only by the pin check, which narrows but does not close that race. A
  retry must pass the same `time_secs`, because the commit id depends on
  it. Accept writes nothing to the working tree: working-tree accept stays
  with the consumer, as section 5 says.
- **Tracked secrets.** `CloneReport::tracked_secrets` names the copied
  tracked files that match the coding pack's credential patterns
  (`agentkit_toolpacks_coding::is_sensitive_path`).
- **Codes.** Rows were added for the six codes of section 5. One more,
  `git_failed`, covers a git step that failed or answered outside its
  grammar, and a ref conflict. Other failures reuse existing codes:
  - a host git timeout is `git_timeout`
  - an unusable filter config is `git_config_unreadable`
  - a sink refusal is `export_refused` or `export_failed`
  - an unknown guest outcome is `tool_result_uncertain`
- **Clone record.** The record is a `sandbox_clone` table
  (`SCHEMA_VERSION` 26) with states `ready` and `ended`. An insert stamps
  `created_at` and `updated_at` from the write time. The same clone
  replays; another clone in the folder is refused.
- **Repository paths.** The `.git` check strips the HFS-ignorable code
  points and also strips combining marks U+0300–U+036F. It treats a
  `:`-suffixed NTFS stream name (`.git::$INDEX_ALLOCATION`) as `.git`.
- **No model tool.** Section 5 says "no model tool exists for it in v1".
  `SANDBOX_TOOL_NAMES` stays at nine.
- **Open.** A repository whose in-tree `.gitattributes` asks for
  line-ending conversion can give a guest tree other than the host's on
  `git add`. That clone fails closed with `clone_tree_mismatch`.
