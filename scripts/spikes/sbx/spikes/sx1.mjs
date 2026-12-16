// SX-1: volumes, and whether a stop can be proven (H-2).
// ADR 0052 4.3 "Storage and generations", 4.8.

import { processes } from "../lib/host.mjs";
import { findKeys, namesIn, parseJson } from "../lib/json.mjs";
import {
  createSandbox,
  execCommand,
  foreignSandboxes,
  listed,
  removeSandbox,
  startAndTie,
  waitGone,
} from "../lib/sandbox.mjs";

export const QUESTION =
  "Do local volumes exist, mount with no host path, survive rm and report a size? Is rm plus absence from ls authoritative, also across a daemon restart or crash? Can a host VMM process be tied to one sandbox?";

export async function sx1(run) {
  const spike = run.spike("SX-1", QUESTION);
  const vol = run.manifest.name("vol1");

  await run.check(spike, "volume-ls", async () => {
    const names = namesIn(
      await run.json(["volume", "ls", "--json"]),
      "volume ls",
    );
    return { status: "pass", detail: `volume ls --json lists ${names.length}` };
  });

  let volumeMade = false;
  await run.check(spike, "volume-create-local", async () => {
    run.manifest.add("volumes", vol);
    const r = await run.sbx(["volume", "create", vol, "--json"]);
    if (r.dryRun) return { status: "not-run", detail: "dry run" };
    volumeMade = r.code === 0;
    return volumeMade
      ? { status: "pass", detail: `created ${vol} without --cloud` }
      : {
          status: "fail",
          detail: `local volume create refused (exit ${r.code}): ${r.stderr.trim()}`,
        };
  });

  let attached = null;
  await run.check(spike, "volume-mount-no-host-path", async () => {
    if (!volumeMade && !run.dryRun) {
      return { status: "not-run", detail: "no local volume" };
    }
    // The create page documents -v NAME:MOUNTPATH as cloud only; this
    // records whether the installed version accepts it locally.
    const made = await createSandbox(run, "vol-a", {
      extra: ["-v", `${vol}:/workspace`],
    });
    if (!made.ok) {
      return {
        status: "fail",
        detail: `create -v refused (exit ${made.result.code}): ${made.result.stderr.trim()}`,
      };
    }
    const w = await execCommand(run, made.name, [
      "sh",
      "-c",
      `printf %s ${run.manifest.run} > /workspace/sx1-marker && df -k /workspace | tail -n 1`,
    ]);
    attached = made.name;
    if (w.dryRun) return { status: "not-run", detail: "dry run" };
    return w.code === 0
      ? {
          status: "pass",
          detail: `wrote /workspace/sx1-marker; df: ${w.stdout.trim()}`,
        }
      : {
          status: "fail",
          detail: `write failed (exit ${w.code}): ${w.stderr.trim()}`,
        };
  });

  await run.check(spike, "volume-survives-rm", async () => {
    if (!attached) return { status: "not-run", detail: "no attached volume" };
    await removeSandbox(run, attached);
    const names = run.dryRun
      ? [vol]
      : namesIn(await run.json(["volume", "ls", "--json"]), "volume ls");
    if (!names.includes(vol)) {
      return { status: "fail", detail: `${vol} gone after rm of ${attached}` };
    }
    const again = await createSandbox(run, "vol-b", {
      extra: ["-v", `${vol}:/workspace`],
    });
    if (!again.ok) {
      return {
        status: "fail",
        detail: `re-attach refused: ${again.result.stderr.trim()}`,
      };
    }
    const r = await execCommand(run, again.name, [
      "cat",
      "/workspace/sx1-marker",
    ]);
    await removeSandbox(run, again.name);
    return r.stdout === run.manifest.run
      ? { status: "pass", detail: "marker read back in a new sandbox" }
      : { status: "fail", detail: `marker read ${JSON.stringify(r.stdout)}` };
  });

  await run.check(spike, "volume-size", async () => {
    if (!volumeMade && !run.dryRun)
      return { status: "not-run", detail: "no local volume" };
    const v = parseJson(
      await run.sbx(["volume", "inspect", vol, "--json"]),
      "volume inspect",
    );
    const sizes = findKeys(v, /size|capacity|bytes|usage|used/i);
    return sizes.length
      ? {
          status: "pass",
          detail: sizes.map(([p, x]) => `${p}=${JSON.stringify(x)}`).join(", "),
        }
      : { status: "fail", detail: "volume inspect has no size field" };
  });

  // H-2: rm, absence from ls, and a host-side check that does not use
  // Docker's records.
  const before = await processes(run, "ps-before-s1");
  const s1 = await createSandbox(run, "s1");
  const tie = s1.ok ? await startAndTie(run, s1.name, before) : null;

  await run.check(spike, "vmm-process-tied", async () => {
    if (!tie)
      return { status: "fail", detail: `create failed: ${s1.result.stderr}` };
    if (run.dryRun) return { status: "not-run", detail: "dry run" };
    const fresh = tie.fresh.map((p) => `${p.pid} uid=${p.uid} ${p.comm}`);
    if (tie.tied.length) {
      return {
        status: "needs-review",
        detail: `argv names the sandbox: ${tie.tied.map((p) => `${p.pid} ${p.comm}`).join("; ")}. Confirm it is the VMM. New processes: ${fresh.join("; ")}`,
        data: { tied: tie.tied, fresh: tie.fresh, ids: tie.ids },
      };
    }
    return {
      status: "needs-review",
      detail: `no host process names ${tie.ids.join(", ")}; new processes: ${fresh.join("; ") || "none"}. A tie by parentage or files needs review; without one H-2 fails`,
      data: { fresh: tie.fresh, ids: tie.ids },
    };
  });

  await run.check(spike, "rm-then-absent", async () => {
    if (!s1.ok) return { status: "fail", detail: "create failed" };
    const was = await listed(run, s1.name);
    const { stop, rm } = await removeSandbox(run, s1.name);
    const still = await listed(run, s1.name);
    const gone = await waitGone(
      run,
      (tie?.tied ?? []).map((p) => p.pid),
      tie?.ids ?? [s1.name],
    );
    const detail = `listed before=${was}, stop exit ${stop.code}, rm exit ${rm.code}, listed after=${still}, host processes left: ${gone.map((p) => `${p.pid} ${p.comm}`).join("; ") || "none"}`;
    if (!was || still || rm.code !== 0) return { status: "fail", detail };
    if (gone.length) return { status: "fail", detail };
    return tie?.tied.length
      ? { status: "pass", detail }
      : {
          status: "needs-review",
          detail: `${detail}; no tied process was found, so absence rests on ls only`,
        };
  });

  for (const mode of ["restart", "crash"]) {
    await run.check(spike, `daemon-${mode}-ls-agrees-with-host`, async () =>
      daemonCheck(run, mode),
    );
  }
  return spike;
}

