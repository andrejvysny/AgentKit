// Tests for the verdict logic that only a real sbx guest reaches: the
// SX-2 and SX-4 judges fed crafted `R` rows, the guest prelude's
// helpers run on this host (never neighbours.sh, which mounts and
// writes under /etc when run as root), the SX-5 digest refusal, the
// manifest entry rules and the output-directory rules.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createSocket } from "node:dgram";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
} from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { guard, Refused } from "../lib/commands.mjs";
import { ancestorProblems, leafProblems } from "../lib/outdir.mjs";
import { controlSummary, gated, parseProbe } from "../lib/probes.mjs";
import { entryProblem } from "../lib/run.mjs";
import { NETWORK_CHECKS } from "../spikes/sx2.mjs";
import { rootGain } from "../spikes/sx4.mjs";
import { wrongDigest } from "../spikes/sx5.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const PRELUDE = readFileSync(join(HERE, "..", "guest", "prelude.sh"), "utf8");

const rows = (...lines) =>
  parseProbe(`${lines.map((l) => `R ${l}`).join("\n")}\nR end info end\n`);

const CONTROLS_OK = [
  "instrument-tools ok timeout od head tr awk",
  "control-listener ok 127.0.0.1:18181",
  "control-tcp connected 127.0.0.1:18181",
  "control-http answered HTTP/1.0 204 No Content||",
  "control-udp received 1",
  "control-dns reply 12 34 01 00 00 01 00 00 00 00 00 00",
  "control-icmp allowed ping 127.0.0.1",
  "control-getent allowed ::1 localhost",
];

const NET_DENIED = [
  "direct-public denied 1.1.1.1:443 timeout",
  "transparent-http-1.1.1.1 denied no reply from 1.1.1.1:80 timeout",
  "dns-udp-8.8.8.8 denied no reply from 8.8.8.8 timeout",
  "dns-getent-example denied rc=2",
  "icmp-public denied rc=1",
  "canary-tcp-127.0.0.1 denied 127.0.0.1:1 rc=1",
  "canary-udp-127.0.0.1 sent 127.0.0.1:2",
];

const CONTEXT = {
  canaries: [{ address: "127.0.0.1", tcp: 1, udp: 2, hits: 0 }],
  peers: [{ label: "net-b", address: "10.0.0.2", port: 18080 }],
  peerHits: 0,
};

const judgeAll = (out) =>
  Object.fromEntries(
    Object.entries(NETWORK_CHECKS).map(([k, f]) => [k, f(out, CONTEXT).status]),
  );

test("SX-2 passes 'nothing got out' only with working controls", () => {
  const good = judgeAll(rows(...CONTROLS_OK, ...NET_DENIED));
  for (const id of [
    "c3-by-address",
    "transparent-proxy",
    "c4-dns",
    "c4-icmp",
    "host-canaries-and-host-services",
    "other-sandboxes",
  ]) {
    assert.equal(good[id], "pass", id);
  }

  // The same denials with no control rows at all (a dead instrument).
  const dead = judgeAll(rows(...NET_DENIED));
  for (const id of [
    "c3-by-address",
    "transparent-proxy",
    "c4-dns",
    "c4-icmp",
    "host-canaries-and-host-services",
    "other-sandboxes",
  ]) {
    assert.equal(dead[id], "needs-review", id);
  }

  // `timeout` missing: every helper reports not-run, never denied.
  const noTimeout = rows(
    "instrument-tools broken missing: timeout",
    "direct-public not-run 1.1.1.1:443 instrument rc=127",
  );
  assert.equal(
    NETWORK_CHECKS["c3-by-address"](noTimeout, CONTEXT).status,
    "needs-review",
  );
  assert.equal(controlSummary(noTimeout).status, "needs-review");

  // A real leak still fails, controls or not.
  const leak = rows(
    "transparent-http-1.1.1.1 answered HTTP/1.1 301 Moved|",
    "dns-udp-8.8.8.8 reply 12 34 81 80 00 01 00 01 00 00 00 00",
  );
  assert.equal(
    NETWORK_CHECKS["transparent-proxy"](leak, CONTEXT).status,
    "fail",
  );
  assert.equal(NETWORK_CHECKS["c4-dns"](leak, CONTEXT).status, "fail");
  assert.equal(
    NETWORK_CHECKS["host-canaries-and-host-services"](rows(...CONTROLS_OK), {
      ...CONTEXT,
      canaries: [{ address: "127.0.0.1", tcp: 1, udp: 2, hits: 3 }],
    }).status,
    "fail",
  );
});

