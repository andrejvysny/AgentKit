//! Git object ids, tree listings and the expected tree id (ADR 0050 §4,
//! "Tree check"): a pure function from an `ls-tree -r` listing to the id
//! git gives the same tree. Git tree ids are content addresses, so a guest
//! that committed exactly the listed blobs holds a tree with this id.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::sha1::sha1;

/// A repository's object format (`extensions.objectFormat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectFormat {
    /// SHA-1, 40 hex characters (git's default).
    Sha1,
    /// SHA-256, 64 hex characters.
    Sha256,
}

impl ObjectFormat {
    /// The name git uses (`sha1`, `sha256`).
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectFormat::Sha1 => "sha1",
            ObjectFormat::Sha256 => "sha256",
        }
    }

    /// Parse git's name.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sha1" => Some(ObjectFormat::Sha1),
            "sha256" => Some(ObjectFormat::Sha256),
            _ => None,
        }
    }

    /// Hex characters of one id.
    pub fn hex_len(self) -> usize {
        match self {
            ObjectFormat::Sha1 => 40,
            ObjectFormat::Sha256 => 64,
        }
    }

    fn digest(self, bytes: &[u8]) -> ObjectId {
        let hex = match self {
            ObjectFormat::Sha1 => sha1(bytes).iter().map(|b| format!("{b:02x}")).collect(),
            ObjectFormat::Sha256 => agentkit_kernel::sha256_hex(bytes),
        };
        ObjectId(hex)
    }
}

/// A full-length lowercase hex git object id. Guest output is parsed with
/// [`ObjectId::parse`], so a short, upper-case or padded id is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ObjectId(String);

/// Why text is not an [`ObjectId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObjectIdError {
    /// Not 40 or 64 characters, or not the length the format needs.
    #[error("object id must be {expected} hex characters, got {found}")]
    Length {
        /// Length the format needs (40 when none was named).
        expected: usize,
        /// Length of the text.
        found: usize,
    },
    /// A character outside `0-9a-f`.
    #[error("object id must be lowercase hex")]
    NotLowercaseHex,
}

impl ObjectId {
    /// A full-length id of `format`.
    pub fn parse(format: ObjectFormat, text: &str) -> Result<Self, ObjectIdError> {
        if text.len() != format.hex_len() {
            return Err(ObjectIdError::Length {
                expected: format.hex_len(),
                found: text.len(),
            });
        }
        Self::parse_any(text)
    }

    /// A full-length id of either format (40 or 64 characters).
    pub fn parse_any(text: &str) -> Result<Self, ObjectIdError> {
        if text.len() != 40 && text.len() != 64 {
            return Err(ObjectIdError::Length {
                expected: 40,
                found: text.len(),
            });
        }
        if !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ObjectIdError::NotLowercaseHex);
        }
        Ok(Self(text.to_owned()))
    }

    /// The format whose length this id has.
    pub fn format(&self) -> ObjectFormat {
        if self.0.len() == 64 {
            ObjectFormat::Sha256
        } else {
            ObjectFormat::Sha1
        }
    }

    /// The hex text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for the all-zero id git prints for a missing side.
    pub fn is_zero(&self) -> bool {
        self.0.bytes().all(|b| b == b'0')
    }

    fn raw(&self) -> Vec<u8> {
        self.0
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| (nibble(pair[0]) << 4) | nibble(pair[1]))
            .collect()
    }
}

fn nibble(hex: u8) -> u8 {
    match hex {
        b'0'..=b'9' => hex - b'0',
        _ => hex - b'a' + 10,
    }
}

impl TryFrom<String> for ObjectId {
    type Error = ObjectIdError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse_any(&text)
    }
}

