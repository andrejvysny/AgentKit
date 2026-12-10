#!/usr/bin/env node
// Enforce docs/adr/0021-layered-crate-architecture.md over `cargo metadata`.
// Existing violations live in arch-allowlist.json, which may only shrink.
//
// A finding's identity is its id string ("R5 agentkit-core src/run.rs
// #[path] run_parallel.rs"): rule, crate, file and symbol or edge, the same
// form arch-allowlist.json stores.
//
//   node rust/scripts/check-arch.mjs                 # findings vs allowlist
//   node rust/scripts/check-arch.mjs --changed <rev> # findings vs merge base
//   node rust/scripts/check-arch.mjs --json          # machine-readable report
//   node rust/scripts/check-arch.mjs --update-allowlist
//
// --changed <rev> takes the merge base of <rev> and HEAD, exports its rust
// tree to a temporary directory with `git archive`, runs these same rules
// over it, and fails only on identities the working tree has and the merge
// base lacks (DLV-1, AK-G.2). An unrelated fix elsewhere cannot hide a new
// violation, because totals are not compared. The allowlist is not consulted
// in this mode. --root <dir> points the checker at another rust workspace
// (used by the fixture test, check-arch.test.mjs).
//
// Exit status: 0 clean, 1 findings (new or stale), 2 usage, git or cargo
// error.
import { spawnSync } from "node:child_process";
import {
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = dirname(fileURLToPath(import.meta.url));

class CheckError extends Error {}

function parseArgs(argv) {
  const options = {
    update: false,
    json: false,
    changed: undefined,
    root: realpathSync(resolve(scriptDir, "..")),
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const valued = (name) => {
      if (arg.startsWith(`${name}=`)) return arg.slice(name.length + 1);
      if (i + 1 >= argv.length) throw new CheckError(`${name} needs a value`);
      i += 1;
      return argv[i];
    };
    if (arg === "--update-allowlist") options.update = true;
    else if (arg === "--json") options.json = true;
    else if (arg === "--changed" || arg.startsWith("--changed="))
      options.changed = valued("--changed");
    else if (arg === "--root" || arg.startsWith("--root="))
      options.root = realpathSync(resolve(valued("--root")));
    else throw new CheckError(`unknown argument ${arg}`);
  }
  if (options.update && options.changed !== undefined)
    throw new CheckError("--update-allowlist and --changed do not combine");
  return options;
}

// Deployables (ADR 0053, AK-X.2) are the Track B processes that run with
// their own privileges and release cadence. They sit outside the numbered
// layers: R14 lets a deployable depend only on layer-1 crates and
// `agentkit-sys`, and no library crate (layers 1-6 or testkit) may depend on
// a deployable. Dev-only edges are exempt, as for every graph rule, so tests
// may still run a deployable in-process.
const DEPLOYABLE = "deployable";
const LAYERS = {
  "agentkit-kernel": 1,
  "agentkit-contracts": 1,
  "agentkit-sandbox-proto": 1,
  "agentkit-core": 2,
  "agentkit-native": 2,
  "agentkit-engine": 3,
  "agentkit-governance": 3,
  "agentkit-sessions": 3,
  "agentkit-chat": 3,
  "agentkit-agents": 3,
  "agentkit-memory": 3,
  "agentkit-native-exec": 3,
  "agentkit-workspaces": 3,
  "agentkit-store": 4,
  "agentkit-providers": 4,
  "agentkit-toolpacks-coding": 4,
  "agentkit-toolpacks-web": 4,
  "agentkit-toolpacks-sandbox": 4,
  "agentkit-lsp": 4,
  "agentkit-mcp": 4,
  "agentkit-connections": 4,
  "agentkit-embed-local": 4,
  "agentkit-sys": 4,
  "agentkit-native-broker": 4,
  "agentkit-claude": 4,
  "agentkit-sandboxd": DEPLOYABLE,
  "agentkit-sandbox-launcher": DEPLOYABLE,
  "agentkit-egress": 4,
  "agentkit-sandbox-container": 4,
  "agentkit-sandbox-microvm": 4,
  "agentkit-runtime": 5,
  "agentkit-napi": 6,
  "agentkit-http": 6,
  "agentkit-client": 6,
  "agentkit-rust": 6,
  "agentkit-eval": 6,
};
const TESTKIT = "agentkit-testkit";
const SYS = "agentkit-sys";
const BANNED_INNER = new Set([
  "axum",
  "napi",
  "napi-derive",
  "rusqlite",
  "reqwest",
  "rmcp",
  "keyring",
]);
// R2: layer-3 package -> layer-3 packages it may depend on.
const CONTEXT_DEPS = {
  "agentkit-engine": [],
  "agentkit-governance": ["agentkit-engine"],
  "agentkit-sessions": ["agentkit-engine", "agentkit-governance"],
  "agentkit-chat": [
    "agentkit-engine",
    "agentkit-sessions",
    "agentkit-governance",
  ],
  "agentkit-agents": [
    "agentkit-engine",
    "agentkit-sessions",
    "agentkit-chat",
    "agentkit-governance",
  ],
  "agentkit-memory": ["agentkit-engine", "agentkit-sessions"],
  "agentkit-native-exec": ["agentkit-engine", "agentkit-sessions"],
  "agentkit-workspaces": ["agentkit-engine"],
};
const SKIP_DIRS = new Set(["tests", "benches", "examples", "target"]);
// R5 (G1): a static is process-global mutable state when its type has
// interior mutability (mutexes, atomics, cells, sync primitives), when it
// is `static mut`, or when it sits in a `thread_local!` block. Write-once
// caches — `LazyLock<T>`, `OnceLock<T>`, `OnceCell<T>`, `Once<T>` whose T
// carries no interior mutability (regexes, lookup tables, parsed schemas) —
// are immutable constants and are not reported. A wrapper whose inner type
// is itself mutable (`LazyLock<Mutex<_>>`, `LazyLock<Arc<_>>`, a nested
// `OnceCell`) stays a violation, and so does an aliased global whose
// initializer still constructs a lock.
const STATIC_DECL_RE =
  /^\s*(pub(\([^)]*\))?\s+)?static\s+(mut\s+)?([A-Z_0-9]+)\s*:/;
