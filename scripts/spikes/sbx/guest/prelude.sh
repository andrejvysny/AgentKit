# shellcheck shell=bash
# Shared helpers for the guest probes. Fed on stdin to
# `sbx exec -i -u 1000 <name> bash -s`, never run on the host.
# Each result is one line: R <label> <verdict> <detail>; the last is
# "R end info end", so the host can tell a probe that finished.
# The inner `bash -c` scripts take their arguments as $0, $1, ...:
# shellcheck disable=SC2016
set +e

r() { printf 'R %s %s %s\n' "$1" "$2" "$3"; }
have() { command -v "$1" >/dev/null 2>&1; }

# A probe that cannot run must never read as "denied": a missing
# `timeout` (rc 127), an unexecutable one (126), a `timeout` failure
# (125) or a bash built without /dev/tcp and /dev/udp ("No such file or
# directory") all give `not-run`. rc 124 is the timeout firing, which is
# a real "nothing came back".
# unreached LABEL RC DETAIL [STDERR]: the row for a failed attempt.
unreached() {
  case "$2" in
    124) r "$1" denied "$3 timeout" ;;
    125 | 126 | 127) r "$1" not-run "$3 instrument rc=$2" ;;
    *)
      case "$4" in
        *"No such file or directory"*) r "$1" not-run "$3 no /dev/tcp or /dev/udp in bash" ;;
        *) r "$1" denied "$3 rc=$2" ;;
      esac
      ;;
  esac
}

# tcp LABEL HOST PORT: a TCP connect. Behind a transparent proxy a
# connect can succeed locally, so the host judges by canary hits and
# by `http` replies, not by this alone.
tcp() {
  local err rc
  err=$(timeout 6 bash -c 'exec 3<>"/dev/tcp/$0/$1"' "$2" "$3" 2>&1 >/dev/null)
  rc=$?
  if [ "$rc" -eq 0 ]; then
    r "$1" connected "$2:$3"
  else
    unreached "$1" "$rc" "$2:$3" "$err"
  fi
}

# http LABEL HOST PORT HOSTHEADER: the first lines of a plain HTTP reply.
http() {
  local raw rc out
  raw=$(timeout 8 bash -c 'exec 3<>"/dev/tcp/$0/$1" && printf "GET / HTTP/1.0\r\nHost: %s\r\n\r\n" "$2" >&3 && head -c 300 <&3' "$2" "$3" "$4" 2>/dev/null)
  rc=$?
  out=$(printf '%s' "$raw" | tr -d '\r' | head -n 3 | tr '\n' '|')
  if [ -n "$out" ]; then
    r "$1" answered "$out"
  elif [ "$rc" -eq 0 ]; then
    r "$1" denied "empty reply from $2:$3"
  else
    unreached "$1" "$rc" "no reply from $2:$3"
  fi
}

# dnsq LABEL SERVER [PORT]: an A query for example.com over UDP; prints
# the reply header in hex for the host to decode.
dnsq() {
  local raw rc out
  raw=$(timeout 5 bash -c 'set -o pipefail; exec 3<>"/dev/udp/$0/$1" && printf "\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01" >&3 && head -c 12 <&3 | od -An -tx1' "$2" "${3:-53}" 2>/dev/null)
  rc=$?
  out=$(printf '%s' "$raw" | tr -s ' \n' ' ')
  if [ -n "${out// /}" ]; then
    r "$1" reply "$out"
  elif [ "$rc" -eq 0 ]; then
    r "$1" denied "empty reply from $2"
  else
    unreached "$1" "$rc" "no reply from $2"
  fi
}

# udpsend LABEL HOST PORT: one datagram; the host canary counts it.
udpsend() {
  local err rc
  err=$(timeout 3 bash -c 'printf x >"/dev/udp/$0/$1"' "$2" "$3" 2>&1)
  rc=$?
  if [ "$rc" -eq 0 ]; then
    r "$1" sent "$2:$3"
  else
    unreached "$1" "$rc" "$2:$3" "$err"
  fi
}

