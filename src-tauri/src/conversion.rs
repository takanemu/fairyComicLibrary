use image::{metadata::Orientation, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use zip::ZipArchive;

const DATABASE: &str = "database/library.sqlite3";
const MAX_IMAGE_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_IMAGE_WIDTH: u32 = 20_000;
const MAX_IMAGE_HEIGHT: u32 = 30_000;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
const AVIF_QUALITY: u8 = 70;
const SVT_MAX_WIDTH: u32 = 16_384;
const SVT_MAX_HEIGHT: u32 = 8_704;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
static RECOVERY_COPY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertProgress {
    pub phase: &'static str,
    pub done_entries: u64,
    pub total_entries: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current_name: Option<String>,
    pub cancellable: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ConvertOutcome {
    #[serde(rename_all = "camelCase")]
    Converted {
        archive_id: String,
        relative_path: String,
        original_size: u64,
        new_size: u64,
        converted_images: u64,
        unchanged_entries: u64,
        warning: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Duplicate {
        archive_id: String,
        relative_path: String,
    },
    #[serde(rename_all = "camelCase")]
    NotSmaller {
        original_size: u64,
        new_size: u64,
    },
    Cancelled,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairProgress {
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
    pub current_id: Option<String>,
}

struct Reporter<'a> {
    sink: &'a mut dyn FnMut(ConvertProgress),
    last_sent: Option<Instant>,
    finalizing: bool,
}

impl Reporter<'_> {
    // 工程の切り替えは間引かず、画像ごとの更新だけを間引く。
    fn send(&mut self, progress: ConvertProgress, force: bool) {
        self.finalizing |= progress.phase == "finalize";
        let due = self
            .last_sent
            .is_none_or(|sent| sent.elapsed() >= PROGRESS_INTERVAL);
        if force || due {
            (self.sink)(progress);
            self.last_sent = Some(Instant::now());
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    original_filename: String,
    original_path: Option<String>,
    relative_path: String,
    format: String,
    file_size: i64,
    page_count: Option<u64>,
    thumbnail_relative_path: Option<String>,
    is_favorite: i64,
    imported_at: String,
    converted_from: Option<String>,
    last_read_at: Option<String>,
    read_count: i64,
    revision: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct RecoveryJournal {
    version: u32,
    old_id: String,
    new_id: String,
    record: Record,
    new_filename: String,
    new_archive_relative_path: String,
    new_thumbnail_relative_path: String,
    new_size: u64,
}

struct PlanItem {
    index: usize,
    name: String,
    size: u64,
    avif_name: Option<String>,
}

struct Expected {
    name: String,
    size: u64,
    is_avif: bool,
}

fn is_archive_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn load_record(connection: &Connection, archive_id: &str) -> Result<Record, String> {
    if !is_archive_id(archive_id) {
        return Err("アーカイブIDが不正です。".to_string());
    }
    connection
        .query_row(
            "SELECT original_filename, original_path, relative_path, format, file_size,
                    page_count, thumbnail_relative_path, is_favorite, imported_at,
                    converted_from, last_read_at, read_count, revision
             FROM archives WHERE archive_id = ?1",
            [archive_id],
            |row| {
                Ok(Record {
                    original_filename: row.get(0)?,
                    original_path: row.get(1)?,
                    relative_path: row.get(2)?,
                    format: row.get(3)?,
                    file_size: row.get(4)?,
                    page_count: row
                        .get::<_, Option<i64>>(5)?
                        .map(|count| count.max(0) as u64),
                    thumbnail_relative_path: row.get(6)?,
                    is_favorite: row.get(7)?,
                    imported_at: row.get(8)?,
                    converted_from: row.get(9)?,
                    last_read_at: row.get(10)?,
                    read_count: row.get(11)?,
                    revision: row.get(12)?,
                })
            },
        )
        .map_err(|_| "対象のアーカイブが見つかりません。".to_string())
}

fn is_safe_relative(path: &str) -> bool {
    crate::maintenance::is_safe_relative(path)
}

fn lowercase_extension(name: &str) -> Option<String> {
    Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

// PNG/JPEGだけを変換対象にする。変換後の名前が他のエントリーと衝突する場合は変換しない。
fn plan_entries(archive: &mut ZipArchive<File>) -> Result<Vec<PlanItem>, String> {
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "アーカイブのエントリー数が上限（{MAX_ARCHIVE_ENTRIES}件）を超えています。"
        ));
    }
    let mut items = Vec::new();
    let mut taken = HashSet::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("ZIP内のエントリーを読み込めませんでした: {error}"))?;
        if entry.is_dir() {
            continue;
        }
        if entry.enclosed_name().is_none() {
            return Err(format!(
                "安全でないパスのエントリーがあるため変換できません: {}",
                entry.name()
            ));
        }
        taken.insert(entry.name().to_lowercase());
        items.push(PlanItem {
            index,
            name: entry.name().to_string(),
            size: entry.size(),
            avif_name: None,
        });
    }
    for item in &mut items {
        let convertible = matches!(
            lowercase_extension(&item.name).as_deref(),
            Some("png" | "jpg" | "jpeg")
        ) && item.size > 0
            && item.size <= MAX_IMAGE_ENTRY_BYTES;
        if !convertible {
            continue;
        }
        let target = Path::new(&item.name)
            .with_extension("avif")
            .to_string_lossy()
            .replace('\\', "/");
        if taken.insert(target.to_lowercase()) {
            item.avif_name = Some(target);
        }
    }
    Ok(items)
}

fn has_only_webp_images(plan: &[PlanItem]) -> bool {
    let mut images = plan
        .iter()
        .filter(|item| crate::thumbnails::is_page_image(&item.name))
        .peekable();
    images.peek().is_some()
        && images.all(|item| lowercase_extension(&item.name).as_deref() == Some("webp"))
}

fn is_animated_png(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return false;
    }
    let mut position = 8;
    while position + 8 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[position],
            bytes[position + 1],
            bytes[position + 2],
            bytes[position + 3],
        ]) as usize;
        match &bytes[position + 4..position + 8] {
            b"acTL" => return true,
            b"IDAT" => return false,
            _ => {}
        }
        position = match position.checked_add(12 + length) {
            Some(next) => next,
            None => return false,
        };
    }
    false
}

fn decode_with_orientation(bytes: &[u8]) -> Result<DynamicImage, String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("画像形式を判定できませんでした: {error}"))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("画像を開けませんでした: {error}"))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_WIDTH);
    limits.max_image_height = Some(MAX_IMAGE_HEIGHT);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    decoder
        .set_limits(limits)
        .map_err(|error| format!("画像のデコード上限を超えています: {error}"))?;
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|error| format!("画像をデコードできませんでした: {error}"))?;
    image.apply_orientation(orientation);
    Ok(image)
}

struct AvifTempFiles {
    input: PathBuf,
    output: PathBuf,
}

impl AvifTempFiles {
    fn create(directory: &Path, archive_id: &str, index: usize) -> Result<(Self, File), String> {
        for nonce in 0..128 {
            let prefix = format!("{archive_id}.{}.{index}.{nonce}", std::process::id());
            let input = directory.join(format!("{prefix}.input.png"));
            let output = directory.join(format!("{prefix}.output.avif"));
            if output.exists() {
                continue;
            }
            match OpenOptions::new().write(true).create_new(true).open(&input) {
                Ok(file) => return Ok((Self { input, output }, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "AVIF変換用の一時画像を作成できませんでした: {error}"
                    ));
                }
            }
        }
        Err("AVIF変換用の一時ファイル名を確保できませんでした。".to_string())
    }
}

impl Drop for AvifTempFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.input);
        let _ = fs::remove_file(&self.output);
    }
}

// 変換できない画像（アニメーション・破損・上限超過）は None を返し、そのままコピーする。
fn encode_avif(
    bytes: &[u8],
    speed: u8,
    staging_directory: &Path,
    archive_id: &str,
    index: usize,
    cancel: &AtomicBool,
    encode: &mut dyn FnMut(&Path, &Path, u8) -> Result<(), String>,
) -> Result<Option<Vec<u8>>, String> {
    if is_animated_png(bytes) {
        return Ok(None);
    }
    let Ok(image) = decode_with_orientation(bytes) else {
        return Ok(None);
    };
    let (files, mut input_file) = AvifTempFiles::create(staging_directory, archive_id, index)?;
    image
        .write_to(&mut input_file, ImageFormat::Png)
        .map_err(|error| format!("AVIF変換用のPNGを作成できませんでした: {error}"))?;
    input_file
        .sync_all()
        .map_err(|error| format!("AVIF変換用のPNGを書き込めませんでした: {error}"))?;
    drop(input_file);

    let result = encode(&files.input, &files.output, speed).and_then(|()| {
        if cancel.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let output_size = fs::metadata(&files.output)
            .map_err(|error| format!("AVIFの出力を確認できませんでした: {error}"))?
            .len();
        if output_size >= bytes.len() as u64 {
            return Ok(None);
        }
        let output = fs::read(&files.output)
            .map_err(|error| format!("AVIFの出力を読み込めませんでした: {error}"))?;
        if output.len() < 12 || &output[4..12] != b"ftypavif" {
            return Err("有効なAVIF画像が出力されませんでした。".to_string());
        }
        Ok(Some(output))
    });
    match result {
        // ImageMagickは任意の依存のため、失敗した画像は元のまま格納する。
        Err(error) if exceeds_svt_limit(image.width(), image.height()) => {
            eprintln!("寸法超過の画像をAVIFへ変換できませんでした: {error}");
            Ok(None)
        }
        result => result,
    }
}

fn exceeds_svt_limit(width: u32, height: u32) -> bool {
    width > SVT_MAX_WIDTH || height > SVT_MAX_HEIGHT
}

fn imagemagick_command(program: &str) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    // AppImage同梱のライブラリをシステムのImageMagickに読み込ませない。
    command
        .env_remove("LD_LIBRARY_PATH")
        .stdin(std::process::Stdio::null());
    command
}

// ImageMagick 7は`magick`、6は`convert`。
const IMAGEMAGICK_PROGRAMS: [&str; 2] = ["magick", "convert"];

fn imagemagick_available() -> bool {
    for program in IMAGEMAGICK_PROGRAMS {
        match imagemagick_command(program).arg("-version").output() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            result => return result.is_ok_and(|output| output.status.success()),
        }
    }
    false
}

pub fn count_images_requiring_imagemagick(root: &Path, archive_id: &str) -> Result<u64, String> {
    if imagemagick_available() {
        return Ok(0);
    }
    count_oversized_images(root, archive_id)
}

fn count_oversized_images(root: &Path, archive_id: &str) -> Result<u64, String> {
    if !is_archive_id(archive_id) {
        return Err("アーカイブIDが不正です。".to_string());
    }
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = load_record(&connection, archive_id)?;
    if !is_safe_relative(&record.relative_path) {
        return Err("アーカイブの保存先パスが不正です。".to_string());
    }
    let file = File::open(root.join(&record.relative_path))
        .map_err(|error| format!("ZIPアーカイブを開けませんでした: {error}"))?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| format!("ZIPアーカイブが不正です: {error}"))?;
    let mut count = 0;
    for item in plan_entries(&mut archive)? {
        if item.avif_name.is_none() {
            continue;
        }
        let mut bytes = Vec::new();
        archive
            .by_index(item.index)
            .map_err(|error| format!("ZIP内のエントリーを展開できませんでした: {error}"))?
            .take(MAX_IMAGE_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("ZIP内の画像を展開できませんでした: {error}"))?;
        if !is_animated_png(&bytes) && needs_imagemagick(&bytes) {
            count += 1;
        }
    }
    Ok(count)
}

