//! C-15, the pure part: hostile patches the validator refuses on every
//! host, and the shapes git really writes that it accepts.

use super::*;
use crate::git::{ObjectId, TreeEntry, TreeMode};

const OLD: &str = "587be6b4c3f93f93c489c0111bba5596147a26cb";
const NEW: &str = "d735d349cd07d14df2401dd401efccb2818872ab";
const ZERO: &str = "0000000000000000000000000000000000000000";
const BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

fn base_entry(mode: TreeMode, path: &str) -> TreeEntry {
    TreeEntry {
        mode,
        path: path.to_owned(),
        oid: ObjectId::parse_any(BLOB).unwrap(),
    }
}

fn base() -> PatchBase {
    PatchBase::new(
        ObjectFormat::Sha1,
        &[
            base_entry(TreeMode::Regular, "README.md"),
            base_entry(TreeMode::Regular, "ok.txt"),
            base_entry(TreeMode::Symlink, "link"),
            base_entry(TreeMode::Gitlink, "vendor/sub"),
        ],
    )
}

/// A modification of `name` (as written on every name line).
fn modify(name: &str) -> String {
    let (a, b) = names(name);
    format!(
        "diff --git {a} {b}\nindex {OLD}..{NEW} 100644\n--- {a}\n+++ {b}\n@@ -1 +1 @@\n-x\n+x2\n"
    )
}

/// An added text file `name` with `mode`.
fn add(name: &str, mode: &str) -> String {
    let (a, b) = names(name);
    format!(
        "diff --git {a} {b}\nnew file mode {mode}\nindex {ZERO}..{NEW}\n--- /dev/null\n+++ {b}\n@@ -0,0 +1 @@\n+hello\n"
    )
}

fn names(name: &str) -> (String, String) {
    match name.strip_prefix('"') {
        Some(quoted) => (format!("\"a/{quoted}"), format!("\"b/{quoted}")),
        None => (format!("a/{name}"), format!("b/{name}")),
    }
}

fn refused(patch: &str) -> PatchRefusalReason {
    match validate_patch(patch.as_bytes(), &base()) {
        Ok(valid) => panic!("accepted: {valid:?}\n{patch}"),
        Err(refusal) => refusal.reason,
    }
}

fn accepted(patch: &str) -> ValidatedPatch {
    validate_patch(patch.as_bytes(), &base()).unwrap_or_else(|e| panic!("{e}\n{patch}"))
}

#[test]
fn git_dir_paths_are_refused_in_every_spelling() {
    for name in [
        ".git/config",
        "sub/.git/hooks/post-checkout",
        ".git/hooks/post-checkout",
        ".GIT/config",
        ".git./x",
        ".Git /x",
        "git~1/config",
        ".g\u{200C}it/config",
        // NFD of nothing special still folds: a combining mark on `i`.
        ".gi\u{0307}t/config",
        // C-quoted escapes that decode to `.git`.
        "\"\\056git/config\"",
        "\"\\056g\\342\\200\\214it/config\"",
    ] {
        assert_eq!(refused(&modify(name)), PatchRefusalReason::GitDir, "{name}");
        assert_eq!(
            refused(&add(name, "100644")),
            PatchRefusalReason::GitDir,
            "{name}"
        );
    }
}

#[test]
fn escaping_paths_are_refused() {
    for name in [
        "../x",
        "a/../../x",
        "/etc/passwd",
        "a\\b",
        "\"a\\000b\"",
        "\"\\056\\056/x\"",
    ] {
        let patch = add(name, "100644");
        assert_eq!(refused(&patch), PatchRefusalReason::PathEscape, "{name}");
    }
    // Not UTF-8.
    assert_eq!(
        refused(&add("\"caf\\351\"", "100644")),
        PatchRefusalReason::PathEscape
    );
}

