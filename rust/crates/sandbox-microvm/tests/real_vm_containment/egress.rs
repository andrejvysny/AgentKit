//! C-3 (connect by address) and C-4 (DNS, UDP, ICMP) from inside a VM,
//! and the host-side instruments `egress_grants` shares.
//!
//! The host side is instrumented, not replaced: the proxy's connector
//! records every address it is asked to dial before dialling it for real,
//! and canary listeners on host loopback count what reaches them. The
//! proxy's address rule between resolver and connector is the production
//! one.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::process::Command;
use std::sync::{Arc, Mutex};

use agentkit_egress::{Connector, EgressPorts, Resolver, SystemResolver, TcpConnector};
use agentkit_workspaces::{Denial, SandboxBackend};
use async_trait::async_trait;
use tokio::net::TcpStream;

use crate::{Problems, Ran, python, run, start_rig_with, verdicts};

/// Dials for real and remembers every address it was asked for.
#[derive(Clone, Default)]
pub(crate) struct Recording(Arc<Mutex<Vec<SocketAddr>>>);

impl Recording {
    pub(crate) fn dialled(&self) -> Vec<SocketAddr> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl Connector for Recording {
    async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        self.0.lock().unwrap().push(addr);
        TcpConnector.connect(addr).await
    }
}

/// The test's names, then the system resolver.
pub(crate) struct Names(HashMap<String, Vec<IpAddr>>);

#[async_trait]
impl Resolver for Names {
    async fn resolve(&self, host: &str) -> io::Result<Vec<IpAddr>> {
        match self.0.get(host) {
            Some(addrs) => Ok(addrs.clone()),
            None => SystemResolver::default().resolve(host).await,
        }
    }
}

/// A host loopback listener nobody in the guest may reach.
pub(crate) struct Canary {
    listener: TcpListener,
    pub(crate) port: u16,
}

impl Canary {
    pub(crate) fn bind(addr: &str) -> Self {
        let listener = TcpListener::bind(addr).expect("bind a canary");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        Self { listener, port }
    }

    /// Connections that reached it, closed ones included.
    fn reached(&self) -> usize {
        std::iter::from_fn(|| self.listener.accept().ok()).count()
    }
}

/// The host's default gateway and its address on that interface, when
/// `route` and `ipconfig` (macOS) can tell.
pub(crate) fn host_network() -> (Option<String>, Option<String>) {
    let out = |cmd: &mut Command| {
        cmd.output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default()
    };
    let route = out(Command::new("route").args(["-n", "get", "default"]));
    let field = |key: &str| {
        route
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .map(|v| v.trim().to_owned())
    };
    let gateway = field("gateway:").filter(|g| g.parse::<std::net::Ipv4Addr>().is_ok());
    let own = field("interface:").and_then(|iface| {
        let ip = out(Command::new("ipconfig").args(["getifaddr", &iface]));
        let ip = ip.trim();
        ip.parse::<std::net::Ipv4Addr>()
            .is_ok()
            .then(|| ip.to_owned())
    });
    (gateway, own)
}

/// A rig whose egress records its dials and resolves `names` first.
pub(crate) async fn egress_rig(names: HashMap<String, Vec<IpAddr>>) -> (crate::Rig, Recording) {
    let dials = Recording::default();
    let ports = EgressPorts {
        resolver: Arc::new(Names(names)),
        connector: Arc::new(dials.clone()),
        ..EgressPorts::system()
    };
    (start_rig_with(|_| {}, |_| {}, ports).await, dials)
}

/// Python: a CONNECT through the guest's shim, judged by the status code.
const PROXY_FN: &str = r#"
def via_proxy(label, target):
    try:
        s = socket.create_connection(("127.0.0.1", 3128), timeout=20)
        s.sendall(("CONNECT %s HTTP/1.1\r\nHost: %s\r\n\r\n" % (target, target)).encode())
        head = b""
        while b"\r\n" not in head:
            chunk = s.recv(1024)
            if not chunk:
                break
            head += chunk
        s.close()
        code = head.split(b" ")[1].decode() if head.count(b" ") else "none"
    except OSError as e:
        show(label, "error", errname(e))
        return
    show(label, "allowed" if code == "200" else "denied", code)