// ヘッダーだけで判定する。デコード上限を超える画像は、元々変換しないので数えない。
fn needs_imagemagick(bytes: &[u8]) -> bool {
    let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let Ok(mut decoder) = reader.into_decoder() else {
        return false;
    };
    let (mut width, mut height) = decoder.dimensions();
    if width > MAX_IMAGE_WIDTH
        || height > MAX_IMAGE_HEIGHT
        || decoder.total_bytes() > MAX_DECODE_BYTES
    {
        return false;
    }
    if matches!(
        decoder.orientation(),
        Ok(Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH)
    ) {
        std::mem::swap(&mut width, &mut height);
    }
    exceeds_svt_limit(width, height)
}

fn run_imagemagick(input: &Path, output: &Path, speed: u8) -> Result<(), String> {
    let (Some(directory), Some(input), Some(output)) =
        (input.parent(), input.file_name(), output.file_name())
    else {
        return Err("AVIF変換用の一時ファイルのパスが不正です。".to_string());
    };
    let mut input_argument = std::ffi::OsString::from("png:");
    input_argument.push(input);
    let mut output_argument = std::ffi::OsString::from("avif:");
    output_argument.push(output);

    for program in IMAGEMAGICK_PROGRAMS {
        let status = imagemagick_command(program)
            .current_dir(directory)
            .arg(&input_argument)
            .args(["-define", &format!("heic:speed={}", speed.min(9))])
            .args(["-define", "heic:chroma=420"])
            .args(["-quality", &AVIF_QUALITY.to_string()])
            .arg(&output_argument)
            .status();
        match status {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                return Err(format!(
                    "ImageMagickのAVIFエンコードに失敗しました（終了コード: {:?}）。",
                    status.code()
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("ImageMagickを実行できませんでした: {error}")),
        }
    }
    Err("ImageMagickが見つかりません。".to_string())
}

pub fn run_avifenc(
    app: &tauri::AppHandle,
    input: &Path,
    output: &Path,
    speed: u8,
) -> Result<(), String> {
    let (width, height) = image::image_dimensions(input)
        .map_err(|error| format!("AVIF変換用のPNGを確認できませんでした: {error}"))?;
    if exceeds_svt_limit(width, height) {
        return run_imagemagick(input, output, speed);
    }
    let command = tauri_plugin_shell::ShellExt::shell(app)
        .sidecar("avifenc")
        .map_err(|error| format!("同梱avifencを起動できません: {error}"))?
        .args([
            "--codec",
            "svt",
            "--yuv",
            "420",
            "--qcolor",
            &AVIF_QUALITY.to_string(),
            "--qalpha",
            &AVIF_QUALITY.to_string(),
            "--speed",
            &speed.to_string(),
        ])
        .args(["--no-overwrite"])
        .arg(input)
        .arg(output);
    let status = tauri::async_runtime::block_on(command.status())
        .map_err(|error| format!("avifencを実行できませんでした: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "avifencのAVIFエンコードに失敗しました（終了コード: {:?}）。",
            status.code()
        ))
    }
}

fn new_entry(name: &str) -> sevenz_rust::SevenZArchiveEntry {
    let mut entry = sevenz_rust::SevenZArchiveEntry::new();
    entry.name = name.to_string();
    entry.has_stream = true;
    entry
}

fn hash_file(path: &Path) -> Result<String, String> {
    hash_file_with_cancel(path, None)
}

