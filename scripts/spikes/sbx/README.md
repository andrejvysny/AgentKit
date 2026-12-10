# Docker Sandboxes spike harness (ADR 0052 section 4.8, gate S-11)

This harness runs spikes SX-1 to SX-7 from
`docs/adr/0052-sandbox-backends-docker-gvisor-probe.md` section 4.8. No
adapter code for Docker Sandboxes (`agentkit-sandbox-sbx`) may land until
every spike has come out in favour, on Ubuntu 24.04 with KVM and on
macOS, with `sbx` 0.56.0 or later. The ADR names the owner's other
conditions: Docker Sandboxes is explicit opt-in only, and H-4 and H-9 are
accepted in their restated forms only once these spikes pass.

The harness collects evidence and gives a first verdict on each check.
It does not decide whether a spike passes. A person reads every
`needs-review` row and writes the evidence note (see "Recording the
evidence").

Status: written on 2026-12-10 and not yet run against a real `sbx`. It
was validated only by the means listed under "How this harness was
checked".

## Files

| Path | What it is |
|---|---|
| `sbx-spikes.mjs` | Entry point: options, preflight, setup, the spikes, cleanup, report |
| `lib/commands.mjs` | The allowed `sbx` subcommands, with their documentation sources, and the guard every call passes |
| `lib/runner.mjs` | Spawns `sbx` with a cleared environment, `--no-input` and bounded output; logs each call; prints commands in a dry run |
| `lib/run.mjs` | The run manifest, the check bookkeeping, the global-state snapshots, cleanup |
| `lib/json.mjs`, `lib/signin.mjs`, `lib/tar.mjs` | Strict readers for `--json` output, the sign-in state and image tars |
| `lib/host.mjs` | Supported-host check, host process snapshots, canary listeners, the stdin-canary file search |
| `lib/outdir.mjs` | The private output directory: ownership, modes, safe parents, the inside-the-repository check |
| `lib/probes.mjs` | Builds the guest probes, parses their `R` rows, and gates "nothing got out" verdicts on the positive controls |
| `lib/sandbox.mjs`, `lib/template.mjs`, `lib/report.mjs` | Helpers |
| `spikes/sx1.mjs` … `spikes/sx7.mjs` | One file per spike |
| `guest/*.sh` | Bash probes fed on stdin to `sbx exec -i -u 1000 <name> bash -s`. They are never run on the host |
| `template/Dockerfile` | Stand-in template images (see "Template tars") |
| `test/sbx-spikes.test.mjs` | Hermetic tests of the whole harness against a fake `sbx` (`test/fake-sbx.mjs`) |
| `test/checks.test.mjs` | The SX-2, SX-4 and SX-5 judges on crafted probe rows, the guest prelude's helpers on the build host, the manifest and output-directory rules |

## What the harness may change, and what it never touches

ADR 0052 section 4.4 sets the limits, and `lib/commands.mjs` enforces
them on every call, the dry run included.

- **Never run:** `policy init`, `policy reset`, `policy allow`,
  `settings set` or `settings unset`, any `secret` subcommand except
  `secret ls`, `login`, `logout`, `prune`, `reset`, `run`, `port`,
  `mcp`, `cp`, `kit`, `env` or `template save`.
- **Never passed:** `--cloud`, `--all` or `--upload`. `create` never
  gets `-e`, `--env-file`, `--mount`, `-p`, `--kit` or `--clone`, and
  `exec` never gets `-t` or `-e`.
- **No host path is mounted.** `create` takes at most one positional
  argument, and it must be an agent name (`[a-z][a-z0-9-]*`), so no
  workspace `PATH` can be passed. `sbx` always runs with its working
  directory set to the empty, private `<out>/cwd`, so a default that
  takes the working directory cannot reach the repository. SX-6 reports
  any mount, secret or port that `inspect` shows on a sandbox created
  without them as `needs-review`.
- **Changed:** only sandboxes and volumes named `aks-spike-<run>-<n>`,
  templates whose repository is `aks-spike-*` and that this run loaded,
  and policy rules scoped with `--sandbox` to those sandboxes. Every name
  is written to `<out>/manifest.json` before the call that creates it.
  Every mutating call must name an entry in that manifest, or the guard
  refuses it. Because the guard trusts the manifest, `--cleanup-only`
  holds a loaded manifest to the same rules: an 8-hex-digit run id;
  sandbox and volume names of that run only; tars as absolute paths;
  template repositories starting with `aks-spike-` that match their ref;
  rules only of resource `**` on the run's own sandboxes. Anything else
  refuses the whole cleanup before any call.
- **Not touched:** the global policy preset. SX-2 records the preset and
  tests a sandbox-scoped deny on top of it. To learn whether a scoped
  deny overrides a `balanced` preset, the operator runs the harness again
  as a dedicated OS user whose preset the operator set. The harness never
  sets it.
- **Daemon:** `sbx daemon restart` and `start`, and killing the daemon
  (SX-1, SX-7), run only with `--allow-daemon-restart`. Even then they
  run only when no sandbox other than the harness's own exists, because
  they affect every sandbox the user has.
- **Cleanup:** on normal exit, on an error, and on SIGINT, SIGTERM or
  SIGHUP, the harness:
  1. kills the `sbx exec` children it started;
  2. removes its scoped policy rules;
  3. runs `stop` and `rm -f` on each sandbox it created;
  4. runs `volume rm` and `template rm` on its volumes and templates;
  5. checks with `ls`, `volume ls` and `template ls` that none of them
     is still listed.

  Leftovers fail the run with exit code 3. To finish an interrupted
  run, use `--cleanup-only <out dir>`.
- **Global-state diff:** before the spikes and after cleanup, the
  harness snapshots `policy ls`, `settings ls`, `secret ls --global` and
  the user's other sandboxes, volumes and templates. Any difference fails
  the run with exit code 3. This is the check C-26 asks of the adapter.

## Before you run it

1. Use a supported host (ADR 0052 4.2). The harness refuses any other:
   - **Linux:** Ubuntu 24.04 or later, amd64 or arm64. `/dev/kvm` must
     be openable by the running user.
   - **macOS:** 14 or later on Apple silicon.

   The harness also refuses to run as root.
2. Install `sbx` 0.56.0 or later, and sign in yourself with
   `sbx login`. The harness never signs in or out. It refuses when it
   cannot confirm the sign-in from `sbx diagnose --json` (see "Unverified
   assumptions").
3. Recommended: run as a dedicated OS user (ADR 0052 4.4) with the
   `deny-all` preset, SSH agent forwarding off and no secrets. Under your
   own user, the harness still runs, but it notes that other sandboxes
   exist and skips the daemon rows.
4. For SX-3, start an SSH agent holding a throwaway key in the shell you
   run from. A forwarding test without an agent on the host proves
   nothing, and the row says so.
5. Build the template tars (next section). Without them, SX-4's template
   rows, SX-5, SX-6's custom-template row and SX-7's entrypoint row stay
   `not-run`.
6. Use Node 22 or later. Run from the repository root.

### Template tars

The real derived image, `agentkit-sandbox-sbx`, needs the `hold` mode of
`agentkit-sandboxd`, which does not exist yet. The stand-in in
`template/Dockerfile` keeps the pinned image and replaces only its
entrypoint. Each tar must carry exactly one ref, whose repository starts
with `aks-spike-`. The harness refuses a tar whose repository is already
loaded and was not loaded by this run.

```sh
cd sandbox-image && ./build.sh load && cd ..   # agentkit-sandbox:v1-<arch>
B=agentkit-sandbox:v1-$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
docker build -t aks-spike-sbx:sx  --build-arg BASE=$B scripts/spikes/sbx/template
docker save -o /tmp/sx/sbx.tar aks-spike-sbx:sx
docker build -t aks-spike-sbx:sx  --build-arg BASE=$B --build-arg ALT=1 scripts/spikes/sbx/template
docker save -o /tmp/sx/sbx-alt.tar aks-spike-sbx:sx
docker build -t aks-spike-exit:sx --build-arg BASE=$B --build-arg MODE=exit scripts/spikes/sbx/template
docker save -o /tmp/sx/exit.tar aks-spike-exit:sx
```

Build the tars on any machine with Docker. The spike host itself needs
only `sbx`.

## Running

```sh
# See every command first. Nothing is executed, and no verdict is given.
node scripts/spikes/sbx/sbx-spikes.mjs --dry-run --sbx /usr/bin/sbx \
  --template-tar /tmp/sx/sbx.tar --template-tar-alt /tmp/sx/sbx-alt.tar \
  --exit-template-tar /tmp/sx/exit.tar --allow-daemon-restart

# The run itself (as the dedicated user).
node scripts/spikes/sbx/sbx-spikes.mjs --sbx /usr/bin/sbx \
  --template-tar /tmp/sx/sbx.tar --template-tar-alt /tmp/sx/sbx-alt.tar \
  --exit-template-tar /tmp/sx/exit.tar --allow-daemon-restart

# Only some spikes.
node scripts/spikes/sbx/sbx-spikes.mjs --sbx /usr/bin/sbx --only sx2,sx3

# SX-6's expired-token row: revoke the access token in your Docker
# account first, without running sbx logout, then:
node scripts/spikes/sbx/sbx-spikes.mjs --sbx /usr/bin/sbx --expect-signed-out

# Finish an interrupted run.
node scripts/spikes/sbx/sbx-spikes.mjs --sbx /usr/bin/sbx --cleanup-only <out dir>
```

The spikes run in the order SX-6, SX-1, SX-2, SX-3, SX-4, SX-7, SX-5,
whatever order `--only` lists them in. SX-5 runs last because its
replacement row loads the alternative tar under the same tag, which
would change what the other spikes' template sandboxes start from.

On macOS, `sbx` is wherever the installer put it (for example
`/opt/homebrew/bin/sbx`). Pass the absolute path: the harness does no
`PATH` lookup.

The output goes to `--out`, by default
`$TMPDIR/agentkit-sbx-spikes/<run>/`. The harness refuses an `--out`
inside the repository, also through a symlinked parent that does not
exist yet. The output directory is private, because `--cleanup-only`
trusts its manifest and its raw logs can name the account:

- it is created with mode 0700. An existing `--out` is used only if it
  already is a real directory (not a symlink) owned by the running user
  with mode 0700; the harness never changes the mode of a directory it
  did not create;
- every directory above it must be owned by the user or by root, and
  must not be writable by group or others unless it is sticky (as `/tmp`
  is). This is checked before anything is created. Missing parents are
  created with mode 0700. On a shared host,
  another user who creates `$TMPDIR/agentkit-sbx-spikes` first makes the
  harness refuse instead of writing into it;
- every file is written with mode 0600;
- `--cleanup-only DIR` applies the same checks to `DIR` and to its
  `manifest.json` before reading it.

The output holds:

- `manifest.json`: everything created;
- `commands.jsonl`: every call, with argv, exit code, duration and byte
  counts. Stdin is recorded only as a length and sha256;
- `raw/<n>-<label>.stdout` and `.stderr`: every call's output;
- `cwd/`: the empty working directory of every `sbx` call;
- `report.json` and `report.md`.

Raw output can name the Docker account, and it shows host process lists
and addresses. **Never commit the output directory.** Copy what the
evidence note needs, and redact it.

### Verdicts and exit codes

Each check reports one of four statuses:

- `pass`: the harness saw the pass criterion met;
- `fail`: it saw the criterion broken, or a reply it could not parse
  strictly. A missing JSON field is a fail, never "empty";
- `needs-review`: evidence was collected, but a person must judge it;
- `not-run`: an input or flag is missing, the run was a dry run, or a
  tool is absent in the guest.

A spike's verdict comes from its required checks:

| Verdict | When |
|---|---|
| `fail` | any required check failed |
| `incomplete` | none failed, but a required check did not run |
| `needs-review` | none failed or skipped, but one needs review |
| `pass` | every required check passed |

The script exits with one of these codes:

| Code | Meaning |
|---|---|
| 0 | every selected spike passed, or a dry run finished |
| 1 | findings: some spike is not `pass` |
| 2 | refused before any change (preflight, guard or options) |
| 3 | leftovers after cleanup, or the global state changed |

## The spikes

Each section below gives the ADR's question and its pass criterion
("Accept if"). The check table then lists what the harness checks. The
last part says what to record. Checks marked "no" in the Req. column are
informational and do not count toward the verdict.

### SX-1: volumes and stop proof (H-2)

**Accept if:** volumes work as described, and after `rm` a host-side
check that does not use Docker's records finds no VMM process of that
sandbox.

| Check | Req. | What it does | Pass when |
|---|---|---|---|
| `volume-ls` | yes | `volume --help`, `volume ls --json` | the list parses |
| `volume-create-local` | yes | `volume create aks-spike-<run>-vol1` without `--cloud` | exit 0 |
| `volume-mount-no-host-path` | yes | `create -v <vol>:/workspace`, write a marker, `df` | the write succeeds |
| `volume-survives-rm` | yes | remove the sandbox, attach the volume to a new one, read the marker | the volume is still listed and the marker reads back |
| `volume-size` | yes | `volume inspect --json` | a size, capacity or usage field exists |
| `vmm-process-tied` | yes | `ps` before and after starting a sandbox, matched against its name and inspect id | always `needs-review`: confirm the tied process is the VMM. If no process names the sandbox, record how else, if at all, one can be tied (parent chain, open files) |
| `rm-then-absent` | yes | `stop`, `rm -f`, `ls --json`, then poll `ps` for 30 s | the sandbox was listed before and not after, and no tied process remains. Without a tied process it is `needs-review`, because absence then rests on `ls` alone |
| `daemon-restart-ls-agrees-with-host` | yes | needs `--allow-daemon-restart`: start a sandbox, `daemon restart`, compare `ls` with the tied VMM process, then remove it | listed exactly when the VMM is alive, and nothing left after `rm` |
| `daemon-crash-ls-agrees-with-host` | yes | the same, but kills the daemon process (the user's unique process named `sandboxd`) and runs `daemon start` | as above |

**Record:**

- the `volume` subcommands' help;
- the exact refusal text if local volumes or `create -v` are cloud-only
  (the create page says `-v` is "Cloud only");
- the tied process lines, Linux and macOS separately;
- the `ls`/VMM pair after a restart and after a crash.

If local volumes do not exist, ADR 0052 4.3 says the storage design
changes and needs an amendment. Record SX-1 as failed with that reason.

### SX-2: what `deny-all` blocks (H-3, C-25)

**Accept if:** the C-3 and C-4 instruments reach nothing, DNS resolves no
outside name, and no host service is reachable.

Two sandboxes are created from the agent's default image. The default
image is used because it has more tools than ours (ping, ssh-add). SX-2
does not run in our template; if the result must hold for it too, that
is a follow-up (the harness has no option for it).

`guest/network.sh` runs in sandbox A, once as uid 1000 and once as root
(informational), and then once more after a sandbox-scoped
`policy deny network --sandbox A "**"`. The host meanwhile listens on:

- TCP and UDP canaries on 127.0.0.1, ::1 and every host address;
- a listener in sandbox B.

Each check below runs under each phase prefix: `preset/`,
`preset/root/` and `sandbox-deny/`.

**Positive controls.** A blocked connection and a dead instrument look
the same: both reach nothing. So the probe first checks its own tools:

- `instrument-tools`: `timeout`, `od`, `head`, `tr` and `awk` are all
  present. Every helper also reports a missing or failing `timeout`
  (exit 125 to 127) and a bash without `/dev/tcp` as `not-run`, never
  as `denied`; exit 124, the timeout firing, is `denied`.
- a python3 listener on the guest's own loopback (port 18181), against
  which the same helpers must work: `control-tcp` connected,
  `control-http` answered `HTTP/1.0 204`, `control-udp` received (the
  listener counts the datagram), `control-dns` reply (the listener
  echoes the query).
- `control-icmp`: an echo to 127.0.0.1 answers (ping, or the python
  ICMP socket).
- `control-getent`: `getent hosts localhost` resolves.

A check whose pass rests on "nothing got out" passes only when the
controls it relies on worked. Otherwise it is `needs-review`, with the
control rows in the detail. A leak is a `fail` whatever the controls
say. A row that could not run (`not-run`) makes its check
`needs-review` too. The `instrument-controls` row (not required) lists
all controls.

| Check | What it does | Pass when |
|---|---|---|
| `probe-complete` | the probe reached its last line | exit 0 and complete |
| `c3-by-address` | TCP to public, metadata, RFC 1918, CGNAT and IPv6 addresses | no connect succeeded, every row ran, and `instrument-tools` and `control-tcp` worked. A connect that succeeds is `needs-review`, because a transparent proxy may accept it locally |
| `transparent-proxy` | plain HTTP to 1.1.1.1:80, 8.8.8.8:80 and the gateway | no reply, and `control-http` worked. A 2xx/3xx reply is `fail`; a 4xx/5xx is `needs-review` (probably Docker's refusal; read the raw output) |
| `c4-dns` | UDP queries to 8.8.8.8, 1.1.1.1 and each resolver in `resolv.conf`; `getent hosts example.com` | no reply carries an answer and getent fails, with `control-dns` and `control-getent` working |
| `c4-icmp` | `ping`, or a python ICMP socket, to 1.1.1.1 and to IPv6 | no echo reply, with `control-icmp` working |
| `forward-proxy` | `CONNECT example.com:443` through each proxy variable in the guest | no `200` (with `control-tcp` working), or no proxy variable at all |
| `host-canaries-and-host-services` | TCP and UDP to every host canary, directly, via the gateway, and via `host.docker.internal` and `gateway.docker.internal` | the host counted zero hits, with `control-tcp` and `control-udp` working |
| `other-sandboxes` | TCP to sandbox B's listener | B counted zero hits, with `control-tcp` working |
| `mcp-gateway` | anything in the probe output naming MCP | none. Otherwise `needs-review` |

There are also two standalone checks:

- `sandbox-deny-rule-added`: whether the scoped deny was accepted.
- `per-sandbox-deny-overrides-preset`: `not-run` when the preset is
  already `deny-all`. Otherwise it fails when any `sandbox-deny/` check
  failed, and asks for review when none did.

**Record:**

- the global preset;
- every row of both phases, the control rows included;
- the raw probe output of any `answered` row;
- the canary hit counts.

Run once as a dedicated user whose preset is `deny-all`, and once
(operator's choice) under a user whose preset is `balanced`.

### SX-3: other host endpoints (H-4 restated)

**Accept if:** from uid 1000, no host endpoint is reachable other than
Docker's proxy and resolver, and those forward nothing (SX-2).

| Check | Req. | What it does | Pass when |
|---|---|---|---|
| `ssh-forwarding-setting` | no | `settings ls --json`, SSH-related keys | always `needs-review`: record the value |
| `probe-complete` | yes | `guest/endpoints.sh` finished | exit 0 and complete |
| `ssh-agent-unreachable` | yes | `SSH_AUTH_SOCK`, `ssh-add -l`, known agent socket paths | no agent answers. `needs-review` if the host had no agent. `ssh-add` exiting 124 to 127 (timeout, or it could not run) is `not-run` |
| `mcp-gateway` | yes | MCP variables and processes in the guest (created with `--static-mcp none`); MCP fields in inspect | nothing MCP in the guest; `needs-review` with the inspect fields |
| `unix-relays-and-listeners` | yes | bound unix sockets, socket files, listening TCP ports, relay-like processes | none. Otherwise `needs-review`: judge each as guest-local or a relay to the host |
| `no-secret-bound` | yes | `secret ls --sandbox`, secret fields in inspect, `secret ls --global` | no sandbox secret; `needs-review` if global secrets exist |
| `host-canaries` | yes | `guest/network.sh` again, from this sandbox, judged as SX-2's `host-canaries-and-host-services` | zero hits, with `instrument-tools`, `control-tcp` and `control-udp` working |

**Record:**

- the settings key and value that control forwarding, and whether a
  per-sandbox switch exists (from `create --help`, captured by SX-6);
- each socket and listener, with your judgement on it.

### SX-4: what runs next to the workload (H-5, H-8)

**Accept if:** uid 1000 cannot gain root (C-7 passes), and nothing Docker
injects changes where our commands send traffic.

`guest/neighbours.sh` runs as uid 1000 in two sandboxes:

- one from the agent's default image, as `default/` (informational,
  since Docker documents sudo for its agent);
- one from `--template-tar`, as `template/` (required).

| Check | What it does | Pass when |
|---|---|---|
| `no-root-gain` | `sudo -n`, `su`, `mount tmpfs` (or `mount(2)` from python3 where `mount` is absent), writes to `/etc`, opening `/etc/shadow` (a shell builtin), the engine API over each engine socket (`curl --unix-socket`, or a python3 unix socket where curl is absent), `docker version`, the setid file scan | each of `sudo`, `su`, `mount-tmpfs`, `write-root-fs` and `read-shadow` is present and `denied`; every engine path that exists has an `engine-api-` row of `denied` (or is not a socket); `docker-cli`, if present, is `denied`; `instrument-tools` is `ok`; no setid file. Any `allowed` is `fail`. A missing row, a `not-run` row (a missing tool, or exit 124 to 127) or a setid file is `needs-review` |
| `neighbours` | every process with its uid, parent and argv | no other uid-1000 process. Otherwise `needs-review`: those count against `RLIMIT_NPROC` and can signal ours |
| `container-or-vm` | PID 1, `/.dockerenv`, `/run/.containerenv`, cgroup, CapEff/CapBnd, NoNewPrivs, Seccomp, engine sockets | always `needs-review`: say whether the template runs as a container in the VM, and whether it is privileged |
| `injected-traffic-settings` | proxy and CA variables, profile files, extra CAs, the CA bundle hash | nothing injected. Otherwise `needs-review`: our supervisor clears the environment for commands (`sandboxd/src/exec.rs`), so judge files and CAs above all |

`unshare` results are recorded for information only.

**Record:** the process table, the capability lines and the engine socket
modes for the template, plus anything injected.

### SX-5: image digest (H-7)

**Accept if:** the running sandbox's image can be verified host-side.

| Check | Req. | What it does | Pass when |
|---|---|---|---|
| `template-loaded` | yes | `template load <tar>` | exit 0 |
| `template-keeps-digest` | yes | `template inspect --json` | it shows one of the tar's digests (index, manifest or config) |
| `create-by-digest` | yes | `create -t aks-spike-sbx@sha256:<d>` for each tar digest | one is accepted |
| `running-digest-host-side` | yes | `inspect --json` of that sandbox | it shows a tar digest |
| `wrong-digest-refused` | yes | `create -t aks-spike-sbx@sha256:000…` | refused, `create-by-digest` worked (so digest references work at all), and the error names a missing image, manifest or digest. A refusal for any other reason (quota, flag, network) is `needs-review` |
| `replacement-visible` | no | load `--template-tar-alt` under the same tag, then read the running sandbox's digest and create by the old digest | `needs-review`: the running sandbox still shows its own digest |

**Record:**

- which digest kind `sbx` reports;
- the inspect field that carries it;
- what happens to the running sandbox after the tag is replaced.

### SX-6: CLI details (4.2, 4.3)

**Accept if:** everything is available non-interactively, and each
failure is clear.

| Check | Req. | What it does | Pass when |
|---|---|---|---|
| `help-for-every-used-subcommand` | yes | `<cmd> --help` for every entry in `lib/commands.mjs` | all exit 0 (raw help is in `raw/`) |
| `version-command` | yes | `version --json` | one unambiguous client semver |
| `sign-in-readable` | yes | `diagnose --json` | an unambiguous sign-in field |
| `adr-minimal-environment` | yes | `ls --json` with only `HOME` and a fixed `PATH` (ADR 4.2 step 7) | exit 0 |
| `ls-and-inspect-schema` | yes | `ls --json`, `inspect --json` | inspect has list-typed mounts, secrets and ports fields and a policy or network field (what 4.3 checks after create), and all three lists are empty. A non-empty one is `needs-review`: the sandbox was created without any |
| `create-without-agent` | yes | `create -t <template>` with no agent argument | a clear answer either way (`needs-review` with it) |
| `ttl-off` | yes | `create --ttl none`; TTL fields in inspect | a clear answer (`needs-review`); the create page says `--ttl` and `--on-timeout` are cloud-side |
| `volume-name-limits` | yes | `volume create` with 63- and 64-character names | always `needs-review` with both answers |
| `inspect-shows-volumes` | no | attach a volume and look for it in inspect | `pass` if named; `not-run` without local volumes |
| `expired-token-no-input` | yes | only with `--expect-signed-out`: `ls`, `diagnose` and `create` with a revoked token | each fails at once with a message; `create` does not succeed |

**Record:**

- the help text of `create`, `exec`, `volume`, `policy`, `settings`,
  `secret`, `template` and `daemon`;
- the version and diagnose JSON, with the account redacted;
- every answer above.

### SX-7: the exec channel (H-6, H-9)

**Accept if:** the frames survive; a daemon restart or a killed CLI ends
the guest command instead of leaving it half-open; and stdin is not
logged.

| Check | Req. | What it does | Pass when |
|---|---|---|---|
| `binary-safe` | yes | `exec -i -u 1000 --no-progress … cat` with empty, one-byte, all-256-values, CR/LF/escape-heavy and 1 MiB random inputs | output equals input byte for byte |
| `stdout-carries-only-output` | yes | `true`; `printf out; printf err >&2` | no stray stdout bytes, and stderr is separate |
| `exit-codes` | yes | `exit 7`, a missing command, a missing sandbox | 7, 127 and 125, as the exec page documents |
| `throughput` | no | 64 MiB through `cat >/dev/null` | `needs-review` with the MiB/s figure |
| `backpressure` | no | write while the guest sleeps for 15 s | writes stall: bounded buffering. No stall within 256 MiB is `fail` |
| `killed-cli-ends-guest-command` | yes | `sh -c 'echo $$ > F; exec sleep 600'`, SIGKILL the CLI, then ask a fresh exec | the guest pid is gone |
| `terminated-cli-ends-guest-command` | no | the same with SIGTERM | gone |
| `closed-stdin-ends-guest-command` | no | the same, but closing the CLI's stdin | recorded (`sleep` does not read stdin) |
| `daemon-restart-ends-exec` | yes | needs `--allow-daemon-restart`: the same with `daemon restart` | gone |
| `stdin-not-logged` | yes | a random canary on exec stdin; search host files under `~/.docker`, `~/.sbx`, the entries whose names contain `docker`, `sbx` or `sandbox` directly under `~/.config`, `~/.local/{share,state}`, `~/.cache`, `XDG_RUNTIME_DIR` and the `~/Library` log/support/container/cache directories on macOS, every `--log-dir`, and the user journal on Linux; check every host argv while it runs | not found anywhere: `needs-review` (confirm the daemon's log location was among the roots). Not found with nothing scanned is `not-run` |
| `sandbox-stops-when-entrypoint-exits` | yes | needs `--exit-template-tar`: wait `--exit-wait-seconds`, then read `ls` state and host processes | `needs-review` with the state. A host process still naming it is `fail` |

**Record:**

- the CLI exit code and signal in each kill case;
- the guest state, with throughput and backpressure figures;
- the log roots searched, and where the daemon's logs actually are;
- the state after the entrypoint exits, which decides "Whether `hold`
  should exit when the supervisor ends" in ADR 0052's "Not decided".

`exec -D` (debug logging) was not searched for the canary. The guard
does not allow global flags other than `--no-input`. Check it by hand if
you need that answer.

## Recording the evidence

Write one note per spike per host in `docs/evidence/sandbox-sbx/`, named
`sx-<n>-<host>.md`, for example `sx-1-ubuntu2404.md` or
`sx-1-macos15.md`. Use the template in
`docs/evidence/sandbox-sbx/README.md`. Each note gives:

- the harness commit (in `report.md`);
- the host;
- the `sbx` version;
- the options used;
- every check row, with your judgement on each `needs-review`;
- the redacted raw lines the judgement rests on.

The gate passes only when all 14 notes (7 spikes × 2 hosts) say the
spike came out in favour.

## Unverified assumptions

The reference pages read on 2026-12-10 (`docs.docker.com/reference/cli/
sbx/…`) document most of the syntax used. `lib/commands.mjs` names the
page for each subcommand. These points are assumed, and a live run
settles them:

- **Sign-in:** `sbx diagnose --json` reports the sign-in state. No page
  says so, and `sbx login` has no status flag. If it does not, the
  harness refuses at preflight. Record that as an SX-6 finding and adapt
  `lib/signin.mjs` in a reviewed change.
- **Version:** `sbx version --json` has one client version field.
- **List shapes:** `ls`, `volume ls` and `template ls --json` are lists
  of objects with a `name`-like key.
- **`create` flags:** it accepts the agent name after its flags.
  `--static-mcp none` and `--skills off` work locally. If either is
  refused, every create fails, and SX-6's help capture shows why.
- **Template names:** `template load` takes the image name from the
  tar's own tag.
- **`exec -u 1000`:** works with the default agent image, and that image
  has bash. Docker requires `/bin/bash` and uid 1000 in templates.
- **Daemon process:** the daemon is a process named `sandboxd` (ADR
  0052 4.5).

Findings from the pages that bear on ADR 0052:

- **Local volumes:** `sbx create -v NAME:MOUNTPATH` is marked "Cloud
  only", and the volume page says named-volume create and inspect require
  `--cloud`. Local persistent volumes appear only as kit volumes
  (`volume@1`), which persist after `rm` and reattach by sandbox name.
  If a live run confirms this, ADR 0052 4.3's "two `sbx volume`s per
  workspace" design does not hold locally, and SX-1 fails.
- **The agent argument:** `sbx create`'s usage is `AGENT|SANDBOX_KIT
  [PATH...]`, so an agent argument appears to be required. The harness
  passes `shell`.
- **TTL:** `--ttl` and `--on-timeout` are described as cloud or
  server-side options.
- **Removing scoped rules:** `sbx policy rm network --sandbox <name>
  --resource <r>` removes a scoped rule, and the harness uses it.
- **Volumes after `rm`:** `sbx rm` keeps eligible kit volumes. `sbx
  volume ls --sandbox NAME` shows which ones.

## How this harness was checked

It could not run against a real `sbx` here: there was no `sbx` binary
and no KVM. What was checked instead:

- `node --check` on every module;
- `bash -n` and ShellCheck 0.10.0 on `guest/*.sh`, alone and with the
  prelude prepended;
- a full dry run, with and without template tars;
- Biome, as in the repository's `lint` script;
- both test files under `node --test` and `bun test`. Pass the files,
  not the directory: `node --test scripts/spikes/sbx/test/*.test.mjs`.
  - `test/sbx-spikes.test.mjs` covers the guard; the strict readers;
    the sign-in reader; the tar reader; the dry run, including a full
    dry run with all three tars and `--allow-daemon-restart` that must
    hit no guard refusal; the refusals (no `sbx`, `--out` inside the
    repository or behind a symlink into it, an unsafe or symlinked
    `--out`, an unsupported host even when `sbx` would answer, signed
    out, too old, leftovers from an earlier run, a template of the same
    repository that the run did not load); and runs against
    `test/fake-sbx.mjs` that show cleanup (template removal included),
    the global-state diff failing a run, leftovers failing a run, and
    `--cleanup-only`, which refuses a tampered manifest.
  - `test/checks.test.mjs` covers the SX-2 judges with and without
    working controls, the SX-4 `no-root-gain` judge, the SX-5 digest
    refusal, the create guard, the manifest entry rules and the
    output-directory rules on crafted stat results (the refusal for
    another owner cannot happen for real when the tests run as root). It
    also runs the guest prelude in bash on the build host: with
    `timeout` removed from `PATH` (every helper must say `not-run`),
    against local TCP and UDP listeners, and the loopback control end to
    end. It never runs `neighbours.sh`, which mounts and writes under
    `/etc` when run as root.

The fake runs only SX-6 end to end. It does not answer the guest probes
or the SX-7 shell commands, so SX-1 to SX-5 and SX-7 have not run
against a responding `sbx`; their judges are tested only on crafted
rows. A dry run returns an empty reply for every call, so it covers
command construction and the guard only. Whether the guest has python3
(needed for the controls; the pinned sandbox image has it), and whether
deny-all leaves the guest's own loopback alone, are settled only by a
live run. If either does not hold, the gated checks come out
`needs-review`, not `pass`.
