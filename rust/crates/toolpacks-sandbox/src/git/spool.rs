//! The copy-in tar stream, written once to a host spool file and hashed on
//! the way (ADR 0055 §4, "Transport"). The format is the subset of
//! `agentkit_sandbox_proto::tar`: ustar headers, regular files and links,
//! pax `path` / `linkpath` records for long values.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentkit_sandbox_proto::tar::{BLOCK_BYTES, TarBuilder};
use agentkit_workspaces::{ArchiveBytes, ArchiveSource, Sha256};
use sha2::Digest;

use super::error::GitFlowError;

const SPOOL_MAX_BYTES: u64 = 1024 * 1024 * 1024 + 128 * 1024 * 1024;

/// A spool file below the scratch root, removed when the last handle to it
/// is dropped.
#[derive(Debug)]
pub(crate) struct Spool {
    path: PathBuf,
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl ArchiveBytes for Spool {
    fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        Ok(Box::new(File::open(&self.path)?))
    }
}

/// Writes entries, counting bytes and hashing them.
pub(crate) struct SpoolWriter {
    spool: Spool,
    out: BufWriter<File>,
    hash: sha2::Sha256,
    size: u64,
}

fn io(error: std::io::Error) -> GitFlowError {
    GitFlowError::GitFailed {
        command: "copy-in spool",
        detail: error.to_string(),
    }
}

impl SpoolWriter {
    /// A new, exclusively created spool file below `root`.
    pub(crate) fn create(root: &Path, segment: &str) -> Result<Self, GitFlowError> {
        let mut last = None;
        for attempt in 0..64u32 {
            let path = root.join(format!("clone-{segment}-{attempt}.tar"));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        spool: Spool { path },
                        out: BufWriter::new(file),
                        hash: sha2::Sha256::new(),
                        size: 0,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    last = Some(error);
                }
                Err(error) => return Err(io(error)),
            }
        }
        Err(io(
            last.unwrap_or_else(|| std::io::Error::other("no spool name"))
        ))
    }

    fn put(&mut self, bytes: &[u8]) -> Result<(), GitFlowError> {
        if self.size.saturating_add(bytes.len() as u64) > SPOOL_MAX_BYTES {
            return Err(GitFlowError::GitFailed {
                command: "copy-in spool",
                detail: "archive exceeds the 1.125 GiB spool limit".to_owned(),
            });
        }
        self.out.write_all(bytes).map_err(io)?;
        self.hash.update(bytes);
        self.size += bytes.len() as u64;
        Ok(())
    }

    fn pad(&mut self, len: u64) -> Result<(), GitFlowError> {
        let rest = (BLOCK_BYTES as u64 - len % BLOCK_BYTES as u64) % BLOCK_BYTES as u64;
        self.put(&vec![0u8; rest as usize])
    }

    /// A regular file, mode 0755 when `executable`, else 0644.
    pub(crate) fn file(
        &mut self,
        path: &str,
        executable: bool,
        bytes: &[u8],
    ) -> Result<(), GitFlowError> {
        let mode = if executable { 0o755 } else { 0o644 };
        self.entry(b'0', path, "", mode, bytes)
    }

    /// A symbolic link to `target`.
    pub(crate) fn symlink(&mut self, path: &str, target: &str) -> Result<(), GitFlowError> {
        self.entry(b'2', path, target, 0o777, &[])
    }

    fn entry(
        &mut self,
        typeflag: u8,
        path: &str,
        link: &str,
        mode: u32,
        bytes: &[u8],
    ) -> Result<(), GitFlowError> {
        let mut pax = String::new();
        let (name, prefix) = match split_path(path) {
            Some(split) => split,
            None => {
                pax.push_str(&record("path", path));
                (String::new(), String::new())
            }
        };
        let link = if link.len() > 100 {
            pax.push_str(&record("linkpath", link));
            ""
        } else {
            link
        };
        if !pax.is_empty() {
            let header = TarBuilder::header(b'x', "pax", "", "", 0o644, pax.len() as u64);
            self.put(&header)?;
            self.put(pax.as_bytes())?;
            self.pad(pax.len() as u64)?;
        }
        let header = TarBuilder::header(typeflag, &name, &prefix, link, mode, bytes.len() as u64);
        self.put(&header)?;
        self.put(bytes)?;
        self.pad(bytes.len() as u64)
    }

    /// The end-of-archive marker; the stream as an unpack source with its
    /// digest and size.
    pub(crate) fn finish(mut self) -> Result<(ArchiveSource, Sha256, u64), GitFlowError> {
        self.put(&[0u8; 2 * BLOCK_BYTES])?;
        self.out.flush().map_err(io)?;
        let digest = format!("{:x}", self.hash.finalize());
        let sha256 = Sha256::parse(&digest).map_err(|error| GitFlowError::GitFailed {
            command: "copy-in spool",
            detail: error.to_string(),
        })?;
        Ok((ArchiveSource::new(Arc::new(self.spool)), sha256, self.size))
    }
}