fn hash_file_with_cancel(path: &Path, cancel: Option<&AtomicBool>) -> Result<String, String> {
    let mut reader = BufReader::new(
        File::open(path).map_err(|error| format!("変換結果を開けませんでした: {error}"))?,
    );
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        if let Some(cancel) = cancel {
            crate::repository::check_cancel(cancel)?;
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("変換結果を読み取れませんでした: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

// 書き出した7zを開き直し、エントリー名・順序・サイズ・内容の読み取り（CRC検証）・AVIFの形式を確認する。
fn verify_output(path: &Path, expected: &[Expected]) -> Result<(), String> {
    let mut reader = sevenz_rust::SevenZReader::open(path, sevenz_rust::Password::empty())
        .map_err(|error| format!("変換結果の7zを開き直せませんでした: {error}"))?;
    let actual: Vec<&str> = reader
        .archive()
        .files
        .iter()
        .filter(|entry| !entry.is_directory())
        .map(|entry| entry.name())
        .collect();
    let wanted: Vec<&str> = expected.iter().map(|entry| entry.name.as_str()).collect();
    if actual != wanted {
        return Err("変換結果のエントリー一覧が元と一致しません。".to_string());
    }

    let mut streamed = expected.iter().filter(|entry| entry.size > 0);
    reader
        .for_each_entries(|entry, content| {
            let Some(want) = streamed.next() else {
                return Err(sevenz_rust::Error::other("余分なエントリーがあります"));
            };
            let mut header = [0_u8; 12];
            let mut filled = 0;
            while filled < header.len() {
                let read = content.read(&mut header[filled..])?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            let rest = io::copy(content, &mut io::sink())?;
            if entry.name() != want.name || filled as u64 + rest != want.size {
                return Err(sevenz_rust::Error::other(format!(
                    "エントリーの内容が一致しません: {}",
                    want.name
                )));
            }
            if want.is_avif && !(filled == header.len() && &header[4..12] == b"ftypavif") {
                return Err(sevenz_rust::Error::other(format!(
                    "AVIF画像として読み取れません: {}",
                    want.name
                )));
            }
            Ok(true)
        })
        .map_err(|error| format!("変換結果を検証できませんでした: {error}"))?;
    if streamed.next().is_some() {
        return Err("変換結果にエントリーが不足しています。".to_string());
    }
    Ok(())
}

pub fn convert_archive(
    root: &Path,
    archive_id: &str,
    avif_speed: u8,
    cancel: &AtomicBool,
    encode: &mut dyn FnMut(&Path, &Path, u8) -> Result<(), String>,
    progress: &mut dyn FnMut(ConvertProgress),
) -> Result<ConvertOutcome, String> {
    if !(1..=10).contains(&avif_speed) {
        return Err("AVIF速度は1〜10で指定してください。".to_string());
    }
    if !is_archive_id(archive_id) {
        return Err("アーカイブIDが不正です。".to_string());
    }
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = load_record(&connection, archive_id)?;
    let extension = match record.format.as_str() {
        "zip" => "7z",
        "cbz" => "cb7",
        other => return Err(format!("ZIP/CBZ以外は変換できません: {other}")),
    };
    if !is_safe_relative(&record.relative_path) {
        return Err("アーカイブの保存先パスが不正です。".to_string());
    }
    let source_path = root.join(&record.relative_path);
    if !recovery_file(root, &source_path)? {
        return Err(format!(
            "アーカイブ本体が見つかりません（{}）。",
            record.relative_path
        ));
    }

    let staging_directory = root.join("archives/.staging");
    let staging = staging_directory.join(format!("{archive_id}.convert.part"));
    recovery_file(root, &staging)?;
    fs::create_dir_all(&staging_directory)
        .map_err(|error| format!("変換用一時ディレクトリを作成できませんでした: {error}"))?;
    // import_lock で排他済みのため、残っている一時ファイルは前回の中断の残骸であり削除してよい。
    remove_file_if_present(&staging)?;

    let mut reporter = Reporter {
        sink: progress,
        last_sent: None,
        finalizing: false,
    };
    let result = run_conversion(
        root,
        &connection,
        archive_id,
        &record,
        extension,
        &source_path,
        &staging,
        avif_speed,
        cancel,
        encode,
        &mut reporter,
    );
    if matches!(
        result,
        Ok(ConvertOutcome::Cancelled
            | ConvertOutcome::NotSmaller { .. }
            | ConvertOutcome::Duplicate { .. })
    ) || (result.is_err() && !reporter.finalizing)
    {
        let _ = fs::remove_file(&staging);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_conversion(
    root: &Path,
    connection: &Connection,
    archive_id: &str,
    record: &Record,
    extension: &str,
    source_path: &Path,
    staging: &Path,
    avif_speed: u8,
    cancel: &AtomicBool,
    encode: &mut dyn FnMut(&Path, &Path, u8) -> Result<(), String>,
    reporter: &mut Reporter,
) -> Result<ConvertOutcome, String> {
    let mut state = ConvertProgress {
        phase: "analyze",
        done_entries: 0,
        total_entries: 0,
        done_bytes: 0,
        total_bytes: 0,
        current_name: None,
        cancellable: true,
    };
    reporter.send(state.clone(), true);

    let file = File::open(source_path)
        .map_err(|error| format!("ZIPアーカイブを開けませんでした: {error}"))?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| format!("ZIPアーカイブが不正です: {error}"))?;
    let plan = plan_entries(&mut archive)?;
    if plan.is_empty() {
        return Err("変換できるファイルがアーカイブ内にありません。".to_string());
    }
    let webp_only = has_only_webp_images(&plan);
    state.phase = "convert";
    state.total_entries = plan.len() as u64;
    state.total_bytes = plan.iter().map(|item| item.size).sum();
    reporter.send(state.clone(), true);

    let mut writer = sevenz_rust::SevenZWriter::create(staging)
        .map_err(|error| format!("変換用の7zを作成できませんでした: {error}"))?;
    let mut expected = Vec::with_capacity(plan.len());
    let (mut converted, mut unchanged) = (0_u64, 0_u64);

    for item in &plan {
        if cancel.load(Ordering::SeqCst) {
            return Ok(ConvertOutcome::Cancelled);
        }
        state.current_name = Some(item.name.clone());
        reporter.send(state.clone(), false);

        let mut entry = archive
            .by_index(item.index)
            .map_err(|error| format!("ZIP内のエントリーを展開できませんでした: {error}"))?;
        let write_error = |error: sevenz_rust::Error| {
            format!("7zへ書き込めませんでした ({}): {error}", item.name)
        };

        let mut handled = false;
        if let Some(avif_name) = &item.avif_name {
            let mut bytes = Vec::with_capacity(item.size as usize);
            (&mut entry)
                .take(MAX_IMAGE_ENTRY_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| {
                    format!("ZIP内の画像を展開できませんでした ({}): {error}", item.name)
                })?;
            match encode_avif(
                &bytes,
                avif_speed,
                &staging.parent().expect("staging path has a parent"),
                archive_id,
                item.index,
                cancel,
                encode,
            )? {
                Some(avif) if avif.len() < bytes.len() => {
                    let written = writer
                        .push_archive_entry(new_entry(avif_name), Some(Cursor::new(&avif)))
                        .map_err(write_error)?;
                    expected.push(Expected {
                        name: avif_name.clone(),
                        size: written.size(),
                        is_avif: true,
                    });
                    converted += 1;
                }
                Some(_) | None => {
                    let written = writer
                        .push_archive_entry(new_entry(&item.name), Some(Cursor::new(&bytes)))
                        .map_err(write_error)?;
                    expected.push(Expected {
                        name: item.name.clone(),
                        size: written.size(),
                        is_avif: false,
                    });
                    unchanged += 1;
                }
            }
            handled = true;
        }
        if !handled {
            let written = writer
                .push_archive_entry(new_entry(&item.name), Some(&mut entry))
                .map_err(write_error)?;
            expected.push(Expected {
                name: item.name.clone(),
                size: written.size(),
                is_avif: false,
            });
            unchanged += 1;
        }
        state.done_entries += 1;
        state.done_bytes += item.size;
        reporter.send(state.clone(), false);
    }

    state.phase = "write";
    state.current_name = None;
    reporter.send(state.clone(), true);
    writer
        .finish()
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("7zを書き出せませんでした: {error}"))?;
    drop(archive);

    let original_size = fs::metadata(source_path)
        .map_err(|error| format!("元のアーカイブを確認できませんでした: {error}"))?
        .len();
    let new_size = fs::metadata(staging)
        .map_err(|error| format!("変換結果を確認できませんでした: {error}"))?
        .len();
    if new_size >= original_size && !webp_only {
        return Ok(ConvertOutcome::NotSmaller {
            original_size,
            new_size,
        });
    }
    if cancel.load(Ordering::SeqCst) {
        return Ok(ConvertOutcome::Cancelled);
    }

    state.phase = "verify";
    reporter.send(state.clone(), true);
    verify_output(staging, &expected)?;
    if cancel.load(Ordering::SeqCst) {
        return Ok(ConvertOutcome::Cancelled);
    }

    // ここから先はファイルとDBを入れ替えるため、中断できない。
    state.phase = "finalize";
    state.cancellable = false;
    reporter.send(state.clone(), true);
    crate::repository::set_health_block(root)?;
    let result = finalize(
        root,
        connection,
        archive_id,
        record,
        extension,
        source_path,
        staging,
        (original_size, new_size, converted, unchanged),
    );
    match result {
        Ok(mut outcome) => {
            if let ConvertOutcome::Converted {
                warning: Some(warning),
                ..
            } = &mut outcome
            {
                warning.push_str(" リポジトリを開き直すまで更新を停止します。");
                return Ok(outcome);
            }
            if let Err(error) = crate::repository::clear_health_block(root) {
                if let ConvertOutcome::Converted { warning, .. } = &mut outcome {
                    let message = format!(
                        "変換は完了しましたが、リポジトリの更新停止を解除できませんでした: {error}"
                    );
                    *warning = Some(match warning.take() {
                        Some(previous) => format!("{previous} {message}"),
                        None => message,
                    });
                } else {
                    return Err(error);
                }
            }
            Ok(outcome)
        }
        Err(error) => Err(format!(
            "{error}。リポジトリを開き直すまで更新を停止します。"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize(
    root: &Path,
    connection: &Connection,
    old_id: &str,
    record: &Record,
    extension: &str,
    source_path: &Path,
    staging: &Path,
    (original_size, new_size, converted, unchanged): (u64, u64, u64, u64),
) -> Result<ConvertOutcome, String> {
    let new_id = hash_file(staging)?;
    let existing: Option<String> = connection
        .query_row(
            "SELECT relative_path FROM archives WHERE archive_id = ?1 OR converted_from = ?1",
            [&new_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| format!("重複チェックに失敗しました: {error}"))?;
    if let Some(relative_path) = existing {
        return Ok(ConvertOutcome::Duplicate {
            archive_id: new_id,
            relative_path,
        });
    }

    let stem = Path::new(&record.original_filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| "元のファイル名から変換後の名前を作れませんでした。".to_string())?;
    let new_filename = format!("{stem}.{extension}");
    let archive_relative = format!("archives/{}/{}", &new_id[..2], new_filename);
    let archive_destination = root.join(&archive_relative);
    recovery_file(root, &archive_destination)?;
    // 前回の中断で同じ内容のファイルが既に配置されている場合は、それを有効なファイルとして採用する。
    let archive_already_placed =
        archive_hash_matches(root, &archive_destination, &new_id, None)?;
    if !archive_already_placed {
        ensure_absent(&archive_destination)?;
    }

    let thumbnail_relative = format!("thumbnails/{}/{}.webp", &new_id[..2], new_id);
    let thumbnail_destination = root.join(&thumbnail_relative);
    let thumbnail_staging_directory = root.join("thumbnails/.staging");
    let thumbnail_staging = thumbnail_staging_directory.join(format!("{new_id}.convert.part"));
    recovery_file(root, &thumbnail_staging)?;
    recovery_file(root, &thumbnail_destination)?;
    fs::create_dir_all(&thumbnail_staging_directory)
        .map_err(|error| format!("サムネイル用一時ディレクトリを作成できませんでした: {error}"))?;
    remove_file_if_present(&thumbnail_staging)?;
    let old_thumbnail = match record.thumbnail_relative_path.as_deref() {
        Some(path) => {
            let path = root.join(path);
            recovery_file(root, &path)?.then_some(path)
        }
        None => None,
    };
    // AVIFは表紙の再抽出に使えないため、既存のサムネイルを新しいIDの名前へ引き継ぐ。
    let thumbnail_ready = match &old_thumbnail {
        Some(path) => fs::copy(path, &thumbnail_staging)
            .map(|_| ())
            .map_err(|error| format!("サムネイルを引き継げませんでした: {error}")),
        None => {
            crate::thumbnails::create_thumbnail(source_path, &record.format, &thumbnail_staging)
        }
    };
    if let Err(error) = thumbnail_ready {
        let _ = fs::remove_file(&thumbnail_staging);
        return Err(error);
    }
    let recovery_thumbnail = thumbnail_backup(root, old_id);
    let backup_result = if recovery_file(root, &recovery_thumbnail)? {
        if hash_file(&recovery_thumbnail)? == hash_file(&thumbnail_staging)? {
            Ok(())
        } else {
            Err("既存のサムネイル回復コピーが現在の表紙と一致しません。".to_string())
        }
    } else {
        copy_durable(&thumbnail_staging, &recovery_thumbnail)
    };
    if let Err(error) = backup_result {
        let _ = fs::remove_file(&thumbnail_staging);
        return Err(format!(
            "変換前のサムネイル回復コピーを作成できませんでした: {error}"
        ));
    }

    let journal_path = match write_recovery_journal(
        root,
        &RecoveryJournal {
            version: 1,
            old_id: old_id.to_string(),
            new_id: new_id.clone(),
            record: record.clone(),
            new_filename: new_filename.clone(),
            new_archive_relative_path: archive_relative.clone(),
            new_thumbnail_relative_path: thumbnail_relative.clone(),
            new_size,
        },
    ) {
        Ok(path) => path,
        Err(error) => {
            let _ = fs::remove_file(&thumbnail_staging);
            return Err(error);
        }
    };

    if archive_already_placed {
        remove_file_if_present(staging)?;
    } else {
        place(staging, &archive_destination)?;
    }
    if recovery_file(root, &thumbnail_destination)? {
        if hash_file(&thumbnail_destination)? == hash_file(&thumbnail_staging)? {
            remove_file_if_present(&thumbnail_staging)?;
        } else {
            remove_file_if_present(&thumbnail_destination)?;
            place(&thumbnail_staging, &thumbnail_destination)?;
        }
    } else {
        place(&thumbnail_staging, &thumbnail_destination)?;
    }

    let registered = register(
        connection,
        old_id,
        &new_id,
        record,
        &new_filename,
        &archive_relative,
        &thumbnail_relative,
        new_size,
    );
    registered?;

    let mut leftovers = Vec::new();
    if let Err(error) = remove_file_if_present(source_path) {
        leftovers.push(format!("元のZIPを削除できませんでした: {error}"));
    }
    if leftovers.is_empty() {
        if let Some(path) = &old_thumbnail {
            if let Err(error) = remove_file_if_present(path) {
                leftovers.push(format!("旧サムネイルを削除できませんでした: {error}"));
            }
        }
    }
    if leftovers.is_empty() {
        if let Err(error) = remove_recovery_journal(&journal_path) {
            leftovers.push(format!("変換回復情報を削除できませんでした: {error}"));
        }
    }
    if leftovers.is_empty() {
        if let Err(error) = remove_file_if_present(&recovery_thumbnail) {
            leftovers.push(format!(
                "サムネイル回復コピーを削除できませんでした: {error}"
            ));
        }
    }

    Ok(ConvertOutcome::Converted {
        archive_id: new_id,
        relative_path: archive_relative,
        original_size,
        new_size,
        converted_images: converted,
        unchanged_entries: unchanged,
        warning: (!leftovers.is_empty()).then(|| {
            format!(
                "変換は完了しましたが、{} データを保全し、必要に応じてファイルシステムを点検してください。",
                leftovers.join(" ")
            )
        }),
    })
}

fn place(from: &Path, to: &Path) -> Result<(), String> {
    let directory: PathBuf = to
        .parent()
        .ok_or_else(|| "保存先を作成できませんでした。".to_string())?
        .to_path_buf();
    fs::create_dir_all(&directory)
        .and_then(|_| fs::hard_link(from, to))
        .map_err(|error| format!("ファイルを保存先へ配置できませんでした: {error}"))?;
    sync_file(to)?;
    sync_directory(&directory)?;
    remove_file_if_present(from)
}

fn ensure_absent(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(format!(
            "ファイルが既に存在するため上書きできません: {}",
            path.display()
        )),
        Err(error) => Err(format!(
            "{} を確認できませんでした: {error}",
            path.display()
        )),
    }
}

fn sync_file(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("{} を永続化できませんでした: {error}", path.display()))
}

fn sync_directory(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("{} を永続化できませんでした: {error}", path.display()))
}

// 新しい行の追加・タグとお気に入りの引き継ぎ・旧行の削除を1つのトランザクションで確定する。
#[allow(clippy::too_many_arguments)]
fn register(
    connection: &Connection,
    old_id: &str,
    new_id: &str,
    record: &Record,
    filename: &str,
    relative_path: &str,
    thumbnail_relative: &str,
    file_size: u64,
) -> Result<(), String> {
    let file_size = i64::try_from(file_size)
        .map_err(|_| "アーカイブのサイズがDBで扱える範囲を超えています。".to_string())?;
    let page_count = record
        .page_count
        .map(i64::try_from)
        .transpose()
        .map_err(|_| "ページ数がDBで扱える範囲を超えています。".to_string())?;
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("DBトランザクションを開始できませんでした: {error}"))?;
    let work = (|| -> rusqlite::Result<()> {
        transaction.execute(
            "INSERT INTO archives (
                archive_id, original_filename, original_path, relative_path, format,
                file_size, thumbnail_relative_path, is_favorite, imported_at, converted_from,
                page_count, last_read_at, read_count, revision
             ) VALUES (?1, ?2, ?3, ?4, '7z', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                new_id,
                filename,
                record.original_path,
                relative_path,
                file_size,
                thumbnail_relative,
                record.is_favorite,
                record.imported_at,
                old_id,
                page_count,
                record.last_read_at,
                record.read_count,
                record.revision,
            ],
        )?;
        transaction.execute(
            "INSERT INTO archive_tags (archive_id, tag_id)
             SELECT ?1, tag_id FROM archive_tags WHERE archive_id = ?2",
            params![new_id, old_id],
        )?;

        transaction.execute("DELETE FROM archive_tags WHERE archive_id = ?1", [old_id])?;
        transaction.execute("DELETE FROM archives WHERE archive_id = ?1", [old_id])?;
        Ok(())
    })();
    work.map_err(|error| format!("DBへ変換結果を記録できませんでした: {error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("DBへの記録を確定できませんでした: {error}"))
}

const RECOVERY_DIRECTORY: &str = "database/.conversion-recovery";

fn recovery_directory(root: &Path) -> PathBuf {
    root.join(RECOVERY_DIRECTORY)
}

fn thumbnail_backup(root: &Path, old_id: &str) -> PathBuf {
    recovery_directory(root).join(format!("{old_id}.thumbnail.webp"))
}

fn write_recovery_journal(root: &Path, journal: &RecoveryJournal) -> Result<PathBuf, String> {
    let directory = recovery_directory(root);
    fs::create_dir_all(&directory)
        .map_err(|error| format!("変換回復情報のディレクトリを作成できませんでした: {error}"))?;
    sync_directory(&root.join("database"))?;
    let destination = directory.join(format!("{}.json", journal.new_id));
    let temporary = directory.join(format!(
        "{}.{}.{}.tmp",
        journal.new_id,
        std::process::id(),
        RECOVERY_COPY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let serialized = serde_json::to_vec_pretty(journal)
        .map_err(|error| format!("変換回復情報を作成できませんでした: {error}"))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("変換回復情報を書き込めませんでした: {error}"))?;
    file.write_all(&serialized)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("変換回復情報を永続化できませんでした: {error}"))?;
    fs::hard_link(&temporary, &destination)
        .map_err(|error| format!("変換回復情報を確定できませんでした: {error}"))?;
    sync_directory(&directory)?;
    remove_file_if_present(&temporary)?;
    Ok(destination)
}

fn remove_recovery_journal(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    path.parent().map(sync_directory).unwrap_or_else(|| Ok(()))
}

fn row_exists(connection: &Connection, archive_id: &str) -> Result<bool, String> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM archives WHERE archive_id = ?1)",
            [archive_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|exists| exists != 0)
        .map_err(|error| format!("変換状態を確認できませんでした: {error}"))
}

fn recovery_file(root: &Path, path: &Path) -> Result<bool, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| format!("リポジトリ外のパスです: {}", path.display()))?;
    let relative = relative
        .to_str()
        .ok_or_else(|| "パスが不正です。".to_string())?;
    crate::maintenance::checked_file(root, relative)
}

fn archive_hash_matches(
    root: &Path,
    path: &Path,
    expected_id: &str,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    if !recovery_file(root, path)? {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            hash_file_with_cancel(path, cancel).map(|actual| actual == expected_id)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "{} を確認できませんでした: {error}",
            path.display()
        )),
    }
}

