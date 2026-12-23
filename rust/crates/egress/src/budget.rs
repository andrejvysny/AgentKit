//! Upload budgets of one proxy (plan item 0.5): the bytes the guest may
//! send upstream within a window, in total across every tunnel and per
//! destination host. They bound exfiltration through hosts that are
//! granted; the per-tunnel bound of [`crate::EgressConfig`] does not, since
//! a guest can open tunnel after tunnel.
//!
//! Only upload (guest to upstream) is counted: that is the direction data
//! leaves by. Downloads are bounded per tunnel and by the machine's disk.
//!
//! The window is fixed and aligned to the injected clock's epoch
//! milliseconds (`now / window`), so a guest can send up to twice a budget
//! across a window boundary. A clock that goes backwards never resets the
//! counts; only a later window does. Persisted proxies save reservations,
//! a block at a time, under the workspace lock before allowing the
//! corresponding bytes.
//!
//! Bytes are reserved before they are written, under one lock for both
//! budgets, so neither is ever exceeded. Hosts are keyed by their
//! normalised name (or IP literal text) without the port.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;
mod snapshot;

use crate::denials::DenialReason;
use crate::durable;

/// Which budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spent {
    /// The destination host's budget.
    Host,
    /// The proxy's total budget.
    Total,
    /// The workspace's budget for both directions
    /// ([`crate::workspace_budget`]).
    Workspace,
}

impl Spent {
    pub(crate) fn reason(self) -> DenialReason {
        match self {
            Self::Host => DenialReason::HostBudget,
            Self::Total => DenialReason::TotalBudget,
            Self::Workspace => DenialReason::WorkspaceBudget,
        }
    }
}

/// Upload bytes used in the current window.
#[derive(Debug)]
pub(crate) struct Ledger {
    window_ms: i64,
    total_limit: u64,
    host_limit: u64,
    /// Index of the current window (`now / window_ms`); `None` before the
    /// first use.
    window: Option<i64>,
    total_used: u64,
    /// Only hosts that carried bytes this window; cleared with the window.
    host_used: HashMap<String, u64>,
    /// The counts in the file: the used ones or up to a block more.
    total_saved: u64,
    host_saved: HashMap<String, u64>,
    path: Option<PathBuf>,
    failed: bool,
}

impl Ledger {
    pub(crate) fn new(window: Duration, total_limit: u64, host_limit: u64) -> Self {
        Self {
            window_ms: durable::window_ms(window),
            total_limit,
            host_limit,
            window: None,
            total_used: 0,
            host_used: HashMap::new(),
            total_saved: 0,
            host_saved: HashMap::new(),
            path: None,
            failed: false,
        }
    }

    /// Start a new window if `now_ms` lies past the current one.
    fn roll(&mut self, now_ms: i64) {
        let index = now_ms.div_euclid(self.window_ms);
        if self.window.is_none_or(|current| index > current) {
            self.window = Some(index);
            self.total_used = 0;
            self.host_used.clear();
            self.total_saved = 0;
            self.host_saved.clear();
        }
    }

    fn left(&self, host: &str) -> (u64, u64) {
        if self.failed {
            return (0, 0);
        }
        let key = agentkit_kernel::sha256_hex(host);
        if self.host_used.len() >= snapshot::MAX_HOSTS && !self.host_used.contains_key(&key) {
            return (0, 0);
        }
        let host_used = count(&self.host_used, &key);
        (
            self.host_limit.saturating_sub(host_used),
            self.total_limit.saturating_sub(self.total_used),
        )
    }

    /// The budget that is already spent for `host`, if any: a new tunnel
    /// to it is refused. Adds no entry for `host`.
    pub(crate) fn exhausted(&mut self, host: &str, now_ms: i64) -> Option<Spent> {
        self.roll(now_ms);
        match self.left(host) {
            (_, 0) => Some(Spent::Total),
            (0, _) => Some(Spent::Host),
            _ => None,
        }
    }

    /// Whether taking up to `want` bytes to `host` will write the file.
    pub(crate) fn writes(&mut self, host: &str, want: u64, now_ms: i64) -> bool {
        self.roll(now_ms);
        let (host_left, total_left) = self.left(host);
        let granted = want.min(host_left).min(total_left);
        let key = agentkit_kernel::sha256_hex(host);
        self.path.is_some()
            && granted > 0
            && (self.total_used + granted > self.total_saved
                || count(&self.host_used, &key) + granted > count(&self.host_saved, &key))
    }

    /// Give the unused rest of the saved blocks back. Nothing is granted,
    /// so nothing is written, any more.
    pub(crate) fn close(&mut self) {
        if !self.failed && self.path.is_some() && self.total_saved > 0 {
            self.total_saved = self.total_used;
            self.host_saved.clone_from(&self.host_used);
            // A failed write leaves the higher counts.
            let _ = self.save();
        }
        self.failed = true;
    }

    /// Reserve up to `want` upload bytes to `host`. Answers how many were
    /// reserved and, when fewer than `want`, which budget stopped them.
    pub(crate) fn take(&mut self, host: &str, want: u64, now_ms: i64) -> (u64, Option<Spent>) {
        self.roll(now_ms);
        let (host_left, total_left) = self.left(host);
        let granted = want.min(host_left).min(total_left);
        if granted > 0 {
            let key = agentkit_kernel::sha256_hex(host);
            self.total_used += granted;
            *self.host_used.entry(key.clone()).or_insert(0) += granted;
            if self.reserve(key).is_err() {
                self.failed = true;
                return (0, Some(Spent::Total));
            }
        }
        if granted == want {
            return (granted, None);
        }
        // The smaller allowance is the one that stopped the bytes.
        let spent = if host_left < total_left {
            Spent::Host
        } else {
            Spent::Total
        };
        (granted, Some(spent))
    }

    /// Save a count that passed the one in the file, a block ahead.
    fn reserve(&mut self, key: String) -> io::Result<()> {
        let host_used = count(&self.host_used, &key);
        let host_behind = host_used > count(&self.host_saved, &key);
        let total_behind = self.total_used > self.total_saved;
        if self.path.is_none() || !(host_behind || total_behind) {
            return Ok(());
        }
        if total_behind {
            self.total_saved = durable::reserved(self.total_limit, self.total_used);
        }
        if host_behind {
            let saved = durable::reserved(self.host_limit, host_used);
            self.host_saved.insert(key, saved);
        }
        self.save()
    }

    /// Reserve all of `want` bytes to `host` or none of them.
    pub(crate) fn take_all(&mut self, host: &str, want: u64, now_ms: i64) -> Result<(), Spent> {
        self.roll(now_ms);
        let (host_left, total_left) = self.left(host);
        if want > total_left {
            return Err(Spent::Total);
        }
        if want > host_left {
            return Err(Spent::Host);
        }
        self.take(host, want, now_ms).1.map_or(Ok(()), Err)
    }
}

fn count(counts: &HashMap<String, u64>, key: &str) -> u64 {
    counts.get(key).copied().unwrap_or(0)
}

#[cfg(test)]
mod tests;
