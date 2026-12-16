#!/usr/bin/env node
// Docker Sandboxes spike harness: ADR 0052 section 4.8, SX-1 to SX-7.
// See README.md in this directory before running it.

import { spawnSync } from "node:child_process";
import { accessSync, constants } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { randomBytes } from "node:crypto";
import { AGENT, Refused } from "./lib/commands.mjs";
import { hostFacts, hostProblems } from "./lib/host.mjs";
import {
  clientVersion,
  compareVersions,
  namesIn,
  parseJson,
} from "./lib/json.mjs";
import { checkPrivateDir, inside, preparePrivateDir } from "./lib/outdir.mjs";
import { writeReport } from "./lib/report.mjs";
import { cleanup, diffSnapshots, Manifest, Run } from "./lib/run.mjs";
import { Runner } from "./lib/runner.mjs";
import { signInState } from "./lib/signin.mjs";
import { inspectTar, loadTemplate } from "./lib/template.mjs";
import { sx1 } from "./spikes/sx1.mjs";
import { sx2 } from "./spikes/sx2.mjs";
import { sx3 } from "./spikes/sx3.mjs";
import { sx4 } from "./spikes/sx4.mjs";
import { sx5 } from "./spikes/sx5.mjs";
import { sx6 } from "./spikes/sx6.mjs";
import { sx7 } from "./spikes/sx7.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO = resolve(HERE, "..", "..", "..");
// ADR 0052 4.2 step 2: the lowest version the probe accepts.
export const MIN_VERSION = "0.56.0";
// CLI facts first, then storage, network, guest and channel. SX-5 is
// last because its replacement row loads another image under the
// template's tag, which would change what later spikes run.
export const ORDER = { sx6, sx1, sx2, sx3, sx4, sx7, sx5 };

export const EXIT = { ok: 0, findings: 1, refused: 2, unclean: 3 };

const USAGE = `Usage: node scripts/spikes/sbx/sbx-spikes.mjs --sbx /abs/path/to/sbx [options]

  --sbx PATH               absolute path of the sbx binary (no PATH lookup)
  --out DIR                raw logs and report (default: $TMPDIR/agentkit-sbx-spikes/<run>;
                           must be outside the repository)
  --only LIST              spikes to run, e.g. sx1,sx7 (default: all)
  --agent NAME             built-in agent for plain sandboxes (default: shell)
  --template-tar PATH      the derived image tar (ADR 0052 4.3), tagged aks-spike-*
  --template-tar-alt PATH  a different image under the same tag (SX-5 replacement)
  --exit-template-tar PATH an image whose entrypoint exits (SX-7), tagged aks-spike-*
  --exit-wait-seconds N    how long SX-7 waits for that sandbox to stop (default 60)
  --allow-daemon-restart   allow sbx daemon restart/start and killing the daemon
                           (affects every sandbox of this user; refused if any exist)
  --log-dir DIR            an extra host directory to search for the stdin canary
  --expect-signed-out      run only the SX-6 expired-token row, with a revoked token
  --cleanup-only DIR       remove what the manifest in DIR lists, then exit
  --dry-run                print every command; run nothing
  -h, --help`;

