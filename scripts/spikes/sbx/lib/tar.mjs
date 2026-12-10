// Reads an image tar's own references and digests without loading it,
// so the harness can refuse a tar whose repository would overwrite a
// template that is not the harness's (ADR 0052 4.4) and so SX-5 knows
// which digests to look for. Handles docker-archive (manifest.json) and
// OCI layout (index.json); reads only the small top-level files.

import { createHash } from "node:crypto";
import { closeSync, fstatSync, openSync, readSync } from "node:fs";

const WANTED = new Set(["manifest.json", "index.json", "oci-layout"]);

function readEntries(path) {
  const fd = openSync(path, "r");
  const files = {};
  try {
    const size = fstatSync(fd).size;
    let pos = 0;
    const header = Buffer.alloc(512);
    while (pos + 512 <= size) {
      readSync(fd, header, 0, 512, pos);
      if (header.every((b) => b === 0)) break;
      const name = header.toString("utf8", 0, 100).replace(/\0.*$/s, "");
      const prefix = header.toString("utf8", 345, 500).replace(/\0.*$/s, "");
      const full = (prefix ? `${prefix}/${name}` : name).replace(/^\.\//, "");
      const length = Number.parseInt(
        header.toString("utf8", 124, 136).replace(/\0.*$/s, "").trim() || "0",
        8,
      );
      if (!Number.isFinite(length) || length < 0) {
        throw new Error(`${path}: bad tar header at ${pos}`);
      }
      const type = String.fromCharCode(header[156] || 48);
      pos += 512;
      if ((type === "0" || type === "\0") && WANTED.has(full)) {
        if (length > 4 << 20) throw new Error(`${path}: ${full} too large`);
        const data = Buffer.alloc(length);
        readSync(fd, data, 0, length, pos);
        files[full] = data;
      }
      pos += Math.ceil(length / 512) * 512;
    }
  } finally {
    closeSync(fd);
  }
  return files;
}

const sha = (bytes) =>
  `sha256:${createHash("sha256").update(bytes).digest("hex")}`;

// { refs: ["repo:tag", ...], digests: ["sha256:...", ...], format }
export function imageTarInfo(path) {
  const files = readEntries(path);
  const refs = new Set();
  const digests = new Set();
  let format = "unknown";
  if (files["index.json"]) {
    format = "oci";
    const index = JSON.parse(files["index.json"].toString("utf8"));
    digests.add(sha(files["index.json"]));
    for (const m of index.manifests ?? []) {
      if (typeof m.digest === "string") digests.add(m.digest);
      const a = m.annotations ?? {};
      for (const key of [
        "io.containerd.image.name",
        "org.opencontainers.image.ref.name",
      ]) {
        if (typeof a[key] === "string" && a[key].includes(":"))
          refs.add(a[key]);
      }
    }
  }
  if (files["manifest.json"]) {
    format = format === "oci" ? "oci+docker" : "docker";
    const manifest = JSON.parse(files["manifest.json"].toString("utf8"));
    for (const entry of Array.isArray(manifest) ? manifest : []) {
      for (const tag of entry.RepoTags ?? []) refs.add(tag);
      const config = String(entry.Config ?? "").match(/([0-9a-f]{64})/);
      if (config) digests.add(`sha256:${config[1]}`);
    }
  }
  return { refs: [...refs], digests: [...digests], format };
}

// `docker.io/library/aks-spike-x:sx` -> { repo: "aks-spike-x", ref }
export function splitRef(ref) {
  const noDigest = ref.split("@")[0];
  const last = noDigest.split("/").at(-1) ?? "";
  const [repo, tag = "latest"] = last.split(":");
  return { repo, tag, ref: `${repo}:${tag}` };
}
