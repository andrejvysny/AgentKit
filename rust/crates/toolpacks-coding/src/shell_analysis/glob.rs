//! Globs in path words. Only two segment forms are accepted, so expansion
//! is simple enough to redo here: every file the shell would match is
//! checked like a literal path (inside the root after symlinks, not
//! sensitive).

use std::path::{Path, PathBuf};

use super::Jail;

const MAX_MATCHES: usize = 1000;

/// A segment with glob characters must be `*` (not the last segment, so a
/// glob never lists a directory's files by name) or `*.ext` with a short
/// alphanumeric extension that is not a sensitive one.
pub(super) fn segment_form_ok(segment: &str, last: bool) -> bool {
    if segment == "*" {
        return !last;
    }
    let Some(ext) = segment.strip_prefix("*.") else {
        return false;
    };
    (1..=10).contains(&ext.len())
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
        && !crate::paths::is_sensitive_segment(&format!("x.{ext}"))
}

fn refuse(shown: &str) -> String {
    format!("glob_expansion: {shown}")
}

impl Jail {
    /// Expands `segments` below `dir` and confines every match. Without an
    /// existing root only the lexical rules of `segment_form_ok` apply.
    pub(super) fn expand_glob(
        &self,
        dir: &Path,
        segments: &[&str],
        shown: &str,
    ) -> Result<(), String> {
        if self.canonical_root.is_none() {
            return Ok(());
        }
        let mut level = vec![dir.to_path_buf()];
        for segment in segments.iter().filter(|s| !s.is_empty() && **s != ".") {
            let mut next = Vec::new();
            for base in &level {
                if segment.contains('*') {
                    list_matches(base, segment, &mut next, shown)?;
                } else {
                    let path = base.join(segment);
                    if std::fs::symlink_metadata(&path).is_ok() {
                        next.push(path);
                    }
                }
            }
            if next.len() > MAX_MATCHES {
                return Err(refuse(shown));
            }
            level = next;
        }
        for path in level {
            self.check_inside(&path, shown)?;
        }
        Ok(())
    }
}

/// Entries of `base` that `segment` (`*` or `*.ext`) matches; hidden names
/// never match, as in bash without `dotglob`.
fn list_matches(
    base: &Path,
    segment: &str,
    out: &mut Vec<PathBuf>,
    shown: &str,
) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Ok(());
    };
    let suffix = segment.strip_prefix('*').filter(|s| !s.is_empty());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(refuse(shown));
        };
        if name.starts_with('.') || suffix.is_some_and(|s| !name.ends_with(s)) {
            continue;
        }
        out.push(base.join(name));
        if out.len() > MAX_MATCHES {
            return Err(refuse(shown));
        }
    }
    Ok(())
}