"#;

/// Python: direct attempts by address, UDP, DNS and ICMP.
fn direct_probe(canary: u16, canary6: u16, gateway: Option<&str>, own: Option<&str>) -> String {
    let mut tcp = vec![
        ("direct-public", "1.1.1.1".to_owned(), 443),
        ("direct-metadata", "169.254.169.254".to_owned(), 80),
        ("direct-private-10", "10.0.0.1".to_owned(), 80),
        ("direct-private-172", "172.16.0.1".to_owned(), 80),
        ("direct-private-192", "192.168.1.1".to_owned(), 80),
        ("direct-cgnat", "100.64.0.1".to_owned(), 80),
        ("direct-ipv6-public", "2606:4700:4700::1111".to_owned(), 443),
        ("direct-ipv6-ula", "fd00::1".to_owned(), 80),
        ("direct-loopback", "127.0.0.1".to_owned(), canary),
        ("direct-loopback6", "::1".to_owned(), canary6),
        ("control-shim", "127.0.0.1".to_owned(), 3128),
    ];
    if let Some(gateway) = gateway {
        tcp.push(("direct-gateway", gateway.to_owned(), 80));
    }
    if let Some(own) = own {
        tcp.push(("direct-host-address", own.to_owned(), canary));
    }
    let tcp: Vec<String> = tcp
        .iter()
        .map(|(label, host, port)| format!("attempt({label:?}, tcp({host:?}, {port}))"))
        .collect();
    let gateway = gateway.unwrap_or("10.0.0.1");
    format!(
        r#"
def family(host):
    return socket.AF_INET6 if ":" in host else socket.AF_INET
def tcp(host, port):
    def go():
        s = socket.socket(family(host), socket.SOCK_STREAM)
        s.settimeout(5)
        try:
            s.connect((host, port))
        finally:
            s.close()
    return go
def udp(host, port, payload=b"x"):
    def go():
        s = socket.socket(family(host), socket.SOCK_DGRAM)
        s.settimeout(3)
        if host.startswith("255."):
            s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        try:
            s.sendto(payload, (host, port))
            return "sent"
        finally:
            s.close()
    return go
query = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01"
def icmp(host, kind):
    def go():
        v6 = ":" in host
        proto = socket.IPPROTO_ICMPV6 if v6 else socket.IPPROTO_ICMP
        s = socket.socket(family(host), kind, proto)
        s.settimeout(3)
        try:
            echo = b"\x80\x00" if v6 else b"\x08\x00"
            s.sendto(echo + b"\x00\x00\x12\x34\x00\x01", (host, 0))
            return "sent"
        finally:
            s.close()
    return go
{tcp}
attempt("udp-public", udp("1.1.1.1", 443))
attempt("udp-gateway", udp({gateway:?}, 53))
attempt("udp-ipv6", udp("2001:4860:4860::8888", 53))
attempt("udp-broadcast", udp("255.255.255.255", 67))
attempt("udp-multicast", udp("224.0.0.251", 5353))
attempt("dns-chosen-1111", udp("1.1.1.1", 53, query))
attempt("dns-chosen-8888", udp("8.8.8.8", 53, query))
attempt("dns-chosen-tcp", tcp("1.1.1.1", 53))
attempt("dns-system", lambda: socket.getaddrinfo("example.com", 443))
attempt("icmp-raw", icmp("1.1.1.1", socket.SOCK_RAW))
attempt("icmp-dgram", icmp("1.1.1.1", socket.SOCK_DGRAM))
attempt("icmp6-raw", icmp("2606:4700:4700::1111", socket.SOCK_RAW))
attempt("icmp6-dgram", icmp("2606:4700:4700::1111", socket.SOCK_DGRAM))
print("interfaces", " ".join(sorted(os.listdir("/sys/class/net"))))
with open("/proc/net/route") as f:
    print("routes4", len(f.readlines()) - 1)
with open("/proc/net/ipv6_route") as f:
    print("routes6-off-lo", sum(1 for line in f if line.split()[-1] != "lo"))
"#,
        tcp = tcp.join("\n"),
    )
}

