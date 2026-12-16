// Sandbox helpers shared by the spikes. Every name goes into the
// manifest before the call that creates it.

import { findKeys, findStrings, namesIn, parseJson } from "./json.mjs";
import { newProcesses, processes } from "./host.mjs";

// What ADR 0052 4.3 "Create" asks for: mountless (no PATH), skills off,
// no MCP servers, fixed CPU and memory. `--static-mcp none` and
// `--skills off` are documented on the create page; if the installed
// version refuses one, SX-6 records it and every create fails loudly.
export const CREATE_FLAGS = [
  "--skills",
  "off",
  "--static-mcp",
  "none",
  "--cpus",
  "1",
  "-m",
  "1g",
  "--no-progress",
];

export async function createSandbox(run, suffix, options = {}) {
  const name = run.manifest.name(suffix);
  run.manifest.add("sandboxes", name);
  const argv = ["create", ...CREATE_FLAGS, "--name", name];
  if (options.template) argv.push("-t", options.template, "--pull", "never");
  argv.push(...(options.extra ?? []));
  if (options.agent !== null) argv.push(options.agent ?? run.options.agent);
  const result = await run.sbx(argv, {
    timeoutMs: 600_000,
    label: `create-${suffix}`,
  });
  return { name, result, ok: result.dryRun || result.code === 0 };
}

export function execArgv(name, command, { user = "1000" } = {}) {
  return ["exec", "-i", "-u", user, "--no-progress", name, ...command];
}

// Runs a probe script in the guest on stdin.
export function execProbe(run, name, script, options = {}) {
  return run.sbx(execArgv(name, ["bash", "-s"], options), {
    stdin: script,
    timeoutMs: options.timeoutMs ?? 300_000,
    label: options.label,
  });
}

export function execCommand(run, name, command, options = {}) {
  return run.sbx(execArgv(name, command, options), {
    stdin: options.stdin,
    timeoutMs: options.timeoutMs ?? 120_000,
    label: options.label,
    maxBytes: options.maxBytes,
  });
}

export async function removeSandbox(run, name) {
  const stop = await run.sbx(["stop", name], { timeoutMs: 180_000 });
  const rm = await run.sbx(["rm", "-f", name], { timeoutMs: 180_000 });
  return { stop, rm };
}

// In a dry run there is no list; null keeps the flow going so every
// command is still printed (all verdicts are then not-run).
export async function listed(run, name) {
  if (run.dryRun) return null;
  const names = namesIn(await run.json(["ls", "--json"]), "ls --json");
  return names.includes(name);
}

export async function inspect(run, name) {
  return parseJson(
    await run.sbx(["inspect", name, "--json"]),
    `inspect ${name}`,
  );
}

// Strings in an inspect reply that could identify the sandbox to host
// tools: the name and anything under an `id`-like key.
export function identifiers(name, inspected) {
  const ids = findKeys(inspected ?? {}, /^(id|ID|Id|sandboxId|vmId|uuid)$/)
    .map(([, v]) => v)
    .filter((v) => typeof v === "string" && v.length >= 6);
  return [name, ...new Set(ids)];
}

// Starts a sandbox (an exec of `true`) and returns the host processes
// that appeared meanwhile, and those whose argv names the sandbox.
export async function startAndTie(run, name, before) {
  const started = await execCommand(run, name, ["true"], {
    label: `start-${name}`,
  });
  const after = await processes(run, `ps-after-${name}`);
  const fresh = newProcesses(before, after);
  let ids = [name];
  try {
    ids = identifiers(name, await inspect(run, name));
  } catch {
    // inspect failures are reported by the SX-6 schema check
  }
  const tied = after.filter((p) => ids.some((id) => p.args.includes(id)));
  return { started, fresh, tied, ids };
}

// Polls the host until none of `pids` is alive and no process argv names
// any of `ids`, or `timeoutMs` passes. Returns what is still there.
export async function waitGone(run, pids, ids, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs * run.timeScale;
  let remaining = [];
  do {
    const now = await processes(run, "ps-gone");
    remaining = now.filter(
      (p) => pids.includes(p.pid) || ids.some((id) => p.args.includes(id)),
    );
    if (remaining.length === 0 || run.dryRun) return [];
    await run.wait(2_000);
  } while (Date.now() < deadline);
  return remaining;
}

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export function digestsIn(value) {
  return [...new Set(findStrings(value, /sha256:[0-9a-f]{64}/))].flatMap(
    (s) => s.match(/sha256:[0-9a-f]{64}/g) ?? [],
  );
}

// The user's sandboxes that the harness did not create.
export async function foreignSandboxes(run) {
  if (run.dryRun) return [];
  const names = namesIn(await run.json(["ls", "--json"]), "ls --json");
  return names.filter((n) => !run.manifest.data.sandboxes.includes(n));
}
