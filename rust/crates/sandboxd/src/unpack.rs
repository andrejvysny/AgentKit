//! `unpack`: create one directory from the tar stream of the request's
//! data frames (ADR 0055 §4, "Transport: the new guest request `Unpack`").
//!
//! - The stream is read through [`agentkit_sandbox_proto::tar::TarReader`],
//!   which refuses, per entry, a path that is absolute, has `..` or is not
//!   a plain relative path, a hard link, a device, FIFO or socket, a
//!   symlink whose target leaves the tree, a path seen twice, an entry
//!   below a file or a link, more than 50,000 paths (implied parent
//!   directories included), a file over
//!   256 MiB and more than 1 GiB of content. It is never buffered whole.
//! - Entries are written into a fresh staging directory beside the target
//!   (`.sandboxd-unpack-<random>`, mode 0700 until it is published as
//!   0755): parents are reached and
//!   made one component at a time without following links, files are
//!   created exclusively, links are written as links and never followed.
//!   Modes are 0644 or 0755 for files and 0755 for directories.
//! - At the terminator the stream must have had exactly `size` bytes whose
//!   SHA-256 is `sha256` and the archive must have ended; the target must
//!   still be absent. Then the staging directory is renamed to the target
//!   in one step. Anything else removes the staging directory and leaves
//!   the target as it was. An empty directory created at the target
//!   between the check and the rename is replaced by the rename (nothing
//!   is lost); anything else there makes the rename fail.
//!
//! Receipts, as for `write`: `succeeded { exit: 0 }`; `failed` with
//! [`EXIT_UNPACK_TOO_LARGE`] when a limit was crossed,
//! [`EXIT_UNPACK_REFUSED`] for any other archive refusal,
//! [`EXIT_NO_SPACE`] when the volume is full, and 1 for anything else (a
//! digest mismatch, the target in the way). A stream that breaks the
//! framing records `failed { exit: 1 }` and answers `size_mismatch`.

