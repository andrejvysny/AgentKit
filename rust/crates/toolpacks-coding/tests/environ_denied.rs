//! The marker scan over a real process that denies reads of its environ.
//!
//! A binary of its own: while that process lives it is a genuine suspect for
//! every scan of this user, so it must not run beside tests that expect a
//! clean scan.
#![cfg(target_os = "linux")]

use std::io::{BufRead as _, BufReader, ErrorKind};
use std::process::{Command, Stdio};

use agentkit_toolpacks_coding::process_tree::{EXEC_ID_ENV, find_marked_processes_outcome};

const CHILD: &str = "AGENTKIT_TEST_NON_DUMPABLE_CHILD";

/// Not a test of its own: the child process of the next test. It denies
/// reads of its environ, reports that, and waits to be killed.
#[test]
fn non_dumpable_child_process() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    agentkit_sys::set_non_dumpable().expect("non-dumpable");
    println!("{CHILD} ready");
    std::thread::sleep(std::time::Duration::from_secs(60));
}

/// A privileged caller (root) may read the environ anyway and then has to
/// find the mark. Every other caller has to report the suspect.
#[tokio::test]
async fn a_marked_process_that_denies_its_environ_is_a_suspect() {
    let exec_id = format!("{}:non-dumpable-child", std::process::id());
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "non_dumpable_child_process", "--nocapture"])
        .env(CHILD, "1")
        .env(EXEC_ID_ENV, &exec_id)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");
    let pid = child.id() as i32;
    let ready = BufReader::new(child.stdout.take().expect("child stdout"))
        .lines()
        .map_while(Result::ok)
        .any(|line| line.contains("ready"));
    let environ = std::fs::read(format!("/proc/{pid}/environ"));
    let found = find_marked_processes_outcome(&exec_id, None).await;
    child.kill().expect("kill child");
    child.wait().expect("reap child");
    assert!(ready, "the child never became non-dumpable");
    let (marked, suspects) = found.expect("linux scans");
    match environ {
        Ok(_) => assert_eq!(marked, vec![pid]),
        Err(error) => {
            assert_eq!(error.kind(), ErrorKind::PermissionDenied);
            assert!(marked.is_empty(), "{marked:?}");
            assert!(suspects.contains(&pid), "{pid} not in {suspects:?}");
        }
    }
}
