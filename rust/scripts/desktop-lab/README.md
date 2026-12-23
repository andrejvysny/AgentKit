# B06/F01 synthetic office lab

This is a deterministic offline fixture and failure harness for planning the
desktop experiment. It does **not** start Wayland, Calc, an editor, a PDF
viewer, a VM, or a vsock. A passing result means only that the fixture adapter,
bounded in-memory frame envelope, canary checks, and independent reopen checks
behaved as coded. Native qualification remains pending.

## Run

From the AgentKit checkout:

```sh
python3 rust/scripts/desktop-lab/office_lab.py --runs 3
python3 -m unittest discover -s rust/scripts/desktop-lab -p 'test_*.py' -v
python3 rust/scripts/desktop-lab/office_lab.py --runs 1 --fault stream-truncated
```

The first command prints JSON only. Artifacts live in a temporary directory
and are deleted after independent verification. `--runs` is limited to 1–30.
Every non-`none` fault should return a halt result and exit code 2.

## Synthetic journey

Each run creates an ODS workbook with `10` and `15`. The agent fixture saves
`25`; the owner takeover fixture changes the second input to `20`; handback
produces `30`. A text note and an action-free one-page PDF are written to a
private temporary workspace. Separate reopen code parses the ODS ZIP/XML, note
text, and PDF text/xref before reporting success. Archive members, expanded
bytes, artifacts, output paths, and framed transport payloads have explicit
limits. A private host-canary file is created outside the synthetic workspace;
its value is never returned, and a canary-tainted output must halt.

The frame measurement is an in-memory deterministic byte pattern with a
length-prefixed/checksummed envelope. It is not a codec benchmark, transport
measurement, or vsock test. Wall-clock values are local fixture costs only.
No packets, external processes, credentials, production flags, user files, or
network services are used.

## B06 brief and native F01 plan

**Lab owner:** AgentKit Screen/desktop experiment owner, accountable for the
fixture and evidence packet. **Host custodian:** platform owner, records
hardware, OS, hypervisor, image and resource limits. **Independent verifier:**
security/test owner, reviews canary, reopen and fault evidence. **Safety
observer:** human operator with authority to halt. Record named people and
approval before any native run; this repository currently records roles only.

Reserve matched runners for Apple Silicon with Virtualization.framework and
x86-64 Ubuntu/Debian with Cloud Hypervisor + KVM. Keep the two host records
separate. The harness reports the current machine as a candidate only; it
cannot reserve a host or prove KVM/Virtualization readiness. An absent runner
or `/dev/kvm` leaves that host **pending**, never passed.

For native F01, freeze the same synthetic workbook, note and PDF; use a fresh
disposable image/workspace; run headless Wayland with software rendering and
only Calc, a plain text editor and a PDF viewer. No network interface, host
mount, clipboard, macro, external link, credentials, or user document. Use a
bounded binary frame stream and separately record display codec, compositor,
stream bytes/bandwidth, app memory, cold/warm start and interaction latency.
Exercise Calc correction, note save, approved PDF scenario, dialogs, allowed
window switching, denied unknown window, reopen verification, and host
canaries. Take at least 30 measurements per host/configuration before making a
performance claim. Record image digest, package versions, host model/CPU/RAM,
kernel, hypervisor, compositor, resolution, codec, app allowlist, fault,
median, p95, memory and bandwidth. Do not retain desktop pixels.

## Negative and halt criteria

The synthetic fault matrix covers unknown dialogs, focus loss, an unexpected
window, truncated/oversized frames, disk-full before commit, revoke before
commit, unapproved export, tampered/missing artifacts, canary leakage and
independent-verification mismatch. Every injected fault must halt and return
no artifacts. The tests also enforce archive/member/frame/output bounds and
reject active PDF content.

Halt a native run immediately on any host-canary read, host input/focus change,
unexpected network or clipboard access, macro/external-link execution,
unknown app/window, unapproved export, malformed/oversized frame, lost revoke,
partial artifact treated as committed, or reopen mismatch. Preserve only
sanitized logs and measurements. Do not retry an uncertain save/export until
the output is independently reconciled. A stop criterion failure blocks go;
missing host evidence stays pending.

## Evidence status

This lab supplies a runnable synthetic fixture and a proposed measurement
method for B06. It is not an approved native experiment and does not satisfy
F01. Both host families, actual office applications, compositor, codec and
binary vsock measurements remain unqualified until an owner-approved native
run produces the evidence above.
