#!/usr/bin/env node
// Merge gate (AK-G.3): the enforcement point for a candidate branch. It
// checks the committed HEAD against a base and refuses (exit 1) when any step
// is red. There is no hosted CI, so this is what "the gates ran" means for a
// merge; scripts/gates.mjs stays the full battery.
//
// Steps, all run so the summary shows every verdict:
//   fmt    cargo fmt --check for the changed crates
//   clippy cargo clippy --locked --all-targets --all-features -D warnings
//   arch   node rust/scripts/check-arch.mjs --changed <base>
//   test   cargo test --locked --all-features --no-fail-fast
//   wire and contributor tests when their direct inputs change
//
// "Changed crates" are the workspace members (from `cargo metadata`) owning a
// file in `git diff <merge-base> HEAD`. A change under rust/ outside every
// member (Cargo.toml, Cargo.lock, rust-toolchain.toml, .cargo/, rustfmt or
// clippy config, shared fixtures) selects the whole workspace. Without a Rust
// change the scoped crate steps are skipped. Compatibility tests can still
// run when an input outside Rust changes. Dependents of a changed crate are
// only built when --dependents is given.
//
// The verdict is about HEAD, but cargo reads the working tree, so a dirty
// tree (tracked changes, or untracked Rust and contracts files) is refused unless
// --allow-dirty.
//
// Usage:
//   node scripts/merge.mjs                     # base: origin/master
//   node scripts/merge.mjs --base <rev>        # another base
//   node scripts/merge.mjs --fast              # fmt + arch only (pre-push)
//   node scripts/merge.mjs --dependents        # also every reverse dependent
//   node scripts/merge.mjs --dry-run           # print the plan, run nothing
//   node scripts/merge.mjs --allow-dirty       # accept a dirty working tree
//
// Exit codes: 0 every step green or skipped, 1 a red step, 2 usage, git or
// cargo-metadata errors. CARGO_TARGET_DIR is inherited.
import { spawnSync } from "node:child_process";
import { closeSync, mkdirSync, openSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const RUST = join(ROOT, "rust");
const LOGS = join(ROOT, ".gate-logs");

// Files under rust/ outside every member that no cargo step reads.
const NON_CARGO = [/^api\//, /^scripts\//, /\.md$/, /^deny\.toml$/];
const NON_CARGO_EXACT = new Set([".gitignore"]);

class UsageError extends Error {}

export function parseArgs(argv) {
  const opts = {
    base: undefined,
    fast: false,
    dependents: false,
    dryRun: false,
    allowDirty: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--base") {
      opts.base = argv[++i];
      if (!opts.base) throw new UsageError("--base needs a revision");
    } else if (arg.startsWith("--base=")) opts.base = arg.slice(7);
    else if (arg === "--fast") opts.fast = true;
    else if (arg === "--dependents") opts.dependents = true;
    else if (arg === "--dry-run") opts.dryRun = true;
    else if (arg === "--allow-dirty") opts.allowDirty = true;
    else throw new UsageError(`unknown argument ${arg}`);
  }
  return opts;
}

function git(args, { cwd = ROOT, allowFail = false } = {}) {
  const r = spawnSync("git", args, { cwd, encoding: "utf8" });
  if (r.error) throw new UsageError(`git ${args[0]}: ${r.error.message}`);
  if (r.status !== 0) {
    if (allowFail) return null;
    throw new UsageError(`git ${args.join(" ")}: ${r.stderr.trim()}`);
  }
  return r.stdout;
}

// origin/master when the remote ref exists, else the local master.
function defaultBase() {
  for (const ref of ["origin/master", "master"])
    if (git(["rev-parse", "--verify", "--quiet", ref], { allowFail: true }))
      return ref;
  throw new UsageError("no origin/master or master; pass --base <rev>");
}

// Workspace members as { name, dir (relative to rust/, '/'-separated), deps }.
export function readMembers(metadata) {
  const root = metadata.workspace_root;
  const ids = new Set(metadata.workspace_members);
  const members = metadata.packages
    .filter((p) => ids.has(p.id))
    .map((p) => ({
      name: p.name,
      dir: relative(root, dirname(p.manifest_path)).split(sep).join("/"),
      deps: p.dependencies.map((d) => d.name),
    }));
  // Longest directory first so a nested member wins over its parent.
  return members.sort((a, b) => b.dir.length - a.dir.length);
}

// Map changed repository paths to the crates they touch. Returns
// { workspace: boolean, crates: string[], reasons: string[] }.
export function selectCrates(changedFiles, members) {
  const crates = new Set();
  const reasons = [];
  let workspace = false;
  for (const file of changedFiles) {
    if (!file.startsWith("rust/")) continue;
    const inRust = file.slice("rust/".length);
    const owner = members.find(
      (m) => m.dir === "" || inRust.startsWith(`${m.dir}/`),
    );
    if (owner && owner.dir !== "") {
      crates.add(owner.name);
      continue;
    }
    if (NON_CARGO_EXACT.has(inRust) || NON_CARGO.some((re) => re.test(inRust)))
      continue;
    workspace = true;
    reasons.push(file);
  }
  return { workspace, crates: [...crates].sort(), reasons };
}

// Every workspace member that depends, directly or transitively, on one of
// `crates` (normal, dev or build dependency), plus `crates` itself.
export function withDependents(crates, members) {
  const out = new Set(crates);
  let grew = true;
  while (grew) {
    grew = false;
    for (const m of members)
      if (!out.has(m.name) && m.deps.some((d) => out.has(d))) {
        out.add(m.name);
        grew = true;
      }
  }
  return [...out].sort();
}

export function changedPaths(mergeBase, head = "HEAD", cwd = ROOT) {
  return git(["diff", "--no-renames", "--name-only", "-z", mergeBase, head], {
    cwd,
  })
    .split("\0")
    .filter(Boolean);
}

const WIRE_FIXTURES = "rust/crates/contracts/tests/fixtures/wire/";
const WIRE_RUST_INPUT =
  /^rust\/crates\/(?:agents|contracts|core|http|lsp|memory|runtime|sessions|toolpacks-coding|toolpacks-sandbox|toolpacks-web|workspaces)\/src\//;
const CONTRIBUTOR_ADR = "docs/adr/0050-tool-contributor.md";

export function planSteps(selection, { fast, base, changed = [] }) {
  const scope = selection.workspace
    ? ["--workspace"]
    : selection.crates.flatMap((c) => ["-p", c]);
  const fmtScope = selection.workspace
    ? ["--all"]
    : selection.crates.flatMap((c) => ["-p", c]);
  const hasRust = selection.workspace || selection.crates.length > 0;
  const skip = hasRust ? null : "no changed crate";
  const steps = [
    {
      name: "fmt",
      cmd: ["cargo", "fmt", ...fmtScope, "--check"],
      cwd: RUST,
      skip,
    },
    {
      name: "clippy",
      cmd: [
        "cargo",
        "clippy",
        "--locked",
        ...scope,
        "--all-targets",
        "--all-features",
        "--",
        "-D",
        "warnings",
      ],
      cwd: RUST,
      skip: fast ? "--fast" : skip,
    },
    {
      name: "arch",
      cmd: ["node", "rust/scripts/check-arch.mjs", "--changed", base],
      cwd: ROOT,
      skip: null,
    },
    {
      name: "test",
      cmd: [
        "cargo",
        "test",
        "--locked",
        ...scope,
        "--all-features",
        "--no-fail-fast",
      ],
      cwd: RUST,
      skip: fast ? "--fast" : skip,
    },
  ];
  const sharedWireInput = changed.some(
    (path) =>
      path === "docs/contracts.md" ||
      path.startsWith(WIRE_FIXTURES) ||
      path.startsWith("packages/contracts/") ||
      path === "bun.lock",
  );
  if (
    sharedWireInput ||
    changed.some(
      (path) =>
        WIRE_RUST_INPUT.test(path) ||
        path === "rust/crates/contracts/tests/wire_corpus.rs",
    )
  ) {
    steps.push({
      name: "wire-rust",
      cmd: [
        "cargo",
        "test",
        "--locked",
        "-p",
        "agentkit-contracts",
        "--test",
        "wire_corpus",
      ],
      cwd: RUST,
      skip: fast ? "--fast" : null,
    });
  }
  if (sharedWireInput) {
    steps.push({
      name: "wire-ts",
      cmd: ["bun", "test", "packages/contracts/tests/wire-corpus.test.ts"],
      cwd: ROOT,
      skip: fast ? "--fast" : null,
    });
  }
  if (changed.includes(CONTRIBUTOR_ADR)) {
    steps.push({
      name: "contributor-adr",
      cmd: [
        "cargo",
        "test",
        "--locked",
        "-p",
        "agentkit-core",
        "--test",
        "tool_contribution",
      ],
      cwd: RUST,
      skip: fast ? "--fast" : null,
    });
  }
  return steps;
}

function run(opts) {
  const base = opts.base ?? defaultBase();
  const head = git(["rev-parse", "--short", "HEAD"]).trim();
  const mergeBase = git(["merge-base", base, "HEAD"]).trim();

  // An untracked source module can satisfy an import that is broken at HEAD.
  const dirty = [
    git(["status", "--porcelain", "--untracked-files=no"]).trim(),
    git([
      "status",
      "--porcelain",
      "--untracked-files=all",
      "--",
      "rust",
      "packages/contracts",
    ])
      .split("\n")
      .filter((l) => l.startsWith("??"))
      .join("\n"),
  ]
    .filter(Boolean)
    .join("\n");
  if (dirty && !opts.allowDirty && !opts.dryRun)
    throw new UsageError(
      `the working tree has uncommitted changes, so cargo would not check HEAD:\n${dirty}\ncommit or stash them, or pass --allow-dirty`,
    );

  const changed = changedPaths(mergeBase);

  const meta = spawnSync(
    "cargo",
    ["metadata", "--no-deps", "--format-version", "1", "--locked"],
    { cwd: RUST, encoding: "utf8", maxBuffer: 64 * 1024 * 1024 },
  );
  if (meta.error || meta.status !== 0)
    throw new UsageError(
      `cargo metadata failed: ${meta.error?.message ?? meta.stderr.trim()}`,
    );
  const members = readMembers(JSON.parse(meta.stdout));
  const selection = selectCrates(changed, members);
  if (opts.dependents && !selection.workspace)
    selection.crates = withDependents(selection.crates, members);

  console.log(
    `merge: HEAD ${head} vs ${base} (merge base ${mergeBase.slice(0, 12)}); ${changed.length} changed file(s)`,
  );
  if (dirty)
    console.log(
      "merge: WARNING the working tree is dirty; cargo reads it, not HEAD",
    );
  if (selection.workspace)
    console.log(
      `merge: whole workspace (outside any member: ${selection.reasons.slice(0, 5).join(", ")}${selection.reasons.length > 5 ? ", ..." : ""})`,
    );
  else
    console.log(
      `merge: changed crates${opts.dependents ? " and dependents" : ""}: ${selection.crates.join(", ") || "(none)"}`,
    );

  const steps = planSteps(selection, { fast: opts.fast, base, changed });
  if (opts.dryRun) {
    for (const s of steps)
      console.log(
        s.skip
          ? `SKIP ${s.name} (${s.skip})`
          : `PLAN ${s.name}: ${s.cmd.join(" ")}`,
      );
    return 0;
  }

  mkdirSync(LOGS, { recursive: true });
  const results = [];
  for (const step of steps) {
    if (step.skip) {
      console.log(`SKIP ${step.name} (${step.skip})`);
      results.push({ name: step.name, status: "SKIP" });
      continue;
    }
    const start = Date.now();
    const logPath = join(LOGS, `merge-${step.name}.log`);
    const log = openSync(logPath, "w");
    const r = spawnSync(step.cmd[0], step.cmd.slice(1), {
      cwd: step.cwd,
      stdio: ["ignore", log, log],
    });
    closeSync(log);
    const seconds = Math.round((Date.now() - start) / 1000);
    const why = r.error
      ? `spawn failed: ${r.error.message}`
      : r.status !== 0
        ? `exit ${r.status}`
        : null;
    if (why) {
      const tail = readFileSync(logPath, "utf8")
        .trimEnd()
        .split("\n")
        .slice(-20)
        .join("\n");
      console.log(
        `FAIL ${step.name} (${seconds}s): ${why} — ${relative(ROOT, logPath)}`,
      );
      console.log(tail);
      results.push({ name: step.name, status: "FAIL" });
    } else {
      console.log(`PASS ${step.name} (${seconds}s)`);
      results.push({ name: step.name, status: "PASS" });
    }
  }

  const failed = results.filter((r) => r.status === "FAIL");
  console.log(
    `merge: ${results.map((r) => `${r.name}=${r.status}`).join(" ")}`,
  );
  if (failed.length > 0) {
    console.log(
      `merge: REFUSED — ${failed.map((r) => r.name).join(", ")} red on ${head}`,
    );
    return 1;
  }
  if (opts.fast || dirty) {
    const scope = opts.fast ? "fast" : "dirty-tree";
    console.log(`merge: OK — ${head} passed the ${scope} checks`);
  } else {
    console.log(`merge: OK — ${head} may merge into ${base}`);
  }
  return 0;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  try {
    process.exit(run(parseArgs(process.argv.slice(2))));
  } catch (e) {
    if (e instanceof UsageError) {
      console.error(`merge: ${e.message}`);
      process.exit(2);
    }
    throw e;
  }
}
