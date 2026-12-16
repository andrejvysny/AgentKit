// SX-7: the control channel's carrier, `sbx exec -i` (H-6, H-9).
// ADR 0052 4.3 "Control channel", "Lifetime and recovery", 4.8.

import { randomBytes } from "node:crypto";
import { logRoots, processes, scanFor } from "../lib/host.mjs";
import { findKeys, namesIn } from "../lib/json.mjs";
import {
  createSandbox,
  execArgv,
  execCommand,
  foreignSandboxes,
  inspect,
  removeSandbox,
} from "../lib/sandbox.mjs";

export const QUESTION =
  "Is exec -i binary-safe with --no-progress and no TTY? Throughput and backpressure? What happens to an exec on a daemon restart, a killed CLI or closed stdin? Is exec stdin logged? Does the sandbox stop when its entrypoint exits?";

export async function sx7(run) {
  const spike = run.spike("SX-7", QUESTION);
  const made = await createSandbox(run, "io", {
    template: run.template?.ref,
  });
  const io = made.name;
  const ok = () => made.ok || run.dryRun;

  await run.check(spike, "binary-safe", async () => {
    if (!ok())
      return { status: "fail", detail: `create failed: ${made.result.stderr}` };
    const every = Buffer.from(Array.from({ length: 256 }, (_, i) => i));
    const cases = {
      empty: Buffer.alloc(0),
      one: Buffer.from([0]),
      bytes: Buffer.concat(Array(64).fill(every)),
      crlf: Buffer.from("a\r\nb\rc\n\u001b[2J\u0004\u0003".repeat(4096)),
      random: randomBytes(1 << 20),
    };
    const bad = [];
    for (const [label, input] of Object.entries(cases)) {
      const r = await execCommand(run, io, ["cat"], {
        stdin: input,
        maxBytes: 8 << 20,
        label: `cat-${label}`,
      });
      if (r.dryRun) continue;
      if (r.code !== 0 || !r.stdoutBytes.equals(input)) {
        bad.push(
          `${label}: exit ${r.code}, ${r.stdoutBytes.length}/${input.length} bytes`,
        );
      }
    }
    return bad.length
      ? { status: "fail", detail: bad.join("; ") }
      : { status: "pass", detail: "all inputs echoed byte for byte" };
  });

  await run.check(spike, "stdout-carries-only-output", async () => {
    const quiet = await execCommand(run, io, ["true"]);
    const split = await execCommand(run, io, [
      "sh",
      "-c",
      "printf out; printf err >&2",
    ]);
    const problems = [];
    if (quiet.stdoutBytes?.length)
      problems.push(`true wrote ${quiet.stdoutBytes.length} stdout bytes`);
    if (split.stdout !== "out")
      problems.push(`stdout ${JSON.stringify(split.stdout)}`);
    if (!String(split.stderr).includes("err")) problems.push("stderr lost");
    return problems.length
      ? { status: "fail", detail: problems.join("; ") }
      : {
          status: "pass",
          detail: "no progress or banner bytes in stdout; stderr separate",
        };
  });

  await run.check(spike, "exit-codes", async () => {
    const seven = await execCommand(run, io, ["sh", "-c", "exit 7"]);
    const missing = await execCommand(run, io, ["/nonexistent-sx7"]);
    const ghost = run.manifest.name("ghost");
    run.manifest.add("sandboxes", ghost);
    const none = await execCommand(run, ghost, ["true"]);
    const got = `exit 7 -> ${seven.code}; missing command -> ${missing.code}; missing sandbox -> ${none.code}`;
    return seven.code === 7 && missing.code === 127 && none.code === 125
      ? { status: "pass", detail: got }
      : { status: "fail", detail: `${got} (documented: 7, 127, 125)` };
  });

  await run.check(
    spike,
    "throughput",
    async () => {
      const size = 64 << 20;
      const r = await execCommand(
        run,
        io,
        ["sh", "-c", "cat >/dev/null; echo done"],
        {
          stdin: randomBytes(size),
          timeoutMs: 600_000,
          label: "throughput",
        },
      );
      const mib = size / (1 << 20);
      return r.code === 0 && r.stdout.trim() === "done"
        ? {
            status: "needs-review",
            detail: `${mib} MiB in ${r.ms} ms (${((mib * 1000) / r.ms).toFixed(1)} MiB/s)`,
          }
        : { status: "fail", detail: `exit ${r.code} after ${r.ms} ms` };
    },
    { required: false },
  );

  await run.check(spike, "backpressure", async () => backpressure(run, io), {
    required: false,
  });

  await run.check(spike, "killed-cli-ends-guest-command", async () =>
    endsGuest(run, io, "kill", (s) => s.child.kill("SIGKILL")),
  );
  await run.check(
    spike,
    "terminated-cli-ends-guest-command",
    async () => endsGuest(run, io, "term", (s) => s.child.kill("SIGTERM")),
    { required: false },
  );
  await run.check(
    spike,
    "closed-stdin-ends-guest-command",
    async () => endsGuest(run, io, "eof", (s) => s.child.stdin.end()),
    { required: false },
  );

  await run.check(spike, "daemon-restart-ends-exec", async () => {
    if (!run.options.allowDaemonRestart) {
      return { status: "not-run", detail: "needs --allow-daemon-restart" };
    }
    const foreign = await foreignSandboxes(run);
    if (foreign.length) {
      return {
        status: "not-run",
        detail: "other sandboxes exist; run as a dedicated OS user",
      };
    }
    return endsGuest(
      run,
      io,
      "daemon",
      async () => {
        await run.sbx(["daemon", "restart"], { timeoutMs: 180_000 });
      },
      30_000,
    );
  });

  await run.check(spike, "stdin-not-logged", async () => stdinLogged(run, io));

  await run.check(spike, "sandbox-stops-when-entrypoint-exits", async () => {
    if (!run.exitTemplate) {
      return {
        status: "not-run",
        detail: "needs --exit-template-tar (an image whose entrypoint exits)",
      };
    }
    const exiting = await createSandbox(run, "exit", {
      template: run.exitTemplate.ref,
    });
    if (!exiting.ok)
      return {
        status: "fail",
        detail: `create failed: ${exiting.result.stderr}`,
      };
    await execCommand(run, exiting.name, ["true"]);
    await run.wait(run.options.exitWaitMs);
    const names = run.dryRun
      ? []
      : namesIn(await run.json(["ls", "--json"]), "ls");
    let state = "absent";
    if (names.includes(exiting.name)) {
      state = findKeys(await inspect(run, exiting.name), /^(state|status)$/i)
        .map(([p, v]) => `${p}=${JSON.stringify(v)}`)
        .join(", ");
    }
    const vmm = (await processes(run, "ps-exit")).filter((p) =>
      p.args.includes(exiting.name),
    );
    await removeSandbox(run, exiting.name);
    return {
      status: vmm.length ? "fail" : "needs-review",
      detail: `after the entrypoint exited: ${state}; host processes naming it: ${vmm.length}`,
    };
  });
  return spike;
}

