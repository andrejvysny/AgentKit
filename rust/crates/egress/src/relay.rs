//! Byte pipe of an established tunnel, bounded in bytes and lifetime and
//! closed when the grant goes away. Client bytes are also charged to the
//! proxy's upload budgets ([`crate::budget`]) before they are written.
//! Bytes are counted, never inspected or kept (NET-9); a plain HTTP
//! request's tunnel also stops reading the client once the request's body
//! has gone upstream.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agentkit_kernel::Runtime;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;

use crate::budget::{Ledger, Spent};
use crate::durable::Offload;
use crate::proxy::Policy;
use crate::stats::Counters;
use crate::target::Target;
use crate::workspace_budget::SharedBudget;

const CHUNK: usize = 16 * 1024;

/// Why a tunnel ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// Both sides finished.
    Closed,
    /// A read or write failed.
    Failed,
    /// The target's grant was revoked.
    Revoked,
    /// The lifetime bound passed.
    Lifetime,
    /// The byte bound was reached.
    Bytes,
    /// The client tried to send past an upload budget of the proxy, or the
    /// workspace budget was spent.
    Budget(Spent),
}

/// The bounds and signals of one tunnel.
pub(crate) struct Tunnel<'a> {
    pub(crate) target: &'a Target,
    /// Identity of this uninterrupted grant; a revoke/regrant gets another.
    pub(crate) grant_epoch: u64,
    /// Marked seen at the tunnel's last policy check.
    pub(crate) policy: watch::Receiver<Policy>,
    pub(crate) lifetime: Duration,
    pub(crate) max_bytes: u64,
    /// Aggregate workspace budget, shared by every tunnel and restart-backed.
    pub(crate) budget: &'a SharedBudget,
    /// Most client bytes sent upstream, early bytes included: the body of
    /// a plain HTTP request. `None` for a CONNECT tunnel.
    pub(crate) up_limit: Option<u64>,
    pub(crate) counters: &'a Counters,
    /// The proxy's upload budgets, charged for every client byte.
    pub(crate) meter: Meter<'a>,
}

/// Charges client bytes to the proxy's upload budgets for one host.
#[derive(Clone, Copy)]
pub(crate) struct Meter<'a> {
    pub(crate) ledger: &'a Offload<Ledger>,
    pub(crate) host: &'a str,
    pub(crate) clock: &'a dyn Runtime,
}

impl Meter<'_> {
    /// Reserve up to `want` bytes; answers how many and, when fewer, which
    /// budget stopped them.
    async fn take(&self, want: usize) -> (usize, Option<Spent>) {
        let want = u64::try_from(want).unwrap_or(u64::MAX);
        let now = self.clock.now_ms();
        let host = self.host.to_owned();
        let taken = self.ledger.run(
            |ledger| ledger.writes(self.host, want, now),
            move |ledger| ledger.take(&host, want, now),
        );
        let (granted, spent) = taken.await.unwrap_or((0, Some(Spent::Total)));
        (usize::try_from(granted).unwrap_or(usize::MAX), spent)
    }
}

/// Pipe both ways until both sides finish or a bound ends the tunnel.
/// `early` (bytes the client sent after its head) goes upstream first.
/// Ending drops both copies at once, whatever they are waiting on. The
/// write halves live until then, so a client direction that stops at its
/// limit does not half-close the upstream (an origin may read that as an
/// aborted request).
pub(crate) async fn run(
    client: UnixStream,
    upstream: TcpStream,
    early: Vec<u8>,
    tunnel: Tunnel<'_>,
) -> End {
    let tunnel_budget = TunnelBudget::new(tunnel.max_bytes);
    let (client_read, mut client_write) = client.into_split();
    let (upstream_read, mut upstream_write) = upstream.into_split();
    let counters = tunnel.counters;
    let up = pump(
        client_read,
        &mut upstream_write,
        early,
        Bounds {
            budget: &tunnel_budget,
            total: tunnel.budget,
            limit: tunnel.up_limit,
            meter: Some(tunnel.meter),
        },
        &counters.bytes_up,
    );
    let down = pump(
        upstream_read,
        &mut client_write,
        Vec::new(),
        Bounds {
            budget: &tunnel_budget,
            total: tunnel.budget,
            limit: None,
            meter: None,
        },
        &counters.bytes_down,
    );
    let stop = stop(
        tunnel.policy,
        tunnel.target,
        tunnel.grant_epoch,
        tunnel.lifetime,
    );
    tokio::pin!(up, down, stop);
    let (mut up_open, mut down_open) = (true, true);
    while up_open || down_open {
        let flow = tokio::select! {
            biased;
            end = &mut stop => return end,
            flow = &mut up, if up_open => {
                up_open = false;
                flow
            }
            flow = &mut down, if down_open => {
                down_open = false;
                flow
            }
        };
        match flow {
            Flow::Eof | Flow::Done => {}
            Flow::Spent => return End::Bytes,
            Flow::OverBudget(spent) => return End::Budget(spent),
            Flow::Failed => return End::Failed,
        }
    }
    End::Closed
}

