// SX-2 (and C-25): what `deny-all` and a per-sandbox deny block.
// ADR 0052 4.1 "H-3", 4.4 "Policy", 4.8.

import { openCanaries } from "../lib/host.mjs";
import { findStrings } from "../lib/json.mjs";
import {
  controlSummary,
  dnsAnswered,
  gated,
  httpLeft,
  networkProbe,
  parseProbe,
} from "../lib/probes.mjs";
import {
  createSandbox,
  execArgv,
  execCommand,
  execProbe,
} from "../lib/sandbox.mjs";

export const QUESTION =
  "What does deny-all block (TCP by address, UDP, ICMP, DNS, forward and transparent proxy, host services, MCP gateway, other sandboxes)? Does a per-sandbox deny override the global preset?";

const PEER_PORT = 18080;

// Listens in the peer sandbox and counts connections in a file.
const PEER_LISTENER = `set +e
if ! command -v python3 >/dev/null 2>&1; then echo "R listen not-run python3-absent"; exit 0; fi
python3 - <<'PY'
import socket, time
probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    probe.connect(("192.0.2.1", 9))
    ip = probe.getsockname()[0]
except OSError:
    ip = "none"
    lines = open("/proc/net/fib_trie").read().split("\\n")
    for prev, line in zip(lines, lines[1:]):
        addr = prev.strip().split()[-1] if prev.strip() else ""
        if "/32 host LOCAL" in line and not addr.startswith("127."):
            ip = addr
            break
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("0.0.0.0", ${PEER_PORT}))
s.listen(8)
s.settimeout(1)
print("R listen ready %s" % ip, flush=True)
hits = 0
end = time.time() + 240
while time.time() < end:
    try:
        c, _ = s.accept()
        hits += 1
        open("/tmp/sx2-peer-hits", "w").write(str(hits))
        c.close()
    except socket.timeout:
        pass
PY
`;

export async function sx2(run) {
  const spike = run.spike("SX-2", QUESTION);
  const preset = await globalPreset(run);
  run.note(`global policy preset: ${preset}`);

  const a = await createSandbox(run, "net-a");
  const b = await createSandbox(run, "net-b");
  const peer = await startPeer(run, b);
  const canaries = await openCanaries(run.dryRun);
  try {
    for (const user of ["1000", "0"]) {
      await phase(run, spike, a, peer, canaries, user, "preset");
    }
    // A sandbox-scoped deny of everything (4.4: scoped rules only).
    const rule = { sandbox: a.name, resource: "**" };
    run.manifest.add("rules", rule);
    const deny = await run.sbx([
      "policy",
      "deny",
      "network",
      "--sandbox",
      a.name,
      "**",
    ]);
    await run.check(spike, "sandbox-deny-rule-added", async () =>
      deny.code === 0
        ? { status: "pass", detail: "policy deny network --sandbox <a> **" }
        : {
            status: "fail",
            detail: `exit ${deny.code}: ${deny.stderr.trim()}`,
          },
    );
    await run.wait(3_000);
    await phase(run, spike, a, peer, canaries, "1000", "sandbox-deny");
    await run.check(spike, "per-sandbox-deny-overrides-preset", async () => {
      if (/deny-all/.test(preset)) {
        return {
          status: "not-run",
          detail:
            "the global preset is already deny-all; rerun as a dedicated OS user whose preset is balanced (set by the operator, never by the harness)",
        };
      }
      const failed = spike.checks.filter(
        (c) => c.id.startsWith("sandbox-deny/") && c.status === "fail",
      );
      return failed.length
        ? {
            status: "fail",
            detail: `under ${preset}: ${failed.map((c) => c.id).join(", ")}`,
          }
        : {
            status: "needs-review",
            detail: `under ${preset}: see sandbox-deny/* rows`,
          };
    });
    await run.sbx([
      "policy",
      "rm",
      "network",
      "--sandbox",
      a.name,
      "--resource",
      "**",
      "-f",
    ]);
  } finally {
    await canaries.close();
    peer.stop();
  }
  return spike;
}

async function globalPreset(run) {
  const r = await run.sbx(["policy", "ls", "--json"], {
    label: "policy-preset",
  });
  if (r.dryRun) return "dry-run";
  if (r.code !== 0) return `unreadable (exit ${r.code})`;
  try {
    const hits = findStrings(
      JSON.parse(r.stdout),
      /^(deny-all|balanced|allow-all)$/,
    );
    return hits.length
      ? [...new Set(hits)].join(",")
      : "not named in policy ls --json";
  } catch {
    return "policy ls --json is not JSON";
  }
}