#[test]
fn modes_other_than_regular_and_executable_are_refused() {
    assert_eq!(refused(&add("l", "120000")), PatchRefusalReason::Symlink);
    assert_eq!(refused(&add("s", "160000")), PatchRefusalReason::Gitlink);
    assert_eq!(refused(&add("x", "100777")), PatchRefusalReason::Mode);
    assert_eq!(refused(&add("x", "100664")), PatchRefusalReason::Mode);
    let to_link = "diff --git a/ok.txt b/ok.txt\nold mode 100644\nnew mode 120000\n";
    assert_eq!(refused(to_link), PatchRefusalReason::Symlink);
    let modified_link = format!(
        "diff --git a/l b/l\nindex {OLD}..{NEW} 120000\n--- a/l\n+++ b/l\n@@ -1 +1 @@\n-a\n+/etc\n"
    );
    assert_eq!(refused(&modified_link), PatchRefusalReason::Symlink);
}

#[test]
fn paths_below_base_links_and_submodules_are_refused() {
    assert_eq!(
        refused(&add("link/x", "100644")),
        PatchRefusalReason::Symlink
    );
    assert_eq!(refused(&add("link", "100644")), PatchRefusalReason::Symlink);
    assert_eq!(
        refused(&add("vendor/sub", "100644")),
        PatchRefusalReason::Gitlink
    );
    assert_eq!(
        refused(&add("vendor/sub/x", "100644")),
        PatchRefusalReason::Gitlink
    );
    // A sibling of the submodule is fine.
    accepted(&add("vendor/other", "100644"));
}

#[test]
fn refused_headers_and_shapes() {
    let rename = "diff --git a/ok.txt b/new.txt\nsimilarity index 100%\nrename from ok.txt\nrename to new.txt\n";
    assert_eq!(refused(rename), PatchRefusalReason::Grammar);
    let rename_same = "diff --git a/ok.txt b/ok.txt\nrename from ok.txt\nrename to ok.txt\n";
    assert_eq!(refused(rename_same), PatchRefusalReason::Grammar);
    let combined = "diff --cc ok.txt\nindex 1,2..3\n";
    assert_eq!(refused(combined), PatchRefusalReason::Grammar);
    let no_data =
        format!("diff --git a/b b/b\nindex {OLD}..{NEW} 100644\nBinary files a/b and b/b differ\n");
    assert_eq!(refused(&no_data), PatchRefusalReason::Grammar);
    // `diff --git` names one path, `+++` another.
    let mismatch = format!(
        "diff --git a/ok.txt b/ok.txt\nindex {OLD}..{NEW} 100644\n--- a/ok.txt\n+++ b/.git/config\n@@ -1 +1 @@\n-x\n+x2\n"
    );
    assert_eq!(refused(&mismatch), PatchRefusalReason::GitDir);
    let mismatch_plain = format!(
        "diff --git a/ok.txt b/ok.txt\nindex {OLD}..{NEW} 100644\n--- a/ok.txt\n+++ b/other.txt\n@@ -1 +1 @@\n-x\n+x2\n"
    );
    assert_eq!(refused(&mismatch_plain), PatchRefusalReason::Grammar);
    let differing = "diff --git a/ok.txt b/.git/config\nold mode 100644\nnew mode 100755\n";
    assert_eq!(refused(differing), PatchRefusalReason::Grammar);
    let unprefixed = format!(
        "diff --git ok.txt ok.txt\nindex {OLD}..{NEW} 100644\n--- ok.txt\n+++ ok.txt\n@@ -1 +1 @@\n-x\n+x2\n"
    );
    assert_eq!(refused(&unprefixed), PatchRefusalReason::Grammar);
    let short_index = "diff --git a/ok.txt b/ok.txt\nindex 587be6b..d735d34 100644\n--- a/ok.txt\n+++ b/ok.txt\n@@ -1 +1 @@\n-x\n+x2\n";
    assert_eq!(refused(short_index), PatchRefusalReason::Grammar);
    assert_eq!(refused("garbage\n"), PatchRefusalReason::Grammar);
    assert_eq!(
        refused(modify("ok.txt").trim_end()),
        PatchRefusalReason::Grammar
    );
}

