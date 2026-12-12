// Fixture test for `check-arch.mjs --changed <base>` (AK-G.2): the gate
// compares finding identities against the merge base, so a change that adds
// one violation and removes another fails even though the total is unchanged.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";

const checker = join(dirname(fileURLToPath(import.meta.url)), "check-arch.mjs");

const PATH_FINDING = "R5 agentkit-kernel src/lib.rs #[path] extra.rs";
const STATIC_FINDING = "R5 agentkit-core src/lib.rs static COUNTER";

function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, encoding: "utf8" });
  if (result.error) throw result.error;
  assert.equal(
    result.status,
    0,
    `${command} ${args.join(" ")}\n${result.stdout}${result.stderr}`,
  );
  return result.stdout;
}

function write(root, path, text) {
  mkdirSync(dirname(join(root, path)), { recursive: true });
  writeFileSync(join(root, path), text);
}

function crateManifest(name, deps = "") {
  return `[package]\nname = "${name}"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n\n[dependencies]\n${deps}`;
}

const KERNEL_WITH_PATH = '#[path = "extra.rs"]\nmod extra;\n';
const KERNEL_CLEAN = "pub fn kernel() {}\n";
const CORE_CLEAN = "pub fn core() {}\n";
const CORE_WITH_STATIC =
  "use std::sync::Mutex;\n\npub static COUNTER: Mutex<u8> = Mutex::new(0);\n";

let repo;
let rust;

before(() => {
  repo = mkdtempSync(join(tmpdir(), "check-arch-fixture-"));
  rust = join(repo, "rust");
  write(
    rust,
    "Cargo.toml",
    '[workspace]\nresolver = "2"\nmembers = ["crates/kernel", "crates/core"]\n',
  );
  write(rust, "crates/kernel/Cargo.toml", crateManifest("agentkit-kernel"));
  write(rust, "crates/kernel/src/lib.rs", KERNEL_WITH_PATH);
  write(rust, "crates/kernel/src/extra.rs", "pub fn extra() {}\n");
  write(
    rust,
    "crates/core/Cargo.toml",
    crateManifest(
      "agentkit-core",
      'agentkit-kernel = { path = "../kernel" }\n',
    ),
  );
  write(rust, "crates/core/src/lib.rs", CORE_CLEAN);
  write(
    rust,
    "scripts/arch-allowlist.json",
    `${JSON.stringify({ comment: "fixture", violations: [PATH_FINDING] })}\n`,
  );
  run("cargo", ["generate-lockfile", "--offline"], rust);
  run("git", ["init", "--quiet", "--initial-branch=main"], repo);
  run("git", ["add", "-A"], repo);
  run(
    "git",
    [
      "-c",
      "user.name=fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "commit",
      "--quiet",
      "--no-gpg-sign",
      "-m",
      "base",
    ],
    repo,
  );
});

after(() => {
  if (repo) rmSync(repo, { recursive: true, force: true });
});

function checkChanged() {
  const result = spawnSync(
    process.execPath,
    [checker, "--root", rust, "--changed", "main", "--json"],
    { encoding: "utf8" },
  );
  if (result.error) throw result.error;
  return { status: result.status, report: JSON.parse(result.stdout) };
}

test("the merge base carries exactly the #[path] finding", () => {
  write(rust, "crates/kernel/src/lib.rs", KERNEL_WITH_PATH);
  write(rust, "crates/core/src/lib.rs", CORE_CLEAN);
  const { status, report } = checkChanged();
  assert.equal(status, 0);
  assert.equal(report.ok, true);
  assert.deepEqual(report.base.findings, [PATH_FINDING]);
  assert.deepEqual(report.candidate.findings, [PATH_FINDING]);
  assert.deepEqual(report.new, []);
  assert.deepEqual(report.resolved, []);
});

test("adding one violation and removing another fails on the new identity", () => {
  write(rust, "crates/kernel/src/lib.rs", KERNEL_CLEAN);
  write(rust, "crates/core/src/lib.rs", CORE_WITH_STATIC);
  const { status, report } = checkChanged();
  assert.equal(status, 1);
  assert.equal(report.ok, false);
  // Totals match, so a count-based gate would have passed.
  assert.equal(report.base.total, 1);
  assert.equal(report.candidate.total, 1);
  assert.deepEqual(report.new, [STATIC_FINDING]);
  assert.deepEqual(report.resolved, [PATH_FINDING]);
  assert.match(report.base.mergeBase, /^[0-9a-f]{40}$/);
});

test("removing a violation without adding one passes", () => {
  write(rust, "crates/kernel/src/lib.rs", KERNEL_CLEAN);
  write(rust, "crates/core/src/lib.rs", CORE_CLEAN);
  const { status, report } = checkChanged();
  assert.equal(status, 0);
  assert.equal(report.ok, true);
  assert.equal(report.candidate.total, 0);
  assert.deepEqual(report.resolved, [PATH_FINDING]);
});

test("the human-readable --changed output names the new identity", () => {
  write(rust, "crates/kernel/src/lib.rs", KERNEL_CLEAN);
  write(rust, "crates/core/src/lib.rs", CORE_WITH_STATIC);
  const result = spawnSync(
    process.execPath,
    [checker, "--root", rust, "--changed", "main"],
    { encoding: "utf8" },
  );
  assert.equal(result.status, 1);
  assert.match(result.stdout, /merge base [0-9a-f]{12} \(main\): 1 finding/);
  assert.match(result.stdout, /candidate: 1 finding/);
  assert.match(
    result.stdout,
    new RegExp(`resolved: ${escapeRegExp(PATH_FINDING)}`),
  );
  assert.match(
    result.stderr,
    new RegExp(`violation: ${escapeRegExp(STATIC_FINDING)}`),
  );
});

