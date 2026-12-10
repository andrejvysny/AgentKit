// One harness run: the manifest of everything it created, the checks
// and their verdicts, the global-state snapshots and the cleanup.

import { randomBytes } from "node:crypto";
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import {
  NAME_PATTERN,
  Refused,
  TEMPLATE_PATTERN,
  templateRepo,
} from "./commands.mjs";
import { canonical, DryRun, Malformed, namesIn, parseJson } from "./json.mjs";
import { splitRef } from "./tar.mjs";

export const KINDS = ["sandboxes", "volumes", "templates", "tars", "rules"];
export const RUN_ID = /^[0-9a-f]{8}$/;
// The only resource the harness writes a rule for (SX-2).
export const RULE_RESOURCE = "**";

// Why `entry` may not appear under `kind` in the manifest of run `run`
// (undefined when it may). The guard trusts the manifest to say what
// the run owns, so a loaded manifest is held to the same rules as one
// the run wrote: no name another run or the user could own gets in.
export function entryProblem(kind, entry, run, sandboxes = []) {
  switch (kind) {
    case "sandboxes":
    case "volumes":
      return typeof entry === "string" &&
        NAME_PATTERN.test(entry) &&
        entry.startsWith(`aks-spike-${run}-`)
        ? undefined
        : `${JSON.stringify(entry)} is not a name of run ${run}`;
    case "tars":
      return typeof entry === "string" && isAbsolute(entry)
        ? undefined
        : `tar ${JSON.stringify(entry)} is not an absolute path`;
    case "templates":
      return entry &&
        typeof entry.repo === "string" &&
        typeof entry.ref === "string" &&
        TEMPLATE_PATTERN.test(entry.repo) &&
        templateRepo(entry.ref) === entry.repo
        ? undefined
        : `template ${JSON.stringify(entry)} lacks an aks-spike- repository matching its ref`;
    case "rules":
      return entry &&
        entry.resource === RULE_RESOURCE &&
        typeof entry.sandbox === "string" &&
        sandboxes.includes(entry.sandbox)
        ? undefined
        : `rule ${JSON.stringify(entry)} is not a ${RULE_RESOURCE} rule on a sandbox of this run`;
    default:
      return `unknown kind ${kind}`;
  }
}

// The record of every name the run may change, written to disk before
// the call that creates it, so `--cleanup-only` can finish a crashed run.
export class Manifest {
  constructor(out, { run, dryRun, host }) {
    this.path = join(out, "manifest.json");
    this.data = {
      run: run ?? randomBytes(4).toString("hex"),
      dryRun: !!dryRun,
      host,
      started: new Date().toISOString(),
    };
    for (const kind of KINDS) this.data[kind] = [];
    this.save();
  }

  static load(out) {
    const path = join(out, "manifest.json");
    if (!existsSync(path)) throw new Refused(`no manifest at ${path}`);
    let data;
    try {
      data = JSON.parse(readFileSync(path, "utf8"));
    } catch (error) {
      throw new Refused(`manifest ${path}: ${error.message}`);
    }
    if (typeof data?.run !== "string" || !RUN_ID.test(data.run)) {
      throw new Refused(`manifest ${path}: bad run id`);
    }
    for (const kind of KINDS) {
      if (!Array.isArray(data[kind])) {
        throw new Refused(`manifest ${path}: ${kind} is not a list`);
      }
      for (const entry of data[kind]) {
        const problem = entryProblem(kind, entry, data.run, data.sandboxes);
        if (problem) throw new Refused(`manifest ${path}: ${problem}`);
      }
    }
    const manifest = Object.create(Manifest.prototype);
    manifest.path = path;
    manifest.data = data;
    return manifest;
  }

  get run() {
    return this.data.run;
  }

  name(suffix, { maxLength = 63 } = {}) {
    const name = `aks-spike-${this.run}-${suffix}`;
    if (!NAME_PATTERN.test(name) || name.length > maxLength) {
      throw new Refused(`bad harness name ${name}`);
    }
    return name;
  }

  add(kind, entry) {
    const problem = entryProblem(kind, entry, this.run, this.data.sandboxes);
    if (problem) throw new Refused(problem);
    this.data[kind].push(entry);
    this.save();
  }