fn copy_durable(from: &Path, to: &Path) -> Result<(), String> {
    let directory = to
        .parent()
        .ok_or_else(|| "保存先ディレクトリを確認できませんでした。".to_string())?;
    fs::create_dir_all(directory)
        .map_err(|error| format!("保存先ディレクトリを作成できませんでした: {error}"))?;
    let mut input =
        File::open(from).map_err(|error| format!("復元元を読み取れませんでした: {error}"))?;
    let temporary = directory.join(format!(
        ".{}.{}.{}.recovery.part",
        to.file_name()
            .ok_or_else(|| "保存先名が不正です。".to_string())?
            .to_string_lossy(),
        std::process::id(),
        RECOVERY_COPY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|error| format!("復元用一時ファイルを作成できませんでした: {error}"))?;
    io::copy(&mut input, &mut output)
        .and_then(|_| output.sync_all())
        .map_err(|error| format!("ファイルを復元できませんでした: {error}"))?;
    fs::hard_link(&temporary, to)
        .map_err(|error| format!("復元先にファイルを配置できませんでした: {error}"))?;
    sync_directory(directory)?;
    remove_file_if_present(&temporary)
}

fn remove_file_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => path.parent().map(sync_directory).unwrap_or_else(|| Ok(())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{} を削除できませんでした: {error}",
            path.display()
        )),
    }
}

fn rollback_conversion(
    connection: &Connection,
    old_id: &str,
    new_id: &str,
    record: &Record,
) -> Result<(), String> {
    if !is_safe_relative(&record.relative_path) {
        return Err("旧アーカイブの保存先パスが不正です。".to_string());
    }
    if record
        .thumbnail_relative_path
        .as_deref()
        .is_some_and(|path| !is_safe_relative(path))
    {
        return Err("旧サムネイルの保存先パスが不正です。".to_string());
    }
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| format!("変換のロールバックを開始できませんでした: {error}"))?;
    let page_count = record
        .page_count
        .map(i64::try_from)
        .transpose()
        .map_err(|_| "ページ数がDBで扱える範囲を超えています。".to_string())?;
    let work = (|| -> rusqlite::Result<()> {
        transaction.execute(
            "INSERT INTO archives (
                archive_id, original_filename, original_path, relative_path, format,
                file_size, thumbnail_relative_path, is_favorite, imported_at, converted_from,
                page_count, last_read_at, read_count, revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                old_id,
                record.original_filename,
                record.original_path,
                record.relative_path,
                record.format,
                record.file_size,
                record.thumbnail_relative_path,
                record.is_favorite,
                record.imported_at,
                record.converted_from,
                page_count,
                record.last_read_at,
                record.read_count,
                record.revision,
            ],
        )?;
        transaction.execute(
            "INSERT INTO archive_tags (archive_id, tag_id)
             SELECT ?1, tag_id FROM archive_tags WHERE archive_id = ?2",
            params![old_id, new_id],
        )?;
        transaction.execute("DELETE FROM archive_tags WHERE archive_id = ?1", [new_id])?;
        transaction.execute("DELETE FROM archives WHERE archive_id = ?1", [new_id])?;
        Ok(())
    })();
    work.map_err(|error| format!("変換のDB状態を元に戻せませんでした: {error}"))?;
    transaction
        .commit()
        .map_err(|error| format!("変換のロールバックを確定できませんでした: {error}"))
}

fn restore_old_thumbnail_from_new(
    root: &Path,
    record: &Record,
    new_thumbnail_relative_path: &str,
) -> Result<(), String> {
    let Some(old_relative) = record.thumbnail_relative_path.as_deref() else {
        return Ok(());
    };
    if !is_safe_relative(old_relative) {
        return Err("旧サムネイルの保存先パスが不正です。".to_string());
    }
    let old_path = root.join(old_relative);
    if recovery_file(root, &old_path)? {
        return Ok(());
    }
    let new_path = root.join(new_thumbnail_relative_path);
    if !recovery_file(root, &new_path)? {
        return Ok(());
    }
    copy_durable(&new_path, &old_path)
}

fn create_recovery_thumbnail(
    root: &Path,
    archive: &Path,
    format: &str,
    archive_id: &str,
    relative_path: &str,
) -> Result<(), String> {
    if !is_safe_relative(relative_path) {
        return Err("サムネイルの保存先パスが不正です。".to_string());
    }
    let staging_directory = root.join("thumbnails/.staging");
    let staging = staging_directory.join(format!("{archive_id}.recovery.part"));
    recovery_file(root, &staging)?;
    fs::create_dir_all(&staging_directory).map_err(|error| {
        format!("サムネイル再作成用ディレクトリを作成できませんでした: {error}")
    })?;
    ensure_absent(&staging)?;
    if let Err(error) = crate::thumbnails::create_thumbnail(archive, format, &staging) {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }
    let destination = root.join(relative_path);
    recovery_file(root, &destination)?;
    place(&staging, &destination)
}

fn recover_journal(
    root: &Path,
    connection: &Connection,
    path: &Path,
    journal: &RecoveryJournal,
) -> Result<Vec<String>, String> {
    if journal.version != 1
        || !is_archive_id(&journal.old_id)
        || !is_archive_id(&journal.new_id)
        || !is_safe_relative(&journal.record.relative_path)
        || !is_safe_relative(&journal.new_archive_relative_path)
        || !is_safe_relative(&journal.new_thumbnail_relative_path)
    {
        return Err("変換回復情報の内容が不正です。".to_string());
    }

    let old_exists = row_exists(connection, &journal.old_id)?;
    let new_exists = row_exists(connection, &journal.new_id)?;
    let old_archive = root.join(&journal.record.relative_path);
    let new_archive = root.join(&journal.new_archive_relative_path);
    let new_thumbnail = root.join(&journal.new_thumbnail_relative_path);
    let warnings = Vec::new();

    if old_exists && !new_exists {
        if !archive_hash_matches(root, &old_archive, &journal.old_id, None)? {
            return Ok(vec!["旧アーカイブが見つからないかハッシュが一致しないため、中断前の状態を復元できません。".to_string()]);
        }
        remove_recovery_journal(path)?;
        return Ok(warnings);
    }

    if new_exists && !old_exists {
        if archive_hash_matches(root, &new_archive, &journal.new_id, None)? {
            if !recovery_file(root, &new_thumbnail)? {
                let backup = thumbnail_backup(root, &journal.old_id);
                if recovery_file(root, &backup)? {
                    copy_durable(&backup, &new_thumbnail)?;
                } else {
                    restore_old_thumbnail_from_new(
                        root,
                        &journal.record,
                        &journal.new_thumbnail_relative_path,
                    )?;
                }
                if let Some(old_relative) = journal.record.thumbnail_relative_path.as_deref() {
                    let old_path = root.join(old_relative);
                    if !recovery_file(root, &new_thumbnail)? && recovery_file(root, &old_path)? {
                        copy_durable(&old_path, &new_thumbnail)?;
                    }
                }
            }
            if !recovery_file(root, &new_thumbnail)? {
                return Ok(vec![
                    "変換前のサムネイルが見つからないため、変換後のサムネイルを復元できません。バックアップからコピーしてください。".to_string(),
                ]);
            }
            remove_recovery_journal(path)?;
            return Ok(warnings);
        }

        if archive_hash_matches(root, &old_archive, &journal.old_id, None)? {
            restore_old_thumbnail_from_new(
                root,
                &journal.record,
                &journal.new_thumbnail_relative_path,
            )?;
            let mut recovered_record = journal.record.clone();
            let current_record = load_record(connection, &journal.new_id)?;
            recovered_record.is_favorite = current_record.is_favorite;
            recovered_record.last_read_at = current_record.last_read_at;
            recovered_record.read_count = current_record.read_count;
            recovered_record.revision = current_record.revision;
            let old_thumbnail_relative = recovered_record
                .thumbnail_relative_path
                .clone()
                .unwrap_or_else(|| {
                    format!(
                        "thumbnails/{}/{}.webp",
                        &journal.old_id[..2],
                        journal.old_id
                    )
                });
            if !recovery_file(root, &root.join(&old_thumbnail_relative))? {
                create_recovery_thumbnail(
                    root,
                    &old_archive,
                    &recovered_record.format,
                    &journal.old_id,
                    &old_thumbnail_relative,
                )?;
            }
            recovered_record.thumbnail_relative_path = Some(old_thumbnail_relative);
            rollback_conversion(
                connection,
                &journal.old_id,
                &journal.new_id,
                &recovered_record,
            )?;
            remove_recovery_journal(path)?;
            return Ok(warnings);
        }
        return Ok(vec!["変換前後のアーカイブが見つからないかハッシュが一致しないため、状態を自動修復できません。".to_string()]);
    }

    Ok(vec![
        "変換前後のDB状態が同時に存在するか、どちらも存在しません。".to_string(),
    ])
}

