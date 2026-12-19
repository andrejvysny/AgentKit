//! The fake host's filesystem: absolute paths to nodes, with symbolic links
//! resolved the way the transport contract requires (a resolution that
//! leaves the root is refused).

use std::collections::BTreeMap;

use agentkit_hosts::{
    EntryKind, FileStat, HostError, ListEntry, RelPath, RemoteRoot, SEARCH_LINE_MAX_BYTES,
    SearchMatch,
};

const LINK_HOPS_MAX: usize = 40;

#[derive(Debug, Clone)]
pub(super) enum Node {
    Dir,
    File { bytes: Vec<u8>, modified_ms: i64 },
    Link(String),
}

#[derive(Default)]
pub(super) struct Fs {
    nodes: BTreeMap<String, Node>,
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(index) => &path[..index],
        None => "/",
    }
}

fn join(base: &str, name: &str) -> String {
    if base == "/" {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// `.` and `..` folded lexically, as the host would after following a link.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

fn within(root: &RemoteRoot, path: &str) -> bool {
    let root = root.as_str();
    path == root || (path.starts_with(root) && path.as_bytes().get(root.len()) == Some(&b'/'))
}

impl Fs {
    pub(super) fn mkdir_all(&mut self, path: &str) {
        let mut current = String::from("/");
        self.nodes.insert(current.clone(), Node::Dir);
        for part in path.split('/').filter(|p| !p.is_empty()) {
            current = join(&current, part);
            self.nodes.entry(current.clone()).or_insert(Node::Dir);
        }
    }

    pub(super) fn node(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    pub(super) fn set(&mut self, path: String, node: Node) {
        self.nodes.insert(path, node);
    }

    /// The absolute path `rel` names below `root`. Links in every segment
    /// but the last are followed; the last too when `follow_last`. A
    /// resolution outside the root is `OutsideRoot`; a missing segment
    /// before the last is `PathNotFound`.
    pub(super) fn resolve(
        &self,
        root: &RemoteRoot,
        rel: &RelPath,
        follow_last: bool,
    ) -> Result<String, HostError> {
        let outside = || HostError::OutsideRoot(rel.clone());
        if !matches!(self.nodes.get(root.as_str()), Some(Node::Dir)) {
            return Err(HostError::PathNotFound(RelPath::root()));
        }
        let parts: Vec<&str> = rel.as_str().split('/').filter(|p| !p.is_empty()).collect();
        let mut current = root.as_str().to_owned();
        for (index, part) in parts.iter().enumerate() {
            let last = index + 1 == parts.len();
            current = join(&current, part);
            let mut hops = 0;
            while let Some(Node::Link(target)) = self.nodes.get(&current) {
                if last && !follow_last {
                    break;
                }
                hops += 1;
                if hops > LINK_HOPS_MAX {
                    return Err(outside());
                }
                current = if target.starts_with('/') {
                    normalize(target)
                } else {
                    normalize(&join(parent(&current), target))
                };
                if !within(root, &current) {
                    return Err(outside());
                }
            }
            if !last && !matches!(self.nodes.get(&current), Some(Node::Dir)) {
                return Err(HostError::PathNotFound(rel.clone()));
            }
        }
        Ok(current)
    }

    pub(super) fn stat(&self, path: &str, rel: &RelPath) -> Result<FileStat, HostError> {
        match self.nodes.get(path) {
            None => Err(HostError::PathNotFound(rel.clone())),
            Some(Node::Dir) => Ok(FileStat {
                kind: EntryKind::Dir,
                size: 0,
                modified_ms: 0,
            }),
            Some(Node::File { bytes, modified_ms }) => Ok(FileStat {
                kind: EntryKind::File,
                size: bytes.len() as u64,
                modified_ms: *modified_ms,
            }),
            Some(Node::Link(target)) => Ok(FileStat {
                kind: EntryKind::Link,
                size: target.len() as u64,
                modified_ms: 0,
            }),
        }
    }

    /// Direct children of `dir`, sorted by name.
    pub(super) fn children(&self, dir: &str) -> Vec<ListEntry> {
        let prefix = if dir == "/" {
            "/".to_owned()
        } else {
            format!("{dir}/")
        };
        self.nodes
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .filter(|(path, _)| !path[prefix.len()..].contains('/') && path.len() > prefix.len())
            .map(|(path, node)| ListEntry {
                name: path[prefix.len()..].to_owned(),
                kind: match node {
                    Node::Dir => EntryKind::Dir,
                    Node::File { .. } => EntryKind::File,
                    Node::Link(_) => EntryKind::Link,
                },
                size: match node {
                    Node::File { bytes, .. } => bytes.len() as u64,
                    _ => 0,
                },
            })
            .collect()
    }

    /// Regular files below `dir`, never through a link, sorted, as paths
    /// relative to `root`.
    pub(super) fn files_below(&self, root: &RemoteRoot, dir: &str) -> Vec<(RelPath, &[u8])> {
        let prefix = format!("{dir}/");
        let root_prefix = format!("{}/", root.as_str());
        self.nodes
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .filter_map(|(path, node)| match node {
                Node::File { bytes, .. } => {
                    // A file reached through a link would sit below a link
                    // path; nodes are keyed by real path, so none is.
                    let rel = path.strip_prefix(&root_prefix)?;
                    Some((RelPath::parse(rel).ok()?, bytes.as_slice()))
                }
                _ => None,
            })
            .collect()
    }
}

/// Glob match of a relative path: `*` and `?` within a segment, `**` any
/// number of segments.
pub(super) fn glob_matches(glob: &str, path: &str) -> bool {
    let pattern: Vec<&str> = glob.split('/').collect();
    let segments: Vec<&str> = path.split('/').collect();
    match_segments(&pattern, &segments)
}

fn match_segments(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| match_segments(rest, &path[skip..])),
        Some((first, rest)) => match path.split_first() {
            Some((segment, path_rest)) => {
                match_segment(first.as_bytes(), segment.as_bytes())
                    && match_segments(rest, path_rest)
            }
            None => false,
        },
    }
}

fn match_segment(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| match_segment(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && match_segment(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && match_segment(rest, &text[1..]),
    }
}

/// Lines of `bytes` that contain `needle`, as search matches of `path`.
pub(super) fn search_lines(
    path: &RelPath,
    bytes: &[u8],
    needle: &str,
    case_sensitive: bool,
) -> Vec<SearchMatch> {
    let text = String::from_utf8_lossy(bytes);
    let needle_folded = needle.to_lowercase();
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            if case_sensitive {
                line.contains(needle)
            } else {
                line.to_lowercase().contains(&needle_folded)
            }
        })
        .map(|(index, line)| {
            let mut cut = line.len().min(SEARCH_LINE_MAX_BYTES);
            while !line.is_char_boundary(cut) {
                cut -= 1;
            }
            SearchMatch {
                path: path.clone(),
                line: u32::try_from(index + 1).unwrap_or(u32::MAX),
                text: line[..cut].to_owned(),
            }
        })
        .collect()
}
