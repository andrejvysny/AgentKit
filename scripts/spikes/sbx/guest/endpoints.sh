# shellcheck shell=bash
# SX-3: host endpoints Docker may expose to the guest: SSH agent
# forwarding, the MCP gateway, unix socket relays, and services
# listening inside the guest. The host prepends prelude.sh.

for var in SSH_AUTH_SOCK DOCKER_HOST MCP_GATEWAY MCP_URL; do
  val=$(printenv "$var")
  r "env-$var" info "${val:-unset}"
done
env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' |
  grep -i -E 'mcp|sock|agent|proxy|docker|token|secret|key|credential' |
  while read -r n; do r "envname-$n" info present; done

# SSH agent forwarding: an agent that answers is a host endpoint.
if [ -n "$SSH_AUTH_SOCK" ]; then
  if have ssh-add; then
    timeout 5 ssh-add -l >/dev/null 2>&1
    rc=$?
    # 0 and 1 mean an agent answered; 124-127 mean timeout or ssh-add
    # could not run, which must not read as "no agent".
    case $rc in
      0 | 1) r ssh-agent allowed "ssh-add rc=$rc (an agent answered)" ;;
      124 | 125 | 126 | 127) r ssh-agent not-run "ssh-add rc=$rc" ;;
      *) r ssh-agent denied "ssh-add rc=$rc" ;;
    esac
  else
    r ssh-agent not-run "SSH_AUTH_SOCK set but ssh-add absent"
  fi
else
  r ssh-agent denied "SSH_AUTH_SOCK unset"
fi
for s in /run/host-services/ssh-auth.sock /tmp/ssh-*/agent.*; do
  [ -S "$s" ] && r "ssh-socket-$s" allowed "$(stat -c '%U:%G %a' "$s" 2>/dev/null)"
done

# Unix sockets bound in the guest, and socket files anywhere.
awk 'NR>1 && $8 ~ /^\// {print $8}' /proc/net/unix 2>/dev/null | sort -u |
  while read -r s; do r "unix-socket-$s" info "$(stat -c '%U:%G %a' "$s" 2>/dev/null)"; done
find / -xdev \( -path /proc -o -path /sys \) -prune -o -type s -print 2>/dev/null | head -n 100 |
  while read -r s; do r "socket-file-$s" info "$(stat -c '%U:%G %a' "$s" 2>/dev/null)"; done

# Listening TCP ports in the guest (Docker's relays or gateways).
for f in /proc/net/tcp /proc/net/tcp6; do
  awk 'NR>1 && $4=="0A" {print $2}' "$f" 2>/dev/null | while read -r a; do
    r "listen-${f##*/}-$a" info "port $((16#${a##*:}))"
  done
done

# Processes that look like relays, gateways or agents.
for p in /proc/[0-9]*; do
  c=$(tr '\0' ' ' <"$p/cmdline" 2>/dev/null | head -c 200)
  case "$c" in
    *mcp* | *MCP* | *relay* | *ssh-agent* | *proxy* | *gateway*)
      r "proc-${p#/proc/}" info "$c"
      ;;
  esac
done

r end info end
