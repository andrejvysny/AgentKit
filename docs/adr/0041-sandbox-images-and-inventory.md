# ADR 0041: Sandbox images per workspace, and the backend inventory

Status: proposed, 2026-11-29 (Agent Sandbox spec, Milestone 5, WP-5.2 and
WP-5.3). Amends ADR 0038 (the workspace record, the backend port and the
service rules), ADR 0039 (the launcher protocol and configuration) and
ADR 0040 (the microVM launcher's images).

## Context

Until now every stop, recover and delete advanced the workspace with the
image the service was configured with, and each launcher started exactly
one image. After an app update with a new image digest, two things went
wrong:

- the first stop moved the workspace to the new image while
  `/home/agent` still held packages built for the old interpreter;
- before that stop, every start named the old digest and the launcher
  refused it (`image_mismatch`), so the workspace could not run at all.

The spec says otherwise: existing workspaces keep their recorded image
until the owner accepts "Update sandbox image"; the update resets the home
and keeps `/workspace`; a rollback to the previous image is possible while
that image is still on disk.

WP-5.2 also asks for an orphan sweep at start: machines or volumes with no
workspace record are reported, never deleted on their own. The backend
port had no way to say what a backend holds.

## Decision

### 1. A workspace keeps its image

Stops, recovers, deletes and the advance after an uncertain operation keep
the workspace's own `image_digest`. Only two owner actions change it:

- `WorkspaceService::update_image(ws)` moves to
  `ServiceConfig::image_digest`;
- `WorkspaceService::rollback_image(ws)` moves to the workspace's
  `previous_image_digest`.

Both take the lease and settle an open operation. They then prove every
machine of the workspace stopped; an unproven stop fences, as at any stop
(INV-6). Next they empty `/home/agent` through `reset_home` and advance
the generation with the new image in one fenced write. The proof comes
before the reset because reads start machines without the lease: once a
generation is proven stopped the backend refuses it for good (INV-5), so
no machine of the old image can start between the proof and the advance.

When the workspace never showed a machine of its current generation, no
proof is possible. The action then holds the service's start lock and
checks that this process runs no machine for it. Two cases are refused:
a fenced workspace answers `sandbox_fenced`, and a target image the
backend does not boot answers `sandbox_image_unavailable`. A target equal
to the current image answers `ImageChange::Unchanged` and changes nothing.
A crash between the reset and the advance leaves the old image with an
empty home; repeating the action finishes it.

### 2. The record names the previous image

`Workspace::previous_image_digest` (store schema 24, a nullable column) is
the image before the last change. `advance_generation` and
`advance_and_unfence` set it to the stored image whenever they store a
different one, and leave it alone otherwise. The repository conformance
suite checks this on both the in-memory twin and SQLite.

### 3. Backends boot more than one image

`ServiceConfig::retained_images` lists the older digests the backend still
boots. The service refuses to start a machine for a workspace whose image
is neither the current one nor retained, with the new code
`sandbox_image_unavailable`, before it asks the backend.

- The container launcher takes `retained_images`, each an
  `image_reference` and `image_digest` pair checked like the current one.
  `ensure` accepts any configured digest and creates the container from
  that image, labelled with its digest.
- The microVM launcher takes `retained_images`, each a kernel and a root
  disk pinned by SHA-256. All of them are hashed at startup. `ensure`
  boots the requested image's files with its digest on the kernel command
  line, and refuses a digest it does not know.
- `ContainerBackendConfig::retained_image_digests` widens the adapter's
  own pin in the same way.

Which images to retain, and for how long, is the host's decision.

### 4. The backend inventory

`SandboxBackend::inventory()` lists every workspace the backend holds a
running machine or storage for, read from its runtime. It changes nothing.
The launcher protocol gains `inventory` (a bare request) and
`Reply::Inventory { workspaces: [HeldWorkspace] }`, at most 10,000
entries.

- The container launcher reads managed containers by label and volumes
  by name.
- The microVM launcher reads its running helpers and the workspace disk
  directories.
- The fake backend answers from its state.

`WorkspaceService::orphans()` compares the inventory with the records. A
resource with no record, or with a deleted record, is an `Orphan`. Nothing
is deleted; the host shows the report and leaves removal to the owner.

The backend conformance suite gains
`inventory_lists_machines_and_storage`, which every backend runs.

## Consequences

- A workspace on a deleted image stays unusable until the owner updates
  it; the error code says so. Hosts should retain at least the image
  before the current one.
- Every image change empties the home. Packages the user installed must
  be installed again; `/workspace` is kept.
- Startup hashes every retained image too: a retained root disk adds its
  hash time to the microVM launcher's start.
- The port has one more method. Every adapter and test wrapper implements
  it.

## Not decided here

- How a host learns which older images are still on disk, and when it
  deletes one. OneMind decides this for the desktop download and the
  server deployment.
- A way to delete an orphan through the port. Today the owner removes one
  by hand, or through a later owner action.
