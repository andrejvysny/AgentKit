#!/usr/bin/env bash
# Claude Code Stop hook: in a cloud session Claude may not end its turn while
# scripts/check.sh is red.
#
# Exit 0: Claude may stop. Exit 2: stderr goes back to Claude and it keeps
# working. Any other code: the hook itself is broken; Claude stops anyway.
set -u
input=$(cat)

# Hooks run outside the sandbox on a developer machine, and the pre-push hook
# already runs the same checks there, so this only gates cloud sessions.
[ "${CLAUDE_CODE_REMOTE:-}" = "true" ] || exit 0

root=${CLAUDE_PROJECT_DIR:-$(git rev-parse --show-toplevel 2>/dev/null)}
cd "$root" 2>/dev/null || exit 1

session=$(printf '%s' "$input" |
  sed -n 's/.*"session_id"[[:space:]]*:[[:space:]]*"\([A-Za-z0-9_-]*\)".*/\1/p' | head -n 1)
state_dir=${TMPDIR:-/tmp}/claude-stop-hook/${session:-unknown}
mkdir -p "$state_dir" || exit 1

# The tree as it stands: HEAD, tracked edits and untracked files. A tree that
# already passed is not checked again, so question-and-answer turns stay fast.
tree=$({
  git rev-parse HEAD
  git diff HEAD
  git ls-files -z --others --exclude-standard | xargs -0 -r git hash-object
} 2>/dev/null | git hash-object --stdin)
[ "$(cat "$state_dir/passed" 2>/dev/null)" = "$tree" ] && exit 0

log=$state_dir/check.log
bash scripts/check.sh >"$log" 2>&1
status=$?

if [ "$status" -eq 0 ]; then
  printf '%s' "$tree" >"$state_dir/passed"
  rm -f "$state_dir/failures"
  exit 0
fi

if [ "$status" -ne 1 ]; then
  echo "stop hook: scripts/check.sh could not run (exit $status); nothing was verified" >&2
  tail -n 20 "$log" >&2
  exit 1
fi

# Three blocked stops per session, then let the turn end: a check Claude
# cannot fix must not hold the session forever. Red code can get through
# this way, so the merge gate still decides.
failures=$(($(cat "$state_dir/failures" 2>/dev/null || echo 0) + 1))
printf '%s' "$failures" >"$state_dir/failures"
if [ "$failures" -gt 3 ]; then
  echo "stop hook: scripts/check.sh is still red after 3 attempts; stopping with a red tree" >&2
  exit 1
fi

{
  echo "scripts/check.sh failed (attempt $failures of 3). Fix the cause; do not edit the check."
  tail -n 60 "$log"
} >&2
exit 2
