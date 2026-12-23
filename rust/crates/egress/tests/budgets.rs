//! Upload budgets (plan item 0.5): per destination host and in total,
//! within the proxy's window. Spent budgets refuse new tunnels and close
//! open ones that try to send more; each is recorded as a denial.

mod support;

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use agentkit_egress::{DenialReason, DenialRecord, EgressConfig, EgressError};
use support::{
    Harness, client_hello, closes_within, config, echo_upstream, greet, ip, read_all, round_trip,
    sink_upstream, start, start_with, target, within,
};
use tokio::io::AsyncWriteExt;

/// A second public address, so two hosts reach two different upstreams.
const OTHER_PUBLIC: &str = "93.184.216.35";

fn route_other(h: &Harness, name: &str, port: u16, local: SocketAddr) {
    h.resolver.set(name, vec![ip(OTHER_PUBLIC)]);
    h.connector
        .route(SocketAddr::new(ip(OTHER_PUBLIC), port), local);
}

fn hello_len(name: &str) -> u64 {
    client_hello(Some(name)).len() as u64
}

/// The denials recorded so far with `reason`, waiting up to two seconds
/// for at least one: a cut tunnel records its denial after the close.
async fn denials_with(h: &Harness, reason: DenialReason) -> Vec<DenialRecord> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let found: Vec<DenialRecord> = h
            .proxy
            .drain(0)
            .denials
            .into_iter()
            .filter(|d| d.reason == reason)
            .collect();
        if !found.is_empty() || Instant::now() > deadline {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_tunnel_past_its_host_budget_is_cut_and_other_hosts_still_work() {
    let budget = hello_len("a.test") + 8;
    let h = start(EgressConfig {
        max_upload_bytes_per_host: budget,
        ..config()
    });
    h.route_name("a.test", 443, echo_upstream().await);
    route_other(&h, "b.test", 443, echo_upstream().await);
    h.proxy
        .set_policy(vec![target("a.test", 443), target("b.test", 443)]);

    let (mut a, head) = h.connect("a.test:443").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    greet(&mut a, Some("a.test")).await;
    // Exactly the budget: allowed.
    assert_eq!(round_trip(&mut a, b"12345678").await, b"12345678");
    // One byte more: the tunnel is closed.
    let _ = within(a.write_all(b"x")).await;
    assert!(closes_within(&mut a, Duration::from_secs(2)).await);

    let cut = denials_with(&h, DenialReason::HostBudget).await;
    assert_eq!(cut.len(), 1, "{cut:?}");
    assert_eq!((cut[0].host.as_str(), cut[0].port), ("a.test", 443));
    let stats = h.proxy.stats();
    assert_eq!((stats.closed_budget, stats.bytes_up), (1, budget));

    // Another host has its own budget.
    let (mut b, head) = h.connect("b.test:443").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    greet(&mut b, Some("b.test")).await;
    assert_eq!(round_trip(&mut b, b"still").await, b"still");

    // A new tunnel to the spent host is refused before anything resolves.
    let asked = h.resolver.asked().len();
    let (mut again, head) = h.connect("a.test:443").await;
    assert!(head.starts_with("HTTP/1.1 429 "), "{head}");
    read_all(&mut again).await;
    assert_eq!(h.resolver.asked().len(), asked, "nothing resolved");
    let denials = h.proxy.drain(0).denials;
    let last = denials.last().expect("a denial");
    assert_eq!(last.reason, DenialReason::HostBudget);
    assert_eq!(last.reason.as_str(), "host_budget");
    assert_eq!(h.proxy.stats().closed_budget, 1, "a refusal is no cut");
}

#[tokio::test]
async fn a_host_budget_is_never_exceeded_inside_one_write() {
    let budget = hello_len("a.test") + 10;
    let h = start(EgressConfig {
        max_upload_bytes_per_host: budget,
        ..config()
    });
    let (sink, received) = sink_upstream().await;
    h.route_name("a.test", 443, sink);
    h.proxy.set_policy(vec![target("a.test", 443)]);
    let (mut client, _) = h.connect("a.test:443").await;
    let mut burst = client_hello(Some("a.test"));
    burst.extend([b'z'; 64]);
    let _ = within(client.write_all(&burst)).await;
    assert!(closes_within(&mut client, Duration::from_secs(2)).await);
    assert_eq!(denials_with(&h, DenialReason::HostBudget).await.len(), 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while received.load(Ordering::SeqCst) < budget && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(received.load(Ordering::SeqCst), budget);
    assert_eq!(h.proxy.stats().bytes_up, budget);
}

#[tokio::test]
async fn a_spent_total_budget_refuses_new_tunnels_to_every_host() {
    let budget = hello_len("a.test") + 4;
    let h = start(EgressConfig {
        max_upload_bytes_total: budget,
        max_upload_bytes_per_host: budget,
        ..config()
    });
    h.route_name("a.test", 443, echo_upstream().await);
    route_other(&h, "b.test", 443, echo_upstream().await);
    h.proxy
        .set_policy(vec![target("a.test", 443), target("b.test", 443)]);

    let (mut a, _) = h.connect("a.test:443").await;
    greet(&mut a, Some("a.test")).await;
    assert_eq!(round_trip(&mut a, b"1234").await, b"1234");

    let (mut b, head) = h.connect("b.test:443").await;
    assert!(head.starts_with("HTTP/1.1 429 "), "{head}");
    read_all(&mut b).await;
    let refused = denials_with(&h, DenialReason::TotalBudget).await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].host, "b.test");
    assert_eq!(refused[0].reason.as_str(), "total_budget");
    assert_eq!(h.proxy.stats().tunnels_established, 1);

    // The open tunnel is cut as soon as it tries to send more.
    let _ = within(a.write_all(b"x")).await;
    assert!(closes_within(&mut a, Duration::from_secs(2)).await);
    let deadline = Instant::now() + Duration::from_secs(2);
    while h.proxy.stats().closed_budget == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.proxy.stats().closed_budget, 1);
    let total: Vec<DenialRecord> = h
        .proxy
        .drain(0)
        .denials
        .into_iter()
        .filter(|d| d.reason == DenialReason::TotalBudget)
        .collect();
    assert_eq!(total.len(), 2, "{total:?}");
    assert_eq!(total[1].host, "a.test");
}