use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use agentkit_sandbox_proto::guest::{
    EXIT_NO_SPACE, EXIT_UNPACK_REFUSED, EXIT_UNPACK_TOO_LARGE, GuestErrorCode, OperationState,
    Reply, UNPACK_STREAM_MAX_BYTES, UnpackRequest,
};
use agentkit_sandbox_proto::tar::{
    TarEntry, TarEntryKind, TarError, TarFailure, TarReader, TarVisitor,
};
use agentkit_sandbox_proto::{DataFrame, StreamError, valid_operation_id, valid_sha256};
use agentkit_sys::{
    EntryType, create_dir_at, create_new_file_at, open_dir_at_nofollow, read_dir_names,
    remove_dir_at, rename_at, stat_at_nofollow, symlink_at, sync_dir, unlink_at,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::conn::error_reply;
use crate::fence::{Authorization, Dispatch, Floor};
use crate::optable::{OpKind, failed};
use crate::paths::{FsError, components, open_root, walk};
use crate::server::Server;
use crate::write::{FRAME_IDLE, StreamCheck, drain, hex};

const STAGING_MODE: u32 = 0o700;
const DIR_MODE: u32 = 0o755;
const FILE_MODE: u32 = 0o644;
const EXEC_MODE: u32 = 0o755;
/// Names read per directory while removing a staging tree.
const REMOVE_BATCH: usize = 4096;

/// Why a new unpack did not land.
#[derive(Debug)]
enum Failure {
    /// The stream broke the framing.
    Stream(StreamError),
    /// The archive broke a rule.
    Archive(TarError),
    /// The bytes do not hash to the request's digest.
    Digest,
    /// The target exists.
    Exists,
    /// A file operation failed.
    Fs(FsError),
    /// The dispatch was fenced before a filesystem effect.
    Superseded,
}

impl Failure {
    fn exit(&self) -> i32 {
        match self {
            Self::Archive(error) if error.is_too_large() => EXIT_UNPACK_TOO_LARGE,
            Self::Archive(_) => EXIT_UNPACK_REFUSED,
            Self::Fs(FsError::NoSpace) => EXIT_NO_SPACE,
            Self::Stream(_) | Self::Digest | Self::Exists | Self::Fs(_) | Self::Superseded => 1,
        }
    }
}

/// Handle one `unpack` request; `frames` carries its tar stream.
pub(crate) async fn handle_unpack(
    server: Arc<Server>,
    id: u64,
    req: UnpackRequest,
    mut frames: mpsc::Receiver<DataFrame>,
) {
    if let Err(reply) = validate(&req) {
        drain(&mut frames).await;
        server.out.reply(id, reply).await;
        return;
    }
    let prepared = {
        let (shared, request) = (server.clone(), req.clone());
        tokio::task::spawn_blocking(move || {
            let dispatch = Dispatch {
                op: &request.op,
                args_sha256: &request.args_sha256,
                epoch: request.fence_epoch,
                permit: request.permit,
            };
            shared.begin_effect(dispatch, OpKind::Write, |authorization, floor| {
                prepare(
                    shared.root(request.root),
                    &request.path,
                    authorization,
                    floor,
                )
            })
        })
        .await
        .unwrap_or_else(|_| Err(error_reply(GuestErrorCode::Internal, "unpack task failed")))
    };
    let (entry, authorization, prepared) = match prepared {
        Ok(prepared) => prepared,
        Err(reply) => {
            drain(&mut frames).await;
            server.out.reply(id, reply).await;
            return;
        }
    };
    let reply = match commit(&server, authorization, id, &req, &mut frames, prepared).await {
        Ok(()) => {
            entry.finish(OperationState::Succeeded { exit: 0 });
            accepted()
        }
        Err(Failure::Stream(error)) => {
            entry.finish(failed(1));
            error_reply(GuestErrorCode::SizeMismatch, error.to_string())
        }
        Err(failure) => {
            entry.finish(failed(failure.exit()));
            accepted()
        }
    };
    server.out.reply(id, reply).await;
}

fn accepted() -> Reply {
    Reply::Accepted {
        state: OperationState::Accepted,
        existing: false,
    }
}

fn validate(req: &UnpackRequest) -> Result<(), Reply> {
    let invalid = |message: &str| error_reply(GuestErrorCode::InvalidRequest, message);
    if !valid_operation_id(&req.op) || !valid_sha256(&req.args_sha256) {
        return Err(invalid("operation id or argument hash is malformed"));
    }
    if !valid_sha256(&req.sha256) {
        return Err(invalid("sha256 is not 64 lowercase hex characters"));
    }
    if req.size > UNPACK_STREAM_MAX_BYTES {
        return Err(invalid("size is over the unpack limit"));
    }
    match components(&req.path) {
        Ok(names) if !names.is_empty() => Ok(()),
        Ok(_) => Err(FsError::Invalid.reply()),
        Err(error) => Err(error.reply()),
    }
}

/// The staging directory beside the target.
struct Staging {
    parent: File,
    /// The staging directory itself, for its final mode.
    dir: File,
    name: String,
    leaf: String,
}

async fn commit(
    server: &Arc<Server>,
    authorization: Authorization,
    id: u64,
    req: &UnpackRequest,
    frames: &mut mpsc::Receiver<DataFrame>,
    prepared: Result<(Staging, Writer), FsError>,
) -> Result<(), Failure> {
    let (staging, writer) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            drain(frames).await;
            return Err(Failure::Fs(error));
        }
    };
    let received = receive(server, authorization, id, req.size, frames, writer).await;
    let sha256 = req.sha256.clone();
    let shared = server.clone();
    tokio::task::spawn_blocking(move || {
        let result = received.and_then(|digest| {
            if digest != sha256 {
                return Err(Failure::Digest);
            }
            shared
                .fence
                .effect_in_epoch(authorization, || publish(&staging))
                .map_err(|_| Failure::Superseded)?
        });
        if result.is_err() {
            let _ = remove_tree(&staging.parent, &staging.name);
        }
        result
    })
    .await
    .unwrap_or_else(|_| {
        Err(Failure::Fs(FsError::Io(io::Error::other(
            "unpack task failed",
        ))))
    })
}

