// Tests for scripts/snapshot-note.mjs. Runs with
// `node --test scripts/snapshot-note.test.mjs` (bun run test:snapshot-note).
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { after, describe, test } from "node:test";
import {
  buildNote,
  itemDiff,
  parseArgs,
  renderMarkdown,
} from "./snapshot-note.mjs";

const SCRIPT = join(
  dirname(fileURLToPath(import.meta.url)),
  "snapshot-note.mjs",
);

describe("parseArgs", () => {
  test("two-dot range, open end, two positionals", () => {
    assert.deepEqual(
      [parseArgs(["a..b"]).from, parseArgs(["a..b"]).to],
      ["a", "b"],
    );
    assert.equal(parseArgs(["a.."]).to, "HEAD");
    assert.equal(parseArgs(["a"]).to, "HEAD");
    assert.equal(parseArgs(["a", "b"]).to, "b");
    assert.equal(parseArgs(["a..b", "--max-lines", "0"]).maxLines, 0);
  });
  test("rejects three dots, a missing from, bad flags", () => {
    assert.throws(() => parseArgs(["a...b"]), /three-dot/);
    assert.throws(() => parseArgs(["..b"]), /no <from>/);
    assert.throws(() => parseArgs([]), /expected a range/);
    assert.throws(
      () => parseArgs(["a..b", "--max-lines", "x"]),
      /non-negative/,
    );
    assert.throws(() => parseArgs(["a..b", "--nope"]), /unknown flag/);
  });
});

describe("itemDiff", () => {
  test("counts repeated lines like git does", () => {
    const d = itemDiff("a\nx\n", "a\nx\nx\nb\n");
    assert.deepEqual(d, { removed: [], added: ["x", "b"] });
    assert.deepEqual(itemDiff("a\nb\n", "a\n"), { removed: ["b"], added: [] });
  });
});

