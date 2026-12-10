// Spawns `sbx` (and a few read-only host tools) the way ADR 0052 4.2
// step 7 requires of the adapter: absolute path, cleared environment,
// `--no-input`, bounded output, no shell. Every call is guarded
// (commands.mjs), logged to <out>/commands.jsonl with its raw output in
// <out>/raw/, or only printed in a dry run.

import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { guard, Refused } from "./commands.mjs";

const SYSTEM_PATH = "/usr/bin:/bin:/usr/sbin:/sbin";
export const DEFAULT_MAX_BYTES = 4 * 1024 * 1024;

export function quote(arg) {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(arg)
    ? arg
    : `'${arg.replaceAll("'", "'\\''")}'`;
}

// The fixed environment every sbx call gets. Nothing the operator's
// shell exported reaches sbx, except XDG_RUNTIME_DIR on Linux, where a
// per-user daemon socket may live (SX-6 records whether sbx works
// without it; see `minimalEnv`).
export function sbxEnv(bin, source = process.env) {
  const env = {
    HOME: source.HOME ?? homedir(),
    PATH: `${dirname(bin)}:${SYSTEM_PATH}`,
    LANG: "C.UTF-8",
  };
  for (const key of ["USER", "LOGNAME"]) {
    if (source[key]) env[key] = source[key];
  }
  if (process.platform === "linux" && source.XDG_RUNTIME_DIR) {
    env.XDG_RUNTIME_DIR = source.XDG_RUNTIME_DIR;
  }
  return env;
}

// What ADR 0052 4.2 step 7 names: HOME and a fixed system PATH only.
export function minimalEnv(source = process.env) {
  return { HOME: source.HOME ?? homedir(), PATH: SYSTEM_PATH };
}

export class Runner {
  constructor({ bin, dryRun, out, owned, allowDaemon, print, env }) {
    this.bin = bin;
    this.dryRun = dryRun;
    this.out = out;
    this.owned = owned;
    this.allowDaemon = allowDaemon;
    this.print = print ?? ((line) => process.stdout.write(`${line}\n`));
    this.env = env ?? sbxEnv(bin);
    this.seq = 0;
    this.children = new Set();
    mkdirSync(join(out, "raw"), { recursive: true, mode: 0o700 });
    // sbx runs in an empty private directory, so nothing that defaults
    // to the working directory (a workspace PATH) can reach the
    // repository the harness was started from.
    this.cwd = join(out, "cwd");
    mkdirSync(this.cwd, { recursive: true, mode: 0o700 });
  }

  // After a signal only cleanup calls run.
  argvFor(argv, options = {}) {
    if (this.aborted && !options.cleanup) throw new Refused("run aborted");
    guard(argv, this.owned, { daemon: this.allowDaemon });
    return ["--no-input", ...argv];
  }

  // Runs sbx to completion. `stdin` is a Buffer or string, or omitted
  // (stdin is then closed at once).
  async sbx(argv, options = {}) {
    const full = this.argvFor(argv, options);
    return this.#run(this.bin, full, { ...options, kind: "sbx" });
  }