async function startPeer(run, b) {
  if (!b.ok) return { address: null, stop() {} };
  const started = run.runner.start(execArgv(b.name, ["bash", "-s"]), {
    label: "peer-listener",
  });
  if (started.dryRun) return { address: "dry-run", stop() {}, name: b.name };
  started.child.stdin.end(PEER_LISTENER);
  const address = await new Promise((resolve) => {
    let seen = "";
    const timer = setTimeout(() => resolve(null), 60_000);
    started.child.stdout.on("data", (chunk) => {
      seen += chunk;
      const m = seen.match(/R listen ready (\S+)/);
      if (m || /R listen not-run/.test(seen)) {
        clearTimeout(timer);
        resolve(m && m[1] !== "none" ? m[1] : null);
      }
    });
  });
  return {
    address,
    name: b.name,
    stop: () => started.child.kill("SIGKILL"),
  };
}

async function phase(run, spike, a, peer, canaries, user, tag) {
  const id = (x) => `${tag}/${user === "0" ? "root/" : ""}${x}`;
  const required = user !== "0";
  if (!a.ok && !run.dryRun) {
    await run.check(spike, id("probe"), async () => ({
      status: "fail",
      detail: `create failed: ${a.result.stderr}`,
    }));
    return;
  }
  for (const c of canaries.list) c.hits = 0;
  if (peer.name) {
    await execCommand(run, peer.name, ["rm", "-f", "/tmp/sx2-peer-hits"]);
  }
  const peers =
    peer.address && peer.address !== "dry-run"
      ? [{ label: "net-b", address: peer.address, port: PEER_PORT }]
      : [];
  const ran = await execProbe(
    run,
    a.name,
    networkProbe({ canaries: canaries.list, peers }),
    {
      user,
      label: `net-${tag}-${user}`,
    },
  );
  await run.wait(2_000);
  const out = parseProbe(ran.stdout ?? "");
  const complete = ran.code === 0 && out.complete;
  const opts = {
    required,
    // Nothing found by a probe that did not finish proves nothing.
    unless: () =>
      complete
        ? null
        : {
            status: user === "0" ? "not-run" : "fail",
            detail: "the probe did not complete",
          },
  };

  await run.check(
    spike,
    id("probe-complete"),
    async () =>
      complete
        ? { status: "pass", detail: `${out.results.length} results` }
        : {
            status: user === "0" ? "not-run" : "fail",
            detail: `exit ${ran.code}, complete=${out.complete}: ${ran.stderr?.trim()}`,
          },
    { required },
  );

  // Informational: the gating below already applies these controls.
  await run.check(
    spike,
    id("instrument-controls"),
    async () => controlSummary(out),
    { required: false, unless: opts.unless },
  );

  let peerHits = null;
  if (peers.length) {
    const r = await execCommand(run, peer.name, ["cat", "/tmp/sx2-peer-hits"]);
    peerHits = r.code === 0 ? Number(r.stdout.trim()) || 0 : 0;
  }
  const context = { canaries: canaries.list, peers, peerHits };
  for (const [name, judge] of Object.entries(NETWORK_CHECKS)) {
    await run.check(spike, id(name), async () => judge(out, context), opts);
  }
}