#[test]
fn hunks_take_exactly_their_counted_lines() {
    // A hunk that claims one line but smuggles a second section's text as
    // content is read as content, and the counts then fail.
    let smuggled = format!(
        "diff --git a/ok.txt b/ok.txt\nindex {OLD}..{NEW} 100644\n--- a/ok.txt\n+++ b/ok.txt\n@@ -1 +1,2 @@\n-x\n+x2\n+diff --git a/.git/config b/.git/config\n"
    );
    let valid = accepted(&smuggled);
    assert_eq!(valid.files.len(), 1);
    let short = format!(
        "diff --git a/ok.txt b/ok.txt\nindex {OLD}..{NEW} 100644\n--- a/ok.txt\n+++ b/ok.txt\n@@ -1 +1,3 @@\n-x\n+x2\n"
    );
    assert_eq!(refused(&short), PatchRefusalReason::Grammar);
    let extra = format!(
        "diff --git a/ok.txt b/ok.txt\nindex {OLD}..{NEW} 100644\n--- a/ok.txt\n+++ b/ok.txt\n@@ -1 +1 @@\n-x\n+x2\n+x3\n"
    );
    assert_eq!(refused(&extra), PatchRefusalReason::Grammar);
}

#[test]
fn collisions_are_refused() {
    let both = format!(
        "{}{}",
        add("README2.md", "100644"),
        add("readme2.md", "100644")
    );
    assert_eq!(refused(&both), PatchRefusalReason::PathCollision);
    let next_to_base = add("Readme.md", "100644");
    assert_eq!(refused(&next_to_base), PatchRefusalReason::PathCollision);
    let nfd = format!(
        "{}{}",
        add("caf\u{e9}", "100644"),
        add("cafe\u{301}", "100644")
    );
    assert_eq!(refused(&nfd), PatchRefusalReason::PathCollision);
    let twice = format!("{}{}", modify("ok.txt"), modify("ok.txt"));
    assert_eq!(refused(&twice), PatchRefusalReason::PathCollision);
    let prefix = format!("{}{}", add("dir", "100644"), add("dir/x", "100644"));
    assert_eq!(refused(&prefix), PatchRefusalReason::PathCollision);
}

#[test]
fn sizes_are_bounded() {
    let mut big = add("a", "100644").into_bytes();
    big.resize(PATCH_MAX_BYTES as usize + 1, b'+');
    let refusal = validate_patch(&big, &base()).unwrap_err();
    assert_eq!(refusal.reason, PatchRefusalReason::TooLarge);
    let many: String = (0..=PATCH_MAX_FILES)
        .map(|n| add(&format!("f{n}"), "100644"))
        .collect();
    assert_eq!(refused(&many), PatchRefusalReason::TooLarge);
    let huge_binary = format!(
        "diff --git a/b b/b\nnew file mode 100644\nindex {ZERO}..{NEW}\nGIT binary patch\nliteral 67108865\nLcmZQzWM%;X01*HQ\n\nliteral 0\nHcmV?d00001\n\n"
    );
    assert_eq!(refused(&huge_binary), PatchRefusalReason::TooLarge);
}

/// git's base85 lines of `bytes` (`encode_85`, 52 bytes a line).
fn base85_lines(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 85] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut out = String::new();
    for chunk in bytes.chunks(52) {
        let len = chunk.len() as u8;
        out.push(char::from(if len <= 26 {
            b'A' + len - 1
        } else {
            b'a' + len - 27
        }));
        for group in chunk.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut acc = u32::from_be_bytes(word);
            let mut digits = [0u8; 5];
            for digit in digits.iter_mut().rev() {
                *digit = DIGITS[(acc % 85) as usize];
                acc /= 85;
            }
            out.push_str(std::str::from_utf8(&digits).unwrap());
        }
        out.push('\n');
    }
    out
}