impl From<ObjectId> for String {
    fn from(id: ObjectId) -> Self {
        id.0
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The mode of one non-tree entry of a listing. Other modes (a legacy
/// `100664`, anything git would not write today) are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeMode {
    /// `100644`.
    Regular,
    /// `100755`.
    Executable,
    /// `120000`.
    Symlink,
    /// `160000`, a submodule commit.
    Gitlink,
}

impl TreeMode {
    /// The six octal digits git writes.
    pub fn as_str(self) -> &'static str {
        match self {
            TreeMode::Regular => "100644",
            TreeMode::Executable => "100755",
            TreeMode::Symlink => "120000",
            TreeMode::Gitlink => "160000",
        }
    }

    /// Parse git's digits.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "100644" => Some(TreeMode::Regular),
            "100755" => Some(TreeMode::Executable),
            "120000" => Some(TreeMode::Symlink),
            "160000" => Some(TreeMode::Gitlink),
            _ => None,
        }
    }

    /// True for a regular file, executable or not.
    pub fn is_file(self) -> bool {
        matches!(self, TreeMode::Regular | TreeMode::Executable)
    }
}

/// One entry of `git ls-tree -r --full-tree`: a file, link or gitlink at a
/// full path below the repository root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    /// Its mode.
    pub mode: TreeMode,
    /// `/`-separated path from the root.
    pub path: String,
    /// The blob (or, for a gitlink, commit) id.
    pub oid: ObjectId,
}

/// Why a listing does not describe a tree.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TreeError {
    /// A path with an empty part, or empty.
    #[error("listing path {0:?} has an empty part")]
    InvalidPath(String),
    /// The same path twice, or a path both a file and a directory.
    #[error("listing path {0:?} appears twice or both as a file and a directory")]
    Conflict(String),
    /// An id of the other object format.
    #[error("listing entry {0:?} has an id of another object format")]
    Format(String),
}

enum Node {
    Leaf { mode: TreeMode, oid: ObjectId },
    Dir(BTreeMap<String, Node>),
}

/// The id git gives a blob holding `bytes` (`blob <len>\0<bytes>`), so a
/// host can check that the bytes it read are the object it listed.
pub fn blob_id(format: ObjectFormat, bytes: &[u8]) -> ObjectId {
    let mut object = format!("blob {}\0", bytes.len()).into_bytes();
    object.extend_from_slice(bytes);
    format.digest(&object)
}

/// The id git gives the tree of `entries` with every gitlink left out
/// (gitlinks never enter the guest), in object format `format`. A directory
/// left empty by the removal is not part of the tree, as in git.
pub fn expected_tree_id(
    format: ObjectFormat,
    entries: &[TreeEntry],
) -> Result<ObjectId, TreeError> {
    let mut root = BTreeMap::new();
    for entry in entries.iter().filter(|e| e.mode != TreeMode::Gitlink) {
        if entry.oid.format() != format {
            return Err(TreeError::Format(entry.path.clone()));
        }
        insert(&mut root, entry)?;
    }
    Ok(hash_dir(format, &root))
}

fn insert(root: &mut BTreeMap<String, Node>, entry: &TreeEntry) -> Result<(), TreeError> {
    let parts: Vec<&str> = entry.path.split('/').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(TreeError::InvalidPath(entry.path.clone()));
    }
    let conflict = || TreeError::Conflict(entry.path.clone());
    let (leaf, parents) = parts.split_last().ok_or_else(conflict)?;
    let mut dir = root;
    for part in parents {
        let node = dir
            .entry((*part).to_owned())
            .or_insert_with(|| Node::Dir(BTreeMap::new()));
        dir = match node {
            Node::Dir(children) => children,
            Node::Leaf { .. } => return Err(conflict()),
        };
    }
    if dir.contains_key(*leaf) {
        return Err(conflict());
    }
    dir.insert(
        (*leaf).to_owned(),
        Node::Leaf {
            mode: entry.mode,
            oid: entry.oid.clone(),
        },
    );
    Ok(())
}