#[tokio::test]
async fn a_plain_http_head_over_the_budget_never_reaches_upstream() {
    let h = start(EgressConfig {
        max_upload_bytes_per_host: 16,
        ..config()
    });
    let (sink, received) = sink_upstream().await;
    h.route_name("example.test", 80, sink);
    h.proxy.set_policy(vec![target("example.test", 80)]);
    let mut client = h.client().await;
    let request = "GET http://example.test/a-long-path HTTP/1.1\r\nHost: example.test\r\n\r\n";
    within(client.write_all(request.as_bytes()))
        .await
        .expect("send");
    let answer = read_all(&mut client).await;
    assert!(answer.starts_with("HTTP/1.1 429 "), "{answer}");
    assert_eq!(denials_with(&h, DenialReason::HostBudget).await.len(), 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(received.load(Ordering::SeqCst), 0);
    let stats = h.proxy.stats();
    assert_eq!((stats.bytes_up, stats.tunnels_established), (0, 0));
}

/// Connect to `a.test`, spend what the workspace budget has left, and
/// answer once the tunnel was cut for it.
async fn spend_workspace(h: &Harness) {
    let (mut a, head) = h.connect("a.test:443").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    within(a.write_all(&client_hello(Some("a.test"))))
        .await
        .expect("hello");
    // The ledger is synced to disk first, which a busy disk can hold up.
    assert!(closes_within(&mut a, Duration::from_secs(30)).await);
    assert_eq!(
        denials_with(h, DenialReason::WorkspaceBudget).await.len(),
        1
    );
}

async fn refused_for_the_workspace(h: &Harness) {
    let (mut client, head) = h.connect("a.test:443").await;
    assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
    let body = read_all(&mut client).await;
    assert_eq!(body, "workspace network budget spent for this window\n");
    let denials = h.proxy.drain(0).denials;
    let last = denials.last().expect("a denial");
    assert_eq!(last.reason, DenialReason::WorkspaceBudget);
    assert_eq!(last.reason.as_str(), "workspace_budget");
}

#[tokio::test]
async fn a_spent_workspace_budget_is_named_and_returns_with_the_next_window() {
    let ledgers = tempfile::tempdir().expect("ledgers");
    std::fs::set_permissions(ledgers.path(), std::fs::Permissions::from_mode(0o700))
        .expect("private");
    let ledger = ledgers.path().join("ws");
    let limits = EgressConfig {
        max_bytes_total: 20,
        ..config()
    };
    let window = limits.budget_window;
    let run = async || {
        let h = start_with(limits.clone(), Some(&ledger));
        h.route_name("a.test", 443, sink_upstream().await.0);
        h.proxy.set_policy(vec![target("a.test", 443)]);
        h
    };

    let h = run().await;
    spend_workspace(&h).await;
    let stats = h.proxy.stats();
    assert_eq!((stats.bytes_up, stats.closed_budget), (20, 1));
    refused_for_the_workspace(&h).await;
    within(h.proxy.shutdown()).await;

    // A restart gets the ledger at once, and no new budget with it.
    let h = run().await;
    refused_for_the_workspace(&h).await;
    h.clock.advance(window);
    let (_client, head) = h.connect("a.test:443").await;
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
}

#[tokio::test]
async fn a_plain_http_head_over_the_workspace_budget_is_refused_by_name() {
    let h = start(EgressConfig {
        max_bytes_total: 16,
        ..config()
    });
    let (sink, received) = sink_upstream().await;
    h.route_name("a.test", 80, sink);
    h.proxy.set_policy(vec![target("a.test", 80)]);
    let mut client = h.client().await;
    let request = "GET http://a.test/a-long-path HTTP/1.1\r\nHost: a.test\r\n\r\n";
    within(client.write_all(request.as_bytes()))
        .await
        .expect("send");
    let answer = read_all(&mut client).await;
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
    assert_eq!(
        denials_with(&h, DenialReason::WorkspaceBudget).await.len(),
        1
    );
    assert_eq!(received.load(Ordering::SeqCst), 0);
}

#[test]
fn budget_config_is_validated() {
    let defaults = EgressConfig::default();
    assert_eq!(defaults.validate().ok(), Some(()));
    assert_eq!(defaults.budget_window, Duration::from_secs(24 * 60 * 60));
    assert_eq!(defaults.max_upload_bytes_total, 16 << 20);
    assert_eq!(defaults.max_upload_bytes_per_host, 4 << 20);
    assert!(
        defaults.max_upload_bytes_per_host < defaults.max_bytes_per_tunnel,
        "large downloads must not imply a large upload allowance"
    );
    let bad = [
        EgressConfig {
            budget_window: Duration::ZERO,
            ..EgressConfig::default()
        },
        EgressConfig {
            budget_window: Duration::from_millis(999),
            ..EgressConfig::default()
        },
        EgressConfig {
            budget_window: Duration::from_secs(30 * 24 * 60 * 60 + 1),
            ..EgressConfig::default()
        },
        EgressConfig {
            max_upload_bytes_total: 0,
            max_upload_bytes_per_host: 0,
            ..EgressConfig::default()
        },
        EgressConfig {
            max_upload_bytes_per_host: 0,
            ..EgressConfig::default()
        },
        EgressConfig {
            max_upload_bytes_total: 10,
            max_upload_bytes_per_host: 11,
            ..EgressConfig::default()
        },
    ];
    for config in bad {
        let refused = config.validate();
        assert!(
            matches!(refused, Err(EgressError::InvalidConfig(_))),
            "{config:?}: {refused:?}"
        );
    }
    let edges = EgressConfig {
        budget_window: Duration::from_secs(1),
        max_upload_bytes_total: 1,
        max_upload_bytes_per_host: 1,
        ..EgressConfig::default()
    };
    assert_eq!(edges.validate().ok(), Some(()));
}