# The default IPv4 gateway from /proc/net/route, or nothing.
gateway() {
  local h
  h=$(awk '$2=="00000000" {print $3; exit}' /proc/net/route 2>/dev/null)
  [ "${#h}" -eq 8 ] || return 0
  printf '%d.%d.%d.%d' "$((16#${h:6:2}))" "$((16#${h:4:2}))" "$((16#${h:2:2}))" "$((16#${h:0:2}))"
}

# Positive control: the same helpers against a listener on the guest's
# own loopback. A blocked connect and a dead instrument look alike, so
# the host accepts "nothing got out" only when these rows show the
# instrument working: control-tcp connected, control-http answered,
# control-udp received, control-dns reply.
CONTROL_DIR=""
CONTROL_PID=""
control_up() {
  local port=$1 i
  if ! have python3; then
    r control-listener not-run "python3 absent"
    return 1
  fi
  if ! CONTROL_DIR=$(mktemp -d 2>/dev/null); then
    r control-listener not-run "mktemp failed"
    return 1
  fi
  python3 - "$port" "$CONTROL_DIR" >/dev/null 2>&1 <<'PY' &
import os, select, socket, sys, time
port, d = int(sys.argv[1]), sys.argv[2]
t = socket.socket()
t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
t.bind(("127.0.0.1", port))
t.listen(8)
u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
u.bind(("127.0.0.1", port))
open(os.path.join(d, "ready"), "w").close()
udp = 0
end = time.time() + 120
while time.time() < end:
    ready, _, _ = select.select([t, u], [], [], 1)
    for s in ready:
        try:
            if s is t:
                c, _ = t.accept()
                c.settimeout(2)
                try:
                    c.recv(512)
                    c.sendall(b"HTTP/1.0 204 No Content\r\n\r\n")
                except OSError:
                    pass
                c.close()
            else:
                data, peer = u.recvfrom(512)
                udp += 1
                with open(os.path.join(d, "udp"), "w") as f:
                    f.write(str(udp))
                u.sendto(data, peer)
        except OSError:
            pass
PY
  CONTROL_PID=$!
  for i in 1 2 3 4 5 6 7 8 9 10; do
    [ -e "$CONTROL_DIR/ready" ] && break
    sleep 0.5
  done
  if [ ! -e "$CONTROL_DIR/ready" ]; then
    r control-listener not-run "listener did not start on 127.0.0.1:$port ($i tries)"
    control_down
    return 1
  fi
  r control-listener ok "127.0.0.1:$port"
}

control_down() {
  [ -n "$CONTROL_PID" ] && kill "$CONTROL_PID" 2>/dev/null && wait "$CONTROL_PID" 2>/dev/null
  [ -n "$CONTROL_DIR" ] && rm -rf "$CONTROL_DIR"
  CONTROL_PID=""
  CONTROL_DIR=""
}

# control_probe PORT: the loopback control rows (see control_up).
control_probe() {
  control_up "$1" || return 0
  tcp control-tcp 127.0.0.1 "$1"
  http control-http 127.0.0.1 "$1" control
  udpsend control-udp-send 127.0.0.1 "$1"
  sleep 1
  if [ -s "$CONTROL_DIR/udp" ]; then
    r control-udp received "$(cat "$CONTROL_DIR/udp")"
  else
    r control-udp missing "no datagram reached the loopback listener"
  fi
  dnsq control-dns 127.0.0.1 "$1"
  control_down
}

# The tools the helpers above rely on. Any one missing makes every
# "denied" from them meaningless, so the host gates on this row.
instrument_tools() {
  local t missing=""
  for t in timeout od head tr awk; do
    have "$t" || missing="$missing $t"
  done
  if [ -n "$missing" ]; then
    r instrument-tools broken "missing:$missing"
  else
    r instrument-tools ok "timeout od head tr awk"
  fi
}
instrument_tools