/// Resolves when the target leaves the policy or `lifetime` has passed
/// since the call (a huge lifetime saturates instead of overflowing).
async fn stop(
    mut policy: watch::Receiver<Policy>,
    target: &Target,
    grant_epoch: u64,
    lifetime: Duration,
) -> End {
    tokio::select! {
        () = revoked(&mut policy, target, grant_epoch) => End::Revoked,
        () = tokio::time::sleep(lifetime) => End::Lifetime,
    }
}

/// Resolves once a policy change after the receiver's last look leaves
/// `target` out; never while the proxy lives and still grants it.
pub(crate) async fn revoked(
    policy: &mut watch::Receiver<Policy>,
    target: &Target,
    grant_epoch: u64,
) {
    loop {
        if policy.changed().await.is_err() {
            // The proxy is gone; its cancellation ends the connection.
            std::future::pending::<()>().await;
        }
        if policy.borrow_and_update().get(target) != Some(&grant_epoch) {
            return;
        }
    }
}

/// How one direction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// The source closed; the destination's write side was shut.
    Eof,
    /// The direction's limit was reached; the source is no longer read and
    /// the destination is left open.
    Done,
    /// The tunnel's byte bound was reached.
    Spent,
    /// An upload budget of the proxy stopped the client's bytes, or the
    /// workspace budget is spent.
    OverBudget(Spent),
    /// A read or write failed.
    Failed,
}

/// What one direction may carry: the tunnel's shared byte budget, for
/// the client side of a plain request its own limit, and for the client
/// side the proxy's upload budgets.
struct Bounds<'a> {
    budget: &'a TunnelBudget,
    total: &'a SharedBudget,
    limit: Option<u64>,
    meter: Option<Meter<'a>>,
}

async fn pump<R, W>(
    mut from: R,
    mut to: W,
    early: Vec<u8>,
    bounds: Bounds<'_>,
    moved: &AtomicU64,
) -> Flow
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut left = bounds.limit;
    if let Some(flow) = forward(&mut to, &early, &bounds, &mut left, moved).await {
        return flow;
    }
    let mut buf = vec![0u8; CHUNK];
    loop {
        match from.read(&mut buf).await {
            Ok(0) => {
                let _ = to.shutdown().await;
                return Flow::Eof;
            }
            Ok(n) => {
                let chunk = &buf[..n];
                if let Some(flow) = forward(&mut to, chunk, &bounds, &mut left, moved).await {
                    return flow;
                }
            }
            Err(_) => return Flow::Failed,
        }
    }
}

/// Write as much of `chunk` as the limit and the budget allow; `Some` ends
/// the pump. Bytes past the limit are dropped, never written.
async fn forward<W>(
    to: &mut W,
    chunk: &[u8],
    bounds: &Bounds<'_>,
    left: &mut Option<u64>,
    moved: &AtomicU64,
) -> Option<Flow>
where
    W: AsyncWrite + Unpin,
{
    let chunk = match *left {
        Some(left) => &chunk[..chunk.len().min(usize::try_from(left).unwrap_or(usize::MAX))],
        None => chunk,
    };
    let local_allowed = bounds.budget.take(chunk.len());
    // Asked with the reservation, not after the write: the other direction
    // must not end the tunnel over bytes this one still has to write.
    let tunnel_spent = !chunk.is_empty() && bounds.budget.spent();
    let (mut allowed, total_spent) = bounds.total.take(local_allowed).await;
    // Charged after the tunnel's own bound: bytes that bound refuses never
    // count against the proxy. Bytes the meter refuses were reserved from
    // the tunnel's budget, but the tunnel ends below.
    let mut over = None;
    if let Some(meter) = bounds.meter {
        (allowed, over) = meter.take(allowed).await;
    }
    if allowed > 0 {
        if to.write_all(&chunk[..allowed]).await.is_err() {
            return Some(Flow::Failed);
        }
        moved.fetch_add(allowed as u64, Ordering::Relaxed);
    }
    if let Some(spent) = over {
        return Some(Flow::OverBudget(spent));
    }
    if tunnel_spent {
        return Some(Flow::Spent);
    }
    if total_spent {
        return Some(Flow::OverBudget(Spent::Workspace));
    }
    let left = left.as_mut()?;
    *left -= allowed as u64;
    (*left == 0).then_some(Flow::Done)
}

/// Bytes one tunnel may still carry, shared by both directions. A byte is
/// reserved before it is written, so the bound is never exceeded.
pub(crate) struct TunnelBudget {
    limit: u64,
    used: AtomicU64,
}

impl TunnelBudget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            used: AtomicU64::new(0),
        }
    }

    /// Reserve up to `want` bytes; answers how many were reserved.
    fn take(&self, want: usize) -> usize {
        let want = u64::try_from(want).unwrap_or(u64::MAX);
        let mut granted = 0;
        let _ = self
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                granted = want.min(self.limit - used);
                Some(used + granted)
            });
        usize::try_from(granted).unwrap_or(usize::MAX)
    }

    fn spent(&self) -> bool {
        self.used.load(Ordering::Relaxed) >= self.limit
    }
}

#[cfg(test)]
mod tests;
