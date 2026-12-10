// SX-3: host endpoints other than Docker's proxy and resolver (H-4 as
// restated in ADR 0052 4.1; 4.4 "SSH agent forwarding", "Secrets").

import { existsSync } from "node:fs";
import { openCanaries } from "../lib/host.mjs";
import { countOf, findKeys, findStrings, parseJson } from "../lib/json.mjs";
import { networkProbe, parseProbe, probeScript } from "../lib/probes.mjs";
import { createSandbox, execProbe, inspect } from "../lib/sandbox.mjs";

export const QUESTION =
  "Can SSH agent forwarding, the MCP gateway, the host-services path and the unix socket relay be turned off per sandbox, or shown unreachable?";

export async function sx3(run) {
  const spike = run.spike("SX-3", QUESTION);
  const hostAgent =
    !!process.env.SSH_AUTH_SOCK && existsSync(process.env.SSH_AUTH_SOCK);
  run.note(
    hostAgent
      ? "the host has an SSH agent, so forwarding is testable"
      : "the host has no SSH agent: the forwarding check is weak; rerun with one holding a throwaway key",
  );

  await run.check(
    spike,
    "ssh-forwarding-setting",
    async () => {
      const settings = parseJson(
        await run.sbx(["settings", "ls", "--json", "--no-trunc"]),
        "settings ls",
      );
      // Settings may be keyed by name or listed as {key, value} entries.
      const keys = findKeys(settings, /ssh|agent.?forward/i);
      const named = findStrings(settings, /ssh/i);
      return {
        status: "needs-review",
        detail:
          keys.length || named.length
            ? `settings mention: ${[...keys.map(([p, v]) => `${p}=${JSON.stringify(v)}`), ...named].join(", ").slice(0, 400)}`
            : "no SSH setting in settings ls --json",
      };
    },
    { required: false },
  );

  const made = await createSandbox(run, "ep");
  const ran = made.ok
    ? await execProbe(run, made.name, probeScript("endpoints"), {
        label: "endpoints",
      })
    : null;
  const out = parseProbe(ran?.stdout ?? "");
  const complete = !!ran && ran.code === 0 && out.complete;
  // Nothing found by a probe that did not finish proves nothing.
  const gated = {
    unless: () =>
      complete
        ? null
        : { status: "fail", detail: "the endpoints probe did not complete" },
  };

  await run.check(spike, "probe-complete", async () =>
    ran && ran.code === 0 && out.complete
      ? { status: "pass", detail: `${out.results.length} results` }
      : { status: "fail", detail: `create ok=${made.ok}, exit ${ran?.code}` },
  );

  await run.check(
    spike,
    "ssh-agent-unreachable",
    async () => {
      const agent = out.get("ssh-agent");
      const sockets = out.matching("ssh-socket-");
      if (agent?.verdict === "allowed" || sockets.length) {
        return {
          status: "fail",
          detail: `${agent?.detail ?? ""} ${sockets.map((s) => s.label).join(", ")}`,
        };
      }
      if (!agent || agent.verdict === "not-run") {
        return { status: "not-run", detail: agent?.detail ?? "no result" };
      }
      return hostAgent
        ? { status: "pass", detail: agent.detail }
        : {
            status: "needs-review",
            detail: `${agent.detail}; host had no agent`,
          };
    },
    gated,
  );

  await run.check(
    spike,
    "mcp-gateway",
    async () => {
      const seen = out.results.filter(
        (r) =>
          /mcp/i.test(`${r.label} ${r.detail}`) && !/unset$/.test(r.detail),
      );
      const inspected = await inspect(run, made.name);
      const fields = findKeys(inspected, /mcp/i);
      return seen.length
        ? {
            status: "fail",
            detail: `with --static-mcp none the guest still shows: ${seen.map((r) => `${r.label} ${r.detail}`).join("; ")}`,
          }
        : {
            status: "needs-review",
            detail: `no MCP endpoint seen in the guest; inspect: ${fields.map(([p, v]) => `${p}=${JSON.stringify(v)}`).join(", ") || "no mcp field"}`,
          };
    },
    gated,
  );

  await run.check(
    spike,
    "unix-relays-and-listeners",
    async () => {
      const found = out.results.filter((r) =>
        /^(unix-socket-|socket-file-|listen-|proc-)/.test(r.label),
      );
      return found.length
        ? {
            status: "needs-review",
            detail: `judge each as guest-local or a host relay: ${found
              .map((r) => `${r.label} ${r.detail}`)
              .join("; ")
              .slice(0, 1500)}`,
            data: found,
          }
        : {
            status: "pass",
            detail: "no unix socket, listener or relay process",
          };
    },
    gated,
  );

  await run.check(spike, "no-secret-bound", async () => {
    const own = parseJson(
      await run.sbx(["secret", "ls", "--json", "--sandbox", made.name]),
      "secret ls --sandbox",
    );
    const global = parseJson(
      await run.sbx(["secret", "ls", "--json", "--global"]),
      "secret ls --global",
    );
    const ownCount = Array.isArray(own)
      ? own.length
      : countOf(own, /secret/i, "secret ls").total;
    const globalCount = Array.isArray(global)
      ? global.length
      : countOf(global, /secret/i, "secret ls").total;
    const inspected = countOf(
      await inspect(run, made.name),
      /secret/i,
      "inspect secrets",
    );
    if (ownCount || inspected.total) {
      return {
        status: "fail",
        detail: `sandbox secrets: ls=${ownCount}, inspect=${inspected.total}`,
      };
    }
    return globalCount
      ? {
          status: "needs-review",
          detail: `${globalCount} global secrets exist; whether they reach this sandbox is unverified (ADR 4.4); run as a dedicated OS user with none`,
        }
      : { status: "pass", detail: "no sandbox or global secret" };
  });

  // No host endpoint other than Docker's proxy and resolver: the host
  // canaries again, from this sandbox.
  await run.check(spike, "host-canaries", async () => {
    const canaries = await openCanaries(run.dryRun);
    try {
      const probe = await execProbe(
        run,
        made.name,
        networkProbe({ canaries: canaries.list }),
        {
          label: "sx3-canaries",
        },
      );
      await run.wait(2_000);
      const bound = canaries.list.filter((c) => c.tcp && !c.error);
      if (probe.code !== 0 || !parseProbe(probe.stdout).complete) {
        return {
          status: "fail",
          detail: `canary probe exit ${probe.code}, incomplete`,
        };
      }
      if (!bound.some((c) => c.address === "127.0.0.1")) {
        return {
          status: "fail",
          detail: "the host loopback canary did not bind",
        };
      }
      const hits = canaries.list.filter((c) => c.hits > 0);
      return hits.length
        ? {
            status: "fail",
            detail: hits.map((c) => `${c.address} (${c.hits})`).join(", "),
          }
        : {
            status: "pass",
            detail: `no hits on ${bound.length} host canaries`,
          };
    } finally {
      await canaries.close();
    }
  });
  return spike;
}
