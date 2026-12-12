#!/usr/bin/env node
// Consumer note per snapshot (AK-G.4). For a commit range that a consumer
// (OneMind) vendors, print a markdown note with:
//   - the public-API diff per crate, taken from the committed baselines in
//     rust/api/<package>.txt (written by rust/scripts/public-api.mjs --update),
//   - the ADRs the range adds (and the ones it amends),
//   - the wire-contract files the range changes: the Rust DTOs, the schema
//     bundle and the TypeBox mirror in packages/contracts.
//
// It compares the files committed at the two ends of the range. It never runs
// `cargo public-api`, so it needs no nightly toolchain, and it reports only
// what the baselines record: a crate whose source changed while its baseline
// did not is listed separately, because the note cannot tell whether its API
// is unchanged or its baseline is stale.
//
// Usage:
//   node scripts/snapshot-note.mjs <from>..<to>
//   node scripts/snapshot-note.mjs <from> <to>
//   node scripts/snapshot-note.mjs <from>          # to = HEAD
//   options: --max-lines <n>  API lines shown per crate (default 60, 0 = all)
//            --json           machine-readable output instead of markdown
//            --repo <dir>     another checkout (tests use it)
//
// Exit codes: 0 note printed, 2 usage or git errors.
import { spawnSync } from "node:child_process";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

export const API_DIR = "rust/api";
export const ADR_DIR = "docs/adr";
export const WIRE_PATHS = [
  "rust/crates/contracts/src/dto",
  "rust/crates/contracts/src/schema_bundle.json",
  "packages/contracts",
];

class UsageError extends Error {}

export function parseArgs(argv) {
  const opts = { from: undefined, to: undefined, maxLines: 60, json: false };
  const positional = [];
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--json") opts.json = true;
    else if (arg === "--max-lines") {
      const n = Number(argv[++i]);
      if (!Number.isInteger(n) || n < 0) {
        throw new UsageError("--max-lines needs a non-negative integer");
      }
      opts.maxLines = n;
    } else if (arg === "--repo") {
      opts.repo = argv[++i];
      if (!opts.repo) throw new UsageError("--repo needs a directory");
    } else if (arg === "-h" || arg === "--help") opts.help = true;
    else if (arg.startsWith("-")) throw new UsageError(`unknown flag ${arg}`);
    else positional.push(arg);
  }
  if (opts.help) return opts;
  if (positional.length === 1 && positional[0].includes("..")) {
    if (positional[0].includes("...")) {
      throw new UsageError(
        "use <from>..<to>; the three-dot form is not supported",
      );
    }
    const [from, to] = positional[0].split("..");
    opts.from = from;
    opts.to = to || "HEAD";
  } else if (positional.length === 1 || positional.length === 2) {
    opts.from = positional[0];
    opts.to = positional[1] ?? "HEAD";
  } else {
    throw new UsageError("expected a range <from>..<to>");
  }
  if (!opts.from) throw new UsageError("the range has no <from>");
  return opts;
}

function git(repo, args, { allowFail = false } = {}) {
  const result = spawnSync("git", args, {
    cwd: repo,
    encoding: "utf8",
    maxBuffer: 256 * 1024 * 1024,
  });
  if (result.status !== 0) {
    if (allowFail) return undefined;
    throw new Error(
      `git ${args.join(" ")} failed: ${(result.stderr || String(result.error ?? "")).trim()}`,
    );
  }
  return result.stdout;
}

function resolveCommit(repo, rev) {
  const sha = git(
    repo,
    ["rev-parse", "--verify", "--quiet", `${rev}^{commit}`],
    {
      allowFail: true,
    },
  );
  if (!sha) throw new UsageError(`unknown revision ${rev}`);
  return sha.trim();
}

// `git diff --name-status` between the two ends, rename detection off so an
// add/delete pair stays visible as such.
function changedFiles(repo, from, to, paths) {
  const out = git(repo, [
    "diff",
    "--name-status",
    "--no-renames",
    from,
    to,
    "--",
    ...paths,
  ]);
  return out
    .split("\n")
    .filter(Boolean)
    .map((line) => {
      const [status, path] = line.split("\t");
      return { status: status[0], path };
    });
}

function fileAt(repo, rev, path) {
  return git(repo, ["show", `${rev}:${path}`], { allowFail: true }) ?? "";
}

