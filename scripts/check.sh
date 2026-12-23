#!/usr/bin/env bash
# Fast gate for the edit loop and the Claude Code Stop hook. It reads the
# working tree, so it also covers work that is not committed yet:
#
#   fmt   cargo fmt --all --check        when a file under rust/ changed
#   arch  check-arch --changed <base>    when a file under rust/ changed
#   lint  biome check <changed files>    for changed .ts/.js/.mjs/.json files
#
# It runs no clippy and no tests. `node scripts/merge.mjs` on a committed
# tree is still the merge gate, and `node scripts/gates.mjs` the full battery.
#
# Exit 0: green. Exit 1: a check is red. Exit 3: the checks could not run
# (missing tool or base revision), which says nothing about the change.
set -u
cd "$(dirname "${BASH_SOURCE[0]}")/.." || exit 3

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "check: $1 is not installed, so the fast gate did not run" >&2
    exit 3
  }
}
need git

base=${AGENTKIT_MERGE_BASE:-origin/master}
git rev-parse -q --verify "$base^{commit}" >/dev/null 2>&1 || base=master
merge_base=$(git merge-base "$base" HEAD 2>/dev/null) || {
  echo "check: no origin/master or master to compare against; fetch it or set AGENTKIT_MERGE_BASE" >&2
  exit 3
}

# Committed, staged, unstaged and untracked paths since the merge base.
changed=$({
  git diff --no-renames --name-only "$merge_base"
  git ls-files --others --exclude-standard
} | sort -u)

failed=""
step() {
  local name=$1
  shift
  if "$@"; then echo "PASS $name"; else
    echo "FAIL $name" >&2
    failed="$failed $name"
  fi
}

if grep -q '^rust/' <<<"$changed"; then
  need cargo
  need node
  step fmt cargo fmt --all --check --manifest-path rust/Cargo.toml
  step arch node rust/scripts/check-arch.mjs --changed "$base"
else
  echo "SKIP fmt, arch (nothing under rust/ changed)"
fi

# Lint only the changed files: `biome check .` also reports fixtures and
# documents that were red before the change.
lintable=()
while IFS= read -r path; do
  case "$path" in
    *.ts | *.tsx | *.js | *.mjs | *.cjs | *.json) [ -f "$path" ] && lintable+=("$path") ;;
  esac
done <<<"$changed"
if [ "${#lintable[@]}" -gt 0 ]; then
  [ -x node_modules/.bin/biome ] || {
    echo "check: biome is not installed; run bun install --frozen-lockfile" >&2
    exit 3
  }
  step lint node_modules/.bin/biome check --no-errors-on-unmatched "${lintable[@]}"
else
  echo "SKIP lint (no changed file biome reads)"
fi

if [ -n "$failed" ]; then
  echo "check: RED:$failed" >&2
  exit 1
fi
echo "check: fast gate green against $base"