/// Git orders tree entries by name bytes, a directory's name compared as if
/// it ended in `/`.
fn hash_dir(format: ObjectFormat, dir: &BTreeMap<String, Node>) -> ObjectId {
    let mut rows: Vec<(Vec<u8>, &'static str, &str, Vec<u8>)> = dir
        .iter()
        .map(|(name, node)| match node {
            Node::Leaf { mode, oid } => (
                name.as_bytes().to_vec(),
                mode.as_str(),
                name.as_str(),
                oid.raw(),
            ),
            Node::Dir(children) => {
                let mut key = name.as_bytes().to_vec();
                key.push(b'/');
                (
                    key,
                    "40000",
                    name.as_str(),
                    hash_dir(format, children).raw(),
                )
            }
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut body = Vec::new();
    for (_, mode, name, raw) in rows {
        body.extend_from_slice(mode.as_bytes());
        body.push(b' ');
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&raw);
    }
    let mut object = format!("tree {}\0", body.len()).into_bytes();
    object.extend_from_slice(&body);
    format.digest(&object)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(mode: TreeMode, path: &str, oid: &str) -> TreeEntry {
        TreeEntry {
            mode,
            path: path.to_owned(),
            oid: ObjectId::parse_any(oid).unwrap(),
        }
    }

    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    #[test]
    fn a_blob_id_matches_git_hash_object() {
        assert_eq!(
            blob_id(ObjectFormat::Sha1, b"").as_str(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            blob_id(ObjectFormat::Sha1, b"hello\n").as_str(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    #[test]
    fn the_empty_tree_has_git_s_well_known_ids() {
        assert_eq!(
            expected_tree_id(ObjectFormat::Sha1, &[]).unwrap().as_str(),
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
        );
        assert_eq!(
            expected_tree_id(ObjectFormat::Sha256, &[])
                .unwrap()
                .as_str(),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
    }

    #[test]
    fn a_gitlink_is_left_out_and_its_emptied_directory_vanishes() {
        let gitlink = "1111111111111111111111111111111111111111";
        let with = [
            entry(TreeMode::Gitlink, "vendor/sub", gitlink),
            entry(TreeMode::Regular, "a", EMPTY_BLOB),
        ];
        let without = [entry(TreeMode::Regular, "a", EMPTY_BLOB)];
        assert_eq!(
            expected_tree_id(ObjectFormat::Sha1, &with),
            expected_tree_id(ObjectFormat::Sha1, &without)
        );
    }

    #[test]
    fn conflicts_and_foreign_ids_are_refused() {
        let twice = [
            entry(TreeMode::Regular, "a", EMPTY_BLOB),
            entry(TreeMode::Regular, "a/b", EMPTY_BLOB),
        ];
        assert!(matches!(
            expected_tree_id(ObjectFormat::Sha1, &twice),
            Err(TreeError::Conflict(_))
        ));
        let foreign = [entry(TreeMode::Regular, "a", EMPTY_BLOB)];
        assert!(matches!(
            expected_tree_id(ObjectFormat::Sha256, &foreign),
            Err(TreeError::Format(_))
        ));
        let empty_part = [entry(TreeMode::Regular, "a//b", EMPTY_BLOB)];
        assert!(matches!(
            expected_tree_id(ObjectFormat::Sha1, &empty_part),
            Err(TreeError::InvalidPath(_))
        ));
    }

    #[test]
    fn ids_parse_strictly() {
        assert!(ObjectId::parse(ObjectFormat::Sha1, EMPTY_BLOB).is_ok());
        assert!(ObjectId::parse(ObjectFormat::Sha256, EMPTY_BLOB).is_err());
        assert!(ObjectId::parse_any(&EMPTY_BLOB.to_uppercase()).is_err());
        assert!(ObjectId::parse_any(&EMPTY_BLOB[..39]).is_err());
        assert!(ObjectId::parse_any(&format!(" {}", &EMPTY_BLOB[1..])).is_err());
    }
}
