// Host-side facts and instruments: the supported-host check, process
// snapshots for the VMM check (SX-1), canary listeners (SX-2, SX-3) and
// the search for an exec-stdin canary in host files (SX-7).

import { spawnSync } from "node:child_process";
import { createSocket } from "node:dgram";
import {
  closeSync,
  constants,
  existsSync,
  openSync,
  readdirSync,
  readFileSync,
  statSync,
} from "node:fs";
import { createServer } from "node:net";
import { arch, homedir, networkInterfaces, platform, release } from "node:os";
import { join } from "node:path";

function read(cmd, args) {
  const r = spawnSync(cmd, args, { encoding: "utf8" });
  return r.status === 0 ? r.stdout.trim() : "";
}

export function hostFacts() {
  const facts = {
    platform: platform(),
    arch: arch(),
    kernel: release(),
    uid: process.getuid?.() ?? null,
    node: process.version,
  };
  if (facts.platform === "linux" && existsSync("/etc/os-release")) {
    const osr = Object.fromEntries(
      readFileSync("/etc/os-release", "utf8")
        .split("\n")
        .map((l) => l.match(/^([A-Z_]+)=(.*)$/))
        .filter(Boolean)
        .map(([, k, v]) => [k, v.replace(/^"|"$/g, "")]),
    );
    facts.os = { id: osr.ID, version: osr.VERSION_ID, pretty: osr.PRETTY_NAME };
    facts.kvm = kvmAccess();
  } else if (facts.platform === "darwin") {
    facts.os = { id: "macos", version: read("sw_vers", ["-productVersion"]) };
  }
  return facts;
}

function kvmAccess() {
  try {
    closeSync(openSync("/dev/kvm", constants.O_RDWR));
    return "openable";
  } catch (error) {
    return `not openable: ${error.code}`;
  }
}

// ADR 0052 4.2 step 3 and 4: the spikes run only where the probe would
// accept the backend. Returns the reasons to refuse (empty = fine).
export function hostProblems(facts) {
  const problems = [];
  if (facts.uid === 0) problems.push("running as root (sbx must not)");
  if (facts.platform === "linux") {
    if (facts.os?.id !== "ubuntu") {
      problems.push(`Linux host is ${facts.os?.id ?? "unknown"}, not Ubuntu`);
    } else if (versionBelow(facts.os.version, [24, 4])) {
      problems.push(`Ubuntu ${facts.os.version} is below 24.04`);
    }
    if (!["x64", "arm64"].includes(facts.arch)) {
      problems.push(`architecture ${facts.arch}`);
    }
    if (facts.kvm !== "openable") problems.push(`/dev/kvm ${facts.kvm}`);
  } else if (facts.platform === "darwin") {
    if (facts.arch !== "arm64")
      problems.push("macOS host is not Apple silicon");
    if (versionBelow(facts.os?.version ?? "0", [14, 0])) {
      problems.push(`macOS ${facts.os?.version} is below 14`);
    }
  } else {
    problems.push(`platform ${facts.platform} is not Ubuntu or macOS`);
  }
  return problems;
}

function versionBelow(text, [major, minor]) {
  const [a = 0, b = 0] = String(text).split(".").map(Number);
  return a < major || (a === major && b < minor);
}

// Every process on the host: pid, ppid, uid, comm, args. `ps -A -ww -o`
// works on Linux procps and macOS.
export function parsePs(stdout) {
  return stdout
    .split("\n")
    .map((line) => line.match(/^\s*(\d+)\s+(\d+)\s+(\d+)\s+(\S+)\s?(.*)$/))
    .filter(Boolean)
    .map(([, pid, ppid, uid, comm, args]) => ({
      pid: Number(pid),
      ppid: Number(ppid),
      uid: Number(uid),
      comm,
      args,
    }));
}

export async function processes(run, label) {
  const r = await run.runner.host(
    "ps",
    ["-A", "-ww", "-o", "pid=,ppid=,uid=,comm=,args="],
    { label },
  );
  return r.dryRun ? [] : parsePs(r.stdout);
}

// Processes in `after` that were not in `before` (by pid and args).
export function newProcesses(before, after) {
  const seen = new Set(before.map((p) => `${p.pid} ${p.args}`));
  return after.filter((p) => !seen.has(`${p.pid} ${p.args}`));
}