fn delta_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A one-file binary modify whose forward block is `delta` over `inflated`.
fn delta_patch(inflated: &[u8]) -> String {
    let data = miniz_oxide::deflate::compress_to_vec_zlib(inflated, 6);
    format!(
        "diff --git a/bin b/bin\nindex {OLD}..{NEW} 100644\nGIT binary patch\ndelta {}\n{}\nliteral 3\nKcmZQzWC8#H2LJ>B\n\n",
        inflated.len(),
        base85_lines(&data)
    )
}

/// A delta over a 64 KiB base: the header, then `copies` copy ops of the
/// whole base (`0x80`: offset 0, size 0x10000).
fn copy_bomb(copies: u64) -> Vec<u8> {
    let mut delta = Vec::new();
    delta_varint(0x10000, &mut delta);
    delta_varint(copies * 0x10000, &mut delta);
    delta.extend(std::iter::repeat_n(0x80u8, copies as usize));
    delta
}

#[test]
fn delta_results_are_bounded_by_their_header() {
    // 1,024 copies: 64 MiB exactly, allowed; the size is the header's.
    let valid = accepted(&delta_patch(&copy_bomb(1024)));
    assert_eq!(
        valid.files[0].content,
        PatchContent::Binary {
            old_size: Some(3),
            new_size: Some(PATCH_BINARY_MAX_BYTES),
        }
    );
    // 1,025 copies in a 1 KiB delta: refused before any git runs.
    assert_eq!(
        refused(&delta_patch(&copy_bomb(1025))),
        PatchRefusalReason::TooLarge
    );
    // 8,208 copies (513 MiB from a 191-byte patch) and a header that
    // states u64::MAX.
    assert_eq!(
        refused(&delta_patch(&copy_bomb(8208))),
        PatchRefusalReason::TooLarge
    );
    let mut max = Vec::new();
    delta_varint(1, &mut max);
    delta_varint(u64::MAX, &mut max);
    assert_eq!(refused(&delta_patch(&max)), PatchRefusalReason::TooLarge);
}

#[test]
fn delta_blocks_must_inflate_to_a_whole_header() {
    // Not zlib.
    let not_zlib = format!(
        "diff --git a/bin b/bin\nindex {OLD}..{NEW} 100644\nGIT binary patch\ndelta 4\n{}\n",
        base85_lines(&[1, 2, 3, 4])
    );
    assert_eq!(refused(&not_zlib), PatchRefusalReason::Grammar);
    // A header that stops after the source size.
    assert_eq!(refused(&delta_patch(&[0x05])), PatchRefusalReason::Grammar);
    assert_eq!(
        refused(&delta_patch(&[0x05, 0x80])),
        PatchRefusalReason::Grammar
    );
    // A source-size varint of the full ten bytes still parses.
    let mut long = vec![0x80u8; 9];
    long.push(0x00);
    delta_varint(7, &mut long);
    assert!(validate_patch(delta_patch(&long).as_bytes(), &base()).is_ok());
}

