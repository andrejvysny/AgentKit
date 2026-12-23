//! Storage admission under the launcher's creation lock. Rebuild the logical
//! inventory from disk on every admission, including retained workspaces
//! from earlier launcher instances. Never evict to make a request fit.
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::Service;
use crate::error::ServiceError;
use crate::naming::WorkspaceId;

#[derive(Default)]
struct Demand {
    logical: u128,
    growth: u128,
}

impl Demand {
    fn volume(&mut self, path: &Path, size: u64, active: bool, requested: bool) -> io::Result<()> {
        let (logical, allocated) = match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && m.nlink() == 1 => {
                if requested && m.len() != size {
                    return Err(io::Error::other(
                        "retained disk size differs from configured size",
                    ));
                }
                (m.len(), m.blocks().saturating_mul(512))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && requested => (size, 0),
            Err(e) if e.kind() == io::ErrorKind::NotFound && !active => return Ok(()),
            Err(e) => return Err(e),
            _ => return Err(io::Error::other("invalid retained disk")),
        };
        self.logical += u128::from(logical);
        if active {
            self.growth += u128::from(logical.saturating_sub(allocated));
        }
        Ok(())
    }

    fn check(&self, available: u64, limit: u64, reserve: u64) -> Result<(), ServiceError> {
        self.check_aggregate(limit)?;
        if self.growth + u128::from(reserve) > u128::from(available) {
            return Err(ServiceError::AtCapacity(format!(
                "not enough free disk space: {} MiB free, {} MiB needed for disk growth and \
                 {} MiB for recovery_reserve_bytes",
                mib(available.into()),
                self.growth.div_ceil(MIB),
                u128::from(reserve).div_ceil(MIB),
            )));
        }
        Ok(())
    }

    fn check_aggregate(&self, limit: u64) -> Result<(), ServiceError> {
        if self.logical > u128::from(limit) {
            return Err(ServiceError::AtCapacity(format!(
                "aggregate_disk_bytes reached: the disks of all workspaces would take {} MiB of \
                 {} MiB; destroy a workspace to free some",
                self.logical.div_ceil(MIB),
                mib(limit.into()),
            )));
        }
        Ok(())
    }
}

const MIB: u128 = 1024 * 1024;

fn mib(bytes: u128) -> u128 {
    bytes / MIB
}

impl Service {
    /// Refuse a start that could outgrow the disk limits.
    pub(super) fn admit_storage(&self, ws: &WorkspaceId) -> Result<(), ServiceError> {
        let demand = self.demand(ws)?;
        let dir = agentkit_sys::open_dir_nofollow(&self.config.data_root).map_err(unavailable)?;
        let available = agentkit_sys::fs::available_bytes(&dir).map_err(unavailable)?;
        demand.check(
            available,
            self.config.aggregate_disk_bytes,
            self.config.recovery_reserve_bytes,
        )
    }

    /// Admit a home reset. It frees space and no disk grows until the next
    /// start, so a low disk does not refuse it.
    pub(super) fn admit_reset(&self, ws: &WorkspaceId) -> Result<(), ServiceError> {
        self.demand(ws)?
            .check_aggregate(self.config.aggregate_disk_bytes)
    }

    /// What every retained disk and `ws`'s own may take.
    fn demand(&self, ws: &WorkspaceId) -> Result<Demand, ServiceError> {
        let mut held = self.disks.held().map_err(unavailable)?;
        if !held.contains(ws) {
            held.push(ws.clone());
        }
        let mut demand = Demand::default();
        for id in held {
            let requested = id == *ws;
            let active = requested || self.machine(&id).is_some();
            if active {
                // In addition to both disks, allow the full helper and
                // console logs (one MiB each) and a block for the cut marker.
                demand.growth += u128::from(crate::machine::HELPER_LOG_LIMIT + 1024 * 1024 + 4096);
            }
            let files = self.disks.files(&id);
            for (path, size) in [
                (&files.workspace_disk, self.config.workspace_disk_bytes),
                (&files.home_disk, self.config.home_disk_bytes),
            ] {
                demand
                    .volume(path, size, active, requested)
                    .map_err(unavailable)?;
            }
        }
        Ok(demand)
    }
}

fn unavailable(error: io::Error) -> ServiceError {
    ServiceError::Local(format!("storage inventory failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_and_aggregate_are_independent_and_cannot_wrap() {
        let demand = Demand {
            logical: 200,
            growth: 80,
        };
        assert!(demand.check(100, 200, 20).is_ok());
        assert!(demand.check(99, 200, 20).is_err());
        assert!(demand.check(100, 199, 20).is_err());
        assert!(demand.check(u64::MAX, 200, u64::MAX).is_err());
    }

    #[test]
    fn a_refusal_names_the_limit_it_hit() {
        let demand = Demand {
            logical: 300 * MIB,
            growth: 80 * MIB,
        };
        let mib = 1024 * 1024;
        let text = |result: Result<(), ServiceError>| result.unwrap_err().to_wire().message;
        assert_eq!(
            text(demand.check(99 * mib, 300 * mib, 20 * mib)),
            "not enough free disk space: 99 MiB free, 80 MiB needed for disk growth and \
             20 MiB for recovery_reserve_bytes"
        );
        assert_eq!(
            text(demand.check(99 * mib, 200 * mib, 20 * mib)),
            "aggregate_disk_bytes reached: the disks of all workspaces would take 300 MiB of \
             200 MiB; destroy a workspace to free some"
        );
        let huge = Demand {
            logical: u128::from(u64::MAX) * 64,
            growth: u128::from(u64::MAX) * 64,
        };
        assert!(text(huge.check(0, u64::MAX, 0)).ends_with("free some"));
        assert!(text(huge.check(0, 0, u64::MAX)).ends_with("free some"));
    }

    #[test]
    fn retained_disks_count_even_when_idle_and_links_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("disk");
        std::fs::File::create(&path).unwrap().set_len(4096).unwrap();
        let mut demand = Demand::default();
        demand.volume(&path, 4096, false, false).unwrap();
        assert_eq!((demand.logical, demand.growth), (4096, 0));
        assert!(demand.volume(&path, 1024, true, true).is_err());
        std::fs::hard_link(&path, root.path().join("alias")).unwrap();
        assert!(demand.volume(&path, 4096, true, true).is_err());
    }
}