  // Starts sbx and hands back the child, for the SX-7 checks that kill
  // the CLI or close its stdin. The child is tracked so cleanup kills it.
  start(argv, options = {}) {
    const full = this.argvFor(argv, options);
    const label = this.#label(full, options.label);
    this.print(`+ ${quote(this.bin)} ${full.map(quote).join(" ")} &`);
    if (this.dryRun) return { dryRun: true, label };
    const child = spawn(this.bin, full, {
      env: options.env ?? this.env,
      cwd: this.cwd,
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.children.add(child);
    // A child that dies before a write must not crash the run (EPIPE).
    child.stdin.on("error", () => {});
    const done = collect(child, options.maxBytes ?? DEFAULT_MAX_BYTES).then(
      (result) => {
        this.children.delete(child);
        this.#record(label, full, result, options.stdinNote);
        return result;
      },
    );
    return { child, done, label };
  }

  // Read-only host tools (ps, sw_vers, ...), logged like sbx calls.
  async host(cmd, args, options = {}) {
    return this.#run(cmd, args, { ...options, kind: "host" });
  }

  async #run(cmd, args, options) {
    const label = this.#label(args, options.label);
    const shown = options.kind === "sbx" ? this.bin : cmd;
    this.print(`+ ${quote(shown)} ${args.map(quote).join(" ")}`);
    if (this.dryRun) {
      return { dryRun: true, code: 0, stdout: "", stderr: "", label };
    }
    const child = spawn(cmd, args, {
      env: options.env ?? (options.kind === "sbx" ? this.env : process.env),
      cwd: this.cwd,
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.children.add(child);
    const timer = setTimeout(() => {
      child.timedOut = true;
      child.kill("SIGKILL");
    }, options.timeoutMs ?? 120_000);
    const pending = collect(child, options.maxBytes ?? DEFAULT_MAX_BYTES);
    child.stdin.on("error", () => {});
    if (options.stdin !== undefined) child.stdin.end(options.stdin);
    else child.stdin.end();
    const result = await pending;
    clearTimeout(timer);
    this.children.delete(child);
    result.timedOut = !!child.timedOut;
    result.label = label;
    const stdinNote =
      options.stdin === undefined
        ? undefined
        : {
            bytes: Buffer.byteLength(options.stdin),
            sha256: createHash("sha256").update(options.stdin).digest("hex"),
          };
    this.#record(label, args, result, stdinNote);
    return result;
  }

  #label(args, label) {
    this.seq += 1;
    const verb = (label ?? args.filter((a) => !a.startsWith("-")).join("-"))
      .replace(/[^A-Za-z0-9_-]+/g, "_")
      .slice(0, 48);
    return `${String(this.seq).padStart(4, "0")}-${verb}`;
  }

  #record(label, argv, result, stdinNote) {
    const raw = join(this.out, "raw");
    const mode = { mode: 0o600 };
    writeFileSync(join(raw, `${label}.stdout`), result.stdoutBytes ?? "", mode);
    writeFileSync(join(raw, `${label}.stderr`), result.stderr ?? "", mode);
    appendFileSync(
      join(this.out, "commands.jsonl"),
      `${JSON.stringify({
        label,
        argv,
        code: result.code,
        signal: result.signal,
        overflow: result.overflow,
        timedOut: result.timedOut,
        ms: result.ms,
        stdoutBytes: result.stdoutBytes?.length ?? 0,
        stdin: stdinNote,
      })}\n`,
      mode,
    );
  }

  killAll() {
    for (const child of this.children) child.kill("SIGKILL");
  }
}

// Collects a child's output up to `maxBytes` per stream; past it the
// child is killed and `overflow` is set (the call then fails).
export function collect(child, maxBytes) {
  const started = Date.now();
  return new Promise((resolve) => {
    const out = [];
    const err = [];
    let outLen = 0;
    let errLen = 0;
    let overflow = false;
    child.stdout.on("data", (chunk) => {
      outLen += chunk.length;
      if (outLen > maxBytes) {
        overflow = true;
        child.kill("SIGKILL");
      } else out.push(chunk);
    });
    child.stderr.on("data", (chunk) => {
      errLen += chunk.length;
      if (errLen > maxBytes) {
        overflow = true;
        child.kill("SIGKILL");
      } else err.push(chunk);
    });
    child.on("error", (error) => {
      resolve({
        code: null,
        signal: null,
        stdout: "",
        stdoutBytes: Buffer.alloc(0),
        stderr: String(error.message),
        overflow,
        ms: Date.now() - started,
      });
    });
    child.on("close", (code, signal) => {
      const stdoutBytes = Buffer.concat(out);
      resolve({
        code,
        signal,
        stdout: stdoutBytes.toString("utf8"),
        stdoutBytes,
        stderr: Buffer.concat(err).toString("utf8"),
        overflow,
        ms: Date.now() - started,
      });
    });
  });
}