#[test]
fn real_git_shapes_are_accepted_with_their_counts_and_flags() {
    let patch = format!(
        "diff --git a/bin b/bin\n\
index {OLD}..{NEW} 100644\n\
GIT binary patch\n\
literal 4\n\
LcmZQzWM%;X01*HQ\n\
\n\
literal 3\n\
KcmZQzWC8#H2LJ>B\n\
\n\
diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n\
index {OLD}..{NEW} 100644\n\
--- \"a/caf\\303\\251.txt\"\n\
+++ \"b/caf\\303\\251.txt\"\n\
@@ -1 +1,2 @@\n\
\x20y\n\
+y\n\
diff --git a/d/empty b/d/empty\n\
new file mode 100644\n\
index {ZERO}..{BLOB}\n\
diff --git a/nonl b/nonl\n\
old mode 100644\n\
new mode 100755\n\
index {OLD}..{NEW}\n\
--- a/nonl\n\
+++ b/nonl\n\
@@ -1 +1 @@\n\
-z\n\
\\ No newline at end of file\n\
+zz\n\
\\ No newline at end of file\n\
diff --git a/with space.txt b/with space.txt\n\
index {OLD}..{NEW} 100644\n\
--- a/with space.txt\t\n\
+++ b/with space.txt\t\n\
@@ -1 +1 @@\n\
-x\n\
+x2\n\
diff --git a/run.sh b/run.sh\n\
old mode 100644\n\
new mode 100755\n\
diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml\n\
deleted file mode 100644\n\
index {OLD}..{ZERO}\n\
--- a/.github/workflows/ci.yml\n\
+++ /dev/null\n\
@@ -1,2 +0,0 @@\n\
-a\n\
-\n\
diff --git a/CLAUDE.md b/CLAUDE.md\n\
new file mode 100755\n\
index {ZERO}..{NEW}\n\
--- /dev/null\n\
+++ b/CLAUDE.md\n\
@@ -0,0 +1 @@ section text\n\
+x\n"
    );
    let valid = accepted(&patch);
    let summary: Vec<(&str, PatchChange, PatchContent, Vec<PatchFlag>)> = valid
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.change, f.content, f.flags.clone()))
        .collect();
    use PatchChange::*;
    use PatchFlag::*;
    assert_eq!(
        summary,
        vec![
            (
                "bin",
                Modified,
                PatchContent::Binary {
                    old_size: Some(3),
                    new_size: Some(4)
                },
                vec![]
            ),
            (
                "caf\u{e9}.txt",
                Modified,
                PatchContent::Text {
                    added: 1,
                    removed: 0
                },
                vec![]
            ),
            ("d/empty", Added, PatchContent::None, vec![]),
            (
                "nonl",
                Modified,
                PatchContent::Text {
                    added: 1,
                    removed: 1
                },
                vec![BecomesExecutable]
            ),
            (
                "with space.txt",
                Modified,
                PatchContent::Text {
                    added: 1,
                    removed: 1
                },
                vec![]
            ),
            (
                "run.sh",
                Modified,
                PatchContent::None,
                vec![BecomesExecutable]
            ),
            (
                ".github/workflows/ci.yml",
                Deleted,
                PatchContent::Text {
                    added: 0,
                    removed: 2
                },
                vec![Automation]
            ),
            (
                "CLAUDE.md",
                Added,
                PatchContent::Text {
                    added: 1,
                    removed: 0
                },
                vec![AgentInstructions, BecomesExecutable]
            ),
        ]
    );
    assert!(accepted("").files.is_empty());
    let attributes = accepted(&add(".gitattributes", "100644"));
    assert_eq!(attributes.files[0].flags, vec![GitMetadata]);
}

#[test]
fn refusals_name_the_path_escaped() {
    let refusal = validate_patch(add(".g\u{200C}it/x", "100644").as_bytes(), &base()).unwrap_err();
    assert_eq!(refusal.path.as_deref(), Some(".g\\u{200c}it/x"));
    assert_eq!(refusal.code(), "patch_refused");
    assert_eq!(refusal.reason.as_str(), "git_dir");
}

#[test]
fn patch_warnings_cover_case_insensitive_automation_and_instructions() {
    for name in [
        ".Claude/settings.json",
        "Makefile",
        "pkg/Package.JSON",
        "build.rs",
        ".GitHub/workflows/test.yml",
    ] {
        assert!(
            accepted(&add(name, "100644")).files[0]
                .flags
                .contains(&PatchFlag::Automation),
            "{name}"
        );
    }
    for name in ["tools/AGENTS.md", ".MCP.json", "claude.MD"] {
        assert!(
            accepted(&add(name, "100644")).files[0]
                .flags
                .contains(&PatchFlag::AgentInstructions),
            "{name}"
        );
    }
}

#[test]
fn aggregate_binary_results_are_bounded_across_files() {
    let patch = delta_patch(&copy_bomb(513));
    let other = patch.replace("a/bin b/bin", "a/other b/other");
    assert_eq!(refused(&(patch + &other)), PatchRefusalReason::TooLarge);
}