const MUTABLE_TYPE_RE =
  /Mutex|RwLock|Atomic[A-Za-z0-9]*|OnceLock|OnceCell|\bOnce\b|Notify|RefCell|\bCell<|Condvar|Barrier|Semaphore|DashMap/;
const WRITE_ONCE_RE =
  /^(?:\w+::)*(LazyLock|OnceLock|OnceCell|Once)<([\s\S]*)>$/;
// Inside a write-once wrapper a lazily-built shared handle is process-global
// state too, so `Arc<` joins the interior-mutability set there.
const WRITE_ONCE_INNER_RE = new RegExp(`${MUTABLE_TYPE_RE.source}|Arc<`);
// Constructor calls that betray mutability hidden behind a type alias, as in
// `static S: LazyLock<StartCache> = LazyLock::new(|| Mutex::new(..))`. The
// wrapper's own `LazyLock::new` and the write-once `Once*::new` cells do not
// count; `\b` keeps `OnceCell::new` from matching the `Cell::new` tail.
const MUTABLE_INIT_RE =
  /\b(?:\w+::)*(?:Mutex|RwLock|Notify|Condvar|Barrier|Semaphore|DashMap|RefCell|Cell|Atomic[A-Za-z0-9]*)\s*::\s*new\b/;
const THREAD_LOCAL_RE = /\bthread_local\s*!\s*\{/;
const R12_LIMIT = 1000;

function fail(message) {
  throw new CheckError(message);
}

function loadMetadata(rustRoot) {
  const result = spawnSync(
    "cargo",
    [
      "metadata",
      "--format-version",
      "1",
      "--locked",
      "--manifest-path",
      join(rustRoot, "Cargo.toml"),
    ],
    { encoding: "utf8", maxBuffer: 256 * 1024 * 1024 },
  );
  if (result.error) throw result.error;
  if (result.status !== 0) fail(`cargo metadata failed\n${result.stderr}`);
  return JSON.parse(result.stdout);
}

function isExample(pkg) {
  const path = pkg.manifest_path.split(sep).join("/");
  return path.includes("/examples/");
}

// R14: the deployable boundary. Returns the finding for one non-dev edge,
// or undefined.
function deployableViolation(from, to) {
  const fromLayer = from === TESTKIT ? "testkit" : LAYERS[from];
  const toLayer = to === TESTKIT ? "testkit" : LAYERS[to];
  if (fromLayer === undefined || toLayer === undefined) return undefined;
  if (fromLayer === DEPLOYABLE) {
    if (toLayer === 1 || to === SYS) return undefined;
    return `R14 ${from} -> ${to}`;
  }
  if (toLayer === DEPLOYABLE) return `R14 ${from} -> ${to}`;
  return undefined;
}

function graphViolations(metadata, crates) {
  const violations = new Set();
  const byId = new Map(metadata.packages.map((pkg) => [pkg.id, pkg]));
  const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
  // testkit is not layered, but as a library it may not reach a deployable.
  const testkit = metadata.packages.find(
    (pkg) =>
      pkg.name === TESTKIT && metadata.workspace_members.includes(pkg.id),
  );
  for (const crate of testkit ? [...crates, testkit] : crates) {
    const from = crate.name;
    const layer = LAYERS[from];
    for (const dep of nodes.get(crate.id).deps) {
      if (!dep.dep_kinds.some((kind) => kind.kind !== "dev")) continue;
      const to = byId.get(dep.pkg).name;
      const deployable = deployableViolation(from, to);
      if (deployable) violations.add(deployable);
      if (from === TESTKIT) continue;
      if (layer === DEPLOYABLE || LAYERS[to] === DEPLOYABLE) continue;
      if (to === TESTKIT) violations.add(`R3 ${from} -> ${to}`);
      if (layer <= 3 && BANNED_INNER.has(to))
        violations.add(`R1 ${from} -> ${to}`);
      // R11: among adapters, only napi may depend on the store.
      if (
        (layer === 4 || layer === 6) &&
        from !== "agentkit-napi" &&
        to === "agentkit-store"
      )
        violations.add(`R11 ${from} -> agentkit-store`);
      const toLayer = LAYERS[to];
      if (toLayer === undefined) continue; // external crate
      if (toLayer > layer) violations.add(`R1b ${from} -> ${to}`);
      else if (layer === 3 && toLayer === 3) {
        if (!(CONTEXT_DEPS[from] ?? []).includes(to))
          violations.add(`R2 ${from} -> ${to}`);
      }
    }
  }
  return violations;
}

function* sourceFiles(directory) {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) {
      if (!SKIP_DIRS.has(entry.name)) yield* sourceFiles(path);
    } else if (
      entry.name.endsWith(".rs") &&
      !entry.name.endsWith("_tests.rs")
    ) {
      yield path;
    }
  }
}