export function parseOptions(argv) {
  const { values } = parseArgs({
    args: argv,
    options: {
      sbx: { type: "string" },
      out: { type: "string" },
      only: { type: "string" },
      agent: { type: "string", default: "shell" },
      "template-tar": { type: "string" },
      "template-tar-alt": { type: "string" },
      "exit-template-tar": { type: "string" },
      "exit-wait-seconds": { type: "string", default: "60" },
      "allow-daemon-restart": { type: "boolean", default: false },
      "log-dir": { type: "string", multiple: true, default: [] },
      "expect-signed-out": { type: "boolean", default: false },
      "cleanup-only": { type: "string" },
      "dry-run": { type: "boolean", default: false },
      help: { type: "boolean", short: "h", default: false },
    },
    strict: true,
  });
  const only = values.only
    ? values.only.split(",").map((s) => s.trim().toLowerCase())
    : Object.keys(ORDER);
  for (const id of only) {
    if (!(id in ORDER)) throw new Refused(`--only: unknown spike ${id}`);
  }
  if (!AGENT.test(values.agent)) {
    throw new Refused(`--agent: bad name ${values.agent}`);
  }
  const wait = Number(values["exit-wait-seconds"]);
  if (!Number.isInteger(wait) || wait < 5 || wait > 3600) {
    throw new Refused("--exit-wait-seconds must be 5..3600");
  }
  return {
    sbx: values.sbx,
    out: values.out,
    only: values["expect-signed-out"] ? ["sx6"] : only,
    agent: values.agent,
    templateTar: values["template-tar"],
    templateTarAlt: values["template-tar-alt"],
    exitTemplateTar: values["exit-template-tar"],
    exitWaitMs: wait * 1000,
    allowDaemonRestart: values["allow-daemon-restart"],
    logDirs: values["log-dir"],
    expectSignedOut: values["expect-signed-out"],
    cleanupOnly: values["cleanup-only"],
    dryRun: values["dry-run"],
    help: values.help,
  };
}

function insideRepo(dir) {
  return inside(REPO, dir);
}

function checkBin(options) {
  if (options.dryRun && !options.sbx) return "/usr/local/bin/sbx";
  if (!options.sbx || !isAbsolute(options.sbx)) {
    throw new Refused("--sbx must be the absolute path of the sbx binary");
  }
  if (!options.dryRun) {
    try {
      accessSync(options.sbx, constants.X_OK);
    } catch {
      throw new Refused(`sbx is not installed at ${options.sbx}`);
    }
  }
  return options.sbx;
}

// ADR 0052 4.2: version range floor, signed in, and a readable list.
// Refuses unless every answer is unambiguous. Returns the version.
async function preflight(run) {
  const version = await run.sbx(["version", "--json"], {
    label: "preflight-version",
  });
  const diagnose = await run.sbx(["diagnose", "--json"], {
    label: "preflight-diagnose",
  });
  const ls = await run.sbx(["ls", "--json"], { label: "preflight-ls" });
  if (run.dryRun) return null;
  let v;
  try {
    v = clientVersion(parseJson(version, "sbx version --json"));
  } catch (error) {
    throw new Refused(`cannot read the sbx version: ${error.message}`);
  }
  if (compareVersions(v, MIN_VERSION) < 0) {
    throw new Refused(`sbx ${v} is below ${MIN_VERSION} (ADR 0052 4.2)`);
  }
  let state;
  try {
    state = signInState(parseJson(diagnose, "sbx diagnose --json"));
  } catch (error) {
    throw new Refused(`cannot read the sign-in state: ${error.message}`);
  }
  const want = !run.options.expectSignedOut;
  if (state.signedIn === null) {
    throw new Refused(
      `sign-in state is not readable from diagnose --json (${state.evidence}); record it as an SX-6 finding and adapt lib/signin.mjs`,
    );
  }
  if (state.signedIn !== want) {
    throw new Refused(
      want
        ? `sbx is not signed in (${state.evidence}); run sbx login yourself first`
        : `sbx is signed in (${state.evidence}); --expect-signed-out needs a revoked token`,
    );
  }
  if (want) {
    let names;
    try {
      names = namesIn(parseJson(ls, "sbx ls --json"), "ls --json");
    } catch (error) {
      throw new Refused(`sbx ls --json unreadable: ${error.message}`);
    }
    const stale = names.filter((n) => n.startsWith("aks-spike-"));
    if (stale.length) {
      throw new Refused(
        `leftovers of an earlier run: ${stale.join(", ")}; run --cleanup-only <that run's out dir>`,
      );
    }
    const others = names.filter((n) => !n.startsWith("aks-spike-"));
    if (others.length) {
      run.note(
        `${others.length} other sandboxes exist: not a dedicated OS user (ADR 0052 4.4)`,
      );
    }
  }
  return v;
}

