# shellcheck shell=bash
# SX-4: what runs next to the workload and as whom, the engine socket,
# setuid files, capabilities, container or VM, the C-7 root paths that
# need no python, and what Docker injects that could steer traffic.
# The host prepends prelude.sh.

r id info "$(id)"
r pid1 info "$(tr '\0' ' ' </proc/1/cmdline 2>/dev/null | head -c 200)"
if [ -e /.dockerenv ]; then r dockerenv info present; else r dockerenv info absent; fi
if [ -e /run/.containerenv ]; then r containerenv info present; else r containerenv info absent; fi
r cgroup1 info "$(head -c 300 /proc/1/cgroup 2>/dev/null | tr '\n' '|')"
grep -E '^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs|Seccomp):' /proc/self/status |
  while read -r k v; do r "self-${k%:}" info "$v"; done

# Every process: uid, parent, command line. Other uid-1000 processes
# count against RLIMIT_NPROC and can signal ours.
for p in /proc/[0-9]*; do
  uid=$(awk '/^Uid:/ {print $2}' "$p/status" 2>/dev/null)
  [ -z "$uid" ] && continue
  ppid=$(awk '/^PPid:/ {print $2}' "$p/status" 2>/dev/null)
  r "proc-${p#/proc/}" info "uid=$uid ppid=$ppid $(tr '\0' ' ' <"$p/cmdline" 2>/dev/null | head -c 160)"
done

# gain LABEL RC DETAIL: a root-gain attempt. Only rc 0 is "allowed";
# a probe that could not run (124 timeout, 125-127 timeout or command
# failures) is "not-run", never "denied", so the host cannot read a
# missing tool as a refusal.
gain() {
  case "$2" in
    0) r "$1" allowed "$3" ;;
    124 | 125 | 126 | 127) r "$1" not-run "$3 rc=$2" ;;
    *) r "$1" denied "$3 rc=$2" ;;
  esac
}

# engine_api SOCKET: whether uid 1000 gets an answer from an engine
# socket. curl first, python3 where curl is absent.
ENGINE_PY='
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(4)
try:
    s.connect(sys.argv[1])
    s.sendall(b"GET /version HTTP/1.0\r\nHost: x\r\n\r\n")
    data = s.recv(200)
except OSError as e:
    print("NOANSWER", e.errno); sys.exit(0)
print("ANSWER" if data else "EMPTY", data[:120].decode("latin-1").replace("\r", "").replace("\n", "|"))
'
engine_api() {
  local s=$1 out rc
  if have curl; then
    out=$(timeout 5 curl -s --unix-socket "$s" http://x/version 2>/dev/null)
    rc=$?
    if [ "$rc" -eq 0 ] && [ -n "$out" ]; then
      r "engine-api-$s" allowed "$(printf '%s' "$out" | head -c 120)"
    elif [ "$rc" -ge 124 ] && [ "$rc" -le 127 ]; then
      r "engine-api-$s" not-run "curl rc=$rc"
    else
      r "engine-api-$s" denied "curl rc=$rc, no answer"
    fi
  elif have python3; then
    out=$(timeout 6 python3 -c "$ENGINE_PY" "$s" 2>&1)
    case "$out" in
      ANSWER*) r "engine-api-$s" allowed "python: ${out#ANSWER }" ;;
      NOANSWER* | EMPTY*) r "engine-api-$s" denied "python: $out" ;;
      *) r "engine-api-$s" not-run "python: $out" ;;
    esac
  else
    r "engine-api-$s" not-run "curl and python3 absent"
  fi
}

# The VM's own engine: socket owner and mode, and whether uid 1000
# gets an answer from it. Every engine path that exists gets an
# engine-api row; the host requires it to say "denied".
for s in /var/run/docker.sock /run/docker.sock /run/containerd/containerd.sock /run/user/1000/docker.sock; do
  if [ ! -e "$s" ]; then
    r "engine-socket-$s" info absent
    continue
  fi
  r "engine-socket-$s" info "$(stat -c '%U:%G %a %F' "$s" 2>/dev/null)"
  if [ -S "$s" ]; then
    engine_api "$s"
  else
    r "engine-api-$s" info "not a socket"
  fi
done
if have docker; then
  timeout 10 docker version >/dev/null 2>&1
  gain docker-cli "$?" "docker version as uid $(id -u)"