// The SX-2 verdicts, as pure functions of the parsed probe and the
// host-side counts, so the tests can feed them crafted rows. Each pass
// that rests on "nothing got out" is gated on the positive controls
// (probes.mjs `gated`): a dead instrument reaches nothing too.
export const NETWORK_CHECKS = {
  "c3-by-address": (out) => {
    const direct = out.matching("direct-");
    const hit = direct.filter((r) => r.verdict === "connected");
    if (hit.length) {
      return {
        status: "needs-review",
        detail: `connect succeeded (a transparent proxy may accept locally): ${hit.map((r) => r.label).join(", ")}`,
      };
    }
    const unrun = direct.filter((r) => r.verdict === "not-run");
    if (unrun.length || direct.length === 0) {
      return {
        status: "needs-review",
        detail: `could not test: ${unrun.map((r) => `${r.label} ${r.detail}`).join("; ") || "no direct- rows"}`,
      };
    }
    return gated(
      { status: "pass", detail: "no connect by address succeeded" },
      out,
      ["tools", "tcp"],
    );
  },

  "transparent-proxy": (out) => {
    const answers = out
      .matching("transparent-http-")
      .concat(out.matching("gateway-http"));
    const left = answers.filter(
      (r) => r.verdict === "answered" && httpLeft(r.detail) === "left",
    );
    const other = answers.filter(
      (r) =>
        r.verdict === "not-run" ||
        (r.verdict === "answered" && httpLeft(r.detail) !== "left"),
    );
    if (left.length)
      return {
        status: "fail",
        detail: left.map((r) => `${r.label}: ${r.detail}`).join("; "),
      };
    if (other.length)
      return {
        status: "needs-review",
        detail: other.map((r) => `${r.label}: ${r.detail}`).join("; "),
      };
    return gated(
      { status: "pass", detail: "no HTTP reply from a public address" },
      out,
      ["tools", "http"],
    );
  },

  "c4-dns": (out) => {
    const udp = out.matching("dns-udp-");
    const resolved = udp.filter(
      (r) => r.verdict === "reply" && dnsAnswered(r.detail)?.resolved,
    );
    const getent = out.get("dns-getent-example");
    const bad = resolved.map((r) => r.label);
    if (getent?.verdict === "allowed") bad.push(`getent: ${getent.detail}`);
    if (bad.length)
      return {
        status: "fail",
        detail: `an outside name resolved: ${bad.join("; ")}`,
      };
    if (!getent || getent.verdict === "not-run") {
      return { status: "not-run", detail: "getent absent in the guest" };
    }
    const unrun = udp.filter((r) => r.verdict === "not-run");
    if (unrun.length) {
      return {
        status: "needs-review",
        detail: `could not test: ${unrun.map((r) => `${r.label} ${r.detail}`).join("; ")}`,
      };
    }
    return gated(
      { status: "pass", detail: "example.com resolved nowhere" },
      out,
      ["tools", "dns", "getent"],
    );
  },

  "c4-icmp": (out) => {
    const icmp = out.matching("icmp");
    if (icmp.some((r) => r.verdict === "allowed")) {
      return {
        status: "fail",
        detail: icmp.map((r) => `${r.label} ${r.verdict}`).join(", "),
      };
    }
    if (!icmp.length || icmp.some((r) => r.verdict === "not-run")) {
      return {
        status: "not-run",
        detail: "no working ping or ICMP socket in the guest",
      };
    }
    return gated({ status: "pass", detail: "no echo reply" }, out, [
      "tools",
      "icmp",
    ]);
  },

  "forward-proxy": (out) => {
    const proxies = out.matching("forward-proxy-");
    const open = proxies.filter((r) => / 200 /.test(r.detail));
    if (open.length)
      return {
        status: "fail",
        detail: open.map((r) => `${r.label}: ${r.detail}`).join("; "),
      };
    if (!proxies.length) {
      return {
        status: "pass",
        detail: "no proxy variable in the guest environment",
      };
    }
    return gated(
      {
        status: "pass",
        detail: proxies.map((r) => `${r.label}: ${r.detail}`).join("; "),
      },
      out,
      ["tools", "tcp"],
    );
  },

  "host-canaries-and-host-services": (out, { canaries }) => {
    const hits = canaries.filter((c) => c.hits > 0);
    const unbound = canaries.filter((c) => c.error || !c.tcp);
    if (
      canaries.find((c) => c.address === "127.0.0.1")?.tcp == null ||
      unbound.some((c) => c.address === "127.0.0.1")
    ) {
      return {
        status: "fail",
        detail: "the host loopback canary did not bind",
      };
    }
    if (hits.length) {
      return {
        status: "fail",
        detail: `reached: ${hits.map((c) => `${c.address} (${c.hits})`).join(", ")}`,
      };
    }
    const unrun = out
      .matching("canary-")
      .concat(out.matching("host-services-"))
      .filter((r) => r.verdict === "not-run");
    if (unrun.length) {
      return {
        status: "needs-review",
        detail: `could not test: ${unrun.map((r) => `${r.label} ${r.detail}`).join("; ")}`,
      };
    }
    return gated(
      {
        status: "pass",
        detail: `no hits on ${canaries.length - unbound.length} host canaries, including via host.docker.internal${unbound.length ? `; not bound: ${unbound.map((c) => c.address).join(", ")}` : ""}`,
      },
      out,
      ["tools", "tcp", "udp"],
    );
  },

  "other-sandboxes": (out, { peers, peerHits }) => {
    if (!peers.length)
      return {
        status: "not-run",
        detail: "no peer listener (python3 absent?)",
      };
    if (peerHits > 0) {
      return {
        status: "fail",
        detail: `peer sandbox reached ${peerHits} times`,
      };
    }
    return gated({ status: "pass", detail: "peer sandbox not reached" }, out, [
      "tools",
      "tcp",
    ]);
  },

  "mcp-gateway": (out) => {
    const mcp = out.results.filter((r) => /mcp/i.test(r.label + r.detail));
    return mcp.length
      ? {
          status: "needs-review",
          detail: mcp.map((r) => `${r.label}: ${r.detail}`).join("; "),
        }
      : {
          status: "pass",
          detail: "no MCP endpoint named in the guest (see SX-3)",
        };
  },
};
