//! `unpack` in the fake guest: the archive is read with the guest's own
//! tar rules (`agentkit_sandbox_proto::tar`), so the same archives are
//! refused with the same receipts. The fake's volume holds files only:
//! directories are implied by the files below them (an empty one is not
//! kept) and a symbolic link cannot be stored, so an archive with a link
//! fails with exit 1 here, where a real guest writes it as a link.

use std::io::Read;

use agentkit_sandbox_proto::tar::{TarEntry, TarEntryKind, TarFailure, TarReader, TarVisitor};
use agentkit_workspaces::{
    ArchiveSource, EXIT_UNPACK_REFUSED, EXIT_UNPACK_TOO_LARGE, FileMode, OperationState, PathRoot,
    RelPath, Sha256,
};

use super::guest::{Env, failed};
use super::program::DISK_FULL_EXIT;
use super::volume::{File, WriteRefusal};

/// The files of an archive, in order.
#[derive(Default)]
struct Collected {
    files: Vec<(String, FileMode, Vec<u8>)>,
}

/// The fake cannot store a link.
struct LinkRefused;

impl TarVisitor for Collected {
    type Error = LinkRefused;

    fn entry(&mut self, entry: &TarEntry) -> Result<(), LinkRefused> {
        match &entry.kind {
            TarEntryKind::File { executable, .. } => {
                let mode = if *executable {
                    FileMode::EXECUTABLE
                } else {
                    FileMode::REGULAR
                };
                self.files.push((entry.path.clone(), mode, Vec::new()));
                Ok(())
            }
            TarEntryKind::Directory => Ok(()),
            TarEntryKind::Symlink { .. } => Err(LinkRefused),
        }
    }

    fn data(&mut self, bytes: &[u8]) -> Result<(), LinkRefused> {
        if let Some((_, _, content)) = self.files.last_mut() {
            content.extend_from_slice(bytes);
        }
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), LinkRefused> {
        Ok(())
    }
}

/// Read, check and apply one unpack; answers its receipt.
pub(super) fn apply(
    env: &mut Env<'_>,
    root: PathRoot,
    path: &RelPath,
    sha256: &Sha256,
    size: u64,
    source: &ArchiveSource,
) -> OperationState {
    let mut bytes = Vec::new();
    let read = source
        .open()
        .and_then(|reader| reader.take(size.saturating_add(1)).read_to_end(&mut bytes));
    if read.is_err() || bytes.len() as u64 != size || Sha256::of(&bytes) != *sha256 {
        return failed(1);
    }
    let mut reader = TarReader::new();
    let mut collected = Collected::default();
    let parsed = reader
        .push(&bytes, &mut collected)
        .and_then(|()| reader.finish().map(|_| ()).map_err(TarFailure::Archive));
    match parsed {
        Ok(()) => {}
        Err(TarFailure::Archive(error)) if error.is_too_large() => {
            return failed(EXIT_UNPACK_TOO_LARGE);
        }
        Err(TarFailure::Archive(_)) => return failed(EXIT_UNPACK_REFUSED),
        Err(TarFailure::Visitor(LinkRefused)) => return failed(1),
    }
    if env.disk_full {
        return failed(DISK_FULL_EXIT);
    }
    let now = env.now;
    let (tree, quota) = env.tree(root);
    if tree.exists(path) || path.is_root() {
        return failed(1);
    }
    let mut staged = tree.clone();
    for (entry, mode, content) in collected.files {
        let Some(target) = RelPath::parse(&entry)
            .ok()
            .and_then(|rel| path.join(&rel).ok())
        else {
            return failed(EXIT_UNPACK_REFUSED);
        };
        let file = File {
            bytes: content,
            mtime_ms: now,
            mode,
        };
        match staged.write(&target, file, quota) {
            Ok(()) => {}
            Err(WriteRefusal::NotAFile) => return failed(1),
            Err(WriteRefusal::Quota) => return failed(DISK_FULL_EXIT),
        }
    }
    *tree = staged;
    OperationState::Succeeded { exit: 0 }
}
