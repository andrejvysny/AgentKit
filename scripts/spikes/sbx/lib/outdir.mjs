// The run's output directory holds the manifest that `--cleanup-only`
// trusts and raw logs that can name the Docker account, so it must be
// private: owned by the current user, mode 0700, and reachable only
// through directories no other user can rename or replace (ADR 0052
// 4.4 recommends a dedicated OS user on a shared host).

import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  realpathSync,
  statSync,
} from "node:fs";
import {
  basename,
  dirname,
  isAbsolute,
  join,
  relative,
  resolve,
  sep,
} from "node:path";
import { Refused } from "./commands.mjs";

const STICKY = 0o1000;

export function currentUid() {
  return process.getuid?.() ?? null;
}

// Problems with one ancestor directory (stat, symlinks followed). An
// ancestor must be owned by the user or by root, and must not be
// writable by group or others unless it is sticky (like /tmp).
export function ancestorProblems(path, st, uid) {
  const problems = [];
  if (!st.isDirectory()) problems.push(`${path} is not a directory`);
  if (uid !== null && st.uid !== uid && st.uid !== 0) {
    problems.push(`${path} is owned by uid ${st.uid}, not by you or root`);
  }
  if ((st.mode & 0o022) !== 0 && (st.mode & STICKY) === 0) {
    problems.push(
      `${path} is writable by group or others (mode ${(st.mode & 0o7777).toString(8)}) and not sticky`,
    );
  }
  return problems;
}

// Problems with the output directory itself (lstat, no symlink).
export function leafProblems(path, st, uid, { mode = true } = {}) {
  const problems = [];
  if (st.isSymbolicLink()) problems.push(`${path} is a symbolic link`);
  else if (!st.isDirectory()) problems.push(`${path} is not a directory`);
  if (uid !== null && st.uid !== uid) {
    problems.push(`${path} is owned by uid ${st.uid}, not by you`);
  }
  if (mode && (st.mode & 0o077) !== 0) {
    problems.push(
      `${path} has mode ${(st.mode & 0o777).toString(8)}, not 0700`,
    );
  }
  return problems;
}

function ancestors(dir) {
  const out = [];
  let p = realpathSync(dir);
  for (;;) {
    out.push(p);
    const up = dirname(p);
    if (up === p) return out;
    p = up;
  }
}

function refuseIf(problems) {
  if (problems.length) {
    throw new Refused(`unsafe output directory: ${problems.join("; ")}`);
  }
}

// Creates `out` as a private directory, or adopts an existing one that
// already is (mode 0700, ours, not a symlink); an existing directory is
// never chmodded. The directories above it are checked before anything
// is created under them. Throws Refused.
export function preparePrivateDir(out, uid = currentUid()) {
  const parent = dirname(out);
  let existing = parent;
  while (!existsSync(existing)) existing = dirname(existing);
  const chain = (dir) =>
    ancestors(dir).flatMap((p) => ancestorProblems(p, statSync(p), uid));
  refuseIf(chain(existing));
  mkdirSync(parent, { recursive: true, mode: 0o700 });
  refuseIf(chain(parent));
  if (existsSync(out) || isLink(out)) {
    refuseIf(leafProblems(out, lstatSync(out), uid));
    return out;
  }
  mkdirSync(out, { mode: 0o700 });
  // mkdir's mode is masked by the umask; this directory is our own.
  chmodSync(out, 0o700);
  refuseIf(leafProblems(out, lstatSync(out), uid));
  return out;
}

// Checks a directory an earlier run made, and its manifest, before
// `--cleanup-only` trusts it. Throws Refused.
export function checkPrivateDir(dir, uid = currentUid()) {
  if (!existsSync(dir)) throw new Refused(`${dir} does not exist`);
  refuseIf(leafProblems(dir, lstatSync(dir), uid));
  refuseIf(
    ancestors(dirname(dir)).flatMap((p) =>
      ancestorProblems(p, statSync(p), uid),
    ),
  );
  const manifest = join(dir, "manifest.json");
  if (existsSync(manifest)) {
    const st = lstatSync(manifest);
    const problems = [];
    if (!st.isFile()) problems.push(`${manifest} is not a regular file`);
    if (uid !== null && st.uid !== uid) {
      problems.push(`${manifest} is owned by uid ${st.uid}, not by you`);
    }
    if ((st.mode & 0o022) !== 0) {
      problems.push(`${manifest} is writable by group or others`);
    }
    refuseIf(problems);
  }
}

function isLink(p) {
  try {
    return lstatSync(p).isSymbolicLink();
  } catch {
    return false;
  }
}

// Whether `dir` (which may not exist yet) lies inside `root`. The
// nearest existing ancestor is resolved through symlinks and the rest
// appended, so a symlinked parent that points into `root` is caught
// before anything is created.
export function inside(root, dir) {
  let existing = resolve(dir);
  const rest = [];
  while (!existsSync(existing)) {
    const up = dirname(existing);
    if (up === existing) break;
    rest.unshift(basename(existing));
    existing = up;
  }
  const real = join(realpathSync(existing), ...rest);
  const rel = relative(realpathSync(root), real);
  return (
    rel === "" ||
    (rel !== ".." && !rel.startsWith(`..${sep}`) && !isAbsolute(rel))
  );
}