test("without --changed the allowlist mode still reports the unlisted finding", () => {
  write(rust, "crates/kernel/src/lib.rs", KERNEL_WITH_PATH);
  write(rust, "crates/core/src/lib.rs", CORE_WITH_STATIC);
  const result = spawnSync(
    process.execPath,
    [checker, "--root", rust, "--json"],
    { encoding: "utf8" },
  );
  assert.equal(result.status, 1);
  const report = JSON.parse(result.stdout);
  assert.equal(report.mode, "allowlist");
  assert.deepEqual(report.new, [STATIC_FINDING]);
  assert.deepEqual(report.stale, []);
});

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

test("R8 distinguishes additions, removals and replacements of N-API exports", () => {
  const root = mkdtempSync(join(tmpdir(), "check-arch-napi-"));
  const workspace = join(root, "rust");
  const file = "crates/napi/src/lib.rs";
  const snippet = (owner, extra = "") => `#[napi(object)]
pub struct ${owner};

#[napi]
impl ${owner} {
    #[napi]
    pub fn first(&self) {}

    #[napi(
        js_name = "protected",
        catch_unwind,
    )]
    pub async fn guarded(&self) {}
}
${extra}`;
  const other = `#[napi]
impl Other {
    #[napi]
    pub fn first(&self) {}
}
`;
  const id = (name) => `R8 agentkit-napi src/lib.rs ${name}::first`;
  const git = (...args) => run("git", args, root);
  const commit = (subject) => {
    git("add", "-A");
    git(
      "-c",
      "user.name=fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "commit",
      "-qm",
      subject,
      "--no-gpg-sign",
    );
  };
  const changed = (base) => {
    const result = spawnSync(
      process.execPath,
      [checker, "--root", workspace, "--changed", base, "--json"],
      { encoding: "utf8" },
    );
    assert.ok(result.status === 0 || result.status === 1, result.stderr);
    const report = JSON.parse(result.stdout);
    return [result.status, report.new, report.resolved];
  };
  try {
    write(
      workspace,
      "Cargo.toml",
      '[workspace]\nresolver = "2"\nmembers = ["crates/napi"]\n',
    );
    write(workspace, "crates/napi/Cargo.toml", crateManifest("agentkit-napi"));
    write(workspace, file, snippet("Class"));
    run("cargo", ["generate-lockfile", "--offline"], workspace);
    git("init", "--quiet", "--initial-branch=main");
    commit("one export");
    const one = git("rev-parse", "HEAD").trim();
    write(workspace, file, snippet("Class", other));
    assert.deepEqual(changed(one), [1, [id("Other")], []]);

    commit("two exports");
    const two = git("rev-parse", "HEAD").trim();
    write(workspace, file, snippet("Class"));
    assert.deepEqual(changed(two), [0, [], [id("Other")]]);

    write(workspace, file, snippet("Replacement"));
    assert.deepEqual(changed(one), [1, [id("Replacement")], [id("Class")]]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

// R14 (AK-X.2, ADR 0053): deployables depend only on layer 1 and
// agentkit-sys, and no library crate (layers 1-6, testkit) depends on a
// deployable. Dev-only edges are exempt.
test("the deployable rule checks both directions of the boundary", () => {
  const root = mkdtempSync(join(tmpdir(), "check-arch-deployable-"));
  try {
    const crates = {
      "agentkit-kernel": ["kernel", ""],
      "agentkit-sys": ["sys", ""],
      "agentkit-core": [
        "core",
        'agentkit-kernel = { path = "../kernel" }\nagentkit-sandboxd = { path = "../sandboxd" }\n\n[dev-dependencies]\nagentkit-sandbox-launcher = { path = "../sandbox-launcher" }\n',
      ],
      "agentkit-sandboxd": [
        "sandboxd",
        'agentkit-kernel = { path = "../kernel" }\nagentkit-sys = { path = "../sys" }\n',
      ],
      "agentkit-sandbox-launcher": [
        "sandbox-launcher",
        'agentkit-kernel = { path = "../kernel" }\nagentkit-core = { path = "../core" }\n',
      ],
      "agentkit-testkit": [
        "testkit",
        'agentkit-sandbox-launcher = { path = "../sandbox-launcher" }\n',
      ],
    };
    const dirs = Object.values(crates).map(([dir]) => `"crates/${dir}"`);
    write(
      root,
      "Cargo.toml",
      `[workspace]\nresolver = "2"\nmembers = [${dirs.join(", ")}]\n`,
    );
    for (const [name, [dir, deps]] of Object.entries(crates)) {
      write(root, `crates/${dir}/Cargo.toml`, crateManifest(name, deps));
      write(root, `crates/${dir}/src/lib.rs`, "pub fn f() {}\n");
    }
    write(
      root,
      "scripts/arch-allowlist.json",
      `${JSON.stringify({ comment: "fixture", violations: [] })}\n`,
    );
    run("cargo", ["generate-lockfile", "--offline"], root);
    const result = spawnSync(
      process.execPath,
      [checker, "--root", root, "--json"],
      { encoding: "utf8" },
    );
    assert.equal(result.status, 1, result.stderr);
    const report = JSON.parse(result.stdout);
    assert.deepEqual(report.new, [
      "R14 agentkit-core -> agentkit-sandboxd",
      "R14 agentkit-sandbox-launcher -> agentkit-core",
      "R14 agentkit-testkit -> agentkit-sandbox-launcher",
    ]);
    assert.deepEqual(report.candidate.rules, { R14: 3 });
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
