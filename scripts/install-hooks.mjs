#!/usr/bin/env node
// Points git at scripts/hooks (AK-G.3) when this package is a git checkout.
// Runs as the root `prepare` script, so `bun install` installs the pre-push
// hook. It never fails an install: every problem is a notice and exit 0.
//
// It does nothing when:
//   - git is missing, or this directory is not the top of a work tree (a
//     tarball install, or a copy vendored inside another repository);
//   - core.hooksPath is already set to anything (a custom setup is kept);
//   - the hooks directory git uses today holds a non-sample hook, which a
//     new hooksPath would silently disable.
// The value is relative (`scripts/hooks`), so each worktree resolves it to
// its own checkout. Note that core.hooksPath lives in the repository config,
// which linked worktrees share.
import { spawnSync } from "node:child_process";
import { existsSync, readdirSync, realpathSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const HOOKS_PATH = "scripts/hooks";

function git(root, args) {
  const r = spawnSync("git", args, { cwd: root, encoding: "utf8" });
  if (r.error || r.status === null) return { ok: false, missing: true };
  return { ok: r.status === 0, out: (r.stdout ?? "").trim() };
}

// Returns a short status word and message; never throws.
export function installHooks(root) {
  const top = git(root, ["rev-parse", "--show-toplevel"]);
  if (top.missing) return { status: "skipped", message: "git not found" };
  if (!top.ok) return { status: "skipped", message: "not a git checkout" };
  if (realpathSync(top.out) !== realpathSync(root))
    return {
      status: "skipped",
      message: `inside another repository (${top.out}), not this checkout`,
    };
  if (!existsSync(resolve(root, HOOKS_PATH, "pre-push")))
    return { status: "skipped", message: `${HOOKS_PATH}/pre-push missing` };

  const current = git(root, ["config", "--get", "core.hooksPath"]);
  if (current.ok && current.out) {
    if (current.out === HOOKS_PATH)
      return { status: "unchanged", message: "already installed" };
    return {
      status: "kept",
      message: `core.hooksPath is ${current.out}; left as is (run ${HOOKS_PATH}/pre-push from it to keep the gate)`,
    };
  }

  const dir = git(root, ["rev-parse", "--git-path", "hooks"]);
  if (dir.ok) {
    const hooksDir = resolve(root, dir.out);
    const custom = existsSync(hooksDir)
      ? readdirSync(hooksDir).filter((f) => !f.endsWith(".sample"))
      : [];
    if (custom.length > 0)
      return {
        status: "kept",
        message: `${hooksDir} has custom hooks (${custom.join(", ")}); core.hooksPath not set`,
      };
  }

  const set = git(root, ["config", "core.hooksPath", HOOKS_PATH]);
  if (!set.ok)
    return { status: "skipped", message: "git config core.hooksPath failed" };
  return { status: "installed", message: `core.hooksPath = ${HOOKS_PATH}` };
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  let result;
  try {
    result = installHooks(root);
  } catch (e) {
    result = { status: "skipped", message: String(e?.message ?? e) };
  }
  console.log(`install-hooks: ${result.status}: ${result.message}`);
}
