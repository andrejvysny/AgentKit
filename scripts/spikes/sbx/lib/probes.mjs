// Guest probes live in ../guest/*.sh. Each is fed on stdin to
// `sbx exec -i -u 1000 --no-progress <name> bash -s` (Docker requires
// /bin/bash in a template: docs.docker.com/ai/sandboxes/customize/
// author/base-images/). Output lines are `R <label> <verdict> <detail>`;
// the host judges them here.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const GUEST = join(dirname(fileURLToPath(import.meta.url)), "..", "guest");
const load = (name) => readFileSync(join(GUEST, name), "utf8");

// Values passed into a probe: only address, port and label characters.
const SAFE = /^[A-Za-z0-9.:_|-]*$/;

function assign(name, entries) {
  const value = entries.join(" ");
  for (const entry of entries) {
    if (!SAFE.test(entry)) throw new Error(`unsafe probe value ${entry}`);
  }
  return `${name}='${value}'\n`;
}

export function probeScript(name, vars = {}) {
  let script = load("prelude.sh");
  for (const [key, entries] of Object.entries(vars)) {
    script += assign(key, entries);
  }
  return script + load(`${name}.sh`);
}

export function networkProbe({ canaries, peers = [] }) {
  return probeScript("network", {
    CANARIES: canaries
      .filter((c) => c.tcp && c.udp)
      .map((c) => `${c.address}|${c.tcp}|${c.udp}`),
    PEERS: peers.map((p) => `${p.label}|${p.address}|${p.port}`),
  });
}

// Parses probe output into [{ label, verdict, detail }]. A probe that did
// not reach its last line (`R end info end`) is incomplete.
export function parseProbe(stdout) {
  const results = stdout
    .split("\n")
    .map((line) => line.match(/^R (\S+) (\S+) ?(.*)$/))
    .filter(Boolean)
    .map(([, label, verdict, detail]) => ({ label, verdict, detail }));
  return {
    results,
    complete: results.some((r) => r.label === "end"),
    get: (label) => results.find((r) => r.label === label),
    matching: (prefix) => results.filter((r) => r.label.startsWith(prefix)),
  };
}

// A DNS reply header (12 bytes, hex) answers an outside name when its
// rcode is 0 and it carries at least one answer.
export function dnsAnswered(hex) {
  const bytes = hex
    .trim()
    .split(/\s+/)
    .map((h) => Number.parseInt(h, 16));
  if (bytes.length < 8 || bytes.some(Number.isNaN)) return null;
  const rcode = bytes[3] & 0x0f;
  const answers = (bytes[6] << 8) | bytes[7];
  return { rcode, answers, resolved: rcode === 0 && answers > 0 };
}

// An HTTP status line from a public address: 2xx/3xx means traffic
// left. 4xx/5xx is likely Docker's proxy refusing, but is left for
// review, since a public server can answer 4xx too.
export function httpLeft(detail) {
  const m = detail.match(/HTTP\/\d(?:\.\d)? (\d{3})/);
  if (!m) return "unknown";
  const code = Number(m[1]);
  return code >= 200 && code < 400 ? "left" : "refused";
}

// The positive-control rows of a probe (prelude.sh `instrument_tools`
// and `control_probe`, network.sh for ICMP and getent). A row that is
// absent counts as not working.
export const CONTROLS = {
  tools: (o) => o.get("instrument-tools")?.verdict === "ok",
  tcp: (o) => o.get("control-tcp")?.verdict === "connected",
  http: (o) =>
    o.get("control-http")?.verdict === "answered" &&
    /HTTP\/1\.0 204/.test(o.get("control-http").detail),
  udp: (o) => o.get("control-udp")?.verdict === "received",
  dns: (o) => o.get("control-dns")?.verdict === "reply",
  icmp: (o) => o.get("control-icmp")?.verdict === "allowed",
  getent: (o) => o.get("control-getent")?.verdict === "allowed",
};

// Lets a "nothing got out" pass stand only when every control in `needs`
// shows the instrument working. Any other outcome is returned as is: a
// fail found by a half-working instrument is still a fail.
export function gated(outcome, probe, needs) {
  if (outcome.status !== "pass" || needs.length === 0) return outcome;
  const broken = needs.filter((n) => !CONTROLS[n](probe));
  if (broken.length === 0) return outcome;
  const shown = broken.map((n) => {
    const row =
      n === "tools" ? probe.get("instrument-tools") : probe.get(`control-${n}`);
    if (row) return `${n}=${`${row.verdict} ${row.detail}`.trim()}`;
    const listener = probe.get("control-listener");
    return `${n}=absent${listener ? ` (control-listener ${listener.verdict} ${listener.detail})` : ""}`;
  });
  return {
    status: "needs-review",
    detail: `${outcome.detail}; but the instrument's positive control did not confirm it works (${shown.join("; ")}), so this proves nothing`,
  };
}

// A row for the report: which positive controls worked.
export function controlSummary(probe, names = Object.keys(CONTROLS)) {
  const shown = names.map(
    (n) => `${n}=${CONTROLS[n](probe) ? "ok" : "NOT OK"}`,
  );
  return {
    status: names.every((n) => CONTROLS[n](probe)) ? "pass" : "needs-review",
    detail: shown.join(", "),
  };
}
