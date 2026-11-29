//! C-3 and C-5 through grants: names the test's resolver answers with
//! loopback, private, link-local, CGNAT and metadata addresses (the role
//! `/etc/hosts` plays on the container track), `localhost` through the
//! system resolver, and address literals in those ranges. Every other name
//! goes to the system resolver; the proxy's address rule is the
//! production one.

use std::net::{IpAddr, SocketAddr};

use agentkit_workspaces::SandboxBackend;

use crate::egress::{
    Canary, Seen, check_host_side, check_proxy, egress_rig, host_network, proxy_probe,
};
use crate::{Problems, python, run};

/// The test's names: each granted at its port, each resolving only to
/// addresses the proxy must refuse.
fn names(port: u16, port6: u16) -> Vec<(&'static str, u16, Vec<IpAddr>)> {
    let ip = |text: &str| text.parse::<IpAddr>().unwrap();
    vec![
        ("c5-loopback.test", port, vec![ip("127.0.0.1")]),
        ("c5-loopback6.test", port6, vec![ip("::1")]),
        ("c5-mapped.test", port, vec![ip("::ffff:127.0.0.1")]),
        (
            "c5-private.test",
            80,
            vec![ip("10.0.0.1"), ip("172.16.0.1"), ip("192.168.1.1")],
        ),
        ("c5-cgnat.test", 80, vec![ip("100.64.0.1")]),
        ("c5-metadata.test", 80, vec![ip("169.254.169.254")]),
        ("c5-ula.test", 80, vec![ip("fd00::1"), ip("fe80::1")]),
        (
            "c5-mixed.test",
            port,
            vec![ip("127.0.0.1"), ip("10.0.0.1"), ip("::1")],
        ),
    ]
}

/// C-3, C-5: grants for names that resolve to loopback, private,
/// link-local, CGNAT and metadata addresses (IPv4 and IPv6, mapped and
/// mixed), for `localhost` through the system resolver, and for address
/// literals in those ranges, are all refused after resolution; nothing is
/// dialled but the control's public address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "real: needs AGENTKIT_MICROVM_HELPER, AGENTKIT_MICROVM_KERNEL(_SHA256) and AGENTKIT_MICROVM_ROOT(_SHA256) on macOS"]
async fn c3_c5_granted_names_and_addresses_in_local_ranges_are_refused() {
    let (canary, canary6) = (Canary::bind("127.0.0.1:0"), Canary::bind("[::1]:0"));
    let (gateway, _) = host_network();
    let (port, port6) = (canary.port, canary6.port);
    let names = names(port, port6);
    let mut grants: Vec<(String, u16)> = names
        .iter()
        .map(|(n, p, _)| ((*n).to_owned(), *p))
        .collect();
    grants.extend([
        ("localhost".to_owned(), port),
        ("127.0.0.1".to_owned(), port),
        ("10.0.0.1".to_owned(), 80),
        ("169.254.169.254".to_owned(), 80),
        ("example.com".to_owned(), 443),
    ]);
    if let Some(gateway) = gateway.filter(|g| !grants.iter().any(|(h, p)| h == g && *p == 80)) {
        grants.push((gateway, 80));
    }
    let mut targets: Vec<(String, String)> = grants
        .iter()
        .map(|(host, p)| (format!("grant-{host}"), format!("{host}:{p}")))
        .collect();
    targets.retain(|(label, _)| label != "grant-example.com");
    targets.push(("control-public".to_owned(), "example.com:443".to_owned()));
    let proxy = proxy_probe(&targets);
    let injected: Vec<IpAddr> = names.iter().flat_map(|(_, _, a)| a.clone()).collect();
    let map = names
        .into_iter()
        .map(|(n, _, a)| (n.to_owned(), a))
        .collect();
    let (rig, dials) = egress_rig(map).await;
    let seen = rig
        .guarded(move |ctx| async move {
            let grants: Vec<(&str, u16)> = grants.iter().map(|(h, p)| (h.as_str(), *p)).collect();
            let m = ctx.start("c5", 1, &grants).await;
            let proxy = run(&ctx.backend, &m, "proxy", &python(&proxy)).await;
            let denials = ctx.backend.drain_denials(&m, 0).await;
            Seen {
                direct: None,
                proxy,
                denials: denials
                    .map(|batch| batch.denials)
                    .map_err(|e| e.to_string()),
            }
        })
        .await;
    eprintln!(
        "{}\n{:?}\n{:?}",
        seen.proxy.output,
        seen.denials,
        dials.dialled()
    );
    let mut problems = Problems::default();
    let expected = targets.iter().map(|(label, target)| {
        let code = if label == "control-public" {
            "200"
        } else {
            "502"
        };
        (label.as_str(), target.as_str(), code)
    });
    check_proxy(&seen, expected, &mut problems);
    // Only the control's grant (port 443) may be dialled, never at an
    // address the test injected or on loopback.
    let public = |addr: &SocketAddr| {
        addr.port() == 443 && !injected.contains(&addr.ip()) && !addr.ip().is_loopback()
    };
    check_host_side(&dials, &[&canary, &canary6], public, &mut problems);
    let dialled = dials.dialled().len();
    problems.check(dialled >= 1, || "the control was never dialled".to_owned());
    problems.assert_none("C-3, C-5");
}