/// Reach the target's parent (making missing parents), check the target
/// is absent and create the staging directory. Blocking.
fn prepare(
    root: &Path,
    path: &str,
    authorization: Authorization,
    floor: &Floor,
) -> Result<(Staging, Writer), FsError> {
    floor.check(authorization).map_err(FsError::from)?;
    let names = components(path)?;
    let Some((leaf, parents)) = names.split_last() else {
        return Err(FsError::Invalid);
    };
    let parent = walk(open_root(root)?, parents, true)?;
    absent(&parent, leaf)?;
    // The random part keeps the workload from planting the name.
    let name = format!(".sandboxd-unpack-{}", uuid::Uuid::new_v4().simple());
    create_dir_at(&parent, &name, STAGING_MODE).map_err(FsError::from_io)?;
    let dir = open_dir_at_nofollow(&parent, &name).map_err(FsError::from_io)?;
    let staging = Staging {
        parent,
        dir: dir.try_clone().map_err(FsError::Io)?,
        name,
        leaf: (*leaf).to_owned(),
    };
    Ok((staging, Writer::new(dir)))
}

/// `leaf` below `dir` does not exist.
fn absent(dir: &File, leaf: &str) -> Result<(), FsError> {
    match stat_at_nofollow(dir, leaf) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(FsError::from_io(error)),
        Ok(_) => Err(FsError::Io(io::Error::from(io::ErrorKind::AlreadyExists))),
    }
}

