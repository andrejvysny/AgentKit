//! Tests of how ripgrep's output is cut and rewritten.

use super::{Cut, Kept, Records};

fn cut(offset: u64, head_limit: Option<u64>, max_bytes: u64) -> Cut {
    Cut {
        offset,
        head_limit,
        max_bytes,
    }
}

#[test]
fn paths_are_rewritten_below_the_root() {
    let mut kept = Kept::new(Records::Lines, cut(0, None, 1 << 20), "src");
    assert!(!kept.push(b"./a.rs\x003:let x\n./b/c.rs\x001-ctx\n--\n"));
    kept.finish();
    assert_eq!(kept.out, b"src/a.rs:3:let x\nsrc/b/c.rs:1-ctx\n--\n");
    let mut kept = Kept::new(Records::NulPaths, cut(0, None, 1 << 20), "");
    assert!(!kept.push(b"./a\nb\x00./c\x00"));
    assert_eq!(kept.out, b"a\nb\x00c\x00");
}

#[test]
fn records_split_across_reads_are_kept_whole() {
    let mut kept = Kept::new(Records::Paths, cut(0, None, 1 << 20), "d");
    assert!(!kept.push(b"./on"));
    assert!(!kept.push(b"e\x00./tw"));
    kept.finish();
    assert_eq!(kept.out, b"d/one\nd/tw\n");
}

#[test]
fn offset_head_limit_and_bytes_cut_the_output() {
    let mut kept = Kept::new(Records::Lines, cut(1, Some(1), 1 << 20), "");
    assert!(kept.push(b"./a\x001:x\n./a\x002:y\n./a\x003:z\n"));
    assert_eq!(
        (kept.out.as_slice(), kept.truncated),
        (&b"a:2:y\n"[..], true)
    );
    let mut kept = Kept::new(Records::Lines, cut(0, None, 8), "");
    assert!(kept.push(b"./a\x001:x\n./a\x002:y\n"));
    assert_eq!(
        (kept.out.as_slice(), kept.truncated),
        (&b"a:1:x\n"[..], true)
    );
}

#[test]
fn one_endless_record_stops_the_read() {
    let mut kept = Kept::new(Records::Lines, cut(0, None, 16), "");
    assert!(kept.push(&vec![b'x'; 8192]));
    assert!(kept.truncated && kept.out.is_empty());
}
