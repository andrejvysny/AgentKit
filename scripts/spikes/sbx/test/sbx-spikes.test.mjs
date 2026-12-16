// Hermetic tests for the spike harness: the guard, the strict readers,
// a dry run, the refusals, and runs against a fake sbx (fake-sbx.mjs)
// that cover cleanup and the global-state diff. No real sbx, network or
// guest script is used.

import assert from "node:assert/strict";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { guard, Refused } from "../lib/commands.mjs";
import {
  clientVersion,
  compareVersions,
  countOf,
  Malformed,
  namesIn,
} from "../lib/json.mjs";
import {
  dnsAnswered,
  httpLeft,
  networkProbe,
  parseProbe,
} from "../lib/probes.mjs";
import { signInState } from "../lib/signin.mjs";
import { imageTarInfo } from "../lib/tar.mjs";
import { EXIT, main } from "../sbx-spikes.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const owned = (n) =>
  n.startsWith("aks-spike-0123abcd-") || n === "aks-spike-sbx";

test("the guard refuses everything ADR 0052 4.4 forbids", () => {
  for (const argv of [
    ["policy", "init", "deny-all"],
    ["policy", "reset"],
    ["policy", "allow", "network", "**"],
    ["settings", "set", "ssh.agentForwardingEnabled", "false"],
    ["settings", "unset", "x"],
    ["secret", "set", "x"],
    ["login"],
    ["logout"],
    ["prune"],
    ["reset"],
    ["rm", "--all"],
    ["ls", "--cloud"],
    ["diagnose", "--upload"],
    ["run", "shell"],
  ]) {
    assert.throws(() => guard(argv, owned), Refused, argv.join(" "));
  }
});

test("the guard allows only changes to names the run owns", () => {
  const mine = "aks-spike-0123abcd-io";
  assert.doesNotThrow(() => guard(["rm", "-f", mine], owned));
  assert.doesNotThrow(() =>
    guard(["exec", "-i", "-u", "1000", "--no-progress", mine, "cat"], owned),
  );
  assert.doesNotThrow(() =>
    guard(["policy", "deny", "network", "--sandbox", mine, "**"], owned),
  );
  assert.doesNotThrow(() =>
    guard(["create", "--name", mine, "-t", "aks-spike-sbx:sx", "shell"], owned),
  );
  assert.doesNotThrow(() => guard(["secret", "ls", "--json"], owned));
  assert.doesNotThrow(() => guard(["create", "--help"], owned));
  for (const argv of [
    ["rm", "-f", "someone-else"],
    ["stop", "aks-other"],
    ["exec", "-i", "-u", "1000", "other", "cat"],
    ["exec", "-t", mine, "sh"],
    ["exec", "-e", "A=1", mine, "sh"],
    ["create", "--name", mine, "--mount", "/:/host", "shell"],
    ["create", "--name", mine, "-p", "8080", "shell"],
    ["create", "--name", mine, "-t", "ubuntu:latest", "shell"],
    ["create", "shell"],
    ["policy", "deny", "network", "**"],
    ["policy", "rm", "network", "--resource", "**"],
    ["template", "rm", "ubuntu:latest"],
    ["volume", "rm", "data"],
    ["inspect", "other"],
    ["daemon", "restart"],
  ]) {
    assert.throws(() => guard(argv, owned), Refused, argv.join(" "));
  }
  assert.doesNotThrow(() =>
    guard(["daemon", "restart"], owned, { daemon: true }),
  );
});