/// `"<len> <key>=<value>\n"`, where `len` counts the whole record.
fn record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    while len.to_string().len() + body.len() > len {
        len += 1;
    }
    format!("{len}{body}")
}

/// `(name, prefix)` when `path` fits a plain ustar header.
fn split_path(path: &str) -> Option<(String, String)> {
    if path.len() <= 100 {
        return Some((path.to_owned(), String::new()));
    }
    let bytes = path.as_bytes();
    (0..bytes.len())
        .filter(|at| bytes[*at] == b'/')
        .find(|at| *at <= 155 && bytes.len() - at - 1 <= 100 && bytes.len() - at > 1)
        .map(|at| (path[at + 1..].to_owned(), path[..at].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit_sandbox_proto::tar::{TarEntry, TarEntryKind, TarReader, TarVisitor};

    #[derive(Default)]
    struct Collect(Vec<(String, Vec<u8>)>);

    impl TarVisitor for Collect {
        type Error = String;
        fn entry(&mut self, entry: &TarEntry) -> Result<(), String> {
            let path = match &entry.kind {
                TarEntryKind::Symlink { target } => format!("{} -> {target}", entry.path),
                _ => entry.path.clone(),
            };
            self.0.push((path, Vec::new()));
            Ok(())
        }
        fn data(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.last_mut().unwrap().1.extend_from_slice(bytes);
            Ok(())
        }
        fn end_file(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_pax_record_counts_its_own_length() {
        for value in ["a", &"x".repeat(5), &"y".repeat(94), &"z".repeat(995)] {
            let rec = record("path", value);
            let (len, _) = rec.split_once(' ').unwrap();
            assert_eq!(len.parse::<usize>().unwrap(), rec.len(), "{rec:?}");
        }
    }

    #[test]
    fn the_spool_is_a_stream_the_guest_reader_accepts() {
        let root = std::env::temp_dir();
        let mut writer = SpoolWriter::create(&root, &format!("t{}", std::process::id())).unwrap();
        let long = format!("{}/{}/f.txt", "d".repeat(200), "e".repeat(200));
        let mid = format!("{}/{}", "m".repeat(120), "n".repeat(90));
        writer.file("a.txt", false, b"hello\n").unwrap();
        writer.file("bin/run", true, b"#!/bin/sh\n").unwrap();
        writer.file(&long, false, b"x").unwrap();
        writer.file(&mid, false, b"y").unwrap();
        writer.symlink("bin/link", "run").unwrap();
        let (source, sha, size) = writer.finish().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut source.open().unwrap(), &mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, size);
        assert_eq!(Sha256::of(&bytes), sha);
        let mut reader = TarReader::new();
        let mut seen = Collect::default();
        if let Err(error) = reader.push(&bytes, &mut seen) {
            panic!("{error:?}");
        }
        reader.finish().unwrap();
        let paths: Vec<&str> = seen.0.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "a.txt",
                "bin/run",
                long.as_str(),
                mid.as_str(),
                "bin/link -> run"
            ]
        );
        assert_eq!(seen.0[0].1, b"hello\n");
    }
}