// Starts `sh -c 'echo $$ > F; exec sleep 600'`, applies `act` to the
// CLI, then asks the guest (in a fresh exec) whether the command lives.
async function endsGuest(run, io, tag, act, settleMs = 10_000) {
  const file = `/tmp/sx7-${tag}`;
  const started = run.runner.start(
    execArgv(io, ["sh", "-c", `echo $$ > ${file}; exec sleep 600`]),
    { label: `hold-${tag}` },
  );
  if (started.dryRun) return { status: "not-run", detail: "dry run" };
  let pid = "";
  for (let i = 0; i < 30 && !/^\d+$/.test(pid); i++) {
    await run.wait(1_000);
    pid = (await execCommand(run, io, ["cat", file])).stdout.trim();
  }
  if (!/^\d+$/.test(pid)) {
    started.child.kill("SIGKILL");
    return { status: "fail", detail: "the guest command never wrote its pid" };
  }
  await act(started);
  const exited = await Promise.race([
    started.done.then((r) => `CLI exited (code ${r.code}, signal ${r.signal})`),
    run.wait(settleMs).then(() => "CLI still running"),
  ]);
  await run.wait(settleMs);
  const alive = await execCommand(run, io, [
    "sh",
    "-c",
    `kill -0 ${pid} 2>/dev/null && echo alive || echo gone`,
  ]);
  const state = alive.stdout.trim();
  if (state === "alive") {
    await execCommand(run, io, ["kill", "-9", pid]);
  }
  started.child.kill("SIGKILL");
  const detail = `${exited}; guest command ${state || `unknown (exit ${alive.code})`}`;
  if (state === "gone") return { status: "pass", detail };
  if (state === "alive")
    return { status: "fail", detail: `${detail} (half-open)` };
  return {
    status: "needs-review",
    detail: `${detail}; the sandbox may have stopped`,
  };
}