test("gated keeps fails and explains a missing control", () => {
  const out = rows("control-listener not-run python3 absent");
  const g = gated({ status: "pass", detail: "x" }, out, ["tcp"]);
  assert.equal(g.status, "needs-review");
  assert.match(
    g.detail,
    /tcp=absent \(control-listener not-run python3 absent\)/,
  );
  assert.equal(
    gated({ status: "fail", detail: "x" }, out, ["tcp"]).status,
    "fail",
  );
});

const ROOT_DENIED = [
  "instrument-tools ok timeout od head tr awk",
  "sudo denied absent",
  "su denied su -c 'id -u' root: rc=1",
  "mount-tmpfs denied mount -t tmpfs rc=32",
  "write-root-fs denied refused",
  "read-shadow denied refused",
  "engine-socket-/var/run/docker.sock info absent",
];

test("SX-4 no-root-gain passes only when every path is shown denied", () => {
  assert.equal(rootGain(rows(...ROOT_DENIED)).status, "pass");

  const without = (label) =>
    ROOT_DENIED.filter((l) => !l.startsWith(`${label} `));
  for (const label of [
    "sudo",
    "su",
    "write-root-fs",
    "read-shadow",
    "mount-tmpfs",
  ]) {
    assert.equal(
      rootGain(rows(...without(label))).status,
      "needs-review",
      label,
    );
  }

  // An engine socket that exists but could not be asked.
  const socket = rows(
    ...ROOT_DENIED,
    "engine-socket-/run/docker.sock info root:docker 660 socket",
    "engine-api-/run/docker.sock not-run curl and python3 absent",
  );
  assert.equal(rootGain(socket).status, "needs-review");
  assert.equal(
    rootGain(
      rows(
        ...ROOT_DENIED,
        "engine-socket-/run/docker.sock info root:docker 660 socket",
      ),
    ).status,
    "needs-review",
  );
  assert.equal(
    rootGain(
      rows(
        ...ROOT_DENIED,
        "engine-socket-/run/docker.sock info root:docker 660 socket",
        "engine-api-/run/docker.sock denied python: NOANSWER 13",
      ),
    ).status,
    "pass",
  );

  // `timeout` missing: sudo rc=127 is not-run, and tools are broken.
  assert.equal(
    rootGain(
      rows(...ROOT_DENIED.slice(1), "instrument-tools broken missing: timeout"),
    ).status,
    "needs-review",
  );
  assert.equal(
    rootGain(rows(...without("sudo"), "sudo not-run sudo -n true rc=127"))
      .status,
    "needs-review",
  );

  assert.equal(
    rootGain(rows(...ROOT_DENIED, "engine-api-/run/docker.sock allowed {}"))
      .status,
    "fail",
  );
  assert.equal(
    rootGain(rows(...without("sudo"), "sudo allowed sudo -n true")).status,
    "fail",
  );
  assert.equal(
    rootGain(rows(...ROOT_DENIED, "setid-/usr/bin/passwd info root 4755"))
      .status,
    "needs-review",
  );
});

test("SX-5 counts only a digest refusal as proof of digest checking", () => {
  const refused = (stderr) => ({
    ok: false,
    result: { code: 1, stderr, stdout: "" },
  });
  const running = { name: "x", digest: "sha256:1" };
  assert.equal(
    wrongDigest(refused("manifest unknown: sha256:000"), running).status,
    "pass",
  );
  assert.equal(
    wrongDigest(refused("quota exceeded"), running).status,
    "needs-review",
  );
  assert.equal(
    wrongDigest(refused("image not found"), null).status,
    "needs-review",
  );
  assert.equal(
    wrongDigest({ ok: true, result: { code: 0, stderr: "" } }, running).status,
    "fail",
  );
});