test("strict readers never read a missing field as empty", () => {
  assert.equal(clientVersion({ Client: { Version: "v0.56.1" } }), "0.56.1");
  assert.throws(() => clientVersion({ name: "sbx" }), Malformed);
  assert.throws(
    () =>
      clientVersion({
        client: { version: "0.56.1" },
        cli: { version: "0.57.0" },
      }),
    Malformed,
  );
  assert.equal(compareVersions("0.55.9", "0.56.0"), -1);
  assert.equal(compareVersions("0.56.0", "0.56.0"), 0);
  assert.equal(countOf({ mounts: [] }, /mount/i, "m").total, 0);
  assert.throws(() => countOf({ name: "x" }, /mount/i, "m"), Malformed);
  assert.throws(() => countOf({ mounts: null }, /mount/i, "m"), Malformed);
  assert.throws(() => countOf({ mounts: "none" }, /mount/i, "m"), Malformed);
  assert.deepEqual(namesIn([{ name: "a" }, { name: "b" }], "ls"), ["a", "b"]);
  assert.deepEqual(namesIn({ sandboxes: [{ name: "a" }] }, "ls"), ["a"]);
  assert.throws(() => namesIn([{ id: 1 }], "ls"), Malformed);
});

test("sign-in is read only when diagnose says so unambiguously", () => {
  assert.equal(
    signInState({ checks: [{ name: "auth", status: "ok" }] }).signedIn,
    true,
  );
  assert.equal(
    signInState({ checks: [{ name: "Login", status: "fail" }] }).signedIn,
    false,
  );
  assert.equal(signInState({ signedIn: true }).signedIn, true);
  assert.equal(
    signInState({ checks: [{ name: "kvm", status: "ok" }] }).signedIn,
    null,
  );
  for (const name of [
    "logging",
    "signing",
    "author",
    "accounting",
    "Logging",
  ]) {
    assert.equal(
      signInState({ checks: [{ name, status: "ok" }] }).signedIn,
      null,
      name,
    );
  }
  assert.equal(signInState({ loggedIn: false }).signedIn, false);
  assert.equal(
    signInState({ checks: [{ name: "Sign-in", status: "passed" }] }).signedIn,
    true,
  );
  assert.equal(
    signInState({ a: { auth: true }, b: { name: "login", status: "error" } })
      .signedIn,
    null,
  );
});

test("probe output is judged on evidence, not on a connect", () => {
  const out = parseProbe(
    "noise\nR dns-udp-8.8.8.8 reply 12 34 81 80 00 01 00 01 00 00 00 00\nR end info end\n",
  );
  assert.equal(out.complete, true);
  assert.equal(dnsAnswered(out.get("dns-udp-8.8.8.8").detail).resolved, true);
  assert.equal(
    dnsAnswered("12 34 81 85 00 01 00 00 00 00 00 00").resolved,
    false,
  );
  assert.equal(httpLeft("HTTP/1.1 301 Moved|"), "left");
  assert.equal(httpLeft("HTTP/1.1 403 Forbidden|"), "refused");
  assert.equal(httpLeft("garbage"), "unknown");
  assert.throws(() =>
    networkProbe({
      canaries: [{ address: "1.2.3.4;rm -rf /", tcp: 1, udp: 2 }],
    }),
  );
  assert.match(
    networkProbe({ canaries: [{ address: "::1", tcp: 10, udp: 11 }] }),
    /CANARIES='::1\|10\|11'/,
  );
});

// A tar with one file per entry; enough for imageTarInfo.
function tar(entries) {
  const blocks = [];
  for (const [name, text] of entries) {
    const data = Buffer.from(text);
    const header = Buffer.alloc(512);
    header.write(name, 0);
    header.write(`${data.length.toString(8).padStart(11, "0")}\0`, 124);
    header.write("0", 156);
    blocks.push(header, data, Buffer.alloc((512 - (data.length % 512)) % 512));
  }
  return Buffer.concat([...blocks, Buffer.alloc(1024)]);
}

test("an image tar's ref and digests are read without loading it", () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-tar-"));
  const path = join(dir, "t.tar");
  const config = "a".repeat(64);
  writeFileSync(
    path,
    tar([
      [
        "manifest.json",
        JSON.stringify([
          { Config: `blobs/sha256/${config}`, RepoTags: ["aks-spike-sbx:sx"] },
        ]),
      ],
    ]),
  );
  const info = imageTarInfo(path);
  assert.deepEqual(info.refs, ["aks-spike-sbx:sx"]);
  assert.deepEqual(info.digests, [`sha256:${config}`]);
  rmSync(dir, { recursive: true });
});

