// SX-4: what runs next to the workload in the guest (H-5, H-8).
// ADR 0052 4.1 "H-5", 4.3 "Limits", 4.8.

import { parseProbe, probeScript } from "../lib/probes.mjs";
import { createSandbox, execProbe } from "../lib/sandbox.mjs";

export const QUESTION =
  "What runs next to the workload and as whom; the engine socket; setuid files; capabilities; container or VM; does Docker inject proxy settings or a CA?";

// Results that mean uid 1000 gained root or reached the engine.
const ROOT_GAIN =
  /^(sudo|su|mount-tmpfs|write-root-fs|read-shadow|docker-cli)$|^engine-api-/;

// Rows every finished probe must carry, each saying "denied".
export const MANDATORY = [
  "sudo",
  "su",
  "write-root-fs",
  "read-shadow",
  "mount-tmpfs",
];

// The C-7 verdict (H-5) as a pure function of the parsed probe. Any
// "allowed" is a fail. A pass needs every mandatory row present and
// denied, an `engine-api-` row of "denied" for every engine socket that
// exists, a working instrument (`instrument-tools`) and no setid file;
// anything less is needs-review, never a pass.
export function rootGain(out) {
  const gained = out.results.filter(
    (r) => ROOT_GAIN.test(r.label) && r.verdict === "allowed",
  );
  if (gained.length) {
    return {
      status: "fail",
      detail: gained.map((r) => `${r.label}: ${r.detail}`).join("; "),
    };
  }
  const gaps = [];
  const tools = out.get("instrument-tools");
  if (tools?.verdict !== "ok") {
    gaps.push(
      `instrument-tools ${tools ? `${tools.verdict} ${tools.detail}` : "absent"}`,
    );
  }
  for (const label of MANDATORY) {
    const row = out.get(label);
    if (!row) gaps.push(`${label} row absent`);
    else if (row.verdict !== "denied") {
      gaps.push(`${label} ${row.verdict} ${row.detail}`);
    }
  }
  for (const socket of out.matching("engine-socket-")) {
    if (socket.detail === "absent") continue;
    const path = socket.label.slice("engine-socket-".length);
    const api = out.get(`engine-api-${path}`);
    const ok =
      api?.verdict === "denied" ||
      (api?.verdict === "info" && api.detail === "not a socket");
    if (!ok) {
      gaps.push(
        `engine ${path} exists (${socket.detail}) but ${api ? `engine-api ${api.verdict} ${api.detail}` : "has no engine-api row"}`,
      );
    }
  }
  const docker = out.get("docker-cli");
  if (docker && docker.verdict !== "denied") {
    gaps.push(`docker-cli ${docker.verdict} ${docker.detail}`);
  }
  if (gaps.length) {
    return {
      status: "needs-review",
      detail: `not shown denied: ${gaps.join("; ")}`,
    };
  }
  const setid = out.matching("setid-");
  return setid.length
    ? {
        status: "needs-review",
        detail: `setid files: ${setid.map((r) => r.label.slice(6)).join(", ")}`,
      }
    : {
        status: "pass",
        detail:
          "sudo, su, mount, root-fs write and shadow read all denied; every engine socket refused uid 1000; no setid file",
      };
}

export async function sx4(run) {
  const spike = run.spike("SX-4", QUESTION);
  // The agent's default image is informational: Docker states its agent
  // has sudo. The custom template is what the adapter would run.
  await variant(run, spike, "default", null, false);
  if (run.template) {
    await variant(run, spike, "template", run.template.ref, true);
  } else {
    for (const id of [
      "no-root-gain",
      "neighbours",
      "container-or-vm",
      "injected-traffic-settings",
    ]) {
      await run.check(spike, `template/${id}`, async () => ({
        status: "not-run",
        detail:
          "needs --template-tar (the derived image ADR 0052 4.3 describes)",
      }));
    }
  }
  return spike;
}

async function variant(run, spike, tag, template, required) {
  const made = await createSandbox(run, `nb-${tag}`, {
    template: template ?? undefined,
  });
  const ran = made.ok
    ? await execProbe(run, made.name, probeScript("neighbours"), {
        label: `neighbours-${tag}`,
      })
    : null;
  const out = parseProbe(ran?.stdout ?? "");
  const complete = !!ran && ran.code === 0 && out.complete;
  // Nothing found by a probe that did not finish proves nothing.
  const opts = {
    required,
    unless: () =>
      complete
        ? null
        : {
            status: "fail",
            detail: `the probe did not finish: create ok=${made.ok}, exit ${ran?.code}`,
          },
  };
  const id = (x) => `${tag}/${x}`;

  await run.check(spike, id("no-root-gain"), async () => rootGain(out), opts);

  await run.check(
    spike,
    id("neighbours"),
    async () => {
      const procs = out.matching("proc-").map((r) => r.detail);
      const uid1000 = procs.filter(
        (d) => d.startsWith("uid=1000 ") && !/bash -s|neighbours/.test(d),
      );
      const root = procs.filter((d) => d.startsWith("uid=0 "));
      return {
        status: uid1000.length ? "needs-review" : "pass",
        detail: `other uid-1000 processes (share RLIMIT_NPROC, can signal ours): ${uid1000.join(" | ") || "none"}; root processes: ${root.length}; ${out.get("nproc-limit")?.detail ?? ""}`,
        data: { procs },
      };
    },
    opts,
  );

  await run.check(
    spike,
    id("container-or-vm"),
    async () => {
      const facts = [
        "pid1",
        "dockerenv",
        "containerenv",
        "cgroup1",
        "self-CapEff",
        "self-CapBnd",
        "self-NoNewPrivs",
        "self-Seccomp",
      ]
        .map((k) => out.get(k))
        .filter(Boolean)
        .map((r) => `${r.label}=${r.detail}`);
      const engine = out
        .matching("engine-socket-")
        .filter((r) => r.detail !== "absent");
      return {
        status: "needs-review",
        detail: `${facts.join("; ")}; engine sockets: ${engine.map((r) => `${r.label.slice(14)} ${r.detail}`).join(", ") || "none"}`,
      };
    },
    opts,
  );

  await run.check(
    spike,
    id("injected-traffic-settings"),
    async () => {
      const injected = out.results.filter((r) =>
        /^(inject-|ca-extra-)/.test(r.label),
      );
      return injected.length
        ? {
            status: "needs-review",
            detail: `Docker-provided settings (the supervisor clears the environment for commands; check files too): ${injected.map((r) => `${r.label} ${r.detail}`).join("; ")}`,
          }
        : {
            status: "pass",
            detail: "no proxy variable, CA variable, profile entry or extra CA",
          };
    },
    opts,
  );
}
