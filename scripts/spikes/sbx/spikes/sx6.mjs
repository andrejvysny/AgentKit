// SX-6: the CLI details ADR 0052 assumes (4.2, 4.3). Questions with an
// answer to record report `needs-review` with the answer; a hang or an
// unclear failure reports `fail`.

import { SUBCOMMANDS } from "../lib/commands.mjs";
import { clientVersion, countOf, findKeys, namesIn } from "../lib/json.mjs";
import { minimalEnv } from "../lib/runner.mjs";
import { createSandbox, inspect, removeSandbox } from "../lib/sandbox.mjs";
import { signInState } from "../lib/signin.mjs";

export const QUESTION =
  "Sign-in state without side effects; the version command; agent argument with a custom template; TTL off; volume name limits; volumes in inspect; --no-input with an expired token.";

export async function sx6(run) {
  const spike = run.spike("SX-6", QUESTION);
  if (run.options.expectSignedOut) {
    await run.check(spike, "expired-token-no-input", async () =>
      expiredToken(run),
    );
    return spike;
  }

  await run.check(spike, "help-for-every-used-subcommand", async () => {
    const missing = [];
    for (const path of Object.keys(SUBCOMMANDS)) {
      const r = await run.sbx([...path.split(" "), "--help"], {
        label: `help-${path}`,
      });
      if (!r.dryRun && r.code !== 0) missing.push(`${path} (exit ${r.code})`);
    }
    return missing.length
      ? { status: "fail", detail: `no help for: ${missing.join(", ")}` }
      : {
          status: "pass",
          detail: `${Object.keys(SUBCOMMANDS).length} subcommands answer --help`,
        };
  });

  await run.check(spike, "version-command", async () => {
    const v = clientVersion(await run.json(["version", "--json"]));
    return { status: "pass", detail: `sbx version --json -> ${v}` };
  });

  await run.check(spike, "sign-in-readable", async () => {
    const state = signInState(await run.json(["diagnose", "--json"]));
    return state.signedIn === null
      ? {
          status: "fail",
          detail: `diagnose --json does not say: ${state.evidence}`,
        }
      : {
          status: "pass",
          detail: `signedIn=${state.signedIn} from ${state.evidence}`,
        };
  });

  await run.check(spike, "adr-minimal-environment", async () => {
    const r = await run.sbx(["ls", "--json"], {
      env: minimalEnv(),
      label: "ls-minimal-env",
    });
    if (r.dryRun) return { status: "not-run", detail: "dry run" };
    return r.code === 0
      ? {
          status: "pass",
          detail: "sbx works with HOME and a fixed system PATH only",
        }
      : {
          status: "fail",
          detail: `exit ${r.code} with HOME+PATH only: ${r.stderr.trim()}`,
        };
  });

  await run.check(spike, "ls-and-inspect-schema", async () => {
    const made = await createSandbox(run, "schema");
    if (!made.ok) {
      return {
        status: "fail",
        detail: `create failed (exit ${made.result.code}): ${made.result.stderr.trim()}`,
      };
    }
    namesIn(await run.json(["ls", "--json"]), "ls --json");
    const v = await inspect(run, made.name);
    // ADR 0052 4.3: after create the adapter needs no mounts, no
    // secrets, no published ports and the policy, all from inspect.
    const counts = Object.fromEntries(
      [
        ["mounts", /mount/i],
        ["secrets", /secret/i],
        ["ports", /port/i],
      ].map(([what, re]) => [what, countOf(v, re, `inspect ${what}`).total]),
    );
    const parts = Object.entries(counts).map(([k, n]) => `${k}=${n}`);
    const policy = findKeys(v, /policy|network/i);
    if (!policy.length) {
      return {
        status: "fail",
        detail: `${parts.join(", ")}; no policy or network field`,
      };
    }
    await removeSandbox(run, made.name);
    // The sandbox was created with no PATH, no secret and no port, so any
    // of them in inspect is either sbx adding one by default or a field
    // the counter misread; either way a person decides.
    const unexpected = Object.entries(counts).filter(([, n]) => n > 0);
    return {
      status: unexpected.length ? "needs-review" : "pass",
      detail: `${unexpected.length ? `expected none of: ${unexpected.map(([k]) => k).join(", ")}; ` : ""}${parts.join(", ")}; policy fields ${policy.map(([p]) => p).join(", ")}; top-level keys ${Object.keys(v).join(", ")}`,
    };
  });

  await run.check(spike, "create-without-agent", async () => {
    if (!run.template)
      return { status: "not-run", detail: "needs --template-tar" };
    const made = await createSandbox(run, "noagent", {
      template: run.template.ref,
      agent: null,
    });
    return answered(made.result, "create -t <template> with no agent argument");
  });

  await run.check(spike, "ttl-off", async () => {
    const made = await createSandbox(run, "nottl", {
      extra: ["--ttl", "none"],
    });
    const r = made.result;
    let ttl = "";
    if (made.ok && !r.dryRun) {
      ttl = findKeys(await inspect(run, made.name), /ttl|timeout|expire/i)
        .map(([p, x]) => `${p}=${JSON.stringify(x)}`)
        .join(", ");
    }
    const a = answered(r, "create --ttl none");
    return {
      ...a,
      detail: `${a.detail}; inspect ttl fields: ${ttl || "none"}`,
    };
  });

  await run.check(spike, "volume-name-limits", async () => {
    const results = [];
    for (const length of [63, 64]) {
      const prefix = run.manifest.name("v").length - 1;
      const name = run.manifest.name(`vlim${"x".repeat(length - prefix - 4)}`, {
        maxLength: 64,
      });
      run.manifest.add("volumes", name);
      const r = await run.sbx(["volume", "create", name, "--json"]);
      results.push(
        `${name.length} chars: exit ${r.code}${r.code ? ` ${r.stderr.trim().slice(0, 160)}` : ""}`,
      );
    }
    return { status: "needs-review", detail: results.join("; ") };
  });

  // Only answerable where a local volume attaches (SX-1); otherwise the
  // question is moot and the row stays not-run.
  await run.check(
    spike,
    "inspect-shows-volumes",
    async () => {
      const vol = run.manifest.name("vin");
      run.manifest.add("volumes", vol);
      const v = await run.sbx(["volume", "create", vol, "--json"]);
      if (!v.dryRun && v.code !== 0) {
        return { status: "not-run", detail: "no local volume (see SX-1)" };
      }
      const made = await createSandbox(run, "vin", {
        extra: ["-v", `${vol}:/workspace`],
      });
      if (!made.ok)
        return {
          status: "not-run",
          detail: "volume does not attach locally (see SX-1)",
        };
      const inspected = await inspect(run, made.name);
      const fields = findKeys(inspected, /volume|mount/i);
      const named = JSON.stringify(inspected).includes(vol);
      await removeSandbox(run, made.name);
      return {
        status: named ? "pass" : "fail",
        detail: `volume named in inspect: ${named}; fields ${fields.map(([p]) => p).join(", ") || "none"}`,
      };
    },
    { required: false },
  );

  await run.check(spike, "expired-token-no-input", async () =>
    run.options.expectSignedOut
      ? expiredToken(run)
      : {
          status: "not-run",
          detail:
            "run again with --expect-signed-out after revoking the token (README)",
        },
  );
  return spike;
}

