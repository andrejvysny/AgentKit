//! The backstop after `git apply --cached`: whatever git did, the result
//! must change exactly the validated files, with their validated modes, no
//! new link and no blob over the bound. These cases are ones the
//! validator never lets through, so only `check_result` can catch them
//! (a differential between the validator's parser and git's).

use super::*;
use agentkit_workspaces::{PatchContent, PatchFile};

const FORMAT: ObjectFormat = ObjectFormat::Sha1;

fn id(digit: char) -> ObjectId {
    ObjectId::parse(FORMAT, &digit.to_string().repeat(40)).unwrap()
}

fn entry(mode: TreeMode, path: &str, oid: char, size: u64) -> RepoEntry {
    RepoEntry {
        entry: TreeEntry {
            mode,
            path: path.to_owned(),
            oid: id(oid),
        },
        size: Some(size),
    }
}

fn file(
    path: &str,
    change: PatchChange,
    old: Option<TreeMode>,
    new: Option<TreeMode>,
) -> PatchFile {
    PatchFile {
        path: path.to_owned(),
        change,
        old_mode: old,
        new_mode: new,
        content: PatchContent::None,
        flags: Vec::new(),
    }
}

fn tree_of(after: &[RepoEntry]) -> ObjectId {
    let entries: Vec<TreeEntry> = after.iter().map(|e| e.entry.clone()).collect();
    expected_tree_id(FORMAT, &entries).unwrap()
}

fn check(before: &[RepoEntry], after: &[RepoEntry], files: Vec<PatchFile>) -> Result<(), String> {
    let validated = ValidatedPatch { files };
    check_result(FORMAT, before, after, &validated, &tree_of(after)).map_err(|error| {
        assert_eq!(error.code(), "patch_tree_mismatch", "{error:?}");
        error.to_string()
    })
}

fn base() -> Vec<RepoEntry> {
    vec![
        entry(TreeMode::Regular, "a.txt", 'a', 6),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ]
}

const REG: Option<TreeMode> = Some(TreeMode::Regular);
const EXE: Option<TreeMode> = Some(TreeMode::Executable);

#[test]
fn the_validated_change_passes() {
    let after = vec![
        entry(TreeMode::Regular, "a.txt", 'c', 7),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ];
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    assert_eq!(check(&base(), &after, files), Ok(()));
}

#[test]
fn a_change_git_made_that_the_list_does_not_name_is_a_mismatch() {
    let after = vec![
        entry(TreeMode::Regular, "a.txt", 'c', 7),
        entry(TreeMode::Regular, "b.txt", 'd', 7),
    ];
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    let error = check(&base(), &after, files).unwrap_err();
    assert!(error.contains("b.txt"), "{error}");
}

#[test]
fn a_listed_file_git_left_alone_is_a_mismatch() {
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    let error = check(&base(), &base(), files).unwrap_err();
    assert!(error.contains("a.txt"), "{error}");
}

#[test]
fn a_mode_other_than_the_validated_one_is_a_mismatch() {
    // git made `a.txt` executable; the validated section kept 100644.
    let after = vec![
        entry(TreeMode::Executable, "a.txt", 'c', 7),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ];
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    let error = check(&base(), &after, files).unwrap_err();
    assert!(error.contains("in a mode"), "{error}");
    // The same result with the mode in the list passes.
    let files = vec![file("a.txt", PatchChange::Modified, REG, EXE)];
    assert_eq!(check(&base(), &after, files), Ok(()));
}

#[test]
fn a_new_link_is_a_mismatch_even_when_listed() {
    let mut after = base();
    after.push(entry(TreeMode::Symlink, "keys", 'e', 9));
    let files = vec![file(
        "keys",
        PatchChange::Added,
        None,
        Some(TreeMode::Symlink),
    )];
    let error = check(&base(), &after, files).unwrap_err();
    assert!(error.contains("link"), "{error}");
}

#[test]
fn a_result_blob_over_the_bound_is_a_mismatch() {
    let after = vec![
        entry(TreeMode::Regular, "a.txt", 'c', APPLIED_BLOB_MAX_BYTES + 1),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ];
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    let error = check(&base(), &after, files).unwrap_err();
    assert!(error.contains("256 MiB"), "{error}");
    let after = vec![
        entry(TreeMode::Regular, "a.txt", 'c', APPLIED_BLOB_MAX_BYTES),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ];
    let files = vec![file("a.txt", PatchChange::Modified, REG, REG)];
    assert_eq!(check(&base(), &after, files), Ok(()));
}

#[test]
fn a_tree_other_than_the_guests_is_a_mismatch() {
    let after = vec![
        entry(TreeMode::Regular, "a.txt", 'c', 7),
        entry(TreeMode::Regular, "b.txt", 'b', 6),
    ];
    let validated = ValidatedPatch {
        files: vec![file("a.txt", PatchChange::Modified, REG, REG)],
    };
    let error = check_result(FORMAT, &base(), &after, &validated, &tree_of(&base())).unwrap_err();
    assert_eq!(error.code(), "patch_tree_mismatch");
}
