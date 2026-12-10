//! An in-memory writer of the [`crate::tar`] subset, for tests and small
//! archives. A host producing a large archive streams the same format; it
//! may use [`TarBuilder::header`] for one entry at a time.

use super::{BLOCK_BYTES, header_checksum, padding};

/// Builds an archive in memory. Nothing is checked here: tests use it to
/// write archives the reader must refuse.
#[derive(Debug, Default, Clone)]
pub struct TarBuilder {
    out: Vec<u8>,
}

impl TarBuilder {
    /// An empty archive.
    pub fn new() -> Self {
        Self::default()
    }

    /// A regular file, mode `0755` when `executable`, else `0644`.
    pub fn file(mut self, path: &str, executable: bool, bytes: &[u8]) -> Self {
        let mode = if executable { 0o755 } else { 0o644 };
        self.entry(b'0', path, "", mode, bytes);
        self
    }

    /// A directory.
    pub fn dir(mut self, path: &str) -> Self {
        self.entry(b'5', path, "", 0o755, &[]);
        self
    }

    /// A symbolic link to `target`.
    pub fn symlink(mut self, path: &str, target: &str) -> Self {
        self.entry(b'2', path, target, 0o777, &[]);
        self
    }

    /// Any entry type, verbatim (a device, a hard link, ...).
    pub fn raw(mut self, typeflag: u8, path: &str, link: &str, mode: u32, bytes: &[u8]) -> Self {
        self.entry(typeflag, path, link, mode, bytes);
        self
    }

    /// Raw bytes appended as they are.
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self.out.extend_from_slice(bytes);
        self
    }

    /// The archive with its end-of-archive marker.
    pub fn finish(mut self) -> Vec<u8> {
        self.out.extend_from_slice(&[0; 2 * BLOCK_BYTES]);
        self.out
    }

    /// The archive without the end-of-archive marker (a truncated stream).
    pub fn unfinished(self) -> Vec<u8> {
        self.out
    }

    fn entry(&mut self, typeflag: u8, path: &str, link: &str, mode: u32, bytes: &[u8]) {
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
            let pax = pax.into_bytes();
            self.out
                .extend_from_slice(&Self::header(b'x', "pax", "", "", 0o644, pax.len() as u64));
            self.data(&pax);
        }
        self.out.extend_from_slice(&Self::header(
            typeflag,
            &name,
            &prefix,
            link,
            mode,
            bytes.len() as u64,
        ));
        self.data(bytes);
    }

    fn data(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
        let pad = padding(bytes.len() as u64);
        self.out.extend(std::iter::repeat_n(0, pad));
    }

    /// One POSIX ustar header block. `name` must fit 100 bytes, `prefix`
    /// 155 and `link` 100; longer values are cut.
    pub fn header(
        typeflag: u8,
        name: &str,
        prefix: &str,
        link: &str,
        mode: u32,
        size: u64,
    ) -> [u8; BLOCK_BYTES] {
        let mut block = [0u8; BLOCK_BYTES];
        put(&mut block[0..100], name.as_bytes());
        put(&mut block[100..108], format!("{mode:07o}").as_bytes());
        put(&mut block[108..116], b"0001750");
        put(&mut block[116..124], b"0001750");
        put(&mut block[124..136], format!("{size:011o}").as_bytes());
        put(&mut block[136..148], b"00000000000");
        block[156] = typeflag;
        put(&mut block[157..257], link.as_bytes());
        put(&mut block[257..263], b"ustar\0");
        put(&mut block[263..265], b"00");
        put(&mut block[345..500], prefix.as_bytes());
        let sum = header_checksum(&block);
        put(&mut block[148..156], format!("{sum:06o}\0 ").as_bytes());
        block
    }
}

fn put(field: &mut [u8], value: &[u8]) {
    let len = value.len().min(field.len());
    field[..len].copy_from_slice(&value[..len]);
}

/// `(name, prefix)` when `path` fits a plain ustar header.
fn split_path(path: &str) -> Option<(String, String)> {
    if path.len() <= 100 {
        return Some((path.to_owned(), String::new()));
    }
    let bytes = path.as_bytes();
    (0..bytes.len())
        .filter(|at| bytes[*at] == b'/')
        .find(|at| *at <= 155 && path.len() - at - 1 <= 100 && *at > 0)
        .map(|at| (path[at + 1..].to_owned(), path[..at].to_owned()))
}

/// One pax record, `<len> <key>=<value>\n`, whose length counts itself.
fn record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    while len.to_string().len() + body.len() != len {
        len = len.to_string().len() + body.len();
    }
    format!("{len}{body}")
}