  owned(name) {
    return (
      this.data.sandboxes.includes(name) ||
      this.data.volumes.includes(name) ||
      this.data.tars.includes(name) ||
      this.data.templates.some((t) => t.repo === name)
    );
  }

  save() {
    const tmp = `${this.path}.tmp`;
    writeFileSync(tmp, `${JSON.stringify(this.data, null, 2)}\n`, {
      mode: 0o600,
    });
    renameSync(tmp, this.path);
  }
}

// Verdict of one sub-check. `not-run` and `needs-review` never count as
// a pass; a spike passes only when every required sub-check passed.
export const STATUSES = ["pass", "fail", "needs-review", "not-run"];

export class Spike {
  constructor(id, question) {
    this.id = id;
    this.question = question;
    this.checks = [];
  }

  verdict() {
    const required = this.checks.filter((c) => c.required);
    if (required.length === 0) return "not-run";
    if (required.some((c) => c.status === "fail")) return "fail";
    if (required.some((c) => c.status === "not-run")) return "incomplete";
    if (required.some((c) => c.status === "needs-review")) {
      return "needs-review";
    }
    return "pass";
  }
}

export class Run {
  constructor({ runner, manifest, options, print }) {
    this.runner = runner;
    this.manifest = manifest;
    this.options = options;
    this.print = print;
    this.spikes = [];
    this.notes = [];
    // Guard refusals inside checks; a dry run with any fails.
    this.refusals = [];
    // Tests shrink waits; the command line has no option for it.
    this.timeScale = 1;
  }

  // Waits `ms` (scaled; nothing in a dry run).
  wait(ms) {
    if (this.dryRun) return Promise.resolve();
    return new Promise((r) => setTimeout(r, Math.round(ms * this.timeScale)));
  }

  get dryRun() {
    return this.runner.dryRun;
  }

  spike(id, question) {
    const spike = new Spike(id, question);
    this.spikes.push(spike);
    this.print(`\n== ${id}: ${question}`);
    return spike;
  }

  // Runs one sub-check. `fn` returns { status, detail, data? }.
  // `unless()` may return an outcome that replaces running `fn`, for
  // checks that read a probe which did not complete.
  async check(spike, id, fn, { required = true, unless } = {}) {
    let outcome;
    try {
      outcome = unless?.() ?? (await fn());
    } catch (error) {
      if (error instanceof DryRun) {
        outcome = { status: "not-run", detail: "dry run" };
      } else if (error instanceof Malformed) {
        outcome = { status: "fail", detail: error.message };
      } else if (error instanceof Refused) {
        this.refusals.push(`${spike.id}/${id}: ${error.message}`);
        outcome = {
          status: "fail",
          detail: `refused by guard: ${error.message}`,
          refused: true,
        };
      } else {
        outcome = { status: "fail", detail: `error: ${error.stack ?? error}` };
      }
    }
    // A guard refusal shows in a dry run too: it would fail live.
    if (this.dryRun && !outcome.refused) {
      outcome = { status: "not-run", detail: "dry run" };
    }
    if (!STATUSES.includes(outcome.status)) {
      outcome = { status: "fail", detail: `bad status ${outcome.status}` };
    }
    const entry = { id, required, ...outcome };
    spike.checks.push(entry);
    this.print(`   [${entry.status}] ${id}: ${oneLine(entry.detail)}`);
    return entry;
  }

  sbx(argv, options) {
    return this.runner.sbx(argv, options);
  }

  async json(argv, what = argv.join(" ")) {
    return parseJson(await this.sbx(argv), what);
  }

  async listNames(argv) {
    return namesIn(await this.json(argv), argv.join(" "));
  }

