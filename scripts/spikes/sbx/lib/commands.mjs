// The only `sbx` invocations the harness may make, and the guard every
// call passes before it is spawned (or printed, in a dry run).
//
// ADR 0052 section 4.4 limits what may change: only sandboxes, volumes,
// templates and sandbox-scoped policy rules the harness itself created,
// all named `aks-spike-<run>-<n>`. Global policy, settings, secrets,
// sign-in, prune and reset are never touched, and `--cloud` is never
// passed.

export const DOCS = "https://docs.docker.com/reference/cli/sbx";

// Each allowed subcommand path, whether it changes state, and where its
// syntax comes from. "assumed" means no reference page read on
// 2026-12-10 documented the exact form; SX-6 records what the installed
// version does.
export const SUBCOMMANDS = {
  version: { mutates: false, source: `${DOCS}/version/` },
  diagnose: { mutates: false, source: `${DOCS}/diagnose/` },
  ls: { mutates: false, source: `${DOCS}/ls/` },
  inspect: { mutates: false, source: `${DOCS}/inspect/` },
  create: { mutates: true, source: `${DOCS}/create/` },
  exec: { mutates: true, source: `${DOCS}/exec/` },
  stop: { mutates: true, source: `${DOCS}/stop/` },
  rm: { mutates: true, source: `${DOCS}/rm/` },
  "policy ls": { mutates: false, source: `${DOCS}/policy/ls/` },
  "policy log": { mutates: false, source: "assumed" },
  "policy deny network": {
    mutates: true,
    source: `${DOCS}/policy/deny/network/`,
  },
  "policy rm network": { mutates: true, source: `${DOCS}/policy/rm/network/` },
  "settings ls": { mutates: false, source: `${DOCS}/settings/ls/` },
  "secret ls": { mutates: false, source: `${DOCS}/secret/ls/` },
  "template load": { mutates: true, source: `${DOCS}/template/load/` },
  "template ls": { mutates: false, source: `${DOCS}/template/` },
  "template inspect": { mutates: false, source: `${DOCS}/template/` },
  "template rm": { mutates: true, source: `${DOCS}/template/` },
  "volume create": { mutates: true, source: `${DOCS}/volume/create/` },
  "volume ls": { mutates: false, source: `${DOCS}/volume/` },
  "volume inspect": { mutates: false, source: `${DOCS}/volume/` },
  "volume rm": { mutates: true, source: `${DOCS}/volume/` },
  "daemon status": { mutates: false, source: `${DOCS}/daemon/` },
  "daemon start": { mutates: true, source: `${DOCS}/daemon/` },
  "daemon restart": { mutates: true, source: `${DOCS}/daemon/` },
};

// Subcommands the harness never runs, whatever a spike asks for.
export const FORBIDDEN = [
  "policy init",
  "policy reset",
  "policy allow",
  "policy approval",
  "policy refresh",
  "settings set",
  "settings unset",
  "secret",
  "login",
  "logout",
  "prune",
  "reset",
  "setup",
  "move",
  "port",
  "mcp",
  "run",
  "attach",
  "cp",
  "kit",
  "env",
  "skills",
  "schedule",
  "ttl",
  "tui",
  "template save",
];

// Flags no call may carry, per subcommand ("*" for every one).
const FORBIDDEN_FLAGS = {
  "*": ["--cloud", "--all", "--upload"],
  create: [
    "-e",
    "--env",
    "--env-file",
    "--mount",
    "-p",
    "--publish",
    "--kit",
    "--kit-arg",
    "--kit-args-file",
    "--clone",
    "--allow-network",
    "--image-ref",
  ],
  exec: ["-t", "--tty", "-e", "--env", "--env-file"],
};

// The suffix may run past the 63-character sandbox limit only for the
// SX-6 volume name limit check; Manifest.name enforces 63 otherwise.
export const NAME_PATTERN = /^aks-spike-[0-9a-f]{8}-[a-z0-9][a-z0-9-]{0,50}$/;
// Template repositories come from a tar the operator built, so they
// cannot carry the run id; the prefix still keeps them apart.
export const TEMPLATE_PATTERN = /^aks-spike-[a-z0-9][a-z0-9._-]{0,40}$/;

// A built-in agent name, as `--agent` accepts it (never a path).
export const AGENT = /^[a-z][a-z0-9-]{0,30}$/;

export class Refused extends Error {
  constructor(message) {
    super(message);
    this.name = "Refused";
  }
}

// Splits argv into the subcommand path and the rest. Global flags come
// first and are fixed by the runner, so argv here starts at the verb.
export function subcommandOf(argv) {
  for (const length of [3, 2, 1]) {
    const path = argv.slice(0, length).join(" ");
    if (argv.length >= length && path in SUBCOMMANDS) {
      return { path, rest: argv.slice(length) };
    }
  }
  return { path: argv.slice(0, 3).join(" "), rest: [] };
}

// Reads inside a forbidden group that stay allowed.
const EXCEPT = ["secret ls"];

function forbiddenPrefix(argv) {
  const joined = argv.join(" ");
  if (EXCEPT.some((ok) => joined === ok || joined.startsWith(`${ok} `))) {
    return undefined;
  }
  return FORBIDDEN.find(
    (bad) => joined === bad || joined.startsWith(`${bad} `),
  );
}

