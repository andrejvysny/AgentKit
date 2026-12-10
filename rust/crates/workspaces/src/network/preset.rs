//! Network presets: closed, named bundles of exact grants, so the owner can
//! allow a package registry on one card (ADR 0038 "Spec corrections": the
//! pip preset names `pypi.org` and `files.pythonhosted.org`). A preset is
//! exact host names on port 443 only. It never names a wildcard or an
//! address, so granting one adds exactly its listed targets and the policy
//! still matches each target exactly (a name never covers a literal IP).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::{HostPort, NetworkGrant, NetworkRequest, OwnerGrants};

/// The one port every preset grants: HTTPS.
pub const PRESET_PORT: u16 = 443;

const PIP: &[&str] = &["pypi.org", "files.pythonhosted.org"];
const NPM: &[&str] = &["registry.npmjs.org"];
const CARGO: &[&str] = &["crates.io", "index.crates.io", "static.crates.io"];
const GITHUB: &[&str] = &[
    "github.com",
    "api.github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// A named bundle of grants. Closed: a new preset is a code change, never
/// caller input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPreset {
    /// Python packages: the index and the file host.
    Pip,
    /// The npm registry.
    Npm,
    /// Cargo: the sparse index, the API and the crate downloads.
    Cargo,
    /// GitHub over HTTPS: git, the API, archives and release downloads.
    Github,
}

/// Why a preset name was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NetworkPresetError {
    /// No preset has this name.
    #[error("`{0}` is not a network preset")]
    Unknown(String),
}

impl NetworkPreset {
    /// Every preset, in a fixed order.
    pub const ALL: [Self; 4] = [Self::Pip, Self::Npm, Self::Cargo, Self::Github];

    /// The stable name (`pip`, `npm`, `cargo`, `github`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Pip => "pip",
            Self::Npm => "npm",
            Self::Cargo => "cargo",
            Self::Github => "github",
        }
    }

    /// The exact host names, without the port.
    pub fn hosts(self) -> &'static [&'static str] {
        match self {
            Self::Pip => PIP,
            Self::Npm => NPM,
            Self::Cargo => CARGO,
            Self::Github => GITHUB,
        }
    }

    /// The exact targets a grant of this preset allows, each on
    /// [`PRESET_PORT`].
    pub fn targets(self) -> Vec<HostPort> {
        self.hosts()
            .iter()
            .map(|host| HostPort::new(host, PRESET_PORT).expect("preset hosts are valid"))
            .collect()
    }
}

impl fmt::Display for NetworkPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for NetworkPreset {
    type Err = NetworkPresetError;

    /// Exact, case-sensitive names only.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|preset| preset.name() == name)
            .ok_or_else(|| NetworkPresetError::Unknown(name.to_owned()))
    }
}

/// The result of granting a preset, each list in the preset's order. A
/// target that already had an active grant (a default grant, or an earlier
/// owner grant) returns that grant. A target the owner rejected earlier and
/// that has no active grant is skipped, never granted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PresetGrant {
    /// The granted preset.
    pub preset: NetworkPreset,
    /// The active grant of every target that is granted after the call.
    pub grants: Vec<NetworkGrant>,
    /// The standing `Rejected` request of every skipped target.
    pub skipped: Vec<NetworkRequest>,
    /// The pending requests of granted targets, settled as owner approvals
    /// (now `Approved`).
    pub settled: Vec<NetworkRequest>,
}

impl PresetGrant {
    pub(crate) fn new(preset: NetworkPreset, outcome: OwnerGrants) -> Self {
        Self {
            preset,
            grants: outcome.granted,
            skipped: outcome.skipped,
            settled: outcome.settled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    #[test]
    fn presets_name_exactly_the_listed_hosts_on_443() {
        let expected: [(NetworkPreset, &[&str]); 4] = [
            (NetworkPreset::Pip, &["pypi.org", "files.pythonhosted.org"]),
            (NetworkPreset::Npm, &["registry.npmjs.org"]),
            (
                NetworkPreset::Cargo,
                &["crates.io", "index.crates.io", "static.crates.io"],
            ),
            (
                NetworkPreset::Github,
                &[
                    "github.com",
                    "api.github.com",
                    "codeload.github.com",
                    "objects.githubusercontent.com",
                    "raw.githubusercontent.com",
                ],
            ),
        ];
        assert_eq!(NetworkPreset::ALL.len(), expected.len());
        for (preset, hosts) in expected {
            let targets: Vec<String> = preset.targets().iter().map(ToString::to_string).collect();
            let want: Vec<String> = hosts.iter().map(|host| format!("{host}:443")).collect();
            assert_eq!(targets, want, "{preset}");
        }
    }

    #[test]
    fn preset_hosts_are_exact_names_never_wildcards_or_addresses() {
        for preset in NetworkPreset::ALL {
            let hosts = preset.hosts();
            let distinct: BTreeSet<&str> = hosts.iter().copied().collect();
            assert_eq!(distinct.len(), hosts.len(), "{preset} repeats a host");
            assert!(!hosts.is_empty(), "{preset} is empty");
            for host in hosts {
                assert!(!host.contains('*'), "{host}");
                assert!(host.parse::<Ipv4Addr>().is_err(), "{host} is an address");
                assert!(host.parse::<IpAddr>().is_err(), "{host} is an address");
                let target = HostPort::new(host, PRESET_PORT).unwrap();
                assert_eq!(target.host(), *host, "{host} is not lowercase");
                assert_eq!(target.port(), 443);
            }
        }
    }

    #[test]
    fn preset_names_round_trip_and_unknown_names_are_refused() {
        for preset in NetworkPreset::ALL {
            assert_eq!(preset.name().parse::<NetworkPreset>(), Ok(preset));
            let json = serde_json::to_value(preset).unwrap();
            assert_eq!(json, serde_json::Value::String(preset.name().to_owned()));
        }
        for bad in ["", "PIP", "pypi", "docker", "all", "*"] {
            assert_eq!(
                bad.parse::<NetworkPreset>(),
                Err(NetworkPresetError::Unknown(bad.to_owned()))
            );
        }
    }
}