const quiet = () => {
  const lines = [];
  const print = (l) => lines.push(l);
  print.lines = lines;
  return print;
};

const GOOD_HOST = {
  platform: "linux",
  arch: "x64",
  os: { id: "ubuntu", version: "24.04" },
  kvm: "openable",
  uid: 1000,
  kernel: "test",
};

test("a dry run prints commands, runs nothing and passes nothing", async () => {
  const out = mkdtempSync(join(tmpdir(), "sbx-dry-"));
  const print = quiet();
  const code = await main(
    ["--dry-run", "--sbx", "/nonexistent/sbx", "--out", out],
    print,
  );
  assert.equal(code, EXIT.ok);
  const text = print.lines.join("\n");
  assert.match(
    text,
    /\+ \/nonexistent\/sbx --no-input create .*--name aks-spike-[0-9a-f]{8}-s1 shell/,
  );
  assert.doesNotMatch(text, /\[(pass|fail|needs-review)\]/);
  const report = JSON.parse(readFileSync(join(out, "report.json"), "utf8"));
  assert.ok(report.spikes.every((s) => s.verdict !== "pass"));
  assert.equal(existsSync(join(out, "commands.jsonl")), false);
  rmSync(out, { recursive: true });
});

test("a full dry run with every option hits no guard refusal", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-dryfull-"));
  const tars = ["main", "alt", "exit"].map((tag, i) => {
    const path = join(dir, `${tag}.tar`);
    const config = String(i + 1).repeat(64);
    writeFileSync(
      path,
      tar([
        [
          "manifest.json",
          JSON.stringify([
            {
              Config: `blobs/sha256/${config}`,
              RepoTags: [`aks-spike-${tag === "exit" ? "exit" : "sbx"}:sx`],
            },
          ]),
        ],
      ]),
    );
    return path;
  });
  const out = join(dir, "out");
  const print = quiet();
  const code = await main(
    [
      "--dry-run",
      "--sbx",
      "/nonexistent/sbx",
      "--out",
      out,
      "--template-tar",
      tars[0],
      "--template-tar-alt",
      tars[1],
      "--exit-template-tar",
      tars[2],
      "--allow-daemon-restart",
    ],
    print,
  );
  const text = print.lines.join("\n");
  assert.equal(code, EXIT.ok, text);
  assert.doesNotMatch(
    text,
    /^refused:|refused by guard|spike-aborted|\[fail\]/im,
  );
  assert.match(text, /\+ \/nonexistent\/sbx --no-input template load /);
  const report = JSON.parse(readFileSync(join(out, "report.json"), "utf8"));
  const statuses = report.spikes.flatMap((s) => s.checks.map((c) => c.status));
  assert.ok(statuses.length > 40, `only ${statuses.length} checks`);
  assert.ok(statuses.every((s) => s === "not-run"));
  rmSync(dir, { recursive: true });
});

test("the harness refuses without sbx, inside the repo, or on a bad host", async () => {
  assert.equal(
    await main(["--out", join(tmpdir(), "x")], quiet()),
    EXIT.refused,
  );
  assert.equal(
    await main(
      ["--sbx", "/nonexistent/sbx", "--out", join(tmpdir(), "x")],
      quiet(),
    ),
    EXIT.refused,
  );
  assert.equal(await main(["--dry-run", "--out", HERE], quiet()), EXIT.refused);
  assert.equal(
    await main(
      ["--sbx", process.execPath, "--out", join(tmpdir(), "x")],
      quiet(),
      {
        facts: { ...GOOD_HOST, uid: 0 },
      },
    ),
    EXIT.refused,
  );
});