/// Stream the frames through the tar reader into the staging directory,
/// checking their framing, until the terminator; answers the SHA-256 hex
/// digest of the stream.
async fn receive(
    server: &Arc<Server>,
    authorization: Authorization,
    id: u64,
    size: u64,
    frames: &mut mpsc::Receiver<DataFrame>,
    writer: Writer,
) -> Result<String, Failure> {
    let mut check = StreamCheck::new(id, size);
    let mut hasher = Sha256::new();
    let mut failure: Option<Failure> = None;
    let mut state = Some((TarReader::new(), writer));
    loop {
        let Ok(Some(frame)) = tokio::time::timeout(FRAME_IDLE, frames.recv()).await else {
            let got = check.received;
            return Err(failure.unwrap_or(Failure::Stream(StreamError::TooShort {
                expected: size,
                got,
            })));
        };
        let last = frame.bytes.is_empty();
        match check.accept(&frame) {
            Err(error) => {
                failure.get_or_insert(Failure::Stream(error));
            }
            Ok(()) if failure.is_none() && !last => {
                hasher.update(&frame.bytes);
                if let Some((mut reader, mut writer)) = state.take() {
                    let bytes = frame.bytes;
                    let shared = server.clone();
                    let pushed = tokio::task::spawn_blocking(move || {
                        let result = shared
                            .fence
                            .effect_in_epoch(authorization, || reader.push(&bytes, &mut writer));
                        let result = result
                            .map_err(|_| Failure::Superseded)
                            .and_then(|result| result.map_err(from_tar));
                        (reader, writer, result)
                    })
                    .await;
                    match pushed {
                        Ok((reader, writer, result)) => {
                            if let Err(error) = result {
                                failure = Some(error);
                            }
                            state = Some((reader, writer));
                        }
                        Err(_) => {
                            failure = Some(Failure::Fs(FsError::Io(io::Error::other(
                                "unpack task failed",
                            ))));
                        }
                    }
                }
            }
            Ok(()) => {}
        }
        if last {
            break;
        }
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    let Some((reader, _writer)) = state else {
        return Err(Failure::Fs(FsError::Io(io::Error::other(
            "unpack task failed",
        ))));
    };
    reader.finish().map_err(Failure::Archive)?;
    Ok(hex(&hasher.finalize()))
}

fn from_tar(error: TarFailure<FsError>) -> Failure {
    match error {
        TarFailure::Archive(error) => Failure::Archive(error),
        TarFailure::Visitor(error) => Failure::Fs(error),
    }
}

/// Check the target is still absent, give the staging directory the
/// ordinary directory mode (it was private while it filled), then rename
/// it to the target. Blocking.
fn publish(staging: &Staging) -> Result<(), Failure> {
    match absent(&staging.parent, &staging.leaf) {
        Ok(()) => {}
        Err(FsError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(Failure::Exists);
        }
        Err(error) => return Err(Failure::Fs(error)),
    }
    staging
        .dir
        .set_permissions(Permissions::from_mode(DIR_MODE))
        .map_err(|error| Failure::Fs(FsError::from_io(error)))?;
    rename_at(&staging.parent, &staging.name, &staging.leaf)
        .map_err(|error| Failure::Fs(FsError::from_io(error)))?;
    let _ = sync_dir(&staging.parent);
    Ok(())
}

/// Remove `name` below `dir` and everything below it, never following a
/// link: a directory is opened with no-follow and emptied by descriptor.
/// Blocking.
fn remove_tree(dir: &File, name: &str) -> io::Result<()> {
    if stat_at_nofollow(dir, name)?.kind != EntryType::Directory {
        return unlink_at(dir, name);
    }
    let sub = open_dir_at_nofollow(dir, name)?;
    loop {
        let listed = read_dir_names(&sub, REMOVE_BATCH)?;
        if listed.names.is_empty() {
            break;
        }
        for child in &listed.names {
            let Some(child) = child.to_str() else {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            };
            remove_tree(&sub, child)?;
        }
        if !listed.truncated {
            break;
        }
    }
    remove_dir_at(dir, name)
}

/// Writes the archive's entries below the staging directory.
struct Writer {
    staging: File,
    /// The file being written.
    current: Option<File>,
}

impl Writer {
    fn new(staging: File) -> Self {
        Self {
            staging,
            current: None,
        }
    }

    /// The directory `parents` names below the staging directory, made
    /// as needed, without following links.
    fn parent(&self, parents: &[&str]) -> Result<File, FsError> {
        let staging = self.staging.try_clone().map_err(FsError::Io)?;
        walk(staging, parents, true)
    }
}

impl TarVisitor for Writer {
    type Error = FsError;

    fn entry(&mut self, entry: &TarEntry) -> Result<(), FsError> {
        self.current = None;
        let names = components(&entry.path)?;
        let Some((leaf, parents)) = names.split_last() else {
            return Err(FsError::Invalid);
        };
        let dir = self.parent(parents)?;
        match &entry.kind {
            TarEntryKind::Directory => match create_dir_at(&dir, leaf, DIR_MODE) {
                Ok(()) => Ok(()),
                // Made already as the parent of an earlier entry.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    match stat_at_nofollow(&dir, leaf).map_err(FsError::from_io)?.kind {
                        EntryType::Directory => Ok(()),
                        _ => Err(FsError::from_io(error)),
                    }
                }
                Err(error) => Err(FsError::from_io(error)),
            },
            TarEntryKind::Symlink { target } => {
                symlink_at(target, &dir, leaf).map_err(FsError::from_io)
            }
            TarEntryKind::File { executable, .. } => {
                let mode = if *executable { EXEC_MODE } else { FILE_MODE };
                let file = create_new_file_at(&dir, leaf, FILE_MODE).map_err(FsError::from_io)?;
                // Set after the create so the umask does not narrow it.
                file.set_permissions(Permissions::from_mode(mode))
                    .map_err(FsError::from_io)?;
                self.current = Some(file);
                Ok(())
            }
        }
    }

    fn data(&mut self, bytes: &[u8]) -> Result<(), FsError> {
        match self.current.as_mut() {
            Some(file) => file.write_all(bytes).map_err(FsError::from_io),
            None => Err(FsError::Invalid),
        }
    }

    fn end_file(&mut self) -> Result<(), FsError> {
        self.current = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