function gitCommit() {
  const r = spawnSync("git", ["-C", REPO, "rev-parse", "HEAD"], {
    encoding: "utf8",
  });
  const dirty = spawnSync(
    "git",
    ["-C", REPO, "status", "--porcelain", "--", "scripts/spikes/sbx"],
    {
      encoding: "utf8",
    },
  );
  if (r.status !== 0) return null;
  return `${r.stdout.trim()}${dirty.stdout.trim() ? " (harness modified)" : ""}`;
}

// `overrides.facts` replaces the host facts and `overrides.timeScale`
// shortens waits; the tests use them to run the harness against a fake
// sbx on a host the spikes would refuse. Neither is a command-line option.
export async function main(
  argv,
  print = (l) => process.stdout.write(`${l}\n`),
  overrides = {},
) {
  let options;
  try {
    options = parseOptions(argv);
  } catch (error) {
    print(`refused: ${error.message}\n\n${USAGE}`);
    return EXIT.refused;
  }
  if (options.help) {
    print(USAGE);
    return EXIT.ok;
  }

  if (options.cleanupOnly) return cleanupOnly(options, print);

  const runId = randomBytes(4).toString("hex");
  const out = resolve(
    options.out ?? join(tmpdir(), "agentkit-sbx-spikes", runId),
  );
  let bin;
  const tars = {};
  try {
    if (insideRepo(out)) {
      throw new Refused(
        `--out ${out} is inside the repository; raw logs may hold account details and are never committed`,
      );
    }
    bin = checkBin(options);
    for (const [key, role] of [
      ["templateTar", "template-tar"],
      ["templateTarAlt", "template-tar-alt"],
      ["exitTemplateTar", "exit-template-tar"],
    ]) {
      if (options[key]) tars[key] = inspectTar(options[key], role);
    }
    if (
      tars.templateTarAlt &&
      tars.templateTarAlt.ref !== tars.templateTar?.ref
    ) {
      throw new Refused(
        "--template-tar-alt must carry the same ref as --template-tar",
      );
    }
  } catch (error) {
    print(`refused: ${error.message}`);
    return EXIT.refused;
  }

  const facts = overrides.facts ?? hostFacts();
  const problems = hostProblems(facts);
  if (problems.length && !options.dryRun) {
    print(
      `refused: unsupported host for the spikes (ADR 0052 4.2): ${problems.join("; ")}`,
    );
    return EXIT.refused;
  }
  for (const p of problems) print(`warning (dry run): ${p}`);

  try {
    preparePrivateDir(out);
  } catch (error) {
    if (!(error instanceof Refused)) throw error;
    print(`refused: ${error.message}`);
    return EXIT.refused;
  }
  const manifest = new Manifest(out, {
    run: runId,
    dryRun: options.dryRun,
    host: facts,
  });
  const runner = new Runner({
    bin,
    dryRun: options.dryRun,
    out,
    owned: (name) => manifest.owned(name),
    allowDaemon: options.allowDaemonRestart,
    print,
  });
  const run = new Run({ runner, manifest, options, print });
  run.timeScale = overrides.timeScale ?? 1;
  print(
    `run ${runId}; output in ${out}${options.dryRun ? " (dry run: nothing is executed)" : ""}`,
  );

  let cleaned = null;
  const finish = () => {
    cleaned ??= cleanup(runner, manifest, print);
    return cleaned;
  };
  const onSignal = (signal) => {
    print(`\n${signal}: cleaning up`);
    runner.aborted = true;
    runner.killAll();
    finish().then((left) => {
      if (left.length)
        print(`LEFTOVERS: ${left.join(", ")}; run --cleanup-only ${out}`);
      process.exit(130);
    });
  };
  const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
  for (const s of signals) process.on(s, onSignal);
  // An error outside the awaited flow (a child's stream, a timer) must
  // still clean up before the process ends.
  const onCrash = (error) => {
    print(`\nunexpected error: ${error?.stack ?? error}; cleaning up`);
    runner.aborted = true;
    runner.killAll();
    finish().then((left) => {
      if (left.length)
        print(`LEFTOVERS: ${left.join(", ")}; run --cleanup-only ${out}`);
      process.exit(EXIT.unclean);
    });
  };
  process.on("uncaughtException", onCrash);
  process.on("unhandledRejection", onCrash);
  const aborted = [];

  let version = null;
  let before = {};
  let after = {};
  let leftovers = [];
  try {
    version = await preflight(run);
    before = await run.snapshotGlobal();
    if (tars.templateTar && !options.expectSignedOut)
      run.template = await loadTemplate(run, tars.templateTar);
    if (tars.templateTarAlt) run.templateAlt = tars.templateTarAlt;
    if (tars.exitTemplateTar && !options.expectSignedOut)
      run.exitTemplate = await loadTemplate(run, tars.exitTemplateTar);
    for (const id of Object.keys(ORDER).filter((k) =>
      options.only.includes(k),
    )) {
      try {
        await ORDER[id](run);
      } catch (error) {
        if (runner.aborted) break;
        const spike = run.spikes.at(-1);
        print(`   ${id} stopped: ${error.message}`);
        aborted.push(`${id}: ${error.message}`);
        spike?.checks.push({
          id: "spike-aborted",
          required: true,
          status: "fail",
          detail: error.message,
        });
      }
    }
  } catch (error) {
    if (!(error instanceof Refused)) throw error;
    print(`refused: ${error.message}`);
    leftovers = await finish();
    return leftovers.length ? EXIT.unclean : EXIT.refused;
  } finally {
    leftovers = await finish();
    for (const s of signals) process.off(s, onSignal);
    process.off("uncaughtException", onCrash);
    process.off("unhandledRejection", onCrash);
  }
  after = await run.snapshotGlobal();
  const globalDiff = options.dryRun ? [] : diffSnapshots(before, after);

  const report = {
    run: runId,
    started: manifest.data.started,
    finished: new Date().toISOString(),
    host: facts,
    sbx: { path: bin, version },
    commit: gitCommit(),
    options: { ...options, sbx: undefined },
    dryRun: options.dryRun,
    notes: run.notes,
    spikes: run.spikes.map((s) => ({
      id: s.id,
      question: s.question,
      verdict: s.verdict(),
      checks: s.checks,
    })),
    globalDiff,
    leftovers,
  };
  writeReport(out, report);
  print("\n== summary");
  for (const s of report.spikes) print(`   ${s.id}: ${s.verdict}`);
  print(`   global state unchanged: ${globalDiff.length === 0 ? "yes" : "NO"}`);
  print(`   leftovers: ${leftovers.join(", ") || "none"}`);
  print(`   report: ${join(out, "report.md")}`);
  if (leftovers.length || globalDiff.length) return EXIT.unclean;
  if (options.dryRun) {
    // A dry run checks the plan: any guard refusal or aborted spike
    // would fail live, so it fails here too.
    for (const r of [...run.refusals, ...aborted]) print(`   would fail: ${r}`);
    return run.refusals.length || aborted.length ? EXIT.findings : EXIT.ok;
  }
  return report.spikes.every((s) => s.verdict === "pass")
    ? EXIT.ok
    : EXIT.findings;
}

async function cleanupOnly(options, print) {
  const dir = resolve(options.cleanupOnly);
  try {
    checkPrivateDir(dir);
    const manifest = Manifest.load(dir);
    if (manifest.data.dryRun)
      throw new Refused(`${dir} holds a dry-run manifest; nothing was created`);
    const bin = checkBin(options);
    const runner = new Runner({
      bin,
      dryRun: options.dryRun,
      out: dir,
      owned: (name) => manifest.owned(name),
      allowDaemon: false,
      print,
    });
    const left = await cleanup(runner, manifest, print);
    print(left.length ? `LEFTOVERS: ${left.join(", ")}` : "clean");
    return left.length ? EXIT.unclean : EXIT.ok;
  } catch (error) {
    print(`refused: ${error.message}`);
    return EXIT.refused;
  }
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  main(process.argv.slice(2)).then(
    (code) => process.exit(code),
    (error) => {
      process.stderr.write(`${error.stack ?? error}\n`);
      process.exit(EXIT.unclean);
    },
  );
}