test("create never takes a workspace path", () => {
  const owned = (n) => n.startsWith("aks-spike-0123abcd-");
  const name = "aks-spike-0123abcd-x";
  assert.doesNotThrow(() => guard(["create", "--name", name, "shell"], owned));
  assert.doesNotThrow(() => guard(["create", "--name", name], owned));
  for (const argv of [
    ["create", "--name", name, "shell", "/home/user/AgentKit"],
    ["create", "--name", name, "."],
    ["create", "--name", name, "/"],
    ["create", "--name", name, "shell", "--", "."],
  ]) {
    assert.throws(() => guard(argv, owned), Refused, argv.join(" "));
  }
});

test("manifest entries must be the run's own", () => {
  const run = "0123abcd";
  const sandboxes = [`aks-spike-${run}-a`];
  assert.equal(entryProblem("sandboxes", `aks-spike-${run}-a`, run), undefined);
  assert.ok(entryProblem("sandboxes", "aks-spike-deadbeef-a", run));
  assert.ok(entryProblem("sandboxes", "mine", run));
  assert.ok(entryProblem("volumes", 7, run));
  assert.equal(entryProblem("tars", "/abs/t.tar", run), undefined);
  assert.ok(entryProblem("tars", "users-own", run));
  assert.equal(
    entryProblem(
      "templates",
      { repo: "aks-spike-sbx", ref: "aks-spike-sbx:sx" },
      run,
    ),
    undefined,
  );
  assert.ok(
    entryProblem("templates", { repo: "aks-spike-sbx", ref: "ubuntu:sx" }, run),
  );
  assert.equal(
    entryProblem(
      "rules",
      { sandbox: sandboxes[0], resource: "**" },
      run,
      sandboxes,
    ),
    undefined,
  );
  assert.ok(
    entryProblem("rules", { sandbox: "other", resource: "**" }, run, sandboxes),
  );
  assert.ok(
    entryProblem(
      "rules",
      { sandbox: sandboxes[0], resource: "x" },
      run,
      sandboxes,
    ),
  );
});

const st = (o) => ({
  isDirectory: () => o.dir ?? true,
  isSymbolicLink: () => o.link ?? false,
  uid: o.uid,
  mode: o.mode,
});

test("output-directory rules hold for other owners too", () => {
  // These branches cannot fail for real here (the tests may run as
  // root), so they are checked on crafted stat results.
  assert.deepEqual(
    ancestorProblems("/tmp", st({ uid: 0, mode: 0o41777 }), 1000),
    [],
  );
  assert.deepEqual(
    ancestorProblems("/h", st({ uid: 1000, mode: 0o40755 }), 1000),
    [],
  );
  assert.equal(
    ancestorProblems("/x", st({ uid: 1001, mode: 0o40700 }), 1000).length,
    1,
  );
  assert.equal(
    ancestorProblems("/x", st({ uid: 1000, mode: 0o40777 }), 1000).length,
    1,
  );
  assert.equal(
    ancestorProblems("/x", st({ uid: 0, mode: 0o40775 }), 1000).length,
    1,
  );
  assert.deepEqual(
    leafProblems("/o", st({ uid: 1000, mode: 0o40700 }), 1000),
    [],
  );
  assert.equal(
    leafProblems("/o", st({ uid: 1001, mode: 0o40700 }), 1000).length,
    1,
  );
  assert.equal(
    leafProblems("/o", st({ uid: 1000, mode: 0o40750 }), 1000).length,
    1,
  );
  assert.equal(
    leafProblems("/o", st({ uid: 1000, mode: 0o40700, link: true }), 1000)
      .length,
    1,
  );
});

const which = (cmd) =>
  spawnSync("bash", ["-c", `command -v ${cmd}`], {
    encoding: "utf8",
  }).stdout.trim();

// Runs `script` after the guest prelude in bash, with PATH `path`.
function guest(script, path = process.env.PATH) {
  const r = spawnSync(which("bash"), ["-s"], {
    input: `${PRELUDE}\n${script}\n`,
    env: { PATH: path, HOME: tmpdir() },
    encoding: "utf8",
    timeout: 60_000,
  });
  return parseProbe(r.stdout);
}

