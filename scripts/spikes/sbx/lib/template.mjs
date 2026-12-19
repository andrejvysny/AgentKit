// Loading operator-built template tars. `template load` writes per-user
// state, so the harness loads only a tar whose single ref names an
// `aks-spike-` repository that is not loaded yet, records it in the
// manifest first, and removes it in cleanup.

import { existsSync } from "node:fs";
import { isAbsolute } from "node:path";
import { Refused, TEMPLATE_PATTERN } from "./commands.mjs";
import { namesIn } from "./json.mjs";
import { imageTarInfo, splitRef } from "./tar.mjs";

// Validates a tar before anything runs. Throws Refused.
export function inspectTar(path, role) {
  if (!isAbsolute(path) || !existsSync(path)) {
    throw new Refused(`--${role}: ${path} is not an existing absolute path`);
  }
  let info;
  try {
    info = imageTarInfo(path);
  } catch (error) {
    throw new Refused(`--${role}: unreadable tar: ${error.message}`);
  }
  const refs = [...new Set(info.refs.map((r) => splitRef(r).ref))];
  if (refs.length !== 1) {
    throw new Refused(
      `--${role}: the tar must carry exactly one image ref, found ${refs.length} (${info.refs.join(", ") || "none"}); tag it, e.g. docker save aks-spike-sbx:sx`,
    );
  }
  const { repo, ref } = splitRef(refs[0]);
  if (!TEMPLATE_PATTERN.test(repo)) {
    throw new Refused(
      `--${role}: repository ${repo} must start with aks-spike-`,
    );
  }
  if (info.digests.length === 0) {
    throw new Refused(`--${role}: no digest found in the tar`);
  }
  return { path, repo, ref, digests: info.digests, format: info.format, role };
}

// Loads a checked tar. `replacing` allows a repository this run already
// loaded (the SX-5 replacement case); any other existing one refuses.
export async function loadTemplate(run, tar, { replacing = false } = {}) {
  if (!run.dryRun) {
    const existing = namesIn(
      await run.json(["template", "ls", "--json"]),
      "template ls",
    ).map((n) => splitRef(n).repo);
    const ours = run.manifest.data.templates.some((t) => t.repo === tar.repo);
    if (existing.includes(tar.repo) && !(replacing && ours)) {
      throw new Refused(
        `template ${tar.repo} is already loaded and not by this run; the harness will not overwrite it`,
      );
    }
  }
  run.manifest.add("tars", tar.path);
  if (!run.manifest.data.templates.some((t) => t.ref === tar.ref)) {
    run.manifest.add("templates", {
      repo: tar.repo,
      ref: tar.ref,
      role: tar.role,
      digests: tar.digests,
    });
  }
  const result = await run.sbx(["template", "load", tar.path], {
    timeoutMs: 900_000,
    label: `template-load-${tar.role}`,
  });
  return { ...tar, loaded: result.dryRun || result.code === 0, result };
}
