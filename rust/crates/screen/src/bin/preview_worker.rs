//! Single-use preview decoder. The authenticated parent supplies codec, width
//! and height as arguments, then one bounded image on stdin, followed by EOF.
//! Accept stdout only on success and at exactly width * height * 4 bytes.
//! This process has no access to control keys through its protocol. A launcher
//! still needs to sandbox the process, clear inherited handles/environment,
//! and impose its own wall-clock and memory ceilings.
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::io::{Cursor, Read, Write};
use std::process::ExitCode;
use std::time::Duration;

fn decode() -> Option<()> {
    let mut args = std::env::args().skip(1);
    let codec = match args.next()?.as_str() {
        "png" => ImageFormat::Png,
        "jpeg" => ImageFormat::Jpeg,
        _ => return None,
    };
    let width: u32 = args.next()?.parse().ok()?;
    let height: u32 = args.next()?.parse().ok()?;
    if args.next().is_some() || !(1..=1920).contains(&width) || !(1..=1080).contains(&height) {
        return None;
    }
    const MAX_INPUT: u64 = 4 * 1024 * 1024;
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    std::io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_INPUT {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(32 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(&bytes[..]), codec);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    if decoder.dimensions() != (width, height) || decoder.total_bytes() > 8 * 1024 * 1024 {
        return None;
    }
    let pixels = zeroize::Zeroizing::new(
        DynamicImage::from_decoder(decoder)
            .ok()?
            .into_rgba8()
            .into_raw(),
    );
    if pixels.len() != (width * height * 4) as usize {
        return None;
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&pixels).ok()?;
    out.flush().ok()
}

fn main() -> ExitCode {
    // Includes a stalled stdin, a pathological decode and a blocked reader.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        std::process::exit(2);
    });
    if decode().is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