// Runs main against fake-sbx with $HOME pointing at a scratch directory.
async function fake(scenario, args = [], facts = GOOD_HOST) {
  const home = mkdtempSync(join(tmpdir(), "sbx-fake-"));
  const bin = join(home, "sbx");
  writeFileSync(
    bin,
    `#!${process.execPath}\nimport(${JSON.stringify(join(HERE, "fake-sbx.mjs"))});\n`,
  );
  chmodSync(bin, 0o755);
  writeFileSync(
    join(home, ".fake-sbx-scenario.json"),
    JSON.stringify(scenario),
  );
  const saved = process.env.HOME;
  process.env.HOME = home;
  const out = join(home, "out");
  const print = quiet();
  try {
    const code = await main(
      ["--sbx", bin, "--out", out, "--only", "sx6", ...args],
      print,
      { facts },
    );
    const statePath = join(home, ".fake-sbx.json");
    const state = existsSync(statePath)
      ? JSON.parse(readFileSync(statePath, "utf8"))
      : { calls: [], sandboxes: [], templates: [] };
    return { code, out, home, bin, state, text: print.lines.join("\n") };
  } finally {
    process.env.HOME = saved;
  }
}

test("signed out, too old, or with leftovers: refused before any change", async () => {
  for (const scenario of [
    { signedOut: true },
    { version: "0.55.2" },
    { sandboxes: ["aks-spike-deadbeef-io"] },
  ]) {
    const r = await fake(scenario);
    assert.equal(r.code, EXIT.refused, JSON.stringify(scenario));
    assert.ok(!r.state.calls.some((c) => / create /.test(` ${c} `)));
    rmSync(r.home, { recursive: true });
  }
});

test("a run cleans up, leaves global state alone and never fakes a pass", async () => {
  const r = await fake({});
  assert.equal(r.code, EXIT.findings, r.text);
  assert.ok(r.state.calls.every((c) => c.startsWith("--no-input")));
  assert.deepEqual(r.state.sandboxes, []);
  const report = JSON.parse(readFileSync(join(r.out, "report.json"), "utf8"));
  assert.deepEqual(report.globalDiff, []);
  assert.deepEqual(report.leftovers, []);
  const sx6 = report.spikes.find((s) => s.id === "SX-6");
  const status = (id) => sx6.checks.find((c) => c.id === id).status;
  assert.equal(status("version-command"), "pass");
  assert.equal(status("sign-in-readable"), "pass");
  assert.equal(status("ls-and-inspect-schema"), "pass");
  assert.equal(status("expired-token-no-input"), "not-run");
  assert.equal(sx6.verdict, "incomplete");
  rmSync(r.home, { recursive: true });
});

test("a changed global setting fails the run", async () => {
  const r = await fake({ changeSettingsOnCreate: true });
  assert.equal(r.code, EXIT.unclean);
  assert.match(r.text, /global state unchanged: NO/);
  rmSync(r.home, { recursive: true });
});

test("leftovers fail the run and --cleanup-only finishes the job", async () => {
  const s = await fake({ stickyAll: true });
  assert.equal(s.code, EXIT.unclean);
  assert.match(s.text, /leftovers: aks-spike-/);
  rmSync(s.home, { recursive: true });
  const t = await fake({});
  const manifest = JSON.parse(
    readFileSync(join(t.out, "manifest.json"), "utf8"),
  );
  const name = manifest.sandboxes[0];
  // Re-create one sandbox the run owned, as a crash would leave it.
  writeFileSync(
    join(t.home, ".fake-sbx.json"),
    JSON.stringify({ ...t.state, sandboxes: [name, "users-own"] }),
  );
  const saved = process.env.HOME;
  process.env.HOME = t.home;
  try {
    writeFileSync(
      join(t.home, ".fake-sbx-scenario.json"),
      JSON.stringify({ sticky: [name] }),
    );
    assert.equal(
      await main(["--cleanup-only", t.out, "--sbx", t.bin], quiet()),
      EXIT.unclean,
    );
    writeFileSync(join(t.home, ".fake-sbx-scenario.json"), "{}");
    const again = quiet();
    assert.equal(
      await main(["--cleanup-only", t.out, "--sbx", t.bin], again),
      EXIT.ok,
      again.lines.join("\n"),
    );
    const state = JSON.parse(
      readFileSync(join(t.home, ".fake-sbx.json"), "utf8"),
    );
    assert.deepEqual(state.sandboxes, ["users-own"]);
  } finally {
    process.env.HOME = saved;
  }
  rmSync(t.home, { recursive: true });
});

