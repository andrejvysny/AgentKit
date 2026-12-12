// Tests for scripts/merge.mjs (crate selection and step plan) and
// scripts/install-hooks.mjs (when the pre-push hook is installed). Runs with
// `node --test scripts/merge.test.mjs` (bun run test:merge); bun test also
// picks it up.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, test } from "node:test";
import { HOOKS_PATH, installHooks } from "./install-hooks.mjs";
import {
  changedPaths,
  parseArgs,
  planSteps,
  readMembers,
  selectCrates,
  withDependents,
} from "./merge.mjs";

const metadata = {
  workspace_root: "/w/rust",
  workspace_members: ["k", "c", "r", "f", "h"],
  packages: [
    {
      id: "k",
      name: "agentkit-kernel",
      manifest_path: "/w/rust/crates/kernel/Cargo.toml",
      dependencies: [],
    },
    {
      id: "c",
      name: "agentkit-core",
      manifest_path: "/w/rust/crates/core/Cargo.toml",
      dependencies: [{ name: "agentkit-kernel" }],
    },
    {
      id: "r",
      name: "agentkit-runtime",
      manifest_path: "/w/rust/crates/runtime/Cargo.toml",
      dependencies: [{ name: "agentkit-core" }, { name: "serde" }],
    },
    {
      id: "f",
      name: "agentkit-rust",
      manifest_path: "/w/rust/crates/agentkit/Cargo.toml",
      dependencies: [],
    },
    {
      id: "h",
      name: "agentkit-http",
      manifest_path: "/w/rust/crates/http/Cargo.toml",
      dependencies: [],
    },
    {
      id: "x",
      name: "serde",
      manifest_path: "/reg/serde/Cargo.toml",
      dependencies: [],
    },
  ],
};
const members = readMembers(metadata);

describe("merge crate selection", () => {
  test("moving a source file selects its old and new crate", () => {
    const repo = mkdtempSync(join(tmpdir(), "ak-merge-move-"));
    const git = (...args) => {
      const result = spawnSync("git", args, { cwd: repo, encoding: "utf8" });
      assert.equal(result.status, 0, result.stderr);
      return result.stdout.trim();
    };
    const from = "rust/crates/core/src/a file.rs";
    const to = "rust/crates/runtime/src/a file.rs";
    try {
      git("init", "--quiet");
      for (const dir of ["core", "runtime"]) {
        mkdirSync(join(repo, `rust/crates/${dir}/src`), { recursive: true });
      }
      writeFileSync(join(repo, from), "pub fn source() {}\n");
      git("add", ".");
      const commit = (subject) =>
        git(
          "-c",
          "user.name=Fixture",
          "-c",
          "user.email=fixture@example.invalid",
          "commit",
          "--no-gpg-sign",
          "-qm",
          subject,
        );
      commit("base");
      const base = git("rev-parse", "HEAD");
      git("mv", from, to);
      commit("move");
      assert.deepEqual(changedPaths(base, "HEAD", repo), [from, to]);
      assert.deepEqual(
        selectCrates(changedPaths(base, "HEAD", repo), members).crates,
        ["agentkit-core", "agentkit-runtime"],
      );
    } finally {
      rmSync(repo, { recursive: true, force: true });
    }
  });

  test("maps files to package names, not directory names", () => {
    const sel = selectCrates(
      [
        "rust/crates/agentkit/src/lib.rs",
        "rust/crates/core/src/run.rs",
        "docs/x.md",
      ],
      members,
    );
    assert.deepEqual(sel, {
      workspace: false,
      crates: ["agentkit-core", "agentkit-rust"],
      reasons: [],
    });
  });

  test("ignores non-cargo files under rust/", () => {
    const sel = selectCrates(
      [
        "rust/scripts/check-arch.mjs",
        "rust/api/agentkit-core.txt",
        "rust/README.md",
        "rust/deny.toml",
      ],
      members,
    );
    assert.deepEqual(sel, { workspace: false, crates: [], reasons: [] });
  });

  test("workspace inputs select the whole workspace", () => {
    for (const f of [
      "rust/Cargo.lock",
      "rust/Cargo.toml",
      "rust/rust-toolchain.toml",
      "rust/fixtures/routes.json",
    ]) {
      const sel = selectCrates([f], members);
      assert.equal(sel.workspace, true, f);
      assert.deepEqual(sel.reasons, [f]);
    }
  });

  test("--dependents adds transitive workspace dependents only", () => {
    assert.deepEqual(withDependents(["agentkit-kernel"], members), [
      "agentkit-core",
      "agentkit-kernel",
      "agentkit-runtime",
    ]);
  });
});

