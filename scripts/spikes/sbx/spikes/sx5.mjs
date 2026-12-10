// SX-5: is the running sandbox's image verifiable host-side (H-7)?
// ADR 0052 4.3 "Image", 4.5 row H-7, 4.8.

import { parseJson } from "../lib/json.mjs";
import { loadTemplate } from "../lib/template.mjs";
import {
  createSandbox,
  digestsIn,
  inspect,
  removeSandbox,
} from "../lib/sandbox.mjs";

export const QUESTION =
  "Does --template accept image@sha256, does template load keep the digest, and can the digest of a running sandbox's image be read host-side?";

const ZERO = `sha256:${"0".repeat(64)}`;

export async function sx5(run) {
  const spike = run.spike("SX-5", QUESTION);
  const t = run.template;
  if (!t) {
    for (const id of [
      "template-loaded",
      "template-keeps-digest",
      "create-by-digest",
      "running-digest-host-side",
      "wrong-digest-refused",
    ]) {
      await run.check(spike, id, async () => ({
        status: "not-run",
        detail: "needs --template-tar",
      }));
    }
    return spike;
  }

  await run.check(spike, "template-loaded", async () =>
    t.loaded
      ? {
          status: "pass",
          detail: `${t.ref} (${t.format}); tar digests ${t.digests.join(", ")}`,
        }
      : {
          status: "fail",
          detail: `template load exit ${t.result.code}: ${t.result.stderr.trim()}`,
        },
  );

  await run.check(spike, "template-keeps-digest", async () => {
    const shown = digestsIn(
      parseJson(
        await run.sbx(["template", "inspect", t.ref, "--json"]),
        "template inspect",
      ),
    );
    const match = shown.filter((d) => t.digests.includes(d));
    return match.length
      ? { status: "pass", detail: `template inspect shows ${match.join(", ")}` }
      : {
          status: "fail",
          detail: `template inspect digests ${shown.join(", ") || "none"} match none of the tar's`,
        };
  });

  let running = null;
  await run.check(spike, "create-by-digest", async () => {
    const tried = [];
    for (const [i, digest] of t.digests.entries()) {
      const made = await createSandbox(run, `dg${i}`, {
        template: `${t.repo}@${digest}`,
      });
      tried.push(`${digest.slice(0, 19)}: exit ${made.result.code}`);
      if (made.ok) {
        running = { name: made.name, digest };
        return { status: "pass", detail: `created from ${t.repo}@${digest}` };
      }
      await removeSandbox(run, made.name);
    }
    return {
      status: "fail",
      detail: `no digest form accepted: ${tried.join("; ")}`,
    };
  });

  await run.check(spike, "running-digest-host-side", async () => {
    const name = running?.name ?? (await fallback(run, t));
    const shown = digestsIn(await inspect(run, name));
    const match = shown.filter((d) => t.digests.includes(d));
    return match.length
      ? { status: "pass", detail: `inspect ${name} shows ${match.join(", ")}` }
      : {
          status: "fail",
          detail: `inspect shows ${shown.join(", ") || "no digest"}`,
        };
  });

  await run.check(spike, "wrong-digest-refused", async () => {
    const made = await createSandbox(run, "dgbad", {
      template: `${t.repo}@${ZERO}`,
    });
    return wrongDigest(made, running);
  });

  // A second `template load` under the same name must not change what a
  // running sandbox reports (the template name is per-user state).
  await run.check(
    spike,
    "replacement-visible",
    async () => {
      if (!run.templateAlt)
        return { status: "not-run", detail: "needs --template-tar-alt" };
      if (!running)
        return { status: "not-run", detail: "no sandbox created by digest" };
      const alt = await loadTemplate(run, run.templateAlt, { replacing: true });
      if (!alt.loaded)
        return { status: "fail", detail: `alt load exit ${alt.result.code}` };
      const shown = digestsIn(await inspect(run, running.name));
      const byOld = await createSandbox(run, "dgold", {
        template: `${t.repo}@${running.digest}`,
      });
      return {
        status: shown.includes(running.digest) ? "needs-review" : "fail",
        detail: `after replacing ${t.ref}: running sandbox shows ${shown.join(", ")}; create by the old digest exit ${byOld.result.code}`,
      };
    },
    { required: false },
  );
  return spike;
}

async function fallback(run, t) {
  const made = await createSandbox(run, "dgtag", { template: t.ref });
  return made.name;
}

// A refusal proves digest checking only when a create by the right
// digest worked (so digest references are supported at all) and the
// refusal names a missing image or digest, not a quota, flag or
// network error.
export function wrongDigest(made, running) {
  const r = made.result;
  const text = `${r.stderr ?? ""} ${r.stdout ?? ""}`.trim();
  if (made.ok && !r.dryRun) {
    return {
      status: "fail",
      detail: "a sandbox was created from a digest no image has",
    };
  }
  if (!running) {
    return {
      status: "needs-review",
      detail: `exit ${r.code}, but no create by a real digest worked, so this refusal may not be about the digest: ${text}`,
    };
  }
  if (!/not found|no such|unknown|does not exist|digest|manifest/i.test(text)) {
    return {
      status: "needs-review",
      detail: `exit ${r.code} without naming a missing image or digest: ${text}`,
    };
  }
  return { status: "pass", detail: `refused: exit ${r.code} ${text}` };
}