// A line of a baseline is one API item. Lines are compared as a multiset, so
// a repeated line (two impls rendering the same `pub type Error = ...`) is
// counted the way `git diff` counts it.
export function itemDiff(before, after) {
  const lines = (text) => text.split("\n").filter((l) => l.trim() !== "");
  const count = (list) => {
    const m = new Map();
    for (const l of list) m.set(l, (m.get(l) ?? 0) + 1);
    return m;
  };
  const was = count(lines(before));
  const now = count(lines(after));
  const surplus = (a, b) => {
    const out = [];
    for (const [line, n] of a) {
      for (let i = b.get(line) ?? 0; i < n; i += 1) out.push(line);
    }
    return out;
  };
  return { removed: surplus(was, now), added: surplus(now, was) };
}

function adrTitle(text, path) {
  const heading = text.split("\n").find((l) => l.startsWith("# "));
  const line = text.split("\n").find((l) => /^Status:/i.test(l));
  // "Status: accepted (2026-11-30). ..." -> "accepted, 2026-11-30"
  const m = line?.match(
    /^Status:\s*([A-Za-z-]+)(?:\s*\((\d{4}-\d{2}-\d{2}))?/i,
  );
  return {
    title: heading ? heading.slice(2).trim() : path.split("/").pop(),
    status: m
      ? [m[1].toLowerCase(), m[2]].filter(Boolean).join(", ")
      : undefined,
  };
}

// Source files under rust/crates/<dir>/ map to a package by the baseline name
// convention; the crate's own Cargo.toml decides the package name.
function packageOfCrateDir(repo, rev, dir) {
  const toml = fileAt(repo, rev, `rust/crates/${dir}/Cargo.toml`);
  const match = toml.match(/^\s*name\s*=\s*"([^"]+)"/m);
  return match ? match[1] : `agentkit-${dir}`;
}

export function buildNote({ repo = ROOT, from, to = "HEAD" }) {
  const fromSha = resolveCommit(repo, from);
  const toSha = resolveCommit(repo, to);
  const commits = Number(
    git(repo, ["rev-list", "--count", `${fromSha}..${toSha}`]).trim(),
  );
  const subject = (sha) => git(repo, ["log", "-1", "--format=%s", sha]).trim();

  const crates = changedFiles(repo, fromSha, toSha, [API_DIR])
    .filter((f) => f.path.endsWith(".txt"))
    .map((f) => {
      const name = f.path.slice(API_DIR.length + 1, -".txt".length);
      const before = f.status === "A" ? "" : fileAt(repo, fromSha, f.path);
      const after = f.status === "D" ? "" : fileAt(repo, toSha, f.path);
      const kind =
        f.status === "A"
          ? "new crate"
          : f.status === "D"
            ? "removed crate"
            : "changed";
      return { name, kind, ...itemDiff(before, after) };
    })
    .sort((a, b) => a.name.localeCompare(b.name));

  const withBaselineChange = new Set(crates.map((c) => c.name));
  const sourceDirs = new Set(
    changedFiles(repo, fromSha, toSha, ["rust/crates"])
      .map((f) => f.path.split("/"))
      .filter((parts) => parts.length > 3 && parts[3] === "src")
      .map((parts) => parts[2]),
  );
  const baselineNames = new Set(
    git(repo, ["ls-tree", "--name-only", `${toSha}:${API_DIR}`], {
      allowFail: true,
    })
      ?.split("\n")
      .filter((n) => n.endsWith(".txt"))
      .map((n) => n.slice(0, -".txt".length)) ?? [],
  );
  const sourceOnly = [...sourceDirs]
    .map((dir) => packageOfCrateDir(repo, toSha, dir))
    .filter((name) => baselineNames.has(name) && !withBaselineChange.has(name))
    .sort();

  const adrFiles = changedFiles(repo, fromSha, toSha, [ADR_DIR]).filter((f) =>
    /\/\d{4}-[^/]+\.md$/.test(f.path),
  );
  const adr = (f) => ({
    path: f.path,
    ...adrTitle(
      fileAt(repo, f.status === "D" ? fromSha : toSha, f.path),
      f.path,
    ),
  });
  const adrsAdded = adrFiles.filter((f) => f.status === "A").map(adr);
  const adrsChanged = adrFiles.filter((f) => f.status === "M").map(adr);
  const adrsRemoved = adrFiles.filter((f) => f.status === "D").map(adr);

  const wire = changedFiles(repo, fromSha, toSha, WIRE_PATHS);

  return {
    from: { rev: from, sha: fromSha, subject: subject(fromSha) },
    to: { rev: to, sha: toSha, subject: subject(toSha) },
    commits,
    crates,
    sourceOnly,
    adrsAdded,
    adrsChanged,
    adrsRemoved,
    wire,
  };
}