// Type text of a declaration: after the first ':' up to the first '=' or
// ';'. A type never contains '='. If the declaration line has neither
// character, join up to five following lines first.
function typeText(lines, index) {
  let text = lines[index];
  for (let extra = 0; extra < 6; extra += 1) {
    const colon = text.indexOf(":");
    const cut = text.slice(colon + 1).search(/[=;]/);
    if (cut >= 0) return text.slice(colon + 1, colon + 1 + cut);
    if (extra === 5 || index + extra + 1 >= lines.length) break;
    text += "\n" + lines[index + extra + 1];
  }
  const colon = text.indexOf(":");
  return text.slice(colon + 1);
}

// Initializer text of a declaration: everything after the first '=' in the
// same up-to-six-line window typeText uses, or "" when the declaration has
// no initializer.
function initText(lines, index) {
  let text = lines[index];
  for (let extra = 0; extra < 6 && !text.includes(";"); extra += 1) {
    if (index + extra + 1 >= lines.length) break;
    text += "\n" + lines[index + extra + 1];
  }
  const eq = text.indexOf("=");
  return eq < 0 ? "" : text.slice(eq + 1);
}

// One boolean per line: the line sits inside a `thread_local! { ... }`
// block, tracked by brace depth.
function threadLocalLines(lines) {
  const inside = new Array(lines.length).fill(false);
  const stack = []; // true per brace level that belongs to a thread_local block
  let depth = 0;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const tl = THREAD_LOCAL_RE.exec(line);
    // Depth at which the thread_local '{' opens (before this line's braces).
    let tlDepth = -1;
    if (tl) {
      let d = depth;
      for (let c = 0; c < tl.index + tl[0].length; c += 1) {
        if (line[c] === "{") d += 1;
        else if (line[c] === "}") d -= 1;
      }
      tlDepth = d - 1; // the block brace itself sits at depth d-1
    }
    let seenTlBrace = false;
    for (let c = 0; c < line.length; c += 1) {
      const ch = line[c];
      if (ch === "{") {
        const isTl = tlDepth >= 0 && !seenTlBrace && depth === tlDepth;
        if (isTl) seenTlBrace = true;
        stack.push(isTl);
        depth += 1;
      } else if (ch === "}") {
        stack.pop();
        depth -= 1;
      }
      if (stack.includes(true)) inside[i] = true;
    }
  }
  return inside;
}