// Non-loopback host addresses a guest might try to reach.
export function hostAddresses() {
  return Object.values(networkInterfaces())
    .flat()
    .filter((a) => a && !a.internal)
    .filter((a) => !(a.family === "IPv6" && a.address.startsWith("fe80")))
    .map((a) => ({ address: a.address, family: a.family }));
}

// TCP and UDP canaries on host loopback and every host address. Each
// counts what reached it; nothing in a sandbox may reach any of them.
export async function openCanaries(dryRun) {
  const targets = [
    { address: "127.0.0.1", family: "IPv4" },
    { address: "::1", family: "IPv6" },
    ...hostAddresses(),
  ];
  const canaries = [];
  if (dryRun) {
    return {
      list: targets.map((t) => ({ ...t, tcp: 0, udp: 0, hits: 0 })),
      close: async () => {},
    };
  }
  for (const target of targets) {
    const entry = { ...target, tcp: 0, udp: 0, hits: 0, error: null };
    try {
      entry.server = createServer((socket) => {
        entry.hits += 1;
        socket.destroy();
      });
      await new Promise((resolve, reject) => {
        entry.server.once("error", reject);
        entry.server.listen(0, target.address, resolve);
      });
      entry.tcp = entry.server.address().port;
      entry.socket = createSocket(target.family === "IPv6" ? "udp6" : "udp4");
      entry.socket.on("message", () => {
        entry.hits += 1;
      });
      await new Promise((resolve, reject) => {
        entry.socket.once("error", reject);
        entry.socket.bind(0, target.address, resolve);
      });
      entry.udp = entry.socket.address().port;
    } catch (error) {
      entry.error = error.code ?? String(error);
    }
    canaries.push(entry);
  }
  return {
    list: canaries,
    close: async () => {
      for (const c of canaries) {
        c.server?.close();
        c.socket?.close();
      }
    },
  };
}

// Where sbx may keep logs or state. Not documented, so: ~/.docker and
// ~/.sbx, plus any entry directly under the usual per-user state, cache,
// log and support directories whose name mentions docker, sbx or
// sandbox. Unrelated user data is not read; the operator adds other
// places with --log-dir.
const RELEVANT = /docker|sbx|sandbox/i;

export function logRoots(extra = []) {
  const home = homedir();
  const roots = [join(home, ".docker"), join(home, ".sbx")];
  const parents = [
    join(home, ".config"),
    join(home, ".local", "share"),
    join(home, ".local", "state"),
    join(home, ".cache"),
  ];
  if (platform() === "darwin") {
    parents.push(
      join(home, "Library", "Logs"),
      join(home, "Library", "Application Support"),
      join(home, "Library", "Containers"),
      join(home, "Library", "Group Containers"),
      join(home, "Library", "Caches"),
    );
  }
  if (process.env.XDG_RUNTIME_DIR) parents.push(process.env.XDG_RUNTIME_DIR);
  for (const parent of parents) {
    let names = [];
    try {
      names = readdirSync(parent);
    } catch {
      continue;
    }
    for (const name of names) {
      if (RELEVANT.test(name)) roots.push(join(parent, name));
    }
  }
  return [...new Set([...roots, ...extra])].filter((r) => existsSync(r));
}

// Searches regular files under `roots` for `needle`. Bounded: files over
// `maxFile` bytes are listed as skipped, never silently ignored.
export function scanFor(roots, needle, { maxFile = 64 << 20 } = {}) {
  const found = [];
  const skipped = [];
  let files = 0;
  const bytes = Buffer.from(needle);
  const walk = (dir, depth) => {
    if (depth > 12) return;
    let entries;
    try {
      entries = readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const path = join(dir, e.name);
      if (e.isDirectory()) walk(path, depth + 1);
      else if (e.isFile()) {
        let size;
        try {
          size = statSync(path).size;
        } catch {
          continue;
        }
        if (size > maxFile) {
          skipped.push(path);
          continue;
        }
        try {
          files += 1;
          if (readFileSync(path).includes(bytes)) found.push(path);
        } catch {
          skipped.push(path);
        }
      }
    }
  };
  for (const root of roots) walk(root, 0);
  return { found, skipped, files };
}