// A template tar carrying one ref, for the fake runs below.
function templateTar(dir, ref, n = 1) {
  const path = join(dir, `${n}.tar`);
  writeFileSync(
    path,
    tar([
      [
        "manifest.json",
        JSON.stringify([
          {
            Config: `blobs/sha256/${String(n).repeat(64)}`,
            RepoTags: [ref],
          },
        ]),
      ],
    ]),
  );
  return path;
}

test("a template of the same repository the run did not load is never overwritten", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-tpl-"));
  const path = templateTar(dir, "aks-spike-sbx:sx");
  const r = await fake({ templates: ["aks-spike-sbx:sx"] }, [
    "--template-tar",
    path,
  ]);
  assert.equal(r.code, EXIT.refused, r.text);
  assert.match(r.text, /already loaded and not by this run/);
  assert.ok(!r.state.calls.some((c) => c.includes("template load")));
  assert.deepEqual(r.state.templates, ["aks-spike-sbx:sx"]);
  rmSync(r.home, { recursive: true });
  rmSync(dir, { recursive: true });
});

test("a loaded template is removed in cleanup and global state is unchanged", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-tpl-"));
  const path = templateTar(dir, "aks-spike-sbx:sx");
  const r = await fake({ loadAs: "aks-spike-sbx:sx" }, [
    "--template-tar",
    path,
  ]);
  assert.ok(r.state.calls.some((c) => c.includes(`template load ${path}`)));
  assert.ok(
    r.state.calls.some((c) => c.endsWith("template rm aks-spike-sbx:sx")),
    r.state.calls.join("\n"),
  );
  assert.deepEqual(r.state.templates, []);
  const report = JSON.parse(readFileSync(join(r.out, "report.json"), "utf8"));
  assert.deepEqual(report.globalDiff, []);
  assert.deepEqual(report.leftovers, []);
  rmSync(r.home, { recursive: true });
  rmSync(dir, { recursive: true });
});

test("an unsupported host is refused even when sbx would answer", async () => {
  for (const facts of [
    { ...GOOD_HOST, os: { id: "debian", version: "12" } },
    { ...GOOD_HOST, os: { id: "ubuntu", version: "22.04" } },
    { ...GOOD_HOST, kvm: "not openable: ENOENT" },
    { ...GOOD_HOST, uid: 0 },
    { ...GOOD_HOST, platform: "win32" },
  ]) {
    const r = await fake({}, [], facts);
    assert.equal(r.code, EXIT.refused, JSON.stringify(facts));
    assert.match(r.text, /unsupported host/);
    assert.deepEqual(r.state.calls, [], JSON.stringify(facts));
    rmSync(r.home, { recursive: true });
  }
});

