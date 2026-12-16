//! Rules across sections and against the export base: no path twice or
//! folded onto another, none a directory prefix of another, none below a
//! base symlink or at or below a base gitlink, and no added path folded
//! onto a different base path.

use std::collections::{HashMap, HashSet};

use crate::git::fold_path;

use super::{PatchBase, PatchChange, PatchFile, PatchRefusalReason, Refuse, refusal};

/// The proper ancestors of `path`: `a`, `a/b` for `a/b/c`.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(at, _)| &path[..at])
}

pub(super) fn across(files: &[PatchFile], base: &PatchBase) -> Result<(), Refuse> {
    for file in files {
        below_base_links(&file.path, base)?;
    }
    let paths: HashSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
    let mut folded: HashMap<String, &str> = HashMap::new();
    let collision =
        |path: &str, detail: &str| refusal(PatchRefusalReason::PathCollision, path, detail);
    for file in files {
        let path = file.path.as_str();
        let key = fold_path(path);
        if let Some(earlier) = folded.insert(key.clone(), path) {
            let detail = if earlier == path {
                "the path appears twice"
            } else {
                "two paths are one file on a case- or normalization-insensitive checkout"
            };
            return Err(collision(path, detail));
        }
        if ancestors(path).any(|ancestor| paths.contains(ancestor)) {
            return Err(collision(path, "one path is a directory prefix of another"));
        }
        if file.change == PatchChange::Added
            && base
                .folded
                .get(&key)
                .is_some_and(|raw| raw.iter().any(|other| other != path))
        {
            return Err(collision(
                path,
                "an added path and a base path are one file on a case- or normalization-insensitive checkout",
            ));
        }
    }
    Ok(())
}

fn below_base_links(path: &str, base: &PatchBase) -> Result<(), Refuse> {
    if base.gitlinks.contains(path) || ancestors(path).any(|a| base.gitlinks.contains(a)) {
        return Err(refusal(
            PatchRefusalReason::Gitlink,
            path,
            "the path is at or below a submodule of the base",
        ));
    }
    if base.symlinks.contains(path) || ancestors(path).any(|a| base.symlinks.contains(a)) {
        return Err(refusal(
            PatchRefusalReason::Symlink,
            path,
            "the path is or lies below a symlink of the base",
        ));
    }
    Ok(())
}