describe("merge step plan", () => {
  test("selects compatibility suites for their non-Cargo inputs", () => {
    for (const [path, names] of [
      ["rust/crates/http/src/handler.rs", ["wire-rust"]],
      ["packages/contracts/src/task-events.ts", ["wire-rust", "wire-ts"]],
      ["docs/contracts.md", ["wire-rust", "wire-ts"]],
      [
        "rust/crates/contracts/tests/fixtures/wire/shapes.json",
        ["wire-rust", "wire-ts"],
      ],
      ["docs/adr/0050-tool-contributor.md", ["contributor-adr"]],
    ]) {
      const selection = selectCrates([path], members);
      const opts = { fast: false, base: "b", changed: [path] };
      const steps = planSteps(selection, opts).slice(4);
      assert.deepEqual(
        steps.map((step) => step.name),
        names,
        path,
      );
      assert.ok(
        steps.every((step) => step.skip === null),
        path,
      );
      assert.ok(
        planSteps(selection, { ...opts, fast: true })
          .slice(4)
          .every((step) => step.skip === "--fast"),
        path,
      );
    }
  });

  test("changed crates are passed with -p, arch always runs", () => {
    const steps = planSteps(
      { workspace: false, crates: ["agentkit-core"] },
      { fast: false, base: "b" },
    );
    const byName = Object.fromEntries(steps.map((s) => [s.name, s]));
    assert.deepEqual(
      steps.map((s) => s.name),
      ["fmt", "clippy", "arch", "test"],
    );
    assert.deepEqual(byName.fmt.cmd, [
      "cargo",
      "fmt",
      "-p",
      "agentkit-core",
      "--check",
    ]);
    assert.ok(
      byName.clippy.cmd
        .join(" ")
        .includes(
          "--locked -p agentkit-core --all-targets --all-features -- -D warnings",
        ),
    );
    assert.deepEqual(byName.arch.cmd.slice(-2), ["--changed", "b"]);
    assert.ok(
      byName.test.cmd
        .join(" ")
        .includes("--locked -p agentkit-core --all-features --no-fail-fast"),
    );
    assert.ok(steps.every((s) => s.skip === null));
  });

  test("no Rust change skips the cargo steps, not passes them", () => {
    const steps = planSteps(
      { workspace: false, crates: [] },
      { fast: false, base: "b" },
    );
    assert.deepEqual(
      steps.map((s) => [s.name, s.skip]),
      [
        ["fmt", "no changed crate"],
        ["clippy", "no changed crate"],
        ["arch", null],
        ["test", "no changed crate"],
      ],
    );
  });

  test("--fast keeps fmt and arch; workspace scope uses --all/--workspace", () => {
    const steps = planSteps(
      { workspace: true, crates: [] },
      { fast: true, base: "b" },
    );
    assert.deepEqual(
      steps.map((s) => [s.name, s.skip]),
      [
        ["fmt", null],
        ["clippy", "--fast"],
        ["arch", null],
        ["test", "--fast"],
      ],
    );
    assert.deepEqual(steps[0].cmd, ["cargo", "fmt", "--all", "--check"]);
    assert.ok(steps[1].cmd.includes("--workspace"));
  });

  test("arguments", () => {
    assert.deepEqual(parseArgs(["--base", "x", "--fast", "--dry-run"]), {
      base: "x",
      fast: true,
      dependents: false,
      dryRun: true,
      allowDirty: false,
    });
    assert.throws(() => parseArgs(["--nope"]), /unknown argument/);
    assert.throws(() => parseArgs(["--base"]), /needs a revision/);
  });
});

describe("install-hooks", () => {
  const scratch = mkdtempSync(join(tmpdir(), "ak-hooks-"));
  // Isolate from the machine's global and system git config.
  const saved = {
    g: process.env.GIT_CONFIG_GLOBAL,
    s: process.env.GIT_CONFIG_NOSYSTEM,
  };
  process.env.GIT_CONFIG_GLOBAL = join(scratch, "gitconfig-global");
  process.env.GIT_CONFIG_NOSYSTEM = "1";
  writeFileSync(process.env.GIT_CONFIG_GLOBAL, "");
  after(() => {
    rmSync(scratch, { recursive: true, force: true });
    for (const [k, v] of [
      ["GIT_CONFIG_GLOBAL", saved.g],
      ["GIT_CONFIG_NOSYSTEM", saved.s],
    ])
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
  });

  let n = 0;
  function checkout({ init = true } = {}) {
    const dir = join(scratch, `repo${n++}`);
    mkdirSync(join(dir, HOOKS_PATH), { recursive: true });
    const hook = join(dir, HOOKS_PATH, "pre-push");
    writeFileSync(hook, "#!/bin/sh\nexit 0\n");
    chmodSync(hook, 0o755);
    if (init) spawnSync("git", ["init", "-q", dir]);
    return dir;
  }
  const hooksPath = (dir) =>
    spawnSync("git", ["config", "--get", "core.hooksPath"], {
      cwd: dir,
      encoding: "utf8",
    }).stdout.trim();

  test("sets a relative hooksPath in a checkout, idempotently", () => {
    const dir = checkout();
    assert.equal(installHooks(dir).status, "installed");
    assert.equal(hooksPath(dir), HOOKS_PATH);
    assert.equal(installHooks(dir).status, "unchanged");
  });

  test("keeps an existing custom hooksPath", () => {
    const dir = checkout();
    spawnSync("git", ["config", "core.hooksPath", ".husky"], { cwd: dir });
    assert.equal(installHooks(dir).status, "kept");
    assert.equal(hooksPath(dir), ".husky");
  });

  test("keeps custom hooks in .git/hooks", () => {
    const dir = checkout();
    writeFileSync(join(dir, ".git", "hooks", "pre-commit"), "#!/bin/sh\n");
    assert.equal(installHooks(dir).status, "kept");
    assert.equal(hooksPath(dir), "");
  });

  test("is a no-op outside git (tarball install)", () => {
    const dir = checkout({ init: false });
    assert.equal(installHooks(dir).status, "skipped");
  });

  test("is a no-op when vendored inside another repository", () => {
    const outer = checkout();
    const inner = join(outer, "vendor", "agentkit");
    mkdirSync(join(inner, HOOKS_PATH), { recursive: true });
    writeFileSync(join(inner, HOOKS_PATH, "pre-push"), "#!/bin/sh\n");
    const r = installHooks(inner);
    assert.equal(r.status, "skipped");
    assert.match(r.message, /inside another repository/);
    assert.equal(hooksPath(outer), "");
  });
});