function staticViolations(crateName, rel, lines, violations) {
  if (crateName === "agentkit-sys") return;
  const insideThreadLocal = threadLocalLines(lines);
  for (let i = 0; i < lines.length; i += 1) {
    const text = lines[i].trim();
    if (text.startsWith("//")) continue;
    const decl = STATIC_DECL_RE.exec(lines[i]);
    if (!decl) continue;
    const isMut = decl[3] !== undefined;
    const name = decl[4];
    const prefix = `R5 ${crateName} ${rel}`;
    if (isMut) {
      violations.add(`${prefix} static mut ${name}`);
      continue;
    }
    if (insideThreadLocal[i]) {
      violations.add(`${prefix} static ${name}`);
      continue;
    }
    const type = typeText(lines, i);
    const writeOnce = WRITE_ONCE_RE.exec(type.replace(/\s+/g, ""));
    const innerMutable =
      writeOnce !== null && WRITE_ONCE_INNER_RE.test(writeOnce[2]);
    // Mutability hidden behind a type alias: `LazyLock<StartCache>` whose
    // initializer constructs a `Mutex`.
    const initMutable =
      writeOnce !== null && MUTABLE_INIT_RE.test(initText(lines, i));
    // A write-once cache of plain value types is an immutable constant.
    if (writeOnce !== null && !innerMutable && !initMutable) continue;
    if (MUTABLE_TYPE_RE.test(type) || innerMutable || initMutable)
      violations.add(`${prefix} static ${name}`);
  }
}

// R8: #[napi] exports that neither run under catch_unwind nor decode a
// derived object DTO. The measured count is part of the id, so the entry
// goes stale the moment an export gains catch_unwind — it can only lower.
// Only function/method exports are counted: napi-derive accepts
// catch_unwind on functions alone ("#[napi(catch_unwind)] can only be
// applied to a function or method"), so #[napi] attributes that decorate
// declarations (class structs, enums, and the impl blocks that group
// methods — each method carries its own #[napi]) run no code and are not
// exports.
function decoratedItemKind(lines, index) {
  let j = index + 1;
  while (
    j < lines.length &&
    (/^\s*\/\//.test(lines[j]) || /^\s*#\[/.test(lines[j]))
  )
    j += 1;
  const next = (lines[j] ?? "").trim();
  if (
    next.startsWith("fn ") ||
    next.startsWith("pub fn ") ||
    next.startsWith("async fn ") ||
    next.startsWith("pub async fn ")
  )
    return "fn";
  if (next.startsWith("impl")) return "impl";
  return "decl";
}

function napiExportCount(crate) {
  const root = dirname(crate.manifest_path);
  const src = join(root, "src");
  let count = 0;
  for (const file of sourceFiles(src)) {
    const lines = readFileSync(file, "utf8").split("\n");
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      if (
        /^\s*#\[napi(\(|\])/.test(line) &&
        !line.includes("catch_unwind") &&
        !line.includes("object") &&
        decoratedItemKind(lines, i) === "fn"
      )
        count += 1;
    }
  }
  return count;
}