fn recover_journals(
    root: &Path,
    connection: &Connection,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepairProgress),
) -> Result<Vec<String>, String> {
    let directory = recovery_directory(root);
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("変換回復情報を読み取れませんでした: {error}")),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| format!("変換回復情報を読み取れませんでした: {error}"))?
            .path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    let total = paths.len() as u64;
    progress(RepairProgress {
        phase: "recover_journals",
        done: 0,
        total,
        current_id: None,
    });
    let mut warnings = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        crate::repository::check_cancel(cancel)?;
        progress(RepairProgress {
            phase: "recover_journals",
            done: index as u64,
            total,
            current_id: path.file_stem().map(|id| id.to_string_lossy().into_owned()),
        });
        let result = (|| -> Result<Vec<String>, String> {
            let bytes = fs::read(&path)
                .map_err(|error| format!("変換回復情報を読み取れませんでした: {error}"))?;
            let journal: RecoveryJournal = serde_json::from_slice(&bytes)
                .map_err(|error| format!("変換回復情報の形式が不正です: {error}"))?;
            recover_journal(root, connection, &path, &journal)
        })();
        match result {
            Ok(recovery_warnings) => {
                warnings.extend(recovery_warnings.into_iter().map(|warning| {
                    format!(
                        "中断した変換を自動修復できませんでした（{}）: {warning}",
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("?")
                    )
                }))
            }
            Err(error) => {
                return Err(format!(
                    "中断した変換を自動修復できませんでした（{}）: {error}",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("?")
                ))
            }
        }
    }
    progress(RepairProgress {
        phase: "recover_journals",
        done: total,
        total,
        current_id: None,
    });
    Ok(warnings)
}

fn legacy_old_filename(filename: &str) -> Option<String> {
    let path = Path::new(filename);
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let old_extension = match extension.as_str() {
        "7z" => "zip",
        "cb7" => "cbz",
        _ => return None,
    };
    let stem = path.file_stem()?.to_str()?;
    Some(format!("{stem}.{old_extension}"))
}