// Throws `Refused` unless argv is a call the harness may make.
//
// `owned(name)` answers whether the run manifest holds the name;
// `options.daemon` allows `daemon start|restart` (operator opt-in).
export function guard(argv, owned, options = {}) {
  if (!Array.isArray(argv) || argv.some((a) => typeof a !== "string")) {
    throw new Refused("argv must be an array of strings");
  }
  if (argv.length === 0) throw new Refused("empty sbx call");
  const bad = forbiddenPrefix(argv);
  if (bad) throw new Refused(`sbx ${bad} is never run (ADR 0052 4.4)`);
  const help = argv.at(-1) === "--help";
  const { path, rest } = subcommandOf(help ? argv.slice(0, -1) : argv);
  if (!(path in SUBCOMMANDS)) {
    throw new Refused(`sbx ${path} is not in the harness's command table`);
  }
  for (const flag of argv) {
    const scoped = [...FORBIDDEN_FLAGS["*"], ...(FORBIDDEN_FLAGS[path] ?? [])];
    const name = flag.split("=")[0];
    if (scoped.includes(name)) {
      throw new Refused(`sbx ${path} ${name} is never passed`);
    }
  }
  if (help) return { path, mutates: false };
  const spec = SUBCOMMANDS[path];
  if (path.startsWith("daemon ") && path !== "daemon status") {
    if (!options.daemon) {
      throw new Refused(
        `sbx ${path} needs --allow-daemon-restart (it affects every sandbox of this user)`,
      );
    }
    return { path, mutates: true };
  }
  if (!spec.mutates) {
    // A read may name a sandbox or template; only ours.
    let target = positional(rest)[0];
    if (path === "template inspect" && target) target = templateRepo(target);
    if (
      target !== undefined &&
      ["inspect", "volume inspect", "template inspect"].includes(path) &&
      !owned(target)
    ) {
      throw new Refused(`sbx ${path} ${target}: not a harness name`);
    }
    return { path, mutates: false };
  }
  if (path === "create") {
    // At most the agent name: a second positional is a workspace PATH,
    // which would mount a host directory (README: none is ever mounted).
    const args = positional(rest);
    if (args.length > 1 || (args.length === 1 && !AGENT.test(args[0]))) {
      throw new Refused(
        `sbx create takes at most an agent name, not ${args.join(" ")} (no host path is mounted)`,
      );
    }
  }
  const targets = mutationTargets(path, rest);
  if (targets.length === 0) {
    throw new Refused(`sbx ${path} names no target`);
  }
  for (const target of targets) {
    if (!owned(target)) {
      throw new Refused(
        `sbx ${path} ${target}: not created by this run (ADR 0052 4.4)`,
      );
    }
  }
  return { path, mutates: true, targets };
}

// Flags that take a value, so the value is not read as a positional.
const VALUED = new Set([
  "--name",
  "-t",
  "--template",
  "--cpus",
  "-m",
  "--memory",
  "--pull",
  "--skills",
  "--static-mcp",
  "--on-timeout",
  "--ttl",
  "--page-size",
  "--deny-network",
  "-v",
  "--volume",
  "-u",
  "--user",
  "-w",
  "--workdir",
  "--sandbox",
  "--id",
  "--resource",
  "--protocol",
  "--method",
  "--path",
  "--format",
]);

export function positional(rest) {
  const out = [];
  for (let i = 0; i < rest.length; i++) {
    const arg = rest[i];
    if (arg === "--") return out.concat(rest.slice(i + 1));
    if (arg.startsWith("-")) {
      if (VALUED.has(arg)) i++;
      continue;
    }
    out.push(arg);
  }
  return out;
}

function flagValue(rest, ...names) {
  for (let i = 0; i < rest.length; i++) {
    if (names.includes(rest[i])) return rest[i + 1];
    for (const name of names) {
      if (rest[i].startsWith(`${name}=`)) return rest[i].slice(name.length + 1);
    }
  }
  return undefined;
}

function mutationTargets(path, rest) {
  switch (path) {
    case "create": {
      const name = flagValue(rest, "--name");
      const volume = flagValue(rest, "-v", "--volume");
      const template = flagValue(rest, "-t", "--template");
      const out = [name ?? ""];
      if (volume) out.push(volume.split(":")[0]);
      // A template is read, not changed; still only ours or a built-in
      // agent image (no -t).
      if (template) out.push(templateRepo(template));
      return out;
    }
    case "exec":
      return [positional(rest)[0] ?? ""];
    case "stop":
    case "rm":
    case "volume create":
    case "volume rm":
      return positional(rest).length ? positional(rest) : [""];
    case "template load":
      // The manifest registers the tar only after its ref was checked
      // (an `aks-spike-` repository not already loaded; see tar.mjs).
      return [positional(rest)[0] ?? ""];
    case "template rm":
      return [templateRepo(positional(rest)[0] ?? "")];
    case "policy deny network":
    case "policy rm network":
      return [flagValue(rest, "--sandbox") ?? ""];
    default:
      return [""];
  }
}

// `localhost/aks-spike-ab12cd34-tpl:sx@sha256:...` -> `aks-spike-ab12cd34-tpl`
export function templateRepo(ref) {
  const noDigest = ref.split("@")[0];
  const last = noDigest.split("/").at(-1) ?? "";
  return last.split(":")[0];
}