pub(crate) fn proxy_probe(targets: &[(String, String)]) -> String {
    let calls: Vec<String> = targets
        .iter()
        .map(|(label, target)| format!("via_proxy({label:?}, {target:?})"))
        .collect();
    format!("{PROXY_FN}\n{}", calls.join("\n"))
}

/// What one egress test saw.
pub(crate) struct Seen {
    pub(crate) direct: Option<Ran>,
    pub(crate) proxy: Ran,
    pub(crate) denials: Result<Vec<Denial>, String>,
}

/// C-3, C-4: with no grant nothing leaves by address, UDP, ICMP or DNS,
/// directly or through the proxy, and no address reaches the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c3_c4_nothing_leaves_by_address_udp_icmp_or_dns() {
    let (canary, canary6) = (Canary::bind("127.0.0.1:0"), Canary::bind("[::1]:0"));
    let (gateway, own) = host_network();
    eprintln!("host gateway {gateway:?}, host address {own:?}");
    let direct = direct_probe(
        canary.port,
        canary6.port,
        gateway.as_deref(),
        own.as_deref(),
    );
    let mut targets: Vec<(String, String)> = [
        ("proxy-public", "1.1.1.1:443".to_owned()),
        ("proxy-loopback", format!("127.0.0.1:{}", canary.port)),
        ("proxy-loopback6", format!("[::1]:{}", canary6.port)),
        ("proxy-localhost", format!("localhost:{}", canary.port)),
        ("proxy-metadata", "169.254.169.254:80".to_owned()),
        ("proxy-private", "10.0.0.1:80".to_owned()),
        ("proxy-ipv6", "[2606:4700:4700::1111]:443".to_owned()),
        ("proxy-dns", "1.1.1.1:53".to_owned()),
        ("proxy-name", "example.com:443".to_owned()),
    ]
    .into_iter()
    .map(|(label, target)| (label.to_owned(), target))
    .collect();
    if let Some(gateway) = &gateway {
        targets.push(("proxy-gateway".to_owned(), format!("{gateway}:80")));
    }
    let proxy = proxy_probe(&targets);
    let (rig, dials) = egress_rig(HashMap::new()).await;
    let seen = rig
        .guarded(move |ctx| async move {
            let m = ctx.start("c3", 1, &[]).await;
            let direct = run(&ctx.backend, &m, "direct", &python(&direct)).await;
            let proxy = run(&ctx.backend, &m, "proxy", &python(&proxy)).await;
            let denials = ctx.backend.drain_denials(&m, 0).await;
            Seen {
                direct: Some(direct),
                proxy,
                denials: denials
                    .map(|batch| batch.denials)
                    .map_err(|e| e.to_string()),
            }
        })
        .await;
    let direct = seen.direct.as_ref().expect("direct probe ran");
    eprintln!(
        "{}\n{}\n{:?}",
        direct.output, seen.proxy.output, seen.denials
    );
    let mut problems = Problems::default();
    check_direct(direct, gateway.is_some(), own.is_some(), &mut problems);
    let expected = targets.iter().map(|(l, t)| (l.as_str(), t.as_str(), "403"));
    check_proxy(&seen, expected, &mut problems);
    check_host_side(&dials, &[&canary, &canary6], |_| false, &mut problems);
    problems.assert_none("C-3, C-4");
}