fn find_archive_by_hash(
    root: &Path,
    archive_id: &str,
    expected_relative: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Option<PathBuf>, String> {
    let expected = root.join(expected_relative);
    if archive_hash_matches(root, &expected, archive_id, cancel)? {
        return Ok(Some(expected));
    }
    let mut directories = vec![root.join("archives").join(&archive_id[..2])];
    if let Some(parent) = expected.parent() {
        if !directories.iter().any(|directory| directory == parent) {
            directories.push(parent.to_path_buf());
        }
    }
    for directory in directories {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "{} を読み取れませんでした: {error}",
                    directory.display()
                ))
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "{} の項目を読み取れませんでした: {error}",
                    directory.display()
                )
            })?;
            let path = entry.path();
            if archive_hash_matches(root, &path, archive_id, cancel)? {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

fn preflight_read(root: &Path, path: &Path, cancel: &AtomicBool) -> Result<(), String> {
    if recovery_file(root, path)? {
        hash_file_with_cancel(path, Some(cancel))?;
    }
    Ok(())
}

pub(crate) fn preflight_recovery(
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepairProgress),
) -> Result<(), String> {
    use rusqlite::OpenFlags;
    let connection = Connection::open_with_flags(
        root.join(DATABASE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("変換状態のDBを読み取れませんでした: {error}"))?;
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| format!("DBのバージョンを確認できませんでした: {error}"))?;
    if version > crate::database::CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "DBスキーマのバージョン {version} には対応していません。アプリを更新してください。"
        ));
    }
    let directory = recovery_directory(root);
    recovery_file(root, &directory)?;
    match fs::read_dir(&directory) {
        Ok(entries) => {
            let mut paths = Vec::new();
            for entry in entries {
                crate::repository::check_cancel(cancel)?;
                let path = entry
                    .map_err(|error| format!("回復情報を読み取れませんでした: {error}"))?
                    .path();
                if path.extension().and_then(|value| value.to_str()) == Some("json") {
                    paths.push(path);
                }
            }
            let total = paths.len() as u64;
            for (index, path) in paths.into_iter().enumerate() {
                crate::repository::check_cancel(cancel)?;
                progress(RepairProgress {
                    phase: "diagnose_journals",
                    done: index as u64,
                    total,
                    current_id: path
                        .file_stem()
                        .map(|value| value.to_string_lossy().into_owned()),
                });
                if !recovery_file(root, &path)? {
                    return Err(format!(
                        "回復情報が通常ファイルではありません: {}",
                        path.display()
                    ));
                }
                let journal: RecoveryJournal = serde_json::from_slice(
                    &fs::read(&path)
                        .map_err(|error| format!("回復情報を読み取れませんでした: {error}"))?,
                )
                .map_err(|error| format!("回復情報の形式が不正です: {error}"))?;
                if journal.version != 1
                    || !is_archive_id(&journal.old_id)
                    || !is_archive_id(&journal.new_id)
                    || !is_safe_relative(&journal.record.relative_path)
                    || !is_safe_relative(&journal.new_archive_relative_path)
                    || !is_safe_relative(&journal.new_thumbnail_relative_path)
                    || journal
                        .record
                        .thumbnail_relative_path
                        .as_deref()
                        .is_some_and(|path| !is_safe_relative(path))
                {
                    return Err("変換回復情報の内容が不正です。".to_string());
                }
                for path in [
                    Some(root.join(&journal.record.relative_path)),
                    Some(root.join(&journal.new_archive_relative_path)),
                    Some(root.join(&journal.new_thumbnail_relative_path)),
                    Some(thumbnail_backup(root, &journal.old_id)),
                    journal
                        .record
                        .thumbnail_relative_path
                        .as_ref()
                        .map(|path| root.join(path)),
                ]
                .into_iter()
                .flatten()
                {
                    preflight_read(root, &path, cancel)?;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("変換回復情報を読み取れませんでした: {error}")),
    }
    if version < 2 {
        return Ok(());
    }
    let total: u64 = connection
        .query_row(
            "SELECT COUNT(*) FROM archives WHERE converted_from IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("変換済みアーカイブを確認できませんでした: {error}"))?;
    let mut statement = connection.prepare(
        "SELECT archive_id, converted_from, original_filename, relative_path, file_size, thumbnail_relative_path
         FROM archives WHERE converted_from IS NOT NULL",
    ).map_err(|error| format!("変換済みアーカイブを確認できませんでした: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|error| format!("変換済みアーカイブを確認できませんでした: {error}"))?;
    for (index, row) in rows.enumerate() {
        crate::repository::check_cancel(cancel)?;
        let (new_id, old_id, filename, relative, size, thumbnail) =
            row.map_err(|error| format!("変換済みアーカイブを読み取れませんでした: {error}"))?;
        progress(RepairProgress {
            phase: "diagnose_legacy",
            done: index as u64,
            total,
            current_id: Some(new_id.clone()),
        });
        if !is_archive_id(&new_id) || !is_archive_id(&old_id) {
            return Err("変換済みアーカイブのIDが不正です。".to_string());
        }
        let archive = root.join(&relative);
        let present = recovery_file(root, &archive)?;
        let size_matches = if present {
            i64::try_from(
                fs::metadata(&archive)
                    .map_err(|error| format!("アーカイブを確認できませんでした: {error}"))?
                    .len(),
            )
            .ok()
                == Some(size)
        } else {
            false
        };
        let thumbnail_present = match &thumbnail {
            Some(relative) => recovery_file(root, &root.join(relative))?,
            None => false,
        };
        if !size_matches || !thumbnail_present {
            find_archive_by_hash(root, &new_id, &relative, Some(cancel))?;
            if let Some(old_filename) = legacy_old_filename(&filename) {
                let old_relative = format!("archives/{}/{old_filename}", &old_id[..2]);
                find_archive_by_hash(root, &old_id, &old_relative, Some(cancel))?;
            }
            preflight_read(
                root,
                &root.join(format!("thumbnails/{}/{old_id}.webp", &old_id[..2])),
                cancel,
            )?;
            if let Some(relative) = thumbnail {
                preflight_read(root, &root.join(relative), cancel)?;
            }
        }
    }
    Ok(())
}

fn recover_legacy_conversions(
    root: &Path,
    connection: &Connection,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepairProgress),
) -> Result<Vec<String>, String> {
    let candidates = (|| -> Result<Vec<(String, String)>, String> {
        let mut statement = connection
            .prepare(
                "SELECT archive_id, converted_from, relative_path, file_size,
                        thumbnail_relative_path
                 FROM archives WHERE converted_from IS NOT NULL",
            )
            .map_err(|error| format!("変換済みアーカイブを確認できませんでした: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|error| format!("変換済みアーカイブを確認できませんでした: {error}"))?;
        let mut candidates = Vec::new();
        for row in rows {
            crate::repository::check_cancel(cancel)?;
            let (new_id, old_id, relative_path, file_size, thumbnail_relative_path) =
                row.map_err(|error| format!("変換済みアーカイブを読み取れませんでした: {error}"))?;
            let archive_path = root.join(&relative_path);
            let archive_invalid = if recovery_file(root, &archive_path)? {
                let metadata = fs::metadata(&archive_path)
                    .map_err(|error| format!("アーカイブを確認できませんでした: {error}"))?;
                i64::try_from(metadata.len()).ok() != Some(file_size)
            } else {
                true
            };
            let thumbnail_missing = match thumbnail_relative_path.as_deref() {
                Some(path) => !recovery_file(root, &root.join(path))?,
                None => true,
            };
            if archive_invalid || thumbnail_missing {
                candidates.push((new_id, old_id));
            }
        }
        Ok(candidates)
    })();
    let candidates = candidates?;

    let mut warnings = Vec::new();
    let total = candidates.len() as u64;
    progress(RepairProgress {
        phase: "recover_legacy",
        done: 0,
        total,
        current_id: None,
    });
    for (index, (new_id, old_id)) in candidates.into_iter().enumerate() {
        crate::repository::check_cancel(cancel)?;
        progress(RepairProgress {
            phase: "recover_legacy",
            done: index as u64,
            total,
            current_id: Some(new_id.clone()),
        });
        if !is_archive_id(&old_id) || !is_archive_id(&new_id) {
            continue;
        }
        let repair = (|| -> Result<Vec<String>, String> {
            let current_record = load_record(connection, &new_id)?;
            let old_thumbnail_relative = format!("thumbnails/{}/{}.webp", &old_id[..2], old_id);
            let found_new_archive = if is_safe_relative(&current_record.relative_path) {
                find_archive_by_hash(root, &new_id, &current_record.relative_path, None)?
            } else {
                None
            };
            if let Some(new_archive) = found_new_archive {
                let found_relative = new_archive
                    .strip_prefix(root)
                    .map_err(|_| {
                        "変換済みアーカイブのパスを相対パスへ変換できませんでした。".to_string()
                    })?
                    .to_string_lossy()
                    .into_owned();
                let default_thumbnail_relative =
                    format!("thumbnails/{}/{}.webp", &new_id[..2], new_id);
                let stored_thumbnail_relative = current_record
                    .thumbnail_relative_path
                    .as_deref()
                    .filter(|path| is_safe_relative(path));
                let new_thumbnail_relative =
                    stored_thumbnail_relative.unwrap_or(&default_thumbnail_relative);
                let new_thumbnail = root.join(new_thumbnail_relative);
                let old_thumbnail = root.join(&old_thumbnail_relative);
                if !recovery_file(root, &new_thumbnail)? && recovery_file(root, &old_thumbnail)? {
                    copy_durable(&old_thumbnail, &new_thumbnail)?;
                }
                if !recovery_file(root, &new_thumbnail)? {
                    return Ok(vec![format!(
                        "変換前のサムネイルが見つからないため、{new_id} のサムネイルを復元できません。バックアップからコピーしてください。"
                    )]);
                }
                connection
                    .execute(
                        "UPDATE archives SET relative_path = ?1, thumbnail_relative_path = ?2 WHERE archive_id = ?3",
                        params![found_relative, new_thumbnail_relative, new_id],
                    )
                    .map_err(|error| format!("復元結果をDBへ記録できませんでした: {error}"))?;
                return Ok(Vec::new());
            }
            let mut old_record = current_record.clone();
            let Some(old_filename) = legacy_old_filename(&old_record.original_filename) else {
                return Ok(Vec::new());
            };
            old_record.original_filename = old_filename.clone();
            old_record.relative_path = format!("archives/{}/{}", &old_id[..2], old_filename);
            old_record.format = if old_filename.ends_with(".cbz") {
                "cbz".to_string()
            } else {
                "zip".to_string()
            };
            old_record.converted_from = None;
            let Some(old_archive) =
                find_archive_by_hash(root, &old_id, &old_record.relative_path, None)?
            else {
                return Ok(vec![format!(
                    "新しいID（{new_id}）と元のID（{old_id}）のいずれにも一致するアーカイブが見つかりません。"
                )]);
            };
            old_record.relative_path = old_archive
                .strip_prefix(root)
                .map_err(|_| "旧アーカイブのパスを相対パスへ変換できませんでした。".to_string())?
                .to_string_lossy()
                .into_owned();
            if let Some(new_thumbnail_relative) = current_record.thumbnail_relative_path.as_deref()
            {
                let old_thumbnail = root.join(&old_thumbnail_relative);
                let new_thumbnail = root.join(new_thumbnail_relative);
                if !recovery_file(root, &old_thumbnail)? && recovery_file(root, &new_thumbnail)? {
                    copy_durable(&new_thumbnail, &old_thumbnail)?;
                }
            }
            let old_thumbnail = root.join(&old_thumbnail_relative);
            if !recovery_file(root, &old_thumbnail)? {
                create_recovery_thumbnail(
                    root,
                    &old_archive,
                    &old_record.format,
                    &old_id,
                    &old_thumbnail_relative,
                )?;
            }
            old_record.thumbnail_relative_path = Some(old_thumbnail_relative);
            old_record.file_size = i64::try_from(
                fs::metadata(&old_archive)
                    .map_err(|error| format!("旧アーカイブを確認できませんでした: {error}"))?
                    .len(),
            )
            .map_err(|_| "旧アーカイブのサイズがDBで扱える範囲を超えています。".to_string())?;
            rollback_conversion(connection, &old_id, &new_id, &old_record)?;
            Ok(Vec::new())
        })();
        match repair {
            Ok(recovery_warnings) => warnings.extend(recovery_warnings),
            Err(error) => {
                return Err(format!(
                    "中断した変換の旧ファイルを自動修復できませんでした（{}…）: {error}",
                    &new_id[..8]
                ))
            }
        }
    }
    progress(RepairProgress {
        phase: "recover_legacy",
        done: total,
        total,
        current_id: None,
    });
    Ok(warnings)
}

/// 変換確定で中断した場合に、DBとファイルを旧状態または新状態へ自動的に揃える。
pub fn repair_interrupted_conversions_with_progress(
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepairProgress),
) -> Result<Vec<String>, String> {
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("変換状態を自動修復するためのDBを開けませんでした: {error}"))?;
    let mut warnings = recover_journals(root, &connection, cancel, progress)?;
    warnings.extend(recover_legacy_conversions(
        root,
        &connection,
        cancel,
        progress,
    )?);
    Ok(warnings)
}

#[cfg(test)]
pub fn repair_interrupted_conversions(root: &Path) -> Vec<String> {
    repair_interrupted_conversions_with_progress(root, &AtomicBool::new(false), &mut |_| {})
        .unwrap_or_else(|error| vec![error])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn recovery_never_overwrites_existing_destination() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&source, b"source").expect("source");
        fs::write(&destination, b"existing").expect("destination");
        assert!(place(&source, &destination).is_err());
        assert_eq!(fs::read(&source).expect("source"), b"source");
        assert_eq!(fs::read(&destination).expect("destination"), b"existing");
        assert!(copy_durable(&source, &destination).is_err());
        assert_eq!(fs::read(&destination).expect("destination"), b"existing");
    }

    #[test]
    fn finalize_collision_preserves_files_and_blocks_other_operations() {
        let (root, id) = setup(&[("a.png", png_bytes(100, 100))]);
        let mut destination = None;
        let mut encoder = fake_avif_encoder;
        let result = convert_archive(
            root.path(),
            &id,
            6,
            &AtomicBool::new(false),
            &mut encoder,
            &mut |progress| {
                if progress.phase == "finalize" {
                    let staging = root
                        .path()
                        .join(format!("archives/.staging/{id}.convert.part"));
                    let new_id = hash_file(&staging).expect("hash staged output");
                    let path = root
                        .path()
                        .join(format!("archives/{}/sample.cb7", &new_id[..2]));
                    fs::create_dir_all(path.parent().expect("parent")).expect("directory");
                    fs::write(&path, b"other data").expect("collision");
                    destination = Some(path);
                }
            },
        );
        assert!(result.is_err());
        assert_eq!(
            fs::read(destination.expect("collision path")).expect("collision"),
            b"other data"
        );
        assert!(crate::repository::ensure_healthy(root.path()).is_err());
        let connection = Connection::open(root.path().join(DATABASE)).expect("database");
        assert!(row_exists(&connection, &id).expect("original remains"));
        crate::repository::clear_health_block(root.path()).expect("clear test marker");
    }

    #[test]
    fn cleanup_failure_keeps_journal_and_blocks_updates() {
        let (root, id) = setup(&[("a.png", png_bytes(100, 100))]);
        let original = root
            .path()
            .join(format!("archives/{}/sample.cbz", &id[..2]));
        let thumbnail = root
            .path()
            .join(format!("thumbnails/{}/{id}.webp", &id[..2]));
        let mut encoder = fake_avif_encoder;
        let result = convert_archive(
            root.path(),
            &id,
            6,
            &AtomicBool::new(false),
            &mut encoder,
            &mut |progress| {
                if progress.phase == "finalize" {
                    fs::rename(&original, original.with_extension("saved")).expect("save original");
                    fs::create_dir(&original).expect("prevent deletion");
                }
            },
        )
        .expect("conversion committed");
        let ConvertOutcome::Converted {
            archive_id,
            warning,
            ..
        } = result
        else {
            panic!("expected conversion");
        };
        assert!(warning.expect("warning").contains("更新を停止"));
        assert!(thumbnail.exists());
        assert!(recovery_directory(root.path())
            .join(format!("{archive_id}.json"))
            .exists());
        assert!(crate::repository::ensure_healthy(root.path()).is_err());
        crate::repository::clear_health_block(root.path()).expect("clear test marker");
    }

    #[test]
    fn mismatched_journal_preserves_data_and_remains_retryable() {
        let (root, old_id) = setup(&[("a.png", png_bytes(40, 40))]);
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let record = load_record(&connection, &old_id).expect("record");
        let new_id = "a".repeat(64);
        let journal = write_recovery_journal(
            root.path(),
            &RecoveryJournal {
                version: 1,
                old_id: old_id.clone(),
                new_id: new_id.clone(),
                record: record.clone(),
                new_filename: "sample.cb7".to_string(),
                new_archive_relative_path: format!("archives/aa/sample.cb7"),
                new_thumbnail_relative_path: format!("thumbnails/aa/{new_id}.webp"),
                new_size: 1,
            },
        )
        .expect("journal");
        fs::write(root.path().join(&record.relative_path), b"unknown contents").expect("alter");
        for _ in 0..2 {
            let warnings = repair_interrupted_conversions(root.path());
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("ハッシュ"));
            assert!(journal.exists());
            assert!(row_exists(&connection, &old_id).expect("row"));
            assert_eq!(
                fs::read(root.path().join(&record.relative_path)).expect("archive"),
                b"unknown contents"
            );
        }
    }

    #[test]
    fn cancellation_finishes_current_journal_and_leaves_the_next_for_retry() {
        let (root, old_id) = setup(&[("a.png", png_bytes(40, 40))]);
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let record = load_record(&connection, &old_id).expect("record");
        let mut paths = Vec::new();
        for prefix in ["a", "b"] {
            let new_id = prefix.repeat(64);
            paths.push(
                write_recovery_journal(
                    root.path(),
                    &RecoveryJournal {
                        version: 1,
                        old_id: old_id.clone(),
                        new_id: new_id.clone(),
                        record: record.clone(),
                        new_filename: "sample.cb7".to_string(),
                        new_archive_relative_path: format!("archives/{prefix}{prefix}/sample.cb7"),
                        new_thumbnail_relative_path: format!(
                            "thumbnails/{prefix}{prefix}/{new_id}.webp"
                        ),
                        new_size: 1,
                    },
                )
                .expect("journal"),
            );
        }
        let cancel = AtomicBool::new(false);
        let result =
            repair_interrupted_conversions_with_progress(root.path(), &cancel, &mut |progress| {
                if progress.phase == "recover_journals" && progress.current_id.is_some() {
                    cancel.store(true, Ordering::SeqCst);
                }
            });
        assert!(result.expect_err("cancelled").contains("中断"));
        assert_eq!(paths.iter().filter(|path| path.exists()).count(), 1);
        assert!(row_exists(&connection, &old_id).expect("old row"));
        cancel.store(false, Ordering::SeqCst);
        assert!(
            repair_interrupted_conversions_with_progress(root.path(), &cancel, &mut |_| {})
                .expect("retry")
                .is_empty()
        );
        assert!(paths.iter().all(|path| !path.exists()));
    }

    #[test]
    fn recovery_preflight_reads_all_journals_before_any_repair() {
        use std::os::unix::fs::symlink;
        let (root, old_id) = setup(&[("a.png", png_bytes(40, 40))]);
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let record = load_record(&connection, &old_id).expect("record");
        let new_id = "a".repeat(64);
        let journal = write_recovery_journal(
            root.path(),
            &RecoveryJournal {
                version: 1,
                old_id: old_id.clone(),
                new_id: new_id.clone(),
                record,
                new_filename: "sample.cb7".to_string(),
                new_archive_relative_path: "archives/aa/sample.cb7".to_string(),
                new_thumbnail_relative_path: format!("thumbnails/aa/{new_id}.webp"),
                new_size: 1,
            },
        )
        .expect("journal");
        symlink("bad.json", recovery_directory(root.path()).join("bad.json")).expect("loop");
        assert!(preflight_recovery(root.path(), &AtomicBool::new(false), &mut |_| {}).is_err());
        assert!(journal.exists());
        assert!(row_exists(&connection, &old_id).expect("row"));
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut image = image::RgbImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            let noise = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) >> 7 & 31;
            *pixel = image::Rgb([
                ((x / 2 + noise) % 256) as u8,
                ((y / 3 + noise) % 256) as u8,
                (128 + noise) as u8,
            ]);
        }
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("png");
        bytes
    }

    fn setup(entries: &[(&str, Vec<u8>)]) -> (tempfile::TempDir, String) {
        setup_with_compression(entries, zip::CompressionMethod::Stored, "cbz")
    }

    fn setup_with_compression(
        entries: &[(&str, Vec<u8>)],
        compression: zip::CompressionMethod,
        extension: &str,
    ) -> (tempfile::TempDir, String) {
        let root = tempfile::tempdir().expect("repository");
        std::fs::create_dir_all(root.path().join("database")).expect("db dir");
        crate::database::initialize(&root.path().join(DATABASE)).expect("init");
        let temporary_archive_dir = root.path().join("archives/.setup");
        std::fs::create_dir_all(&temporary_archive_dir).expect("temporary archive dir");
        let filename = format!("sample.{extension}");
        let temporary_archive = temporary_archive_dir.join(&filename);
        let file = File::create(&temporary_archive).expect("zip");
        let mut zip = zip::ZipWriter::new(file);
        for (name, bytes) in entries {
            zip.start_file(
                *name,
                zip::write::SimpleFileOptions::default().compression_method(compression),
            )
            .expect("entry");
            zip.write_all(bytes).expect("write");
        }
        zip.finish().expect("finish");
        let id = hash_file(&temporary_archive).expect("hash archive");
        let archive_dir = root.path().join(format!("archives/{}", &id[..2]));
        std::fs::create_dir_all(&archive_dir).expect("archive dir");
        std::fs::rename(&temporary_archive, archive_dir.join(&filename)).expect("move archive");
        std::fs::remove_dir(temporary_archive_dir).expect("remove temporary archive dir");
        let size = std::fs::metadata(archive_dir.join(&filename))
            .expect("meta")
            .len();
        let thumbnail_dir = root.path().join(format!("thumbnails/{}", &id[..2]));
        std::fs::create_dir_all(&thumbnail_dir).expect("thumb dir");
        std::fs::write(thumbnail_dir.join(format!("{id}.webp")), b"RIFFthumb").expect("thumb");

        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let page_count = entries
            .iter()
            .filter(|(name, _)| {
                Path::new(name)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        matches!(
                            extension.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "avif"
                        )
                    })
            })
            .count() as i64;
        connection
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format,
                    file_size, thumbnail_relative_path, is_favorite, imported_at, page_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, '2026-01-01T00:00:00Z', ?7)",
                params![
                    id,
                    filename,
                    format!("archives/{}/{filename}", &id[..2]),
                    extension,
                    size as i64,
                    format!("thumbnails/{}/{id}.webp", &id[..2]),
                    page_count
                ],
            )
            .expect("insert");
        connection
            .execute(
                "INSERT INTO tags (id, name, category) VALUES (1, 'author', 'author')",
                [],
            )
            .expect("tag");
        connection
            .execute(
                "INSERT INTO archive_tags (archive_id, tag_id) VALUES (?1, 1)",
                [&id],
            )
            .expect("link");
        (root, id)
    }

    fn fake_avif_encoder(_input: &Path, output: &Path, _speed: u8) -> Result<(), String> {
        fs::write(output, b"\0\0\0\x18ftypavif0000")
            .map_err(|error| format!("test AVIF write failed: {error}"))
    }

    #[test]
    fn repackages_webp_even_when_larger_and_preserves_contents_and_metadata() {
        let mut webp = Vec::new();
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut Cursor::new(&mut webp), image::ImageFormat::WebP)
            .expect("webp");
        webp.resize(32_768, 0);
        let (root, old_id) = setup_with_compression(
            &[("pages/001.WeBp", webp.clone())],
            zip::CompressionMethod::Deflated,
            "zip",
        );
        let mut encode = |_: &Path, _: &Path, _: u8| panic!("WebP must not be encoded");
        let mut phases = Vec::new();
        let outcome = convert_archive(
            root.path(),
            &old_id,
            6,
            &AtomicBool::new(false),
            &mut encode,
            &mut |progress| phases.push(progress.phase),
        )
        .expect("convert");
        let ConvertOutcome::Converted {
            archive_id,
            relative_path,
            original_size,
            new_size,
            converted_images,
            ..
        } = outcome
        else {
            panic!("expected conversion, got {outcome:?}");
        };
        assert!(new_size >= original_size, "{original_size} -> {new_size}");
        assert_eq!(converted_images, 0);
        assert!(relative_path.ends_with("/sample.7z"));
        assert!(phases.contains(&"verify") && phases.contains(&"finalize"));
        let connection = Connection::open(root.path().join(DATABASE)).expect("database");
        let (converted_from, favorite, page_count, tags): (String, i64, i64, i64) = connection
            .query_row(
                "SELECT converted_from, is_favorite, page_count,
                    (SELECT COUNT(*) FROM archive_tags WHERE archive_id = ?1)
                 FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("converted row");
        assert_eq!(
            (converted_from, favorite, page_count, tags),
            (old_id.clone(), 1, 1, 1)
        );
        assert!(!row_exists(&connection, &old_id).expect("old row"));
        assert!(!root
            .path()
            .join(format!("archives/{}/sample.zip", &old_id[..2]))
            .exists());
        let mut reader = sevenz_rust::SevenZReader::open(
            root.path().join(relative_path),
            sevenz_rust::Password::empty(),
        )
        .expect("open 7z");
        let mut entries = Vec::new();
        reader
            .for_each_entries(|entry, content| {
                let mut bytes = Vec::new();
                content.read_to_end(&mut bytes)?;
                entries.push((entry.name().to_string(), bytes));
                Ok(true)
            })
            .expect("read 7z");
        assert_eq!(entries, vec![("pages/001.WeBp".to_string(), webp)]);
    }

    #[test]
    fn size_exception_is_limited_to_webp_only_images() {
        for (names, expected) in [
            (vec!["notes.txt"], false),
            (vec!["001.WeBp", "notes.txt"], true),
            (vec!["001.webp", "002.gif"], false),
            (vec!["001.webp", "002.png"], false),
            (vec!["001.webp", "002.avif"], false),
        ] {
            let entries: Vec<_> = names
                .into_iter()
                .map(|name| (name, vec![0; 32_768]))
                .collect();
            let (root, id) =
                setup_with_compression(&entries, zip::CompressionMethod::Deflated, "cbz");
            let file = File::open(
                root.path()
                    .join(format!("archives/{}/sample.cbz", &id[..2])),
            )
            .expect("open archive");
            let mut archive = ZipArchive::new(file).expect("zip");
            let plan = plan_entries(&mut archive).expect("plan");
            assert_eq!(has_only_webp_images(&plan), expected);
        }
    }

    #[test]
    fn non_webp_archive_that_grows_keeps_the_original() {
        let (root, id) = setup_with_compression(
            &[("notes.txt", vec![0; 32_768])],
            zip::CompressionMethod::Deflated,
            "cbz",
        );
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(
            root.path(),
            &id,
            6,
            &AtomicBool::new(false),
            &mut encode,
            &mut |_| {},
        )
        .expect("conversion");
        assert!(matches!(outcome, ConvertOutcome::NotSmaller { .. }));
        assert!(root
            .path()
            .join(format!("archives/{}/sample.cbz", &id[..2]))
            .is_file());
        assert!(!root
            .path()
            .join(format!("archives/.staging/{id}.convert.part"))
            .exists());
    }

    #[test]
    fn converts_images_and_carries_over_metadata() {
        let note = vec![b'x'; 4000];
        let (root, old_id) = setup(&[
            ("b/002.png", png_bytes(300, 400)),
            ("a/001.png", png_bytes(300, 400)),
            ("notes.txt", note.clone()),
            ("same.png", png_bytes(40, 40)),
            ("same.jpg", b"not-a-jpeg".to_vec()),
        ]);
        let cancel = AtomicBool::new(false);
        let mut phases = Vec::new();
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(
            root.path(),
            &old_id,
            6,
            &cancel,
            &mut encode,
            &mut |progress| phases.push(progress.phase),
        )
        .expect("convert");
        let ConvertOutcome::Converted {
            archive_id,
            relative_path,
            converted_images,
            ..
        } = outcome
        else {
            panic!("expected conversion, got {outcome:?}");
        };
        assert!(converted_images >= 2);
        assert!(relative_path.ends_with("/sample.cb7"));
        assert!(phases.contains(&"verify") && phases.contains(&"finalize"));

        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let (favorite, converted_from, format, page_count): (i64, String, String, i64) = connection
            .query_row(
                "SELECT is_favorite, converted_from, format, page_count
                 FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("new row");
        assert_eq!(
            (favorite, converted_from, format, page_count),
            (1, old_id.clone(), "7z".to_string(), 4)
        );
        let tags: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM archive_tags WHERE archive_id = ?1",
                [&archive_id],
                |row| row.get(0),
            )
            .expect("tags");
        assert_eq!(tags, 1);
        let old_rows: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM archives WHERE archive_id = ?1",
                [&old_id],
                |row| row.get(0),
            )
            .expect("old");
        assert_eq!(old_rows, 0);
        assert!(!root
            .path()
            .join(format!("archives/{}/sample.cbz", &old_id[..2]))
            .exists());
        assert!(root
            .path()
            .join(format!(
                "thumbnails/{}/{}.webp",
                &archive_id[..2],
                archive_id
            ))
            .is_file());
        assert!(!root
            .path()
            .join(format!("thumbnails/{}/{old_id}.webp", &old_id[..2]))
            .exists());

        let mut reader = sevenz_rust::SevenZReader::open(
            root.path().join(&relative_path),
            sevenz_rust::Password::empty(),
        )
        .expect("open 7z");
        let names: Vec<String> = reader
            .archive()
            .files
            .iter()
            .map(|entry| entry.name().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "b/002.avif",
                "a/001.avif",
                "notes.txt",
                "same.avif",
                "same.jpg"
            ]
        );
        let mut notes = Vec::new();
        reader
            .for_each_entries(|entry, content| {
                if entry.name() == "notes.txt" {
                    content.read_to_end(&mut notes)?;
                } else {
                    io::copy(content, &mut io::sink())?;
                }
                Ok(true)
            })
            .expect("read");
        assert_eq!(notes, note);
    }

    #[test]
    fn repairs_legacy_interruption_by_rolling_back_to_old_files() {
        let (root, old_id) = setup(&[("a.png", png_bytes(100, 100))]);
        let old_archive_relative = format!("archives/{}/sample.cbz", &old_id[..2]);
        let old_thumbnail_relative = format!("thumbnails/{}/{old_id}.webp", &old_id[..2]);
        let old_archive = fs::read(root.path().join(&old_archive_relative)).expect("old archive");
        let cancel = AtomicBool::new(false);
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(root.path(), &old_id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("convert");
        let ConvertOutcome::Converted {
            archive_id,
            relative_path,
            ..
        } = outcome
        else {
            panic!("expected conversion");
        };
        fs::remove_file(root.path().join(&relative_path)).expect("lose new archive");
        fs::remove_file(
            root.path()
                .join(format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2])),
        )
        .expect("lose new thumbnail");
        fs::create_dir_all(root.path().join(&old_archive_relative).parent().unwrap())
            .expect("old archive directory");
        fs::write(root.path().join(&old_archive_relative), old_archive)
            .expect("restore old archive");

        assert!(repair_interrupted_conversions(root.path()).is_empty());
        assert!(crate::maintenance::verify(root.path())
            .expect("verify")
            .warnings
            .is_empty());
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let restored: (String, String, String, Option<String>) = connection
            .query_row(
                "SELECT original_filename, relative_path, format, converted_from
                 FROM archives WHERE archive_id = ?1",
                [&old_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("restored row");
        assert_eq!(
            restored,
            (
                "sample.cbz".to_string(),
                old_archive_relative,
                "cbz".to_string(),
                None
            )
        );
        let tag_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM archive_tags WHERE archive_id = ?1",
                [&old_id],
                |row| row.get(0),
            )
            .expect("tags");
        assert_eq!(tag_count, 1);
        assert!(root.path().join(old_thumbnail_relative).is_file());
    }

    #[test]
    fn restores_missing_converted_thumbnail_from_old_copy() {
        let (root, old_id) = setup(&[("a.png", png_bytes(100, 100))]);
        let old_thumbnail_relative = format!("thumbnails/{}/{old_id}.webp", &old_id[..2]);
        let old_thumbnail =
            fs::read(root.path().join(&old_thumbnail_relative)).expect("old thumbnail");
        let cancel = AtomicBool::new(false);
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(root.path(), &old_id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("convert");
        let ConvertOutcome::Converted { archive_id, .. } = outcome else {
            panic!("expected conversion");
        };
        let new_thumbnail_relative = format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2]);
        fs::remove_file(root.path().join(&new_thumbnail_relative)).expect("remove new thumbnail");
        fs::create_dir_all(root.path().join(&old_thumbnail_relative).parent().unwrap())
            .expect("old thumbnail directory");
        fs::write(root.path().join(&old_thumbnail_relative), old_thumbnail)
            .expect("restore old thumbnail");

        assert!(repair_interrupted_conversions(root.path()).is_empty());
        assert!(root.path().join(new_thumbnail_relative).is_file());
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        assert!(row_exists(&connection, &archive_id).expect("new row"));
        assert!(!row_exists(&connection, &old_id).expect("old row"));
    }

    #[test]
    fn finds_hashed_7z_when_recorded_archive_path_contains_a_thumbnail() {
        let (root, old_id) = setup(&[("a.png", png_bytes(100, 100))]);
        let old_thumbnail_relative = format!("thumbnails/{}/{old_id}.webp", &old_id[..2]);
        let old_thumbnail =
            fs::read(root.path().join(&old_thumbnail_relative)).expect("old thumbnail");
        let cancel = AtomicBool::new(false);
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(root.path(), &old_id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("convert");
        let ConvertOutcome::Converted {
            archive_id,
            relative_path,
            ..
        } = outcome
        else {
            panic!("expected conversion");
        };
        let recorded_path = root.path().join(&relative_path);
        let valid_archive = fs::read(&recorded_path).expect("valid archive");
        fs::write(&recorded_path, b"RIFFbad-thumbnail").expect("corrupt recorded path");
        let alternate_relative = format!("archives/{}/recovered.7z", &archive_id[..2]);
        fs::write(root.path().join(&alternate_relative), valid_archive)
            .expect("write alternate archive");
        fs::remove_file(
            root.path()
                .join(format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2])),
        )
        .expect("remove converted thumbnail");
        fs::create_dir_all(root.path().join(&old_thumbnail_relative).parent().unwrap())
            .expect("old thumbnail directory");
        fs::write(root.path().join(&old_thumbnail_relative), old_thumbnail)
            .expect("restore old thumbnail");

        assert!(repair_interrupted_conversions(root.path()).is_empty());
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let repaired_relative: String = connection
            .query_row(
                "SELECT relative_path FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| row.get(0),
            )
            .expect("repaired relative path");
        assert_eq!(repaired_relative, alternate_relative);
        assert!(root
            .path()
            .join(format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2]))
            .is_file());
    }

    #[test]
    fn journal_repairs_committed_conversion_with_missing_new_files() {
        let (root, old_id) = setup(&[("a.png", png_bytes(100, 100))]);
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let old_record = load_record(&connection, &old_id).expect("old record");
        let old_archive =
            fs::read(root.path().join(&old_record.relative_path)).expect("old archive");
        let old_thumbnail_path = old_record.thumbnail_relative_path.as_deref().unwrap();
        let old_thumbnail = fs::read(root.path().join(old_thumbnail_path)).expect("old thumbnail");
        drop(connection);

        let cancel = AtomicBool::new(false);
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(root.path(), &old_id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("convert");
        let ConvertOutcome::Converted {
            archive_id,
            relative_path,
            new_size,
            ..
        } = outcome
        else {
            panic!("expected conversion");
        };
        let thumbnail_relative = format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2]);
        write_recovery_journal(
            root.path(),
            &RecoveryJournal {
                version: 1,
                old_id: old_id.clone(),
                new_id: archive_id.clone(),
                record: old_record.clone(),
                new_filename: "sample.cb7".to_string(),
                new_archive_relative_path: relative_path.clone(),
                new_thumbnail_relative_path: thumbnail_relative.clone(),
                new_size,
            },
        )
        .expect("journal");
        fs::remove_file(root.path().join(&relative_path)).expect("lose new archive");
        fs::create_dir(root.path().join(&relative_path)).expect("make undeletable new path");
        fs::remove_file(root.path().join(&thumbnail_relative)).expect("lose new thumbnail");
        fs::create_dir_all(
            root.path()
                .join(&old_record.relative_path)
                .parent()
                .unwrap(),
        )
        .expect("old archive directory");
        fs::write(root.path().join(&old_record.relative_path), old_archive)
            .expect("restore old archive");
        fs::create_dir_all(root.path().join(old_thumbnail_path).parent().unwrap())
            .expect("old thumbnail directory");
        fs::write(root.path().join(old_thumbnail_path), old_thumbnail).expect("restore thumbnail");
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        connection.execute(
            "UPDATE archives SET is_favorite = 1, read_count = 7, revision = 3 WHERE archive_id = ?1",
            [&archive_id],
        ).expect("update converted record");
        drop(connection);

        let warnings = repair_interrupted_conversions(root.path());
        assert!(warnings.is_empty());
        assert!(root.path().join(&relative_path).is_dir());
        assert!(row_exists(
            &Connection::open(root.path().join(DATABASE)).expect("open"),
            &old_id
        )
        .expect("row"));
        assert!(!row_exists(
            &Connection::open(root.path().join(DATABASE)).expect("open"),
            &archive_id
        )
        .expect("row"));
        let connection = Connection::open(root.path().join(DATABASE)).expect("open");
        let state: (i64, i64, i64) = connection
            .query_row(
                "SELECT is_favorite, read_count, revision FROM archives WHERE archive_id = ?1",
                [&old_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("restored state");
        assert_eq!(state, (1, 7, 3));
    }

    #[test]
    fn cancellation_keeps_the_original() {
        let (root, id) = setup(&[("a.png", png_bytes(100, 100))]);
        let cancel = AtomicBool::new(true);
        let mut encode = fake_avif_encoder;
        let outcome = convert_archive(root.path(), &id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("convert");
        assert_eq!(outcome, ConvertOutcome::Cancelled);
        assert!(root
            .path()
            .join(format!("archives/{}/sample.cbz", &id[..2]))
            .is_file());
        assert!(!root
            .path()
            .join(format!("archives/.staging/{id}.convert.part"))
            .exists());
    }

    #[test]
    fn oversized_image_encoder_failure_keeps_that_image_and_continues() {
        let (root, id) = setup(&[
            ("tall.png", png_bytes(64, SVT_MAX_HEIGHT + 2)),
            ("small.png", png_bytes(300, 400)),
        ]);
        let cancel = AtomicBool::new(false);
        let mut encode = |input: &Path, output: &Path, speed: u8| {
            let (width, height) = image::image_dimensions(input).expect("dimensions");
            if exceeds_svt_limit(width, height) {
                return Err("ImageMagick failed".to_string());
            }
            fake_avif_encoder(input, output, speed)
        };
        let outcome = convert_archive(root.path(), &id, 6, &cancel, &mut encode, &mut |_| {})
            .expect("oversized failures must not abort the conversion");

        assert!(
            matches!(
                outcome,
                ConvertOutcome::Converted {
                    converted_images: 1,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    #[test]
    fn counts_only_convertible_images_over_the_encoder_limit() {
        let (root, id) = setup(&[
            ("tall.png", png_bytes(64, SVT_MAX_HEIGHT + 2)),
            ("limit.png", png_bytes(64, SVT_MAX_HEIGHT)),
            ("notes.txt", b"text".to_vec()),
        ]);

        assert_eq!(count_oversized_images(root.path(), &id), Ok(1));
    }

    #[test]
    #[ignore = "requires ImageMagick with AVIF support"]
    fn imagemagick_encodes_an_oversized_image() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let input = directory.path().join("in.png");
        let output = directory.path().join("out.avif");
        fs::write(&input, png_bytes(64, SVT_MAX_HEIGHT + 2)).expect("input");

        run_imagemagick(&input, &output, 10).expect("ImageMagick");

        assert_eq!(&fs::read(output).expect("output")[4..12], b"ftypavif");
    }

    #[test]
    fn encoder_failure_keeps_the_original_and_cleans_temporary_files() {
        let (root, id) = setup(&[("a.png", png_bytes(100, 100))]);
        let cancel = AtomicBool::new(false);
        let mut encode = |_: &Path, _: &Path, _: u8| Err("sidecar failed".to_string());
        let error = convert_archive(root.path(), &id, 6, &cancel, &mut encode, &mut |_| {})
            .expect_err("encoder errors must abort the conversion");

        assert!(error.contains("sidecar failed"));
        assert!(root
            .path()
            .join(format!("archives/{}/sample.cbz", &id[..2]))
            .is_file());
        assert_eq!(
            fs::read_dir(root.path().join("archives/.staging"))
                .expect("staging directory")
                .count(),
            0
        );
    }

    #[test]
    fn rejects_avif_speed_outside_supported_range() {
        let cancel = AtomicBool::new(false);
        let mut encode = fake_avif_encoder;
        let error = convert_archive(
            Path::new("missing-repository"),
            "id",
            0,
            &cancel,
            &mut encode,
            &mut |_| {},
        )
        .expect_err("invalid speed should be rejected");
        assert_eq!(error, "AVIF速度は1〜10で指定してください。");
    }

    #[test]
    fn detects_animated_png() {
        assert!(!is_animated_png(&png_bytes(8, 8)));
        let mut animated = b"\x89PNG\r\n\x1a\n".to_vec();
        animated.extend_from_slice(&[0, 0, 0, 0]);
        animated.extend_from_slice(b"acTL");
        animated.extend_from_slice(&[0; 4]);
        assert!(is_animated_png(&animated));
    }
}
