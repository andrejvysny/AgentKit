// Strict reading of `sbx --json` output. A field a check depends on that
// is absent or has an unexpected type fails the check; it never reads as
// empty (ADR 0052 4.2 step 7).

export class DryRun extends Error {
  constructor() {
    super("dry run: no output to read");
    this.name = "DryRun";
  }
}

export class Malformed extends Error {
  constructor(message) {
    super(message);
    this.name = "Malformed";
  }
}

export function parseJson(result, what) {
  if (result.dryRun) throw new DryRun();
  if (result.code !== 0) {
    throw new Malformed(
      `${what}: exit ${result.code}: ${result.stderr.trim().slice(0, 400)}`,
    );
  }
  if (result.overflow) throw new Malformed(`${what}: output over the bound`);
  try {
    return JSON.parse(result.stdout);
  } catch (error) {
    throw new Malformed(`${what}: not JSON (${error.message})`);
  }
}

// Every [path, value] whose last key matches `pattern`, depth first.
export function findKeys(value, pattern, path = []) {
  const out = [];
  if (value && typeof value === "object") {
    for (const [key, child] of Object.entries(value)) {
      const here = [...path, key];
      if (pattern.test(key)) out.push([here.join("."), child]);
      out.push(...findKeys(child, pattern, here));
    }
  }
  return out;
}

// Every string anywhere in `value` that matches `pattern`.
export function findStrings(value, pattern) {
  if (typeof value === "string") return pattern.test(value) ? [value] : [];
  if (value && typeof value === "object") {
    return Object.values(value).flatMap((v) => findStrings(v, pattern));
  }
  return [];
}

// The single field matching `pattern` must exist and be an array or an
// object; returns its entry count. Zero matches, several matches with
// different counts, or another type all throw.
export function countOf(value, pattern, what) {
  const hits = findKeys(value, pattern).filter(
    ([, v]) => v !== null && typeof v === "object",
  );
  if (hits.length === 0) {
    const any = findKeys(value, pattern);
    throw new Malformed(
      any.length
        ? `${what}: ${any.map(([p, v]) => `${p}=${JSON.stringify(v)}`).join(", ")} is not a list`
        : `${what}: no field matching ${pattern}`,
    );
  }
  const counts = hits.map(([, v]) =>
    Array.isArray(v) ? v.length : Object.keys(v).length,
  );
  return { total: counts.reduce((a, b) => a + b, 0), paths: hits };
}

// Names of the sandboxes (or volumes, templates) in a list reply. The
// shape is unknown before SX-6, so accept an array of objects with a
// `name`-like key, or an object holding exactly one such array.
export function namesIn(value, what) {
  const list = Array.isArray(value)
    ? value
    : (() => {
        const arrays = Object.values(value ?? {}).filter(Array.isArray);
        if (arrays.length !== 1) {
          throw new Malformed(
            `${what}: expected one list, found ${arrays.length}`,
          );
        }
        return arrays[0];
      })();
  return list.map((entry, i) => {
    if (typeof entry === "string") return entry;
    const key = Object.keys(entry ?? {}).find((k) =>
      /^(name|Name|sandbox|repository|Repository|ref|reference)$/.test(k),
    );
    if (!key || typeof entry[key] !== "string") {
      throw new Malformed(`${what}: entry ${i} has no name field`);
    }
    return entry[key];
  });
}

export const SEMVER = /(?<![\d.])(\d+)\.(\d+)\.(\d+)(?![\d.])/;

export function compareVersions(a, b) {
  const pa = a.match(SEMVER);
  const pb = b.match(SEMVER);
  if (!pa || !pb) throw new Malformed(`not a version: ${a} / ${b}`);
  for (let i = 1; i <= 3; i++) {
    const d = Number(pa[i]) - Number(pb[i]);
    if (d !== 0) return Math.sign(d);
  }
  return 0;
}

// The client version from `sbx version --json`: the one field whose key
// says version and whose value is semver, preferring a client entry.
export function clientVersion(value) {
  const hits = findKeys(value, /version/i).filter(
    ([, v]) => typeof v === "string" && SEMVER.test(v),
  );
  if (hits.length === 0) throw new Malformed("version: no semver field");
  const client = hits.filter(([p]) => /client|cli/i.test(p));
  const pick = client.length ? client : hits;
  const distinct = new Set(pick.map(([, v]) => v.match(SEMVER)[0]));
  if (distinct.size !== 1) {
    throw new Malformed(
      `version: ambiguous (${pick.map(([p, v]) => `${p}=${v}`).join(", ")})`,
    );
  }
  return [...distinct][0];
}

// Canonical JSON: keys sorted, so two snapshots compare by content.
export function canonical(value) {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value && typeof value === "object") {
    return `{${Object.keys(value)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`)
      .join(",")}}`;
  }
  return JSON.stringify(value);
}
