//! Tests of the staging tree's removal.

use agentkit_sys::open_dir_nofollow;

use super::remove_tree;

#[test]
fn a_staging_tree_is_removed_without_following_links() {
    let scratch = tempfile::tempdir().unwrap();
    let outside = scratch.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), b"k").unwrap();
    let staging = scratch.path().join("staging");
    std::fs::create_dir_all(staging.join("a/b")).unwrap();
    std::fs::write(staging.join("a/b/f"), b"f").unwrap();
    std::os::unix::fs::symlink(&outside, staging.join("a/link")).unwrap();
    let parent = open_dir_nofollow(scratch.path()).unwrap();
    remove_tree(&parent, "staging").unwrap();
    assert!(!staging.exists());
    assert!(
        outside.join("keep").is_file(),
        "a link's target is left alone"
    );
}
