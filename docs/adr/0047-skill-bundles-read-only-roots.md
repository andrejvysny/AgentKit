# ADR 0047: Skill bundles through read-only roots

Status: accepted (2026-12-05). Builds on ADR 0016 (session descriptor) and the
coding toolpack's workspace confinement and sandbox (ADR 0044 for shell
analysis).

## Context

Skills in Claude Code and Codex are multi-file: a folder with a `SKILL.md`
and supporting files (`scripts/`, `references/`, `assets/`). The model reads
`SKILL.md`, then opens the references it needs and runs the scripts. AgentKit
`managed_content` holds one document per skill, so a skill that ships files
cannot be expressed there.

The coding pack confines every file tool and every sandboxed command to the
workspace root plus a private scratch directory. A skill bundle lives outside
the workspace, so the model can neither read it by absolute path nor run its
scripts from the sandbox.

Scripts need no new execution path. They run through `run_command` with the
normal approvals (`python3 <bundle>/scripts/x.py`); the shell analyzer does
not prove paths outside the workspace read-only, so they are asked about like
any other command.

## Decision

1. **Descriptor.** `workspace.readOnlyRoots?: string[]` in the session
   descriptor. Each entry is an absolute path with no NUL and at most 4096
   UTF-16 units; at most 16 entries. A bad value makes the descriptor
   malformed, like a bad `root`. The coding lane takes the same list as the
   `readOnlyRoots` registration option and passes it to the pack as
   `read_only_roots`.
2. **Pack.** At construction each root is canonicalized when it exists; a
   missing root is ignored without error. A root equal to, inside or
   containing the workspace root, or inside scratch, is ignored.
3. **File tools.** `read_file` and `list_dir` accept an absolute path whose
   canonical form lies inside a canonical read-only root (`read_file` also
   keeps the scratch exception). Limits and output match workspace reads.
   The sensitive-name check applies to the path relative to that root, and a
   `..` or symlink that leaves the root is refused as `path_outside_root`.
   `write_file`, `edit_file` and every other mutation stay confined to the
   workspace and refuse these paths.
4. **Sandbox.** The Seatbelt profile adds each root to the read allow list and
   ends with `(deny file-write* (subpath <root>))` after every write allow, so
   commands can read and execute from a bundle but never change it. Execution
   needs no extra rule: the profile starts from `(allow default)`. A root that
   is not profile-safe (quote, backslash, control character) is dropped.

## Consequences

- The host owns bundle storage, revision pinning and materialization. It
  writes the pinned revision to a directory, marks it read-only if it wishes,
  and passes the path. AgentKit never fetches or verifies a bundle.
- `managed_content` stays single-document for now; a bundle-aware content type
  is a later decision.
- The pack is built once per service, so the roots in effect are the ones
  given at registration. A per-session list in the descriptor is validated and
  stored; selecting roots per session needs a per-run lookup that is not part
  of this decision.
- Read-only roots add readable surface outside the workspace: the host must
  only pass directories it is willing to expose to the model and its commands.
