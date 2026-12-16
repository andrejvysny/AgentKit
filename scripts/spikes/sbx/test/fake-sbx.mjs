// A stand-in for `sbx`, for the harness's own tests only. It keeps its
// state in $HOME/.fake-sbx.json and reads its scenario from
// $HOME/.fake-sbx-scenario.json. `exec` never runs a guest script; it
// only echoes stdin for `cat`.

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const home = process.env.HOME;
const statePath = join(home, ".fake-sbx.json");
const scenarioPath = join(home, ".fake-sbx-scenario.json");
const scenario = existsSync(scenarioPath)
  ? JSON.parse(readFileSync(scenarioPath, "utf8"))
  : {};
const state = existsSync(statePath)
  ? JSON.parse(readFileSync(statePath, "utf8"))
  : {
      sandboxes: scenario.sandboxes ?? [],
      volumes: [],
      templates: scenario.templates ?? [],
      calls: [],
    };
const save = () => writeFileSync(statePath, JSON.stringify(state));

let args = process.argv.slice(2);
state.calls.push(args.join(" "));
if (args[0] !== "--no-input") {
  save();
  process.stderr.write("fake-sbx: --no-input missing\n");
  process.exit(99);
}
args = args.slice(1);
const out = (v) =>
  process.stdout.write(typeof v === "string" ? v : JSON.stringify(v));
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
const done = (code = 0) => {
  save();
  process.exit(code);
};

if (args.at(-1) === "--help") done(0);
const verb = args.slice(0, 2).join(" ");
switch (true) {
  case args[0] === "version":
    out({ Client: { Version: scenario.version ?? "0.56.1" } });
    done();
    break;
  case args[0] === "diagnose":
    out({
      checks: [{ name: "auth", status: scenario.signedOut ? "fail" : "ok" }],
    });
    done();
    break;
  case args[0] === "ls":
    out(state.sandboxes.map((name) => ({ name, status: "running" })));
    done();
    break;
  case verb === "policy ls":
    out({ preset: "deny-all", rules: [] });
    done();
    break;
  case verb === "settings ls":
    out([
      {
        key: "ssh.agentForwardingEnabled",
        value: state.settingsChanged ? "true" : "false",
      },
    ]);
    done();
    break;
  case verb === "secret ls":
  case verb === "template ls":
    out(
      verb === "template ls" ? state.templates.map((name) => ({ name })) : [],
    );
    done();
    break;
  case verb === "template load":
    // The fake cannot read the tar; the scenario names what it carries.
    if (scenario.loadAs && !state.templates.includes(scenario.loadAs)) {
      state.templates.push(scenario.loadAs);
    }
    done();
    break;
  case verb === "template rm":
    state.templates = state.templates.filter((t) => t !== args[2]);
    done();
    break;
  case verb === "volume ls":
    out(state.volumes.map((name) => ({ name })));
    done();
    break;
  case verb === "volume create":
    if (!scenario.localVolumes) {
      process.stderr.write("volume create requires --cloud\n");
      done(1);
    }
    state.volumes.push(args[2]);
    done();
    break;
  case verb === "volume rm":
    state.volumes = state.volumes.filter((v) => v !== args[2]);
    done();
    break;
  case args[0] === "create": {
    const name = flag("--name");
    state.sandboxes.push(name);
    if (scenario.changeSettingsOnCreate) state.settingsChanged = true;
    done();
    break;
  }
  case args[0] === "inspect":
    if (!state.sandboxes.includes(args[1])) done(125);
    out({
      name: args[1],
      id: "sbx_0123456789",
      mounts: [],
      secrets: [],
      ports: [],
      network: { policy: "deny-all" },
    });
    done();
    break;
  case args[0] === "stop":
    done(state.sandboxes.includes(args[1]) ? 0 : 1);
    break;
  case args[0] === "rm": {
    const name = args.at(-1);
    if (!scenario.stickyAll && !(scenario.sticky ?? []).includes(name)) {
      state.sandboxes = state.sandboxes.filter((s) => s !== name);
    }
    done();
    break;
  }
  case args[0] === "exec": {
    const name = args[5];
    if (!state.sandboxes.includes(name)) done(125);
    const command = args.slice(6);
    if (command[0] === "cat") {
      save();
      process.stdin.pipe(process.stdout);
      process.stdin.on("end", () => process.exit(0));
      break;
    }
    done(0);
    break;
  }
  default:
    done(0);
}
