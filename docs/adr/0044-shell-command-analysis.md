# ADR 0044: Shell command analysis

Status: accepted (2026-12-05, owner decision). Revises spec 10 (U5) for the
`ask` mode. Builds on ADR 0018 (coding tool pack) and ADR 0019 (human
requests).

## Context

In `ask` mode every `run_command` waits for a human, including `git status`
and `cat README.md`. Spec 10 (U5) let the token classifier
(`classify_shell_command`) skip the prompt for read-only commands in every
mode but `ask`, and that is still the rule for the token path. The classifier
sees a string of plain characters, so any quote, redirect or `cd` makes a
command `unknown` and prompts again. Agents write such commands all the time
(`cd src && rg -n x 2>/dev/null`), so the prompts are mostly noise and
users learn to approve without reading.

A deterministic judge fixes this without trusting the model: parse the
command with a real shell grammar, then prove from the syntax tree that it
cannot write, cannot start another program and cannot read outside the
workspace. This is the approach of Bionic-style command judges. What the
judge cannot prove falls back to the mode, as before.

## Decision

1. **A private module `shell_analysis` in `agentkit-toolpacks-coding`**
   (`mod.rs`, `extract.rs`, `word.rs`, `glob.rs`, `env.rs`, `git_repo.rs`,
   `git_config.rs`, `rules.rs`, `rules_git.rs`, `rules_special.rs`,
   `specs.rs`).
   Everything is `pub(crate)` or private; the crate's public API gains only
   `CodingPermissionGuard::with_workspace_root`. The parser is
   `brush-parser =0.5.0` (MIT, pure Rust, bash grammar, default features).
2. **Entry point**: `analyze(command, &AnalysisContext { root, cwd }) ->
   ShellAnalysis { verdict, reads, commands, reason }`. The verdict is
   `ProvenReadOnly` or `NotProven`. `reason` is the first blocking cause, a
   stable snake_case prefix plus detail (`unknown_command: rm`,
   `syntax: command_substitution`, `path_outside_root: /etc/passwd`).
3. **Fail closed.** A parse error is `NotProven("parse_error")`. The syntax
   allowlist is: sequences (`;`, newline), and-or lists (`&&`, `||`),
   pipelines (also a leading `!`) and simple commands. Subshells, brace
   groups, `if`/`for`/`while`/`case`, functions, `&`, `coproc`, `time`,
   here-documents and here-strings are `NotProven`.
4. **Words must be literal.** Allowed after quote removal: plain characters,
   single quotes, double quotes without `$` or a backtick, backslash escapes.
   Refused: variable, command, arithmetic and process substitution, brace
   expansion and a leading (or after `=` or `:`) tilde. Unquoted `*`, `?`,
   `[` are allowed only in path positions and only as two segment forms: a
   segment that is exactly `*` (never the last one) or `*.ext` with an
   alphanumeric extension of 1 to 10 characters that is not a sensitive
   extension. Anything else with glob characters (`id_*`, `src/x*`, `?`,
   `[a]`) is refused. A glob that opens a word is refused because it could
   expand to a file named like an option. When the root exists the glob is
   also expanded here with `read_dir` (hidden names never match, at most
   1000 matches), and every match must resolve inside the real root and not
   be sensitive, symlinks included. Without a root on disk (unit tests)
   only the lexical rules apply.
5. **Assignments** (`VAR=x cmd`, or alone) are `NotProven`.
6. **Redirects**: only `>/dev/null`, `2>/dev/null`, `&>/dev/null`, `2>&1`,
   `1>&2`, `>&2` and `< path` (a read, confined like any path). A
   duplication target must be all ASCII digits with the value 1 or 2: bash
   reads any other word (`>&+1`, `>& +01`) as a file name and writes to it.
7. **Command name**: a bare name in the rule table, or `/bin/<name>` and
   `/usr/bin/<name>`, mapped to the name. Anything else is
   `unknown_command`. Only the bare word `cd` is the builtin: macOS
   `/usr/bin/cd` changes directory in its own process, so the shell stays
   put while the narrowing below would assume it moved; it is refused.