  // Everything per-user that ADR 0052 4.4 says the adapter never
  // changes, plus the user's other sandboxes, volumes and templates.
  // Harness names are dropped so the before/after diff shows only
  // changes to what was there before.
  async snapshotGlobal() {
    const ours = (n) => n.startsWith(`aks-spike-${this.manifest.run}-`);
    const reads = {
      policy: ["policy", "ls", "--json"],
      settings: ["settings", "ls", "--json", "--no-trunc"],
      secretsGlobal: ["secret", "ls", "--json", "--global"],
      sandboxes: ["ls", "--json"],
      volumes: ["volume", "ls", "--json"],
      templates: ["template", "ls", "--json"],
    };
    const snapshot = {};
    for (const [key, argv] of Object.entries(reads)) {
      const result = await this.sbx(argv, { label: `snapshot-${key}` });
      if (result.dryRun) {
        snapshot[key] = "dry-run";
        continue;
      }
      if (result.code !== 0) {
        snapshot[key] = `exit ${result.code}: ${result.stderr.trim()}`;
        continue;
      }
      try {
        let value = JSON.parse(result.stdout);
        if (["sandboxes", "volumes", "templates"].includes(key)) {
          value = namesIn(value, key)
            .filter((n) => !ours(n) && !this.isOurTemplate(n))
            .sort();
        }
        snapshot[key] = canonical(value);
      } catch (error) {
        snapshot[key] = `unparsed: ${error.message}: ${result.stdout}`;
      }
    }
    return snapshot;
  }

  isOurTemplate(name) {
    return this.manifest.data.templates.some(
      (t) => name === t.repo || name.startsWith(`${t.repo}:`) || name === t.ref,
    );
  }

  note(text) {
    this.notes.push(text);
    this.print(`   note: ${text}`);
  }
}

// Diffs two snapshots; any difference fails the run (C-26 style).
export function diffSnapshots(before, after) {
  const keys = new Set([...Object.keys(before), ...Object.keys(after)]);
  return [...keys]
    .filter((k) => before[k] !== after[k])
    .map((k) => ({ key: k, before: before[k], after: after[k] }));
}

// Removes everything the manifest lists, in reverse dependency order,
// then checks that none of it is still listed. Returns the leftovers.
export async function cleanup(runner, manifest, print) {
  runner.killAll();
  const data = manifest.data;
  const step = async (argv) => {
    try {
      const r = await runner.sbx(argv, { timeoutMs: 180_000, cleanup: true });
      if (!r.dryRun && r.code !== 0) {
        print(`   cleanup: ${argv.join(" ")} -> exit ${r.code}`);
      }
    } catch (error) {
      print(`   cleanup: ${argv.join(" ")} -> ${error.message}`);
    }
  };
  for (const rule of data.rules) {
    await step([
      "policy",
      "rm",
      "network",
      "--sandbox",
      rule.sandbox,
      "--resource",
      rule.resource,
      "-f",
    ]);
  }
  for (const name of data.sandboxes) await step(["stop", name]);
  for (const name of data.sandboxes) await step(["rm", "-f", name]);
  for (const name of data.volumes) await step(["volume", "rm", name]);
  for (const t of data.templates) await step(["template", "rm", t.ref]);
  if (runner.dryRun) return [];
  const leftovers = [];
  const listed = async (argv) => {
    const r = await runner.sbx(argv, { cleanup: true });
    if (r.code !== 0) return null;
    try {
      return namesIn(JSON.parse(r.stdout), argv.join(" "));
    } catch {
      return null;
    }
  };
  if (data.sandboxes.length) {
    const sandboxes = await listed(["ls", "--json"]);
    if (sandboxes === null) leftovers.push("sandboxes: ls --json unreadable");
    else {
      leftovers.push(...data.sandboxes.filter((n) => sandboxes.includes(n)));
    }
  }
  if (data.volumes.length) {
    const volumes = await listed(["volume", "ls", "--json"]);
    if (volumes === null) leftovers.push("volumes: volume ls unreadable");
    else leftovers.push(...data.volumes.filter((n) => volumes.includes(n)));
  }
  if (data.templates.length) {
    const templates = await listed(["template", "ls", "--json"]);
    if (templates === null) leftovers.push("templates: template ls unreadable");
    else {
      for (const t of data.templates) {
        if (templates.some((n) => n === t.ref || splitRef(n).repo === t.repo)) {
          leftovers.push(t.ref);
        }
      }
    }
  }
  return leftovers;
}

export function oneLine(text) {
  const s = String(text ?? "").replace(/\s+/g, " ");
  return s.length > 300 ? `${s.slice(0, 297)}...` : s;
}
