# Stand-in for the derived image of ADR 0052 4.3 (`agentkit-sandbox-sbx`),
# for the spikes only. The real one runs `agentkit-sandboxd hold`, a mode
# that does not exist yet; this one only replaces the entrypoint of the
# pinned sandbox image (sandbox-image/, loaded by `./build.sh load` as
# agentkit-sandbox:v1-<arch>). Everything else (uid 1000, no sudo, no
# setid files) is the image the adapter would run.
#
#   HOLD: an entrypoint that waits and starts nothing  -> aks-spike-sbx:sx
#   EXIT: an entrypoint that exits after EXIT_AFTER s  -> aks-spike-exit:sx
#
# See README.md, "Template tars".
ARG BASE=agentkit-sandbox:v1-amd64
FROM ${BASE}
ARG MODE=hold
ARG EXIT_AFTER=20
ARG ALT=0
ENV SX_MODE=${MODE} SX_EXIT_AFTER=${EXIT_AFTER}
# ALT changes nothing but a label, so `--template-tar-alt` has a
# different digest under the same tag (SX-5 replacement row).
LABEL org.agentkit.spike.alt="${ALT}"
ENTRYPOINT ["/bin/sh", "-c", "if [ \"$SX_MODE\" = exit ]; then exec sleep \"$SX_EXIT_AFTER\"; else exec sleep infinity; fi"]
