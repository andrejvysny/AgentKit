//! `write`: atomically replace one file with the bytes of the request's
//! data stream.
//!
//! The parent directories are reached (and made) without following links;
//! the bytes stream into a fresh temp file in the target directory
//! (`O_EXCL | O_NOFOLLOW`, mode 0600, a random part in its name so the
//! workload cannot occupy the names) while they are hashed; only when the
//! stream carried exactly `size` bytes whose SHA-256 is `sha256` does the
//! file get its mode, an `fsync`, an atomic rename over the target and an
//! `fsync` of the directory. Anything else removes the temp file and leaves
//! the target as it was.
//!
//! The reply comes after the stream ends. A malformed request is answered
//! with an error and not recorded. A new operation answers
//! `accepted { state: accepted }` and records its receipt: `succeeded
//! { exit: 0 }`, or `failed` with exit [`NO_SPACE_EXIT`] when the volume
//! is full and exit 1 for any other failure (digest mismatch, a link or
//! file in the way, the target a directory), as the fake guest does. A
//! stream that breaks the framing (wrong length or order) records
//! `failed { exit: 1 }` and answers `size_mismatch`.
//!
//! With `expected_sha256` (protocol 2) the write is a compare-and-swap: just
//! before the rename the current target is hashed without following a
//! link, and a target that is missing, not a regular file or of another
//! digest leaves it as it was, records `failed` with exit [`EXIT_STALE`]
//! and answers `stale` (a replay answers the recorded receipt). The check
//! and the rename are two steps: a change between them is not seen, which
//! is the window the tool's read-then-write already has.

use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentkit_sandbox_proto::guest::{
    EXIT_NO_SPACE, EXIT_STALE, GuestErrorCode, OperationState, Reply, WriteRequest,
};
use agentkit_sandbox_proto::{DataFrame, StreamError, valid_operation_id, valid_sha256};
use agentkit_sys::{create_new_file_at, open_file_at_nofollow, rename_at, sync_dir, unlink_at};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::conn::error_reply;
use crate::fence::{Authorization, Dispatch, Fence, Floor};
use crate::optable::{OpKind, failed};
use crate::paths::{FsError, components, open_root, walk_checked};
use crate::server::Server;

/// Largest file one write takes: the host's copy-in limit.
pub(crate) const WRITE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Exit status of a write that found the volume full (`ENOSPC`).
pub(crate) const NO_SPACE_EXIT: i32 = EXIT_NO_SPACE;
/// Longest wait for the next data frame.
pub(crate) const FRAME_IDLE: Duration = Duration::from_secs(60);
const TEMP_MODE: u32 = 0o600;
const TEMP_ATTEMPTS: u64 = 8;

/// Why a new write did not land.
#[derive(Debug)]
enum Failure {
    /// The stream broke the framing.
    Stream(StreamError),
    /// The bytes do not hash to the request's digest.
    Digest,
    /// A file operation failed.
    Fs(FsError),
    /// The target is not the file the caller read (`expected_sha256`).
    Stale,
    /// Preparation was possible, but a later effect lost its fence.
    Superseded,
}

impl Failure {
    fn task_failed() -> Self {
        Self::Fs(FsError::Io(io::Error::other("write task failed")))
    }
}