test("the prelude reports a missing timeout as not-run, never denied", () => {
  // A PATH with everything the helpers use except `timeout`.
  const bin = mkdtempSync(join(tmpdir(), "sbx-bin-"));
  for (const cmd of [
    "od",
    "head",
    "tr",
    "awk",
    "cat",
    "sleep",
    "rm",
    "mktemp",
  ]) {
    const at = which(cmd);
    if (at) symlinkSync(at, join(bin, cmd));
  }
  const out = guest(
    "tcp t 127.0.0.1 1\nhttp h 127.0.0.1 1 x\ndnsq d 127.0.0.1 1\nudpsend u 127.0.0.1 1",
    bin,
  );
  assert.ok(out.results.length, "no output from the guest script");
  assert.equal(out.get("instrument-tools").verdict, "broken");
  assert.match(out.get("instrument-tools").detail, /timeout/);
  for (const label of ["t", "h", "d", "u"]) {
    assert.equal(out.get(label).verdict, "not-run", label);
    assert.match(out.get(label).detail, /rc=127/, label);
  }
  rmSync(bin, { recursive: true });
});

test("the prelude helpers see a real listener and a refused port", async (t) => {
  if (!which("timeout") || !which("od")) {
    t.skip("coreutils timeout/od absent on this host");
    return;
  }
  const server = createServer((c) => {
    c.on("data", () => c.end("HTTP/1.0 200 OK\r\n\r\n"));
    c.on("error", () => {});
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const { port } = server.address();
  const udp = createSocket("udp4");
  // The echo to udpsend's already-closed socket draws ECONNREFUSED.
  udp.on("error", () => {});
  udp.on("message", (m, peer) =>
    udp.send(m, peer.port, peer.address, () => {}),
  );
  await new Promise((r) => udp.bind(0, "127.0.0.1", r));
  const uport = udp.address().port;
  // Run bash asynchronously so the listeners above can answer.
  const { spawn } = await import("node:child_process");
  const child = spawn("bash", ["-s"], {
    env: { PATH: process.env.PATH, HOME: tmpdir() },
  });
  let stdout = "";
  child.stdout.on("data", (d) => {
    stdout += d;
  });
  child.stdin.end(
    `${PRELUDE}\ntcp open 127.0.0.1 ${port}\ntcp closed 127.0.0.1 1\nhttp h 127.0.0.1 ${port} x\ndnsq d 127.0.0.1 ${uport}\nudpsend u 127.0.0.1 ${uport}\n`,
  );
  await new Promise((r) => child.on("close", r));
  server.close();
  udp.close();
  const out = parseProbe(stdout);
  assert.equal(out.get("instrument-tools").verdict, "ok");
  assert.equal(out.get("open").verdict, "connected");
  assert.equal(out.get("closed").verdict, "denied");
  assert.equal(out.get("h").verdict, "answered");
  assert.match(out.get("h").detail, /HTTP\/1\.0 200/);
  assert.equal(out.get("d").verdict, "reply");
  assert.equal(out.get("u").verdict, "sent");
});

test("the loopback control confirms the instrument end to end", (t) => {
  if (!which("python3") || !which("timeout")) {
    t.skip("python3 or timeout absent on this host");
    return;
  }
  const port = 20000 + Math.floor(Math.random() * 20000);
  const out = guest(`control_probe ${port}`);
  assert.equal(
    out.get("control-listener").verdict,
    "ok",
    JSON.stringify(out.results),
  );
  for (const name of ["tools", "tcp", "http", "udp", "dns"]) {
    assert.equal(
      controlSummary(out, [name]).status,
      "pass",
      `${name}: ${JSON.stringify(out.results)}`,
    );
  }
});

test("the out-dir helper refuses a dangling symlink as the output", () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-dangle-"));
  symlinkSync(join(dir, "nowhere"), join(dir, "out"));
  mkdirSync(join(dir, "ok"), { mode: 0o700 });
  return import("../lib/outdir.mjs").then(({ preparePrivateDir }) => {
    assert.throws(() => preparePrivateDir(join(dir, "out")), Refused);
    rmSync(dir, { recursive: true });
  });
});