8. **`cd <dir>`** is allowed when the directory resolves inside the root.
   `cd` with no argument, `-` or an option is refused. The working directory
   is tracked as a set: a failed `cd` leaves the shell where it was, so a
   pipeline runs only in the new directory when it follows the `cd` through
   `&&`, the `cd` is not negated (`! cd x` succeeds when `cd` fails), and
   every operator from the start of the and-or list up to it is `&&`
   (`true || cd a && x` and `cd a || cd b && x` run `x` where no `cd`
   moved). Everywhere else, after `;`, newline or `||` included, every path
   is confined under every possible directory. The set of reachable
   directories only grows: at every step
   (`&&`, `||`, `;`) it is the union of the previous set and the new one,
   never replaced, so `cd nosuch && true; cat ../x` is judged from the root
   as well. A `cd` in a multi-stage pipeline runs in a subshell and changes
   nothing.
9. **Paths** resolve lexically (join the working directory, collapse `.` and
   `..`), must stay inside the root, and must not be sensitive by the same
   segment rule the file tools use (`paths::is_sensitive_segment`: `.env`,
   keys, `.ssh`, `.git`). `/dev/null` is allowed. Because the root usually
   exists, existing symlinks are followed too: a path whose real location is
   outside the root, and a `..` after a symlink, are refused. Option values
   that are paths are confined the same way. An option that is not listed is
   refused, so an unknown option is never guessed to be harmless.