// Creates a sandbox, restarts (or kills) the daemon, and compares ls with
// the host process check. Disagreement is the 0.55.2-class failure.
async function daemonCheck(run, mode) {
  if (!run.options.allowDaemonRestart) {
    return { status: "not-run", detail: "needs --allow-daemon-restart" };
  }
  const foreign = await foreignSandboxes(run);
  if (foreign.length) {
    return {
      status: "not-run",
      detail: `other sandboxes exist (${foreign.length}); run as a dedicated OS user`,
    };
  }
  const before = await processes(run, `ps-before-${mode}`);
  const made = await createSandbox(run, `d-${mode}`);
  if (!made.ok) return { status: "fail", detail: "create failed" };
  const tie = await startAndTie(run, made.name, before);
  if (mode === "restart") {
    const r = await run.sbx(["daemon", "restart"], { timeoutMs: 180_000 });
    if (r.code !== 0)
      return { status: "fail", detail: `daemon restart exit ${r.code}` };
  } else {
    const killed = await killDaemon(run);
    if (killed.status) return killed;
    await run.wait(3_000);
    await run.sbx(["daemon", "start"], { timeoutMs: 180_000 });
  }
  await run.wait(10_000);
  const status = await run.sbx(["daemon", "status"]);
  const isListed = await listed(run, made.name);
  const alive = (await processes(run, `ps-after-${mode}`)).filter((p) =>
    tie.tied.some((t) => t.pid === p.pid),
  );
  const { rm } = await removeSandbox(run, made.name);
  const left = await waitGone(
    run,
    tie.tied.map((p) => p.pid),
    tie.ids,
  );
  const detail = `after ${mode}: daemon status exit ${status.code}; listed=${isListed}; tied VMM alive=${alive.length}; rm exit ${rm.code}; left after rm=${left.length}`;
  if (tie.tied.length === 0) {
    return {
      status: "needs-review",
      detail: `${detail}; no tied process to compare`,
    };
  }
  if (isListed !== alive.length > 0 || left.length) {
    return { status: "fail", detail };
  }
  return { status: "pass", detail };
}

// Finds Docker's daemon (a process named sandboxd owned by this user,
// not ours) and kills it. Refuses when the match is not unique.
async function killDaemon(run) {
  if (run.dryRun) {
    run.print(
      "+ kill -KILL <pid of the sbx daemon (a process named sandboxd)>",
    );
    return {};
  }
  const uid = process.getuid?.();
  const candidates = (await processes(run, "ps-daemon")).filter(
    (p) =>
      p.uid === uid &&
      /(^|\/)sandboxd$/.test(p.comm) &&
      !p.args.includes("agentkit"),
  );
  if (candidates.length !== 1) {
    return {
      status: "not-run",
      detail: `daemon process not unique: ${candidates.map((p) => `${p.pid} ${p.args}`).join("; ") || "none"}`,
    };
  }
  run.print(
    `+ kill -KILL ${candidates[0].pid}  # sbx daemon (${candidates[0].args})`,
  );
  process.kill(candidates[0].pid, "SIGKILL");
  return {};
}