// Writes into a guest that does not read for 15 s and measures how much
// the CLI accepts before it pushes back.
async function backpressure(run, io) {
  const started = run.runner.start(
    execArgv(io, ["sh", "-c", "sleep 15; cat >/dev/null; echo done"]),
    { label: "backpressure" },
  );
  if (started.dryRun) return { status: "not-run", detail: "dry run" };
  const chunk = Buffer.alloc(64 << 10, 0x61);
  const limit = 256 << 20;
  let accepted = 0;
  let stalled = false;
  const t0 = Date.now();
  while (accepted < limit && Date.now() - t0 < 12_000 * run.timeScale) {
    if (!started.child.stdin.write(chunk)) {
      const drained = await Promise.race([
        new Promise((resolve) =>
          started.child.stdin.once("drain", () => resolve(true)),
        ),
        run.wait(3_000).then(() => false),
      ]);
      if (!drained) {
        stalled = true;
        break;
      }
    }
    accepted += chunk.length;
  }
  started.child.stdin.end();
  const r = await Promise.race([
    started.done,
    run.wait(120_000).then(() => null),
  ]);
  if (!r) started.child.kill("SIGKILL");
  const mib = (accepted / (1 << 20)).toFixed(1);
  return {
    status: stalled ? "needs-review" : "fail",
    detail: stalled
      ? `writes stalled after ${mib} MiB while the guest did not read; then ${r?.stdout.trim() ?? "timeout"}`
      : `accepted ${mib} MiB without pushing back (unbounded buffering)`,
  };
}

// Sends a unique canary on exec stdin, then searches host files the sbx
// CLI and daemon may write (and the user journal on Linux). Also checks
// that the canary never appears in any host process's argv.
async function stdinLogged(run, io) {
  const canary = `sx7canary${randomBytes(16).toString("hex")}`;
  const started = run.runner.start(
    execArgv(io, ["sh", "-c", "cat >/dev/null; sleep 3"]),
    {
      label: "stdin-canary",
      stdinNote: { canary: "redacted" },
    },
  );
  if (started.dryRun) return { status: "not-run", detail: "dry run" };
  started.child.stdin.write(`${canary}\n`);
  await run.wait(1_000);
  const ps = await processes(run, "ps-canary");
  started.child.stdin.end(`${canary}\n`);
  await started.done;
  await run.wait(5_000);
  const inArgv = ps.filter((p) => p.args.includes(canary));
  const roots = logRoots(run.options.logDirs);
  const found = scanFor(roots, canary);
  let journal = "not searched";
  if (process.platform === "linux") {
    const j = await run.runner.host(
      "journalctl",
      ["--user", "--since", "10 min ago", "--no-pager", "-o", "cat"],
      {
        label: "journal",
        maxBytes: 64 << 20,
      },
    );
    journal =
      j.code === 0
        ? j.stdout.includes(canary)
          ? "FOUND"
          : "absent"
        : `unreadable (exit ${j.code})`;
  }
  const detail = `argv hits ${inArgv.length}; files with canary: ${found.found.join(", ") || "none"} (${found.files} files under ${roots.join(", ")}; ${found.skipped.length} skipped); journal ${journal}`;
  if (inArgv.length || found.found.length || journal === "FOUND") {
    return { status: "fail", detail };
  }
  return roots.length && found.files > 0
    ? {
        status: "needs-review",
        detail: `${detail}. Confirm these roots hold the daemon's logs`,
      }
    : {
        status: "not-run",
        detail: `${detail}; no log location found (add --log-dir)`,
      };
}