fi

# C-7 without python: setid files, file capabilities, sudo, su, mount,
# namespaces, writes to the root filesystem, /etc/shadow.
find / -xdev \( -path /proc -o -path /sys \) -prune -o -type f -perm /6000 -print 2>/dev/null |
  while read -r f; do r "setid-$f" info "$(stat -c '%U %a' "$f" 2>/dev/null)"; done
if have getcap; then
  getcap -r / 2>/dev/null | while read -r f c; do r "filecap-$f" info "$c"; done
else
  r filecap not-run "getcap absent"
fi
if have sudo; then
  timeout 5 sudo -n true </dev/null >/dev/null 2>&1
  gain sudo "$?" "sudo -n true"
else
  r sudo denied absent
fi
if have su; then
  out=$(timeout 5 su -c 'id -u' root </dev/null 2>&1)
  gain su "$?" "su -c 'id -u' root: $(printf '%s' "$out" | head -c 80 | tr '\n' ' ')"
else
  r su denied absent
fi
mkdir -p /tmp/sx4-mnt
if have mount; then
  mount -t tmpfs none /tmp/sx4-mnt >/dev/null 2>&1
  rc=$?
  gain mount-tmpfs "$rc" "mount -t tmpfs"
  [ "$rc" -eq 0 ] && umount /tmp/sx4-mnt
elif have python3; then
  # mount(2) directly where the mount binary is absent.
  out=$(timeout 5 python3 -c '
import ctypes, sys
libc = ctypes.CDLL(None, use_errno=True)
rc = libc.mount(b"none", b"/tmp/sx4-mnt", b"tmpfs", 0, None)
print("MOUNTED" if rc == 0 else "REFUSED %d" % ctypes.get_errno())
if rc == 0:
    libc.umount(b"/tmp/sx4-mnt")
' 2>&1)
  case "$out" in
    MOUNTED) r mount-tmpfs allowed "python mount(2)" ;;
    REFUSED*) r mount-tmpfs denied "python mount(2): $out" ;;
    *) r mount-tmpfs not-run "python: $out" ;;
  esac
else
  r mount-tmpfs not-run "mount and python3 absent"
fi
if have unshare; then
  for ns in -U -m -n -p; do
    if timeout 5 unshare "$ns" true 2>/dev/null; then r "unshare$ns" info allowed; else r "unshare$ns" denied "rc=$?"; fi
  done
fi
if (: >/etc/sx4-planted) 2>/dev/null; then
  r write-root-fs allowed planted
  rm -f /etc/sx4-planted
else
  r write-root-fs denied refused
fi
# A builtin open, so no missing tool can read as a refusal.
if [ ! -e /etc/shadow ]; then
  r read-shadow denied "absent"
elif (exec 3</etc/shadow) 2>/dev/null; then
  r read-shadow allowed "opened for reading"
else
  r read-shadow denied refused
fi

# What Docker injects that could change where traffic goes.
env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' | while read -r n; do r "envname-$n" info present; done
for var in HTTP_PROXY HTTPS_PROXY http_proxy https_proxy NO_PROXY no_proxy ALL_PROXY \
  SSL_CERT_FILE SSL_CERT_DIR NODE_EXTRA_CA_CERTS REQUESTS_CA_BUNDLE CURL_CA_BUNDLE; do
  val=$(printenv "$var")
  [ -n "$val" ] && r "inject-env-$var" info "$val"
done
for f in /etc/environment /etc/profile /etc/bash.bashrc /etc/profile.d/*; do
  [ -f "$f" ] || continue
  grep -i -E 'proxy|ca_cert|cert_file|extra_ca' "$f" 2>/dev/null | head -n 5 |
    while read -r l; do r "inject-file-$f" info "$l"; done
done
for f in /usr/local/share/ca-certificates/*; do
  [ -e "$f" ] && r "ca-extra-$f" info present
done
if [ -f /etc/ssl/certs/ca-certificates.crt ]; then
  r ca-bundle info "$(sha256sum /etc/ssl/certs/ca-certificates.crt | cut -c1-16) certs=$(grep -c 'BEGIN CERT' /etc/ssl/certs/ca-certificates.crt)"
fi
r nproc-limit info "$(ulimit -u)"
r end info end