/// Handle one `write` request; `frames` carries its data stream.
pub(crate) async fn handle_write(
    server: Arc<Server>,
    id: u64,
    req: WriteRequest,
    mut frames: mpsc::Receiver<DataFrame>,
) {
    if let Err(reply) = validate(&req) {
        drain(&mut frames).await;
        server.out.reply(id, reply).await;
        return;
    }
    let req = Arc::new(req);
    let prepared = {
        let (server, req) = (server.clone(), req.clone());
        tokio::task::spawn_blocking(move || {
            let dispatch = Dispatch {
                op: &req.op,
                args_sha256: &req.args_sha256,
                epoch: req.fence_epoch,
                permit: req.permit,
            };
            server.begin_effect(dispatch, OpKind::Write, |authorization, floor| {
                prepare(
                    server.root(req.root),
                    &req.path,
                    &server,
                    authorization,
                    floor,
                )
            })
        })
        .await
        .unwrap_or_else(|_| Err(error_reply(GuestErrorCode::Internal, "write task failed")))
    };
    let (entry, authorization, target) = match prepared {
        Ok(prepared) => prepared,
        Err(reply) => {
            drain(&mut frames).await;
            server.out.reply(id, reply).await;
            return;
        }
    };
    let outcome = match target {
        Ok(target) => commit(&server, authorization, id, &req, &mut frames, target).await,
        Err(failure) => {
            drain(&mut frames).await;
            Err(failure)
        }
    };
    let reply = match outcome {
        Ok(()) => {
            entry.finish(OperationState::Succeeded { exit: 0 });
            accepted()
        }
        Err(Failure::Stream(error)) => {
            entry.finish(failed(1));
            error_reply(GuestErrorCode::SizeMismatch, error.to_string())
        }
        Err(Failure::Fs(FsError::NoSpace)) => {
            entry.finish(failed(NO_SPACE_EXIT));
            accepted()
        }
        Err(Failure::Stale) => {
            entry.finish(failed(EXIT_STALE));
            error_reply(GuestErrorCode::Stale, "the file changed since it was read")
        }
        Err(Failure::Digest | Failure::Fs(_) | Failure::Superseded) => {
            entry.finish(failed(1));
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

fn validate(req: &WriteRequest) -> Result<(), Reply> {
    let invalid = |message: &str| error_reply(GuestErrorCode::InvalidRequest, message);
    if !valid_operation_id(&req.op) || !valid_sha256(&req.args_sha256) {
        return Err(invalid("operation id or argument hash is malformed"));
    }
    if !valid_sha256(&req.sha256) {
        return Err(invalid("sha256 is not 64 lowercase hex characters"));
    }
    if req
        .expected_sha256
        .as_deref()
        .is_some_and(|expected| !valid_sha256(expected))
    {
        return Err(invalid(
            "expected_sha256 is not 64 lowercase hex characters",
        ));
    }
    if req.size > WRITE_MAX_BYTES {
        return Err(invalid("size is over 256 MiB"));
    }
    if req.mode > 0o777 {
        return Err(invalid("mode is over 0o777"));
    }
    match components(&req.path) {
        Ok(names) if !names.is_empty() => Ok(()),
        Ok(_) => Err(FsError::Invalid.reply()),
        Err(error) => Err(error.reply()),
    }
}

/// Read and drop the rest of a stream, up to its terminator.
pub(crate) async fn drain(frames: &mut mpsc::Receiver<DataFrame>) {
    while let Ok(Some(frame)) = tokio::time::timeout(FRAME_IDLE, frames.recv()).await {
        if frame.bytes.is_empty() {
            return;
        }
    }
}

/// A temp file beside the target.
struct Target {
    dir: File,
    leaf: String,
    temp: String,
    file: Arc<File>,
}

async fn commit(
    server: &Arc<Server>,
    authorization: Authorization,
    id: u64,
    req: &WriteRequest,
    frames: &mut mpsc::Receiver<DataFrame>,
    target: Target,
) -> Result<(), Failure> {
    let received = receive(server, authorization, id, req.size, frames, &target).await;
    let checked = received.and_then(|digest| {
        if digest == req.sha256 {
            Ok(())
        } else {
            Err(Failure::Digest)
        }
    });
    let (server, mode, expected) = (server.clone(), req.mode, req.expected_sha256.clone());
    tokio::task::spawn_blocking(move || match checked {
        Ok(()) => publish(
            target,
            mode,
            expected.as_deref(),
            &server.fence,
            authorization,
        ),
        Err(failure) => {
            discard(&target);
            Err(failure)
        }
    })
    .await
    .unwrap_or_else(|_| Err(Failure::task_failed()))
}

/// Reach the target's directory, making missing parents, and create the
/// temp file in it. Blocking.
fn prepare(
    root: &Path,
    path: &str,
    server: &Server,
    authorization: Authorization,
    floor: &Floor,
) -> Result<Target, Failure> {
    let names = components(path).map_err(Failure::Fs)?;
    let Some((leaf, parents)) = names.split_last() else {
        return Err(Failure::Fs(FsError::Invalid));
    };
    let root = open_root(root).map_err(Failure::Fs)?;
    let dir = walk_checked(root, parents, true, || {
        floor.check(authorization).map_err(FsError::from)
    })
    .map_err(Failure::Fs)?;
    for _ in 0..TEMP_ATTEMPTS {
        // The random part keeps the workload from planting the next names.
        let temp = format!(
            ".sandboxd-{}-{}-{}.tmp",
            std::process::id(),
            server.next_temp(),
            uuid::Uuid::new_v4().simple()
        );
        floor
            .check(authorization)
            .map_err(|_| Failure::Superseded)?;
        match create_new_file_at(&dir, &temp, TEMP_MODE) {
            Ok(file) => {
                let leaf = (*leaf).to_owned();
                return Ok(Target {
                    dir,
                    leaf,
                    temp,
                    file: Arc::new(file),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(Failure::Fs(FsError::from_io(error))),
        }
    }
    Err(Failure::Fs(FsError::Io(io::Error::other(
        "no free temp file name",
    ))))
}

/// Stream the frames into `file`, checking their framing, until the
/// terminator; answers the SHA-256 hex digest of the bytes.
async fn receive(
    server: &Arc<Server>,
    authorization: Authorization,
    id: u64,
    size: u64,
    frames: &mut mpsc::Receiver<DataFrame>,
    target: &Target,
) -> Result<String, Failure> {
    let mut check = StreamCheck::new(id, size);
    let mut hasher = Sha256::new();
    let mut failure = None;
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
                let (writing, file) = (server.clone(), target.file.clone());
                failure = tokio::task::spawn_blocking(move || {
                    writing
                        .fence
                        .effect(authorization, || (&*file).write_all(&frame.bytes))
                        .map_err(|_| Failure::Superseded)?
                        .map_err(|error| Failure::Fs(FsError::from_io(error)))
                })
                .await
                .unwrap_or_else(|_| Err(Failure::task_failed()))
                .err();
            }
            Ok(()) => {}
        }
        if last {
            break;
        }
    }
    match failure {
        Some(failure) => Err(failure),
        None => Ok(hex(&hasher.finalize())),
    }
}

/// Mode, `fsync`, compare of `expected`, fenced rename, `fsync` of directory.
fn publish(
    target: Target,
    mode: u32,
    expected: Option<&str>,
    fence: &Fence,
    authorization: Authorization,
) -> Result<(), Failure> {
    let prepared = fence
        .effect(authorization, || {
            target.file.set_permissions(Permissions::from_mode(mode))
        })
        .map_err(|_| Failure::Superseded)
        .and_then(|result| {
            result
                .and_then(|()| target.file.sync_all())
                .map_err(|error| Failure::Fs(FsError::from_io(error)))
        });
    let compared = prepared.and_then(|()| {
        if expected.is_some_and(|expected| {
            current_digest(&target.dir, &target.leaf).as_deref() != Some(expected)
        }) {
            return Err(Failure::Stale);
        }
        Ok(())
    });
    let renamed = compared.and_then(|()| {
        fence
            .effect(authorization, || {
                rename_at(&target.dir, &target.temp, &target.leaf)
            })
            .map_err(|_| Failure::Superseded)?
            .map_err(|error| Failure::Fs(FsError::from_io(error)))
    });
    if let Err(failure) = renamed {
        discard(&target);
        return Err(failure);
    }
    // The rename happened; a directory that cannot be synced does not
    // undo it.
    let _ = sync_dir(&target.dir);
    Ok(())
}

/// SHA-256 hex of the regular file `leaf` below `dir`, not following a
/// link; `None` when it is missing, not a regular file or unreadable.
fn current_digest(dir: &File, leaf: &str) -> Option<String> {
    let mut file = open_file_at_nofollow(dir, leaf).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).ok()?;
    Some(hex(&hasher.finalize()))
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn discard(target: &Target) {
    let _ = unlink_at(&target.dir, &target.temp);
}

/// The framing rules of a data stream (`agentkit_sandbox_proto::stream`)
/// without buffering the bytes: frames in order, never more than the
/// announced size, exactly that size at the terminator.
pub(crate) struct StreamCheck {
    id: u64,
    expected: u64,
    next_seq: u64,
    pub(crate) received: u64,
}

impl StreamCheck {
    pub(crate) fn new(id: u64, expected: u64) -> Self {
        Self {
            id,
            expected,
            next_seq: 0,
            received: 0,
        }
    }

    pub(crate) fn accept(&mut self, frame: &DataFrame) -> Result<(), StreamError> {
        if frame.id != self.id {
            return Err(StreamError::WrongRequest {
                expected: self.id,
                got: frame.id,
            });
        }
        if frame.seq != self.next_seq {
            return Err(StreamError::OutOfOrder {
                expected: self.next_seq,
                got: frame.seq,
            });
        }
        self.next_seq += 1;
        let len = frame.bytes.len() as u64;
        if frame.bytes.is_empty() && self.received != self.expected {
            return Err(StreamError::TooShort {
                expected: self.expected,
                got: self.received,
            });
        }
        if self.received + len > self.expected {
            return Err(StreamError::TooLong {
                expected: self.expected,
            });
        }
        self.received += len;
        Ok(())
    }
}