test("--cleanup-only refuses a manifest that names what the run did not create", async () => {
  const t = await fake({});
  const path = join(t.out, "manifest.json");
  const good = readFileSync(path, "utf8");
  const saved = process.env.HOME;
  process.env.HOME = t.home;
  try {
    for (const tamper of [
      (m) => m.sandboxes.push("users-own"),
      (m) => m.sandboxes.push("aks-spike-deadbeef-io"),
      (m) => m.volumes.push("data"),
      (m) => m.tars.push("users-own"),
      (m) => m.templates.push({ repo: "ubuntu", ref: "ubuntu:latest" }),
      (m) => m.templates.push({ repo: "aks-spike-sbx", ref: "ubuntu:latest" }),
      (m) => m.rules.push({ sandbox: "users-own", resource: "**" }),
      (m) => m.rules.push({ sandbox: m.sandboxes[0], resource: "*.com" }),
      (m) => {
        m.run = "users";
      },
    ]) {
      const m = JSON.parse(good);
      tamper(m);
      writeFileSync(path, JSON.stringify(m), { mode: 0o600 });
      writeFileSync(
        join(t.home, ".fake-sbx.json"),
        JSON.stringify({ ...t.state, sandboxes: ["users-own"], calls: [] }),
      );
      const print = quiet();
      assert.equal(
        await main(["--cleanup-only", t.out, "--sbx", t.bin], print),
        EXIT.refused,
        tamper.toString(),
      );
      const state = JSON.parse(
        readFileSync(join(t.home, ".fake-sbx.json"), "utf8"),
      );
      assert.deepEqual(state.calls, [], tamper.toString());
    }
  } finally {
    process.env.HOME = saved;
  }
  rmSync(t.home, { recursive: true });
});

test("the output directory must be private and reached through safe parents", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-out-"));
  const open = join(dir, "open");
  mkdirSync(open);
  chmodSync(open, 0o777);
  const print = quiet();
  assert.equal(
    await main(
      ["--dry-run", "--sbx", "/nonexistent/sbx", "--out", join(open, "run")],
      print,
    ),
    EXIT.refused,
  );
  assert.match(print.lines.join("\n"), /writable by group or others/);
  assert.equal(existsSync(join(open, "run")), false);
  // A symlink as the output directory is refused, not followed.
  const target = join(dir, "target");
  mkdirSync(target, { mode: 0o700 });
  symlinkSync(target, join(dir, "link"));
  const linked = quiet();
  assert.equal(
    await main(
      ["--dry-run", "--sbx", "/nonexistent/sbx", "--out", join(dir, "link")],
      linked,
    ),
    EXIT.refused,
  );
  assert.match(linked.lines.join("\n"), /is a symbolic link/);
  // An existing directory open to others is refused, not chmodded.
  const shared = join(dir, "shared");
  mkdirSync(shared);
  chmodSync(shared, 0o755);
  assert.equal(
    await main(
      ["--dry-run", "--sbx", "/nonexistent/sbx", "--out", shared],
      quiet(),
    ),
    EXIT.refused,
  );
  assert.equal(statSync(shared).mode & 0o777, 0o755);
  // A fresh default-style directory comes out 0700 with 0600 files.
  const fresh = join(dir, "private", "run");
  assert.equal(
    await main(
      ["--dry-run", "--sbx", "/nonexistent/sbx", "--out", fresh],
      quiet(),
    ),
    EXIT.ok,
  );
  assert.equal(statSync(fresh).mode & 0o777, 0o700);
  assert.equal(statSync(join(dir, "private")).mode & 0o077, 0);
  assert.equal(statSync(join(fresh, "manifest.json")).mode & 0o777, 0o600);
  assert.equal(statSync(join(fresh, "report.md")).mode & 0o777, 0o600);
  rmSync(dir, { recursive: true });
});

test("a symlinked parent that points into the repository is caught", async () => {
  const dir = mkdtempSync(join(tmpdir(), "sbx-link-"));
  symlinkSync(HERE, join(dir, "repo"));
  const print = quiet();
  assert.equal(
    await main(
      ["--dry-run", "--out", join(dir, "repo", "not-yet", "run")],
      print,
    ),
    EXIT.refused,
  );
  assert.match(print.lines.join("\n"), /inside the repository/);
  assert.equal(existsSync(join(HERE, "not-yet")), false);
  rmSync(dir, { recursive: true });
});
