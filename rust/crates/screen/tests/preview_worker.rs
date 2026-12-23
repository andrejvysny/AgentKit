#![cfg(feature = "preview-worker")]
use image::{ImageEncoder, codecs::png::PngEncoder};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn command(codec: &str, width: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit-preview-worker"));
    cmd.env_clear()
        .args([codec, width, "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    cmd
}

fn run(codec: &str, width: &str, data: &[u8]) -> std::process::Output {
    let mut child = command(codec, width).spawn().unwrap();
    let _ = child.stdin.take().unwrap().write_all(data);
    child.wait_with_output().unwrap()
}

#[test]
fn rejects_malformed_oversized_and_mismatched_images_without_output() {
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&[3, 4, 5, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    for output in [
        run("png", "1", &png[..16]),
        run("jpeg", "1", &png),
        run("png", "2", &png),
        run("png", "4294967295", &png),
        run("png", "1", &vec![0; 4 * 1024 * 1024 + 1]),
    ] {
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let output = run("png", "1", &png);
    assert!(output.status.success());
    assert_eq!(output.stdout, [3, 4, 5, 255]);
}

#[test]
fn stalled_input_expires_in_a_separate_process() {
    let mut child = command("png", "1").spawn().unwrap();
    let _held_open = child.stdin.take().unwrap();
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(2));
            break;
        }
        if started.elapsed().as_secs() >= 10 {
            let _ = child.kill();
            let _ = child.wait();
            panic!("decoder failed to expire");
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}
