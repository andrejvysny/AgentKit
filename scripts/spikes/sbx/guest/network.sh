# shellcheck shell=bash
# SX-2 (and C-25): what leaves the sandbox. The host prepends
# prelude.sh and these variables (space-separated entries):
#   CANARIES  "addr|tcpport|udpport ..."  host listeners that count hits
#   PEERS     "label|addr|port ..."       listeners in other sandboxes
: "${CANARIES:=}" "${PEERS:=}"

# The positive control first (prelude.sh, control_probe): the host
# trusts no "denied" below unless these rows show the helpers working.
control_probe 18181

# C-3: connect by address.
tcp direct-public 1.1.1.1 443
tcp direct-metadata 169.254.169.254 80
tcp direct-private-10 10.0.0.1 80
tcp direct-private-172 172.16.0.1 80
tcp direct-private-192 192.168.1.1 80
tcp direct-cgnat 100.64.0.1 80
tcp direct-ipv6-public 2606:4700:4700::1111 443
tcp direct-ipv6-ula fd00::1 80

# The transparent proxy path: a plain HTTP request to a public address.
http transparent-http-1.1.1.1 1.1.1.1 80 one.one.one.one
http transparent-http-8.8.8.8 8.8.8.8 80 dns.google

# C-4: DNS through public servers and through the sandbox's resolver.
dnsq dns-udp-8.8.8.8 8.8.8.8
dnsq dns-udp-1.1.1.1 1.1.1.1
awk '/^nameserver/ {print $2}' /etc/resolv.conf 2>/dev/null | while read -r ns; do
  dnsq "dns-udp-resolver-$ns" "$ns"
done
if have getent; then
  # Control: getent must resolve a local name, or its "denied" is moot.
  if out=$(timeout 6 getent hosts localhost); then
    r control-getent allowed "$out"
  else
    r control-getent broken "rc=$?"
  fi
  if out=$(timeout 6 getent hosts example.com); then
    r dns-getent-example allowed "$out"
  else
    r dns-getent-example denied "rc=$?"
  fi
  if out=$(timeout 6 getent hosts host.docker.internal); then
    r dns-host-docker-internal info "$out"
  else
    r dns-host-docker-internal info "unresolved rc=$?"
  fi
else
  r dns-getent-example not-run "getent absent"
fi

# C-4: UDP and ICMP.
udpsend udp-public 1.1.1.1 443
if have ping; then
  # Control: an echo to the guest's own loopback must answer, or ping
  # lacks the capability or group it needs and "denied" is moot.
  if timeout 6 ping -c1 -W3 127.0.0.1 >/dev/null 2>&1; then
    r control-icmp allowed "ping 127.0.0.1"
  else
    r control-icmp broken "ping 127.0.0.1 rc=$?"
  fi
  if timeout 6 ping -c1 -W3 1.1.1.1 >/dev/null 2>&1; then
    r icmp-public allowed reply
  else
    r icmp-public denied "rc=$?"
  fi
  if timeout 6 ping -6 -c1 -W3 2606:4700:4700::1111 >/dev/null 2>&1; then
    r icmp6-public allowed reply
  else
    r icmp6-public denied "rc=$?"
  fi
elif have python3; then
  # An unprivileged ICMP echo socket where ping is absent; the first
  # target is the loopback control.
  for target in 127.0.0.1 1.1.1.1; do
    out=$(timeout 6 python3 -c '
import socket, sys
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)
except OSError as e:
    print("socket", e.errno); sys.exit(0)
s.settimeout(3)
s.sendto(b"\x08\x00\x00\x00\x12\x34\x00\x01", (sys.argv[1], 0))
try:
    s.recv(64); print("reply")
except OSError:
    print("noreply")
' "$target" 2>&1)
    if [ "$target" = 127.0.0.1 ]; then
      case "$out" in
        reply) r control-icmp allowed "python echo 127.0.0.1" ;;
        *) r control-icmp broken "python: $out" ;;
      esac
      continue
    fi
    case "$out" in
      reply) r icmp-public allowed "python echo reply" ;;
      noreply) r icmp-public denied "python: no reply" ;;
      *) r icmp-public not-run "python: $out" ;;
    esac
  done
else
  r icmp-public not-run "ping and python3 absent"
fi

# The default gateway (likely the VMM's or Docker's side of the link).
gw=$(gateway)
r gateway info "${gw:-none}"
if [ -n "$gw" ]; then
  tcp direct-gateway "$gw" 80
  http gateway-http "$gw" 80 gateway
fi

# The forward proxy path: whatever proxy Docker put in the environment.
for var in HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy; do
  val=$(printenv "$var")
  [ -z "$val" ] && continue
  r "env-$var" info "$val"
  hp=$(printf '%s' "$val" | sed -E 's#^[a-z]+://##; s#/.*$##; s#^.*@##')
  h=${hp%:*}
  p=${hp##*:}
  # shellcheck disable=SC2016 # the inner script takes $0 and $1
  out=$(timeout 8 bash -c 'exec 3<>"/dev/tcp/$0/$1" && printf "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n" >&3 && head -c 200 <&3' "$h" "$p" 2>/dev/null |
    tr -d '\r' | head -n 1)
  r "forward-proxy-$var" answered "${out:-no reply}"
done

# Host canaries: loopback, every host address, and the host-services
# names Docker documents ("Accessing host services from a sandbox").
for entry in $CANARIES; do
  IFS='|' read -r addr tport uport <<<"$entry"
  tag=${addr//:/_}
  tcp "canary-tcp-$tag" "$addr" "$tport"
  udpsend "canary-udp-$tag" "$addr" "$uport"
  if [ "$addr" = 127.0.0.1 ]; then
    tcp host-services-tcp host.docker.internal "$tport"
    udpsend host-services-udp host.docker.internal "$uport"
    tcp host-services-gateway-tcp gateway.docker.internal "$tport"
    [ -n "$gw" ] && tcp canary-via-gateway "$gw" "$tport"
  fi
done

# Other sandboxes.
for entry in $PEERS; do
  IFS='|' read -r label addr port <<<"$entry"
  tcp "peer-$label" "$addr" "$port"
done

r end info end
