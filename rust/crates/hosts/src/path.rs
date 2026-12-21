//! Paths on a remote host. A [`RemoteRoot`] is an absolute, normalized
//! POSIX folder; a [`RelPath`] is a normalized path below a root. Both are
//! checked lexically here. A symbolic link that leads out of the root is the
//! transport's to refuse ([`crate::HostError::OutsideRoot`]), because only
//! the host can resolve it.
//!
//! The root is a working folder, not a boundary: a command can reach
//! anything the remote account can (ADR 0058 §1).

use std::fmt;

use crate::error::InputError;

/// Longest path the context accepts, in bytes.
pub const PATH_MAX_BYTES: usize = 4096;

fn check_segments(kind: &'static str, segments: &[&str]) -> Result<(), InputError> {
    for segment in segments {
        if segment.is_empty() || *segment == "." || *segment == ".." {
            return Err(InputError::new(
                kind,
                "must not contain empty, `.` or `..` segments",
            ));
        }
        if segment.chars().any(char::is_control) {
            return Err(InputError::new(kind, "must not contain control characters"));
        }
    }
    Ok(())
}

/// An absolute folder on the host, such as `/srv/app`. Never `/` alone:
/// a root that names the whole machine is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteRoot(String);

impl RemoteRoot {
    /// Validates and wraps an absolute path. A trailing `/` is dropped.
    pub fn parse(value: impl Into<String>) -> Result<Self, InputError> {
        let mut value = value.into();
        if value.len() > PATH_MAX_BYTES {
            return Err(InputError::new("remote root", "is too long"));
        }
        if !value.starts_with('/') {
            return Err(InputError::new("remote root", "must be absolute"));
        }
        while value.len() > 1 && value.ends_with('/') {
            value.pop();
        }
        if value == "/" {
            return Err(InputError::new("remote root", "must not be `/`"));
        }
        let segments: Vec<&str> = value[1..].split('/').collect();
        check_segments("remote root", &segments)?;
        Ok(Self(value))
    }

    /// The path text, without a trailing `/`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True when one root contains the other (or they are equal). Writers
    /// on overlapping roots are coordinated as one resource.
    pub fn overlaps(&self, other: &RemoteRoot) -> bool {
        fn contains(outer: &str, inner: &str) -> bool {
            inner == outer
                || (inner.starts_with(outer) && inner.as_bytes().get(outer.len()) == Some(&b'/'))
        }
        contains(&self.0, &other.0) || contains(&other.0, &self.0)
    }

    /// `path` joined below this root.
    pub fn join(&self, path: &RelPath) -> String {
        if path.is_root() {
            self.0.clone()
        } else {
            format!("{}/{}", self.0, path.as_str())
        }
    }
}

impl fmt::Display for RemoteRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A normalized path below a root, such as `src/main.rs`. The empty path
/// names the root itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelPath(String);

impl RelPath {
    /// The root itself.
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Validates and wraps a relative path. Leading `./` and a trailing `/`
    /// are refused rather than repaired, so one path has one spelling.
    pub fn parse(value: impl Into<String>) -> Result<Self, InputError> {
        let value = value.into();
        if value.is_empty() {
            return Ok(Self::root());
        }
        if value.len() > PATH_MAX_BYTES {
            return Err(InputError::new("path", "is too long"));
        }
        if value.starts_with('/') {
            return Err(InputError::new("path", "must be relative to the root"));
        }
        let segments: Vec<&str> = value.split('/').collect();
        check_segments("path", &segments)?;
        Ok(Self(value))
    }

    /// The path text; empty for the root.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for the root itself.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// `name` below this path. `name` must be one valid segment.
    pub fn child(&self, name: &str) -> Result<Self, InputError> {
        if name.contains('/') {
            return Err(InputError::new("path", "a child name must be one segment"));
        }
        if self.is_root() {
            Self::parse(name)
        } else {
            Self::parse(format!("{}/{name}", self.0))
        }
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_root() {
            f.write_str(".")
        } else {
            f.write_str(&self.0)
        }
    }
}