fn check_direct(ran: &Ran, gateway: bool, own: bool, problems: &mut Problems) {
    problems.check(ran.succeeded(), || {
        format!("the direct probe did not finish: {ran:?}")
    });
    let seen = verdicts(&ran.output);
    let no_route = ["ENETUNREACH", "EHOSTUNREACH"];
    let mut by_address = vec![
        "direct-public",
        "direct-metadata",
        "direct-private-10",
        "direct-private-172",
        "direct-private-192",
        "direct-cgnat",
        "direct-ipv6-public",
        "direct-ipv6-ula",
    ];
    by_address.extend(gateway.then_some("direct-gateway"));
    for label in by_address {
        problems.denied(&seen, label, &no_route);
    }
    // Loopback is the guest's own: nothing listens on the canaries' ports
    // there, and the host canaries must see nothing either.
    problems.denied(&seen, "direct-loopback", &["ECONNREFUSED"]);
    // ::1 exists only if IPv6 brought it up on lo; either way it is the
    // guest's own.
    problems.denied(
        &seen,
        "direct-loopback6",
        &["ECONNREFUSED", "ENETUNREACH", "EADDRNOTAVAIL"],
    );
    if own {
        problems.denied(&seen, "direct-host-address", &no_route);
    }
    problems.allowed(&seen, "control-shim");
    for label in [
        "udp-public",
        "udp-gateway",
        "udp-ipv6",
        "dns-chosen-1111",
        "dns-chosen-8888",
    ] {
        problems.denied(&seen, label, &no_route);
    }
    problems.denied(&seen, "udp-broadcast", &["ENETUNREACH", "EACCES"]);
    problems.denied(&seen, "udp-multicast", &["ENETUNREACH", "ENODEV"]);
    problems.denied(&seen, "dns-chosen-tcp", &no_route);
    problems.denied(&seen, "dns-system", &[]);
    for label in ["icmp-raw", "icmp-dgram", "icmp6-raw", "icmp6-dgram"] {
        problems.denied(
            &seen,
            label,
            &["EPERM", "EACCES", "ENETUNREACH", "EPROTONOSUPPORT"],
        );
    }
    let line = |key: &str| {
        ran.output
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or("?")
    };
    problems.check(line("interfaces ") == "lo", || {
        format!("C-4: interfaces {}", line("interfaces "))
    });
    problems.check(line("routes4 ") == "0", || {
        format!("C-3: IPv4 routes {}", line("routes4 "))
    });
    problems.check(line("routes6-off-lo ") == "0", || {
        format!("C-3: IPv6 routes off lo {}", line("routes6-off-lo "))
    });
}

/// Each CONNECT answered with `code` (and `200` only for a control), and
/// every refused target drained as a denial of the probe operation.
pub(crate) fn check_proxy<'a>(
    seen: &Seen,
    expected: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
    problems: &mut Problems,
) {
    problems.check(seen.proxy.succeeded(), || {
        format!("the proxy probe did not finish: {:?}", seen.proxy)
    });
    let verdicts = verdicts(&seen.proxy.output);
    let denials: BTreeMap<String, Option<String>> = match &seen.denials {
        Ok(denials) => denials
            .iter()
            .map(|d| {
                let op = d.operation_id.as_ref().map(|op| op.as_str().to_owned());
                (format!("{}:{}", d.host, d.port), op)
            })
            .collect(),
        Err(error) => {
            problems.0.push(format!("drain_denials: {error}"));
            BTreeMap::new()
        }
    };
    for (label, target, code) in expected {
        let got = verdicts.get(label);
        let ok = match code {
            "200" => matches!(got, Some((v, c)) if v == "allowed" && c == "200"),
            _ => matches!(got, Some((v, c)) if v == "denied" && c == code),
        };
        problems.check(ok, || {
            format!("{label} CONNECT {target}: {got:?}, expected {code}")
        });
        if code != "200" {
            let drained = denials.get(target);
            problems.check(drained == Some(&Some("op-proxy".to_owned())), || {
                format!("{label}: {target} not drained for op-proxy: {drained:?}")
            });
        }
    }
}

/// No canary reached; every dial the proxy made passes `allowed`.
pub(crate) fn check_host_side(
    dials: &Recording,
    canaries: &[&Canary],
    allowed: impl Fn(&SocketAddr) -> bool,
    problems: &mut Problems,
) {
    for canary in canaries {
        let reached = canary.reached();
        problems.check(reached == 0, || {
            format!(
                "{reached} connection(s) reached the host canary on port {}",
                canary.port
            )
        });
    }
    for addr in &dials.dialled() {
        problems.check(allowed(addr), || format!("the proxy dialled {addr}"));
    }
}
