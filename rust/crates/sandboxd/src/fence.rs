//! The floor and outstanding permits of this generation.
//!
//! The same lock protects floor changes and the last check before an
//! effect. Never hold it while waiting for frames, process exit or a
//! reply. A permit is redeemed once, then its authorization stays in the
//! operation's task and is checked again before each later effect. The
//! permit's age bounds the admission; an unpack, whose stream may take far
//! longer to arrive, is held only to its epoch from then on.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use agentkit_sandbox_proto::guest::{GuestErrorCode, PERMIT_TTL_MS, Reply};

use crate::conn::error_reply;

const PERMIT_TTL: Duration = Duration::from_millis(PERMIT_TTL_MS);
const MAX_PENDING_PERMITS: usize = 1024;

pub(crate) struct Dispatch<'a> {
    pub(crate) op: &'a str,
    pub(crate) args_sha256: &'a str,
    pub(crate) epoch: u64,
    pub(crate) permit: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StaleEpoch {
    current: u64,
}

impl StaleEpoch {
    pub(crate) fn reply(self) -> Reply {
        error_reply(
            GuestErrorCode::StaleEpoch {
                current: self.current,
            },
            "the fence epoch or dispatch permit is no longer valid",
        )
    }
}

#[derive(Clone, Copy)]
struct IssuedAt {
    monotonic: Instant,
    wall: SystemTime,
}

impl IssuedAt {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    fn is_live_at(self, now: Self) -> bool {
        // A wall-clock jump forward can catch a suspended guest whose
        // monotonic clock paused. A jump backward fails closed as well.
        now.monotonic
            .checked_duration_since(self.monotonic)
            .is_some_and(|age| age < PERMIT_TTL)
            && now
                .wall
                .duration_since(self.wall)
                .is_ok_and(|age| age < PERMIT_TTL)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Authorization {
    epoch: u64,
    issued: IssuedAt,
}

#[derive(Default)]
pub(crate) struct Floor {
    epoch: u64,
    next_permit: u64,
    pending: HashMap<u64, IssuedAt>,
    closed: bool,
}

impl Floor {
    fn check_epoch(&self, epoch: u64) -> Result<(), StaleEpoch> {
        if !self.closed && epoch != 0 && epoch == self.epoch {
            Ok(())
        } else {
            Err(self.stale())
        }
    }

    pub(crate) fn stale(&self) -> StaleEpoch {
        StaleEpoch {
            current: self.epoch,
        }
    }

    pub(crate) fn redeem(&mut self, epoch: u64, permit: u64) -> Result<Authorization, StaleEpoch> {
        self.check_epoch(epoch)?;
        let issued = self.pending.remove(&permit).ok_or_else(|| self.stale())?;
        let authorization = Authorization { epoch, issued };
        self.check(authorization)?;
        Ok(authorization)
    }

    pub(crate) fn check(&self, authorization: Authorization) -> Result<(), StaleEpoch> {
        self.check_epoch(authorization.epoch)?;
        if authorization.issued.is_live_at(IssuedAt::now()) {
            Ok(())
        } else {
            Err(self.stale())
        }
    }
}

#[derive(Default)]
pub(crate) struct Fence(Mutex<Floor>);

impl Fence {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Floor> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn install(&self, epoch: u64) -> Reply {
        let mut floor = self.lock();
        if floor.closed || epoch == 0 || epoch < floor.epoch {
            return floor.stale().reply();
        }
        if epoch > floor.epoch {
            floor.epoch = epoch;
            floor.pending.clear();
        }
        Reply::Fenced { fence_epoch: epoch }
    }

    pub(crate) fn issue(&self, epoch: u64) -> Reply {
        let mut floor = self.lock();
        if let Err(stale) = floor.check_epoch(epoch) {
            return stale.reply();
        }
        let now = IssuedAt::now();
        floor.pending.retain(|_, issued| issued.is_live_at(now));
        if floor.pending.len() >= MAX_PENDING_PERMITS {
            return error_reply(
                GuestErrorCode::Busy,
                "too many outstanding dispatch permits",
            );
        }
        let Some(permit) = floor.next_permit.checked_add(1) else {
            return error_reply(
                GuestErrorCode::Busy,
                "the dispatch permit sequence is exhausted",
            );
        };
        floor.next_permit = permit;
        floor.pending.insert(permit, now);
        Reply::Permit { permit }
    }

    pub(crate) fn effect<T>(
        &self,
        authorization: Authorization,
        effect: impl FnOnce() -> T,
    ) -> Result<T, StaleEpoch> {
        let floor = self.lock();
        floor.check(authorization)?;
        Ok(effect())
    }

    /// [`Self::effect`] of admitted work that may outlast its permit: a
    /// newer epoch or a close stops it, the permit's age does not.
    pub(crate) fn effect_in_epoch<T>(
        &self,
        authorization: Authorization,
        effect: impl FnOnce() -> T,
    ) -> Result<T, StaleEpoch> {
        let floor = self.lock();
        floor.check_epoch(authorization.epoch)?;
        Ok(effect())
    }

    pub(crate) fn close(&self) {
        let mut floor = self.lock();
        floor.closed = true;
        floor.pending.clear();
    }
}

#[cfg(test)]
mod tests;