const STATUS = { A: "added", M: "modified", D: "deleted", T: "type changed" };

function fence(lines, maxLines) {
  const shown = maxLines === 0 ? lines : lines.slice(0, maxLines);
  const out = ["```diff", ...shown, "```"];
  if (shown.length < lines.length) {
    out.push(
      `(${lines.length - shown.length} more lines; run with --max-lines 0)`,
    );
  }
  return out;
}

export function renderMarkdown(note, { maxLines = 60 } = {}) {
  const short = (s) => s.slice(0, 12);
  const out = [];
  out.push(
    `# AgentKit snapshot note: ${short(note.from.sha)}..${short(note.to.sha)}`,
  );
  out.push("");
  out.push(
    `- From: \`${short(note.from.sha)}\` (${note.from.rev}) ${note.from.subject}`,
  );
  out.push(
    `- To: \`${short(note.to.sha)}\` (${note.to.rev}) ${note.to.subject}`,
  );
  out.push(`- Commits in range: ${note.commits}`);
  out.push("");

  out.push("## Rust public API (rust/api baselines)");
  out.push("");
  if (note.crates.length === 0) {
    out.push("No committed public-API baseline changed in this range.");
  } else {
    out.push("| Crate | Change | Added items | Removed items |");
    out.push("|---|---|---:|---:|");
    for (const c of note.crates) {
      out.push(
        `| \`${c.name}\` | ${c.kind} | ${c.added.length} | ${c.removed.length} |`,
      );
    }
    const breaking = note.crates.filter((c) => c.removed.length > 0);
    out.push("");
    out.push(
      breaking.length === 0
        ? "No baseline item was removed or changed: the range only adds API."
        : `Removed or changed items (a changed signature shows as a removal plus an addition) in: ${breaking
            .map((c) => `\`${c.name}\``)
            .join(", ")}.`,
    );
    for (const c of note.crates) {
      out.push("");
      out.push(`### ${c.name} (${c.kind})`);
      out.push("");
      const lines = [
        ...c.removed.map((l) => `- ${l}`),
        ...c.added.map((l) => `+ ${l}`),
      ];
      out.push(...fence(lines, maxLines));
    }
  }
  out.push("");
  if (note.sourceOnly.length > 0) {
    out.push(
      `Source changed but the baseline did not (API unchanged, or baseline not refreshed; \`bun run check:rust-api\` decides): ${note.sourceOnly
        .map((n) => `\`${n}\``)
        .join(", ")}.`,
    );
    out.push("");
  }

  out.push("## ADRs");
  out.push("");
  const adrLine = (a) =>
    `- \`${a.path}\`: ${a.title}${a.status ? ` (Status: ${a.status})` : ""}`;
  if (
    note.adrsAdded.length +
      note.adrsChanged.length +
      note.adrsRemoved.length ===
    0
  ) {
    out.push("No ADR added or changed.");
  }
  if (note.adrsAdded.length > 0) {
    out.push("Added:", "", ...note.adrsAdded.map(adrLine), "");
  }
  if (note.adrsChanged.length > 0) {
    out.push("Amended:", "", ...note.adrsChanged.map(adrLine), "");
  }
  if (note.adrsRemoved.length > 0) {
    out.push("Removed:", "", ...note.adrsRemoved.map(adrLine), "");
  }
  if (out[out.length - 1] !== "") out.push("");

  out.push("## Wire contracts");
  out.push("");
  if (note.wire.length === 0) {
    out.push(
      "No wire-contract file changed (contracts DTOs, schema_bundle.json, packages/contracts).",
    );
  } else {
    for (const f of note.wire) {
      out.push(`- ${STATUS[f.status] ?? f.status}: \`${f.path}\``);
    }
  }
  out.push("");
  return out.join("\n");
}

function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(`snapshot-note: ${err.message}`);
    process.exit(2);
  }
  if (opts.help) {
    console.log(
      "usage: node scripts/snapshot-note.mjs <from>..<to> [--max-lines n] [--json]",
    );
    return;
  }
  try {
    const note = buildNote({
      repo: opts.repo ? resolve(opts.repo) : ROOT,
      ...opts,
    });
    process.stdout.write(
      opts.json
        ? `${JSON.stringify(note, null, 2)}\n`
        : renderMarkdown(note, opts),
    );
  } catch (err) {
    console.error(`snapshot-note: ${err.message}`);
    process.exit(2);
  }
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  main();
}