// A clear answer: success, or a non-zero exit with a message. A timeout
// or a silent failure is not clear.
function answered(r, what) {
  if (r.dryRun) return { status: "not-run", detail: "dry run" };
  if (r.timedOut)
    return {
      status: "fail",
      detail: `${what}: timed out (prompt despite --no-input?)`,
    };
  if (r.code === 0)
    return { status: "needs-review", detail: `${what}: accepted` };
  return r.stderr.trim()
    ? {
        status: "needs-review",
        detail: `${what}: refused (exit ${r.code}): ${r.stderr.trim().slice(0, 300)}`,
      }
    : { status: "fail", detail: `${what}: exit ${r.code} with no message` };
}

async function expiredToken(run) {
  const results = [];
  for (const argv of [
    ["ls", "--json"],
    ["diagnose", "--json"],
  ]) {
    const r = await run.sbx(argv, { timeoutMs: 60_000 });
    results.push(`${argv[0]}: ${answered(r, argv[0]).detail}`);
  }
  const made = await createSandbox(run, "expired");
  const a = answered(made.result, "create");
  if (made.ok) {
    return {
      status: "fail",
      detail: `create succeeded with an expired token; ${results.join("; ")}`,
    };
  }
  return { status: a.status, detail: `${a.detail}; ${results.join("; ")}` };
}