describe("buildNote on a fixture repository", () => {
  const repo = mkdtempSync(join(tmpdir(), "snapshot-note-"));
  after(() => rmSync(repo, { recursive: true, force: true }));
  const env = {
    ...process.env,
    GIT_CONFIG_GLOBAL: "/dev/null",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_AUTHOR_NAME: "t",
    GIT_AUTHOR_EMAIL: "t@example.invalid",
    GIT_COMMITTER_NAME: "t",
    GIT_COMMITTER_EMAIL: "t@example.invalid",
  };
  const git = (...args) => {
    const r = spawnSync("git", args, { cwd: repo, env, encoding: "utf8" });
    assert.equal(r.status, 0, r.stderr);
    return r.stdout.trim();
  };
  const write = (path, text) => {
    mkdirSync(dirname(join(repo, path)), { recursive: true });
    writeFileSync(join(repo, path), text);
  };
  const crate = (dir, name) =>
    write(`rust/crates/${dir}/Cargo.toml`, `[package]\nname = "${name}"\n`);

  git("init", "-q", "-b", "main");
  crate("kernel", "agentkit-kernel");
  crate("core", "agentkit-core");
  crate("gone", "agentkit-gone");
  crate("quiet", "agentkit-quiet");
  write("rust/crates/kernel/src/lib.rs", "// v1\n");
  write("rust/crates/quiet/src/lib.rs", "// v1\n");
  write(
    "rust/api/agentkit-kernel.txt",
    "pub mod agentkit_kernel\npub fn agentkit_kernel::old()\n",
  );
  write("rust/api/agentkit-core.txt", "pub mod agentkit_core\n");
  write("rust/api/agentkit-gone.txt", "pub mod agentkit_gone\n");
  write("rust/api/agentkit-quiet.txt", "pub mod agentkit_quiet\n");
  write(
    "docs/adr/0001-first.md",
    "# ADR 0001: First\n\nStatus: accepted (2026-01-01).\n",
  );
  write("docs/adr/README.md", "index\n");
  write("rust/crates/contracts/src/dto/run_dto.rs", "// v1\n");
  write("packages/contracts/src/run.ts", "// v1\n");
  git("add", "-A");
  git("commit", "-q", "-m", "base");
  const base = git("rev-parse", "HEAD");

  write(
    "rust/api/agentkit-kernel.txt",
    "pub mod agentkit_kernel\npub fn agentkit_kernel::new()\n",
  );
  write("rust/crates/kernel/src/lib.rs", "// v2\n");
  write("rust/crates/quiet/src/lib.rs", "// v2\n");
  git("rm", "-q", "rust/api/agentkit-gone.txt");
  crate("fresh", "agentkit-fresh");
  write(
    "rust/api/agentkit-fresh.txt",
    "pub mod agentkit_fresh\npub struct agentkit_fresh::S\n",
  );
  write(
    "rust/api/agentkit-core.txt",
    "pub mod agentkit_core\npub fn agentkit_core::added()\n",
  );
  git("add", "-A");
  git("commit", "-q", "-m", "api changes");
  write(
    "docs/adr/0002-second.md",
    "# ADR 0002: Second\n\nStatus: proposed (2026-02-02). More.\n",
  );
  write(
    "docs/adr/0001-first.md",
    "# ADR 0001: First\n\nStatus: accepted (2026-01-01).\n\nAmended.\n",
  );
  write("docs/adr/README.md", "index v2\n");
  write("rust/crates/contracts/src/schema_bundle.json", "{}\n");
  write("rust/crates/contracts/src/dto/run_dto.rs", "// v2\n");
  write("packages/contracts/src/run.ts", "// v2\n");
  git("add", "-A");
  git("commit", "-q", "-m", "docs and wire");
  const head = git("rev-parse", "HEAD");

  test("per-crate API diff, ADRs and wire files", () => {
    const note = buildNote({ repo, from: base, to: head });
    assert.equal(note.commits, 2);
    const byName = Object.fromEntries(note.crates.map((c) => [c.name, c]));
    assert.deepEqual(Object.keys(byName), [
      "agentkit-core",
      "agentkit-fresh",
      "agentkit-gone",
      "agentkit-kernel",
    ]);
    assert.deepEqual(byName["agentkit-kernel"], {
      name: "agentkit-kernel",
      kind: "changed",
      removed: ["pub fn agentkit_kernel::old()"],
      added: ["pub fn agentkit_kernel::new()"],
    });
    assert.equal(byName["agentkit-fresh"].kind, "new crate");
    assert.equal(byName["agentkit-fresh"].added.length, 2);
    assert.equal(byName["agentkit-gone"].kind, "removed crate");
    assert.deepEqual(byName["agentkit-gone"].removed, [
      "pub mod agentkit_gone",
    ]);
    // quiet's source changed without a baseline change; kernel had both.
    assert.deepEqual(note.sourceOnly, ["agentkit-quiet"]);
    assert.deepEqual(
      note.adrsAdded.map((a) => [a.path, a.title, a.status]),
      [["docs/adr/0002-second.md", "ADR 0002: Second", "proposed, 2026-02-02"]],
    );
    assert.deepEqual(
      note.adrsChanged.map((a) => a.path),
      ["docs/adr/0001-first.md"],
    );
    assert.deepEqual(note.wire.map((f) => `${f.status} ${f.path}`).sort(), [
      "A rust/crates/contracts/src/schema_bundle.json",
      "M packages/contracts/src/run.ts",
      "M rust/crates/contracts/src/dto/run_dto.rs",
    ]);
  });

  test("markdown names breaking crates and truncates long diffs", () => {
    const md = renderMarkdown(buildNote({ repo, from: base, to: head }), {
      maxLines: 1,
    });
    assert.match(md, /^# AgentKit snapshot note: /);
    assert.match(md, /\| `agentkit-kernel` \| changed \| 1 \| 1 \|/);
    assert.match(
      md,
      /Removed or changed items .* in: `agentkit-gone`, `agentkit-kernel`\./,
    );
    assert.match(md, /\(1 more lines; run with --max-lines 0\)/);
    assert.match(
      md,
      /Source changed but the baseline did not .*`agentkit-quiet`/,
    );
    assert.match(
      md,
      /- `docs\/adr\/0002-second.md`: ADR 0002: Second \(Status: proposed, 2026-02-02\)/,
    );
    assert.match(
      md,
      /- added: `rust\/crates\/contracts\/src\/schema_bundle.json`/,
    );
  });

  test("an empty range says so in every section", () => {
    const md = renderMarkdown(buildNote({ repo, from: head, to: head }));
    assert.match(md, /Commits in range: 0/);
    assert.match(md, /No committed public-API baseline changed/);
    assert.match(md, /No ADR added or changed\./);
    assert.match(md, /No wire-contract file changed/);
  });

  test("CLI prints the note, exit 2 on a bad revision", () => {
    const ok = spawnSync("node", [SCRIPT, "--repo", repo, `${base}..${head}`], {
      encoding: "utf8",
    });
    assert.equal(ok.status, 0, ok.stderr);
    assert.match(ok.stdout, /## Rust public API/);
    const bad = spawnSync("node", [SCRIPT, "--repo", repo, "nope..HEAD"], {
      encoding: "utf8",
    });
    assert.equal(bad.status, 2);
    assert.match(bad.stderr, /unknown revision nope/);
  });
});
