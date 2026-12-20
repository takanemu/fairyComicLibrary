use std::{io::Cursor, process::Command};

#[test]
fn import_worker_counts_and_extracts_webp_from_seven_z() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let archive_path = directory.path().join("comic.7z");
    let thumbnail_path = directory.path().join("thumbnail.webp");
    let mut webp = Vec::new();
    image::DynamicImage::new_rgb8(16, 24)
        .write_to(&mut Cursor::new(&mut webp), image::ImageFormat::WebP)
        .expect("encode WebP");
    let mut writer = sevenz_rust::SevenZWriter::create(&archive_path).expect("create 7z");
    let mut entry = sevenz_rust::SevenZArchiveEntry::new();
    entry.name = "001.webp".to_string();
    entry.has_stream = true;
    writer
        .push_archive_entry(entry, Some(Cursor::new(webp)))
        .expect("write");
    writer.finish().expect("finish");

    let binary = env!("CARGO_BIN_EXE_fairy-comic-library");
    let count = Command::new(binary)
        .arg("--import-worker")
        .arg("count")
        .arg(&archive_path)
        .arg("7z")
        .arg("")
        .output()
        .expect("run worker");
    assert!(
        count.status.success(),
        "{}",
        String::from_utf8_lossy(&count.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "1");

    let cover = Command::new(binary)
        .arg("--import-worker")
        .arg("cover")
        .arg(&archive_path)
        .arg("7z")
        .arg(&thumbnail_path)
        .output()
        .expect("run worker");
    assert!(
        cover.status.success(),
        "{}",
        String::from_utf8_lossy(&cover.stderr)
    );
    let image = image::open(&thumbnail_path).expect("decode thumbnail");
    assert_eq!((image.width(), image.height()), (400, 600));
}