10. **Rules** (per command, allowed options only): `cat head tail wc nl file
    stat du ls tree basename dirname realpath readlink diff cmp comm` (paths);
    `pwd true false which echo` (literals); `grep egrep fgrep rg` (pattern
    first unless `-e`/`-f`; `rg` only with `--no-ignore` and without `--pre`, `-z`, `-u`,
    `--hidden`, `-L`, `-g`/`--glob`/`--iglob`, `-t`/`-T`/`--type*` and
    `--ignore-file`: an override glob, a type, or a `!` rule in a
    workspace `.ignore`, `.rgignore` or `.gitignore` whitelists a path, and
    rg then searches it even when it is hidden (`!.git/` prints
    `.git/config`); `grep` without `-R`); `find` (no `-exec*`, `-ok*`, `-delete`,
    `-fprint*`, `-fls`, `-L`); `ls` and `du` without `-L`/`--dereference`
    and `tree` without `-l`/`--follow` (each would follow a link out of the
    root); `sort` (no `-o`, `-T`, `--compress-program`);
    `uniq` (one operand at most); `cut tr jq`; `sed` (only `-n -E -r -e` and
    print-only scripts); `git` (below). `tail` refuses `-f`, `-F`,
    `--follow`, `--retry`. `diff` refuses `-N`/`--new-file` and any operand
    that is a glob or an existing directory after resolution: with a
    directory it compares every file in it, hidden ones included. `file`
    refuses `-f` (`echo /etc/passwd | file -f -` names its files on stdin).
    `jq` refuses filters that name `env`, `ENV`, `import`, `include`,
    `modulemeta`, `get_search_list` or `input_filename`, and `-f`.
    `git` takes only the leading globals `--no-pager` and `-C <dir>` (the
    directory is confined and becomes the base for `--` paths). Other globals
    (`-c`, `--exec-path`, `--git-dir`, `--work-tree`, `--config-env`, `-p`,
    `--paginate`) are refused. Subcommands: `status log diff show blame
    ls-files rev-parse describe shortlog grep cat-file`, `branch` (no
    arguments, `--list -a -r -v -vv --show-current --contains <rev>`), `tag`
    (no arguments or `-l`/`--list` with patterns), `remote` (no arguments;
    `-v` prints remote URLs, which may embed credentials). Every
    option word is judged by a per-subcommand **allowlist**: exact long option names
    and listed short characters; a short cluster (`-nA3`) is checked
    character by character and a value-taking character consumes the rest of
    the cluster. Git accepts unique abbreviations of long options, so an
    abbreviation (`--open`, `--ext-d`, `--conte`) is never on the list and is
    refused, as is every option not listed. Denied outright: `-O`, `-f`,
    `-X`, `-o`, `-S`, `--open-files-in-pager`, `--ext-diff`, `--textconv`,
    `--contents`, `--output*`, `--no-index`, `--exclude-from`,
    `--show-signature`, `--exec*`, `--filters`, a `--format`/`--pretty`
    and `--format`/`--pretty` without `=` (`shortlog` takes the next word as
    the format). Any argument of a git command that contains `%G`, `%+G`,
    `%-G` or `% G` is refused: a signature placeholder makes git run gpg, and
    formats arrive through other options too (`shortlog
    --group=format:%GS`). Any argument that starts with `:` or
    contains `:(` (pathspec magic, `:path` index revisions) is refused. A
    revision or pathspec that names a sensitive segment (`HEAD:.env`) is
    refused. Before a git command is proven, the repository git would use
    is located the way git finds it (`setup.c`), walking up from the
    canonical working directory and never above the canonical root:
    - A directory on the way that holds `HEAD`, `objects` or `refs` is
      refused (`bare_repository`): git may take it for a bare repository
      before it looks at its `.git`.
    - A `.git` directory must be one git accepts: a valid `HEAD` (a symlink
      into `refs/`, `ref: refs/...` or an object id), and searchable
      `objects/` and `refs/` in the common dir. git skips any other `.git`
      and keeps walking up, so it is refused (`invalid_gitdir`). `HEAD` is
      read as git does: after `ref:` only space, tab, LF and CR are
      skipped (a form feed makes git walk on).
    - A `.git` file must be exactly one line `gitdir: <path>` without
      padding, and a `commondir` file exactly one line, read as git reads
      them; anything else is refused.
    - No repository at or below the root is not proven (`no_repository`):
      a repository found above the root would show files outside it
      (`git log -p`), and outside any repository `git diff a b` compares
      plain files. The walk stops at the root.
    - A `.git` file's target must itself pass the `.git` directory check
      above (git's `read_gitfile` refuses anything else).
    - The git dir and the common dir must resolve inside the canonical
      root, and no entry anywhere in either (at most 50,000 entries each)
      may be a symlink, except a top-level `HEAD` that git accepts (a link
      into `refs/` without `..`). git reads `info/grafts`, `logs/`,
      `worktrees/*/HEAD`, `packed-refs`, objects and refs through a link and
      prints what it finds. A gitfile, a `commondir` or a symlinked `.git`
      that leads outside is refused.
    - An index entry that is a gitlink (mode `160000`) is refused, with or
      without `.gitmodules`: `git status` and `git diff` run `git status`
      in each checked-out gitlink, whose config and hooks are not scanned.
      The index is read the way git reads it: each entry sized by the name
      length in its flags (not by the first NUL), extended flags honoured
      in any version, v4 prefix compression decoded, and the extensions
      walked to the checksum. The object id width comes from the common
      dir's `extensions.objectformat`, read by the same tokenizer as the
      key allowlist; only an exact `sha1` or `sha256` is accepted, and the
      key in any other config file is refused. An index that does not parse
      that way, a split index (a `link` extension), a threaded index
      (`EOIE`/`IEOT`: git then reads entries at recorded offsets), an index
      over 64 MiB, or one that is not a regular file (opened without
      blocking) is refused.

    Then `.gitmodules` at the worktree top, `modules/` or
    `objects/info/alternates` in the git dir or the common dir, and any
    entry of their `hooks/` other than `*.sample` (`git status` refreshes
    the index and fires `post-index-change`) refuse the command. The
    `config` of the git dir and of the common dir, and `config.worktree`,
    are read (at most 256 KiB each, regular files only) with a strict
    subset of git's grammar: a line is blank, a comment, a section header
    alone, or one `key` / `key = value`; a line ending in `\` (git joins the
    next line to the value), a key on a header line, or anything else not
    understood is refused. Every key must be on an **allowlist**:
    `core.{repositoryformatversion, filemode, bare, logallrefupdates,
    ignorecase, precomposeunicode, symlinks, autocrlf, eol, safecrlf,
    quotepath, abbrev}`, `remote.<name>.{url, fetch, pushurl, push, tagopt,
    prune}`, `branch.<name>.{remote, merge, rebase, pushremote}`,
    `user.{name, email}`, `init.defaultbranch`, `pull.{rebase, ff}`,
    `push.{default, autosetupremote}`, `fetch.prune`, `merge.ff`,
    `rebase.autostash`, `color.{ui, diff, status, branch}`,
    `extensions.objectformat`, `gc.auto`, `index.version`,
    `feature.manyfiles`, `protocol.version`. Only `remote` and `branch`
    take a subsection. Every other key is refused, among them
    `core.fsmonitor`, `core.pager`, `core.hooksPath`, `core.worktree`,
    `diff.external`, driver commands, `alias.*`, `include.path`,
    `includeIf.*`, `submodule.*`, `pretty.*` (a named format may hold
    `%G?`, which runs gpg) and `log.showSignature`. Reason:
    `git_repo_config: <section.key>` (`<section>.*.<key>` with a
    subsection) or the check that failed.
11. **Guard integration.** For `run_command` only (never `run_tests`), after
    the namespace, capability and role-ceiling checks and the plan-tool
    handling, and before the mode matrix: if the token classifier does not
    say `HighRisk` and the analyzer proves the command read-only, the call is
    allowed in every mode, `ask` included. The token bypass is unchanged (it
    still excludes `ask`). The analyzer never overrides `HighRisk` and never
    lifts a role ceiling. The guard needs the workspace root:
    `CodingPermissionGuard::with_workspace_root(root)`, set by the runtime's
    coding lane only when the lane's `sandbox` option is `required`. The
    proof that a command reads nothing sensitive leans on the Seatbelt
    profile's file denies (see Known limits), so with `sandbox: "off"` the
    root is withheld and every command keeps the mode's verdict. A host that
    builds the guard itself must follow the same rule. Without a root, or
    with a relative one, the analyzer is not used. The working directory is the call's `directory`/`cwd` argument
    joined to the root, and must itself be inside the root; `run_command`
    resolves the same argument against the root, so both see one directory.
    The analyzer is skipped when the call carries a field other than
    `command`, `directory`/`cwd`/`workdir` and `timeout`/`timeoutMs`.
12. **Environment.** `sanitized_env` always drops `CDPATH`. The analysis
    context carries the environment the command will receive (the pack's
    `environment`, else the process environment, passed through
    `sanitized_env`; `CodingPermissionGuard::with_environment` supplies the
    pack's). If it holds a non-empty `BASH_ENV`, `ENV`, `GLOBIGNORE`,
    `SHELLOPTS` or `BASHOPTS`, a `BASH_FUNC_*` exported function, or one of
    the git variables that name a program, directory or config
    (`GIT_PAGER`, `GIT_EXTERNAL_DIFF`, `GIT_DIR`, `GIT_WORK_TREE`,
    `GIT_EXEC_PATH`, `GIT_CONFIG*`, `GIT_TRACE*` and similar), nothing is
    proven (`environment: <name>`).

### Revision of spec 10 (U5)

Spec 10 kept `ask` out of the read-only bypass so a human saw every command.
That still holds for the token classifier: a command it calls `ReadOnly`
still prompts in `ask`. A command the analyzer proves read-only now runs
without a prompt in `ask` as well, because the proof covers what the token
check cannot (quoting, redirects to `/dev/null`, `cd`, `||`).

## Assumptions

- The binaries behave as documented: `/bin/cat`, `rg`, `git` and the rest are
  not hostile and do not run code from the workspace on a read.
- `PATH`, `RIPGREP_CONFIG_PATH`, the other `GIT_*` variables and the user's
  global (`~/.gitconfig`) and the system git configuration are not
  attacker-controlled; the repository's own config is held to an allowlist
  (rule 10), the global and system ones are out of scope.
- The command is run by `/bin/bash -c` (ADR 0018). The grammar is bash's;
  other shells are out of scope.
- The Seatbelt profile applies to every command the analyzer proves (rule
  11 keeps the analyzer off without it). The analyzer decides when to skip
  a prompt; it does not replace the sandbox.
- Recursive content reads are never proven: `grep -r`/`-R`/`--recursive`/
  `-d recurse` and `diff -r` would read hidden files such as `.env`, and the
  Seatbelt profile does not exist off macOS. `rg --no-ignore` stays proven
  because it skips hidden files and reads no ignore file whose `!` rule
  could whitelist one (`-u`, `--hidden`, `-L`, globs and types refused).
- Claude Code's own `Bash` tool in the native lane is a separate permission
  path and is not covered.

## Fail-closed rules

Anything not understood is `NotProven`, never an error: a parse failure, an
unlisted syntax node, an unlisted command or option, a word that is not
literal, a path that cannot be shown to be inside the root. `NotProven`
returns to the mode matrix, so the worst case is the prompt the user had
before. Added after adversarial review:

- The reachable-directory set is a union, never replaced (rule 8).
- Git options are an exact allowlist; abbreviations and clusters are
  checked per character; `:`-leading and `:(` arguments are refused.
- A git command needs a located repository with a clean config scan.
- Glob segments are `*` or `*.ext` only, expanded here and confined per
  match, at most 1000 matches.
- A backslash-newline (or backslash-CRLF) anywhere in the command is
  `syntax: line_continuation`: the grammar here and bash's disagree on where
  a continuation ends a comment or a word.
- `ls`/`du` `-L` and `--dereference`, and `tree` `-l`/`--follow`, are refused.
- A hostile environment (rule 12) blocks every proof.
- Second review: a directory that looks like a bare repository, a `.git`
  git would skip, a repository only above the root, a padded gitfile, hooks,
  submodules and alternates block git; repository config keys are an
  allowlist read with a strict grammar instead of a substring denylist.
  A `>&` target must be all digits. Only a `cd` reached through `&&` alone
  and not negated narrows the next directory. `diff` never takes a
  directory, a glob, `-N` or `--new-file`; `file` never takes `-f`; `jq`
  never names `modulemeta` or `get_search_list`. The analyzer is off when
  the sandbox is (rule 11).

## Known limits

- Git reads objects, not workspace files, so a secret that was committed (or
  a tracked `.env`) can be printed by `git diff`, `git show`, `git log -p`
  and `git grep`. Pathspecs are checked lexically only. The Seatbelt profile
  cannot help, because the content comes from `.git`.
- `git status` refreshes `.git/index`: a benign write that the Seatbelt
  profile allows for git.
- The global and system git configuration and `PATH` are the user's own and
  are trusted, not scanned. That includes drivers they define: a
  `.gitattributes` in the workspace can select a filter or textconv driver
  of the global config (`filter=lfs` runs `git-lfs`).
- `rg --no-ignore` skips hidden files but reads every other file it finds,
  untracked and ignored ones included: `rg -n .` prints a `server.key` in the root.
  The sensitive-segment rule applies to the paths named on the command
  line, not to the files a search walks into. Only the Seatbelt profile's
  sensitive-file denies keep such a file unread, which is why the analyzer
  is off without the sandbox. A secret under a name the segment rule does
  not know (`notes/token.txt`) is readable by any proven read, as it is by
  the file tools.
- `git diff /dev/null f` (a path outside the worktree) switches git to
  `--no-index`, which reads `f` from disk like `diff` does, untracked and
  ignored files included. `f` still passes the sensitive-segment rule, and
  git prints a symlink's target name, not its content.
- A git dir with more than 50,000 entries (many loose objects) is not
  proven; `git gc` brings it back. A root
  that is a subdirectory of a repository (its `.git` above the root) is
  not proven. Linked worktrees (their git directory has no `config`, and
  the common dir often lies outside the root) are not proven today.
- The analysis and the run are separate steps (TOCTOU): a file, link,
  hook or config that changes in between (another process, an earlier
  approved command still running) is not seen. The sandbox still applies
  to the run.
- `file -L` and `stat -L`/`--dereference` still follow a link out of the
  root to read its type or metadata; they do not print content.

## Consequences

- `ask` stops prompting for the common read-only commands, so a prompt
  carries more information.
- One more dependency (`brush-parser` and its transitive crates) in a layer-4
  crate. Its grammar is a second opinion to bash, not bash; a command the two
  parse differently is the main residual risk, which is why the word and
  option rules are strict and the table is a short allowlist.
- The rule table needs maintenance: a new option of a listed command is
  refused until someone lists it.
- `git branch` and `git tag` are in the table, but the token classifier calls
  them `HighRisk`, so the guard still asks for them.
