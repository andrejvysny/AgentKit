//! A bounded, versioned upload snapshot alongside the existing aggregate
//! counter. The parent proxy holds the workspace lock throughout its lifetime.
//! A digest detects accidental corruption. Directory ownership protects integrity.
//! Each count is saved ahead of its use on its own, so the hosts' counts need
//! not add up to the total.
use super::Ledger;
use crate::durable;
use crate::workspace_budget::{check_private_file_if_exists, write_snapshot};
use agentkit_kernel::sha256_hex;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub(super) const MAX_HOSTS: usize = 1024;
const MAGIC: &[u8; 8] = b"AKUPLD01";
const HEADER: usize = 32;
const ROW: usize = 64 + 8;
const MAX_SIZE: usize = HEADER + ROW * MAX_HOSTS + 64;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid upload budget ledger")
}

impl Ledger {
    pub(crate) fn restore(mut self, ledger: Option<&Path>) -> io::Result<Self> {
        let Some(ledger) = ledger else {
            return Ok(self);
        };
        let mut name = ledger.as_os_str().to_owned();
        name.push(".uploads");
        let path = PathBuf::from(name);
        check_private_file_if_exists(&path)?;
        let file = File::open(&path);
        self.path = Some(path);
        let mut bytes = vec![];
        match file {
            Ok(f) => f.take((MAX_SIZE + 1) as u64).read_to_end(&mut bytes)?,
            // New workspace or pre-upgrade eight-byte aggregate counter.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(self),
            Err(e) => return Err(e),
        };
        if !(HEADER + 64..=MAX_SIZE).contains(&bytes.len()) {
            return Err(invalid());
        }
        let (data, hash) = bytes.split_at(bytes.len() - 64);
        let saved_ms = i64::from_le_bytes(data[8..16].try_into().map_err(|_| invalid())?);
        if sha256_hex(data).as_bytes() != hash
            || !data.starts_with(MAGIC)
            || saved_ms < 1
            || !(data.len() - HEADER).is_multiple_of(ROW)
        {
            return Err(invalid());
        }
        let window = i64::from_le_bytes(data[16..24].try_into().map_err(|_| invalid())?);
        self.window = Some(durable::carried(saved_ms, window, self.window_ms));
        self.total_used = u64::from_le_bytes(data[24..32].try_into().map_err(|_| invalid())?);
        for row in data[HEADER..].chunks_exact(ROW) {
            let key = std::str::from_utf8(&row[..64]).map_err(|_| invalid())?;
            let used = u64::from_le_bytes(row[64..].try_into().map_err(|_| invalid())?);
            if used == 0
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || self.host_used.insert(key.to_owned(), used).is_some()
            {
                return Err(invalid());
            }
        }
        self.total_saved = self.total_used;
        self.host_saved = self.host_used.clone();
        Ok(self)
    }

    pub(super) fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut data = Vec::with_capacity(HEADER + ROW * self.host_saved.len() + 64);
        data.extend_from_slice(MAGIC);
        data.extend_from_slice(&self.window_ms.to_le_bytes());
        data.extend_from_slice(&self.window.ok_or_else(invalid)?.to_le_bytes());
        data.extend_from_slice(&self.total_saved.to_le_bytes());
        for (key, saved) in &self.host_saved {
            data.extend_from_slice(key.as_bytes());
            data.extend_from_slice(&saved.to_le_bytes());
        }
        data.extend_from_slice(sha256_hex(&data).as_bytes());
        write_snapshot(path, &data)
    }
}