function sourceViolations(rustRoot, crates) {
  const violations = new Set();
  for (const crate of crates) {
    const root = dirname(crate.manifest_path);
    if (!root.startsWith(join(rustRoot, "crates") + sep)) continue;
    const src = join(root, "src");
    const layer = LAYERS[crate.name];
    for (const file of sourceFiles(src)) {
      const rel = relative(root, file).split(sep).join("/");
      const lines = readFileSync(file, "utf8").split("\n");
      for (const line of lines) {
        const text = line.trim();
        if (text.startsWith("//")) continue;
        const prefix = `R5 ${crate.name} ${rel}`;
        const glob = text.match(/^pub use (\w+)::\*;/);
        if (rel === "src/lib.rs" && glob)
          violations.add(`${prefix} pub use ${glob[1]}::*`);
        const path = text.match(/#\[path\s*=\s*"([^"]*)"/);
        if (path) violations.add(`${prefix} #[path] ${path[1]}`);
      }
      staticViolations(crate.name, rel, lines, violations);
      // R12: file-size budget for layers 1-3 and 5.
      if ([1, 2, 3, 5].includes(layer) && lines.length > R12_LIMIT)
        violations.add(`R12 ${crate.name} ${rel}`);
    }
  }
  return violations;
}

// Every finding identity for the rust workspace at `rustRoot`. With
// `tolerateUnclassified` (the merge-base tree, checked with this script's
// rules) a crate missing from LAYERS is skipped rather than fatal: it may
// have been renamed or removed since.
export function collectFindings(
  rustRoot,
  { tolerateUnclassified = false } = {},
) {
  const metadata = loadMetadata(rustRoot);
  const members = new Set(metadata.workspace_members);
  const crates = metadata.packages.filter(
    (pkg) => members.has(pkg.id) && !isExample(pkg),
  );
  const unclassified = crates.filter(
    (pkg) => LAYERS[pkg.name] === undefined && pkg.name !== TESTKIT,
  );
  if (unclassified.length > 0 && !tolerateUnclassified)
    fail(
      unclassified
        .map((pkg) => `unclassified crate ${pkg.name}; add it to LAYERS`)
        .join("\n"),
    );
  const checked = crates.filter(
    (pkg) => pkg.name !== TESTKIT && LAYERS[pkg.name] !== undefined,
  );

  const found = new Set([
    ...graphViolations(metadata, checked),
    ...sourceViolations(rustRoot, checked),
  ]);

  const napiCrate = checked.find((pkg) => pkg.name === "agentkit-napi");
  if (napiCrate) {
    const count = napiExportCount(napiCrate);
    // The identity carries no count: with a count, --changed would treat a
    // drop from 2 to 1 as a new finding. The default mode still fails on any
    // count above zero, since R8 is never allowlisted.
    if (count > 0) found.add("R8 agentkit-napi exports-without-catch_unwind");
  }
  return {
    crates: checked.length,
    skipped: unclassified.map((pkg) => pkg.name).sort(),
    findings: [...found].sort(),
  };
}

// Per-rule report, counted by id prefix.
const RULES = [
  "R1",
  "R1b",
  "R2",
  "R3",
  "R5-glob",
  "R5-path",
  "R5-static",
  "R8",
  "R11",
  "R12",
  "R14",
];

function ruleOf(id) {
  if (id.startsWith("R5 ") && id.includes(" pub use ")) return "R5-glob";
  if (id.startsWith("R5 ") && id.includes(" #[path] ")) return "R5-path";
  if (id.startsWith("R5 ") && id.includes(" static ")) return "R5-static";
  const rule = id.split(" ", 1)[0];
  return RULES.includes(rule) ? rule : undefined;
}

function ruleCounts(findings) {
  const counts = new Map(RULES.map((rule) => [rule, 0]));
  for (const id of findings) {
    const key = ruleOf(id);
    if (key) counts.set(key, counts.get(key) + 1);
  }
  return Object.fromEntries(
    RULES.filter((rule) => counts.get(rule) > 0).map((rule) => [
      rule,
      counts.get(rule),
    ]),
  );
}

function summary(counts) {
  return Object.entries(counts)
    .map(([rule, count]) => `${rule} ${count}`)
    .join(", ");
}

function git(cwd, args, options = {}) {
  const result = spawnSync("git", args, {
    cwd,
    encoding: options.encoding ?? "utf8",
    maxBuffer: 1024 * 1024 * 1024,
  });
  if (result.error) throw result.error;
  if (result.status !== 0)
    fail(`git ${args.join(" ")} failed\n${result.stderr}`);
  return result.stdout;
}

// Findings of the merge base of `base` and HEAD, from a `git archive` export
// of its rust tree, checked with this script's rules so that both sides are
// measured by the same definitions.
function baseFindings(rustRoot, base) {
  const top = git(rustRoot, ["rev-parse", "--show-toplevel"]).trim();
  const mergeBase = git(rustRoot, ["merge-base", base, "HEAD"]).trim();
  const prefix = relative(top, rustRoot).split(sep).join("/");
  const scratch = realpathSync(mkdtempSync(join(tmpdir(), "check-arch-base-")));
  try {
    const archive = git(
      top,
      ["archive", "--format=tar", mergeBase, ...(prefix ? [prefix] : [])],
      { encoding: "buffer" },
    );
    const untar = spawnSync("tar", ["-x", "-C", scratch], { input: archive });
    if (untar.error) throw untar.error;
    if (untar.status !== 0)
      fail(`tar failed extracting ${mergeBase}\n${untar.stderr}`);
    const result = collectFindings(join(scratch, prefix), {
      tolerateUnclassified: true,
    });
    return { rev: base, mergeBase, ...result };
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}

function changedReport(rustRoot, base) {
  const candidate = collectFindings(rustRoot);
  const merged = baseFindings(rustRoot, base);
  const before = new Set(merged.findings);
  const after = new Set(candidate.findings);
  const added = candidate.findings.filter((id) => !before.has(id));
  const resolved = merged.findings.filter((id) => !after.has(id));
  return {
    mode: "changed",
    ok: added.length === 0,
    base: {
      rev: merged.rev,
      mergeBase: merged.mergeBase,
      crates: merged.crates,
      skipped: merged.skipped,
      total: merged.findings.length,
      rules: ruleCounts(merged.findings),
      findings: merged.findings,
    },
    candidate: {
      crates: candidate.crates,
      total: candidate.findings.length,
      rules: ruleCounts(candidate.findings),
      findings: candidate.findings,
    },
    new: added,
    resolved,
  };
}

function allowlistReport(rustRoot) {
  const candidate = collectFindings(rustRoot);
  const allowlistPath = join(rustRoot, "scripts", "arch-allowlist.json");
  const allowed = new Set(
    JSON.parse(readFileSync(allowlistPath, "utf8")).violations,
  );
  const found = new Set(candidate.findings);
  const added = candidate.findings.filter((id) => !allowed.has(id));
  const stale = [...allowed].filter((id) => !found.has(id)).sort();
  return {
    mode: "allowlist",
    ok: added.length === 0 && stale.length === 0,
    candidate: {
      crates: candidate.crates,
      total: candidate.findings.length,
      rules: ruleCounts(candidate.findings),
      findings: candidate.findings,
    },
    new: added,
    stale,
  };
}

function printChanged(report) {
  const { base, candidate } = report;
  const lines = [
    `check-arch: merge base ${base.mergeBase.slice(0, 12)} (${base.rev}): ${base.total} finding(s)${base.total ? ` (${summary(base.rules)})` : ""}`,
    `check-arch: candidate: ${candidate.total} finding(s)${candidate.total ? ` (${summary(candidate.rules)})` : ""}`,
  ];
  for (const name of base.skipped)
    lines.push(
      `check-arch: merge base crate ${name} is not in LAYERS; skipped`,
    );
  for (const id of report.resolved) lines.push(`resolved: ${id}`);
  if (report.ok) {
    lines.push(
      `check-arch: ok (${candidate.crates} crates; no new finding relative to the merge base)`,
    );
    process.stdout.write(`${lines.join("\n")}\n`);
  } else {
    process.stdout.write(`${lines.join("\n")}\n`);
    process.stderr.write(
      `check-arch: ${report.new.length} new finding(s) relative to the merge base\n  ${report.new.map((id) => `violation: ${id}`).join("\n  ")}\n`,
    );
  }
}

function printAllowlist(report) {
  if (!report.ok) {
    const lines = [
      ...report.new.map((id) => `violation: ${id}`),
      ...report.stale.map((id) => `stale allowlist entry, remove it: ${id}`),
    ];
    process.stderr.write(
      `check-arch: ${lines.length} problem(s)\n  ${lines.join("\n  ")}\n`,
    );
    return;
  }
  process.stdout.write(
    `check-arch: ok (${report.candidate.crates} crates; ${summary(report.candidate.rules)})\n`,
  );
}

function main() {
  const options = parseArgs(process.argv.slice(2));
  if (options.update) {
    const allowlistPath = join(options.root, "scripts", "arch-allowlist.json");
    const { findings } = collectFindings(options.root);
    const comment =
      "Existing architecture violations (see docs/adr/0021). Only shrinks; remove entries as migration phases resolve them.";
    writeFileSync(
      allowlistPath,
      `${JSON.stringify({ comment, violations: findings }, null, 2)}\n`,
    );
    process.stdout.write(`check-arch: wrote ${findings.length} violations\n`);
    return 0;
  }
  const report =
    options.changed === undefined
      ? allowlistReport(options.root)
      : changedReport(options.root, options.changed);
  if (options.json)
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  else if (report.mode === "changed") printChanged(report);
  else printAllowlist(report);
  return report.ok ? 0 : 1;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  try {
    process.exitCode = main();
  } catch (error) {
    if (!(error instanceof CheckError)) throw error;
    process.stderr.write(`check-arch: ${error.message}\n`);
    process.exitCode = 2;
  }
}
