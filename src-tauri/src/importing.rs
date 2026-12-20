use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::{
    fs::File as StdFile,
    io::{Read, Seek, SeekFrom},
    os::fd::AsRawFd,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Output, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use tokio::fs::{self, File, OpenOptions};

static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);
pub(crate) const CANCELLED: &str = "インポートを中断しました。";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProgress {
    pub phase: &'static str,
    pub cancellable: bool,
}

#[derive(Clone)]
pub struct ImportControl {
    pub cancel: Arc<AtomicBool>,
    pub progress: Arc<dyn Fn(ImportProgress) + Send + Sync>,
    pub use_worker: bool,
}

pub fn run_import_worker(args: &[std::ffi::OsString]) -> Result<(), String> {
    let [operation, source, format, output] = args else {
        return Err("インポート補助プロセスの引数が不正です。".to_string());
    };
    let source = Path::new(source);
    let format = format
        .to_str()
        .ok_or_else(|| "インポート形式が不正です。".to_string())?;
    if operation == "count" {
        let count = crate::thumbnails::count_pages(source, format)?;
        println!(
            "{}",
            serde_json::to_string(&count).map_err(|error| error.to_string())?
        );
    } else if operation == "cover" {
        crate::thumbnails::create_thumbnail(source, format, Path::new(output))?;
    } else if operation == "image" {
        crate::thumbnails::create_thumbnail_from_file(source, Path::new(output))?;
    } else {
        return Err("インポート補助プロセスの操作が不正です。".to_string());
    }
    Ok(())
}

fn run_cancellable_command(
    mut command: Command,
    cancel: &AtomicBool,
    description: &str,
) -> Result<Output, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{description}を開始できませんでした: {error}"))?;
    loop {
        if cancel.load(Ordering::SeqCst) {
            if let Err(error) = child.kill() {
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    state => {
                        let state_error = state.err().map(|error| error.to_string());
                        child.wait_with_output().map_err(|wait_error| {
                            format!("{description}を中断できず、終了も確認できませんでした: {error}; {wait_error}")
                        })?;
                        return Err(format!(
                            "{description}を中断できませんでした: {error}{}",
                            state_error
                                .map(|message| format!(" 状態確認失敗: {message}"))
                                .unwrap_or_default()
                        ));
                    }
                }
            }
            child
                .wait_with_output()
                .map_err(|error| format!("{description}の終了を確認できませんでした: {error}"))?;
            return Err(CANCELLED.to_string());
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return child.wait_with_output().map_err(|error| {
                    format!("{description}の結果を取得できませんでした: {error}")
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let kill_error = child.kill().err();
                let wait_error = child.wait_with_output().err();
                return Err(format!(
                    "{description}の状態を確認できませんでした: {error}{}{}",
                    kill_error
                        .map(|error| format!(" 中断失敗: {error}"))
                        .unwrap_or_default(),
                    wait_error
                        .map(|error| format!(" 終了確認失敗: {error}"))
                        .unwrap_or_default()
                ));
            }
        }
    }
}

fn run_worker(
    operation: &str,
    source: &Path,
    format: &str,
    output: &Path,
    cancel: &AtomicBool,
) -> Result<Output, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("インポート補助プロセスを特定できませんでした: {error}"))?;
    let mut command = Command::new(executable);
    command
        .arg("--import-worker")
        .arg(operation)
        .arg(source)
        .arg(format)
        .arg(output);
    let result = run_cancellable_command(command, cancel, "インポート補助プロセス")?;
    if !result.status.success() {
        return Err(format!(
            "インポート補助プロセスが失敗しました: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(result)
}

impl ImportControl {
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err(CANCELLED.to_string())
        } else {
            Ok(())
        }
    }

    fn report(&self, phase: &'static str, cancellable: bool) {
        (self.progress)(ImportProgress { phase, cancellable });
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ImportOutcome {
    Imported {
        archive_id: String,
        relative_path: String,
        file_size: u64,
        source_removed: bool,
        warning: Option<String>,
    },
    Duplicate {
        archive_id: String,
        relative_path: String,
    },
    Cancelled,
}

#[cfg(test)]
pub async fn import_archive(
    repository_root: &Path,
    source_path: &Path,
) -> Result<ImportOutcome, String> {
    import_archive_with_thumbnail(repository_root, source_path, None).await
}

#[cfg(test)]
pub async fn import_archive_with_thumbnail(
    repository_root: &Path,
    source_path: &Path,
    thumbnail_source: Option<&Path>,
) -> Result<ImportOutcome, String> {
    let control = ImportControl {
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(|_| {}),
        use_worker: false,
    };
    import_archive_controlled(repository_root, source_path, thumbnail_source, &control).await
}

pub async fn import_archive_controlled(
    repository_root: &Path,
    source_path: &Path,
    thumbnail_source: Option<&Path>,
    control: &ImportControl,
) -> Result<ImportOutcome, String> {
    match import_archive_inner(repository_root, source_path, thumbnail_source, control).await {
        Err(error) if error == CANCELLED => Ok(ImportOutcome::Cancelled),
        result => result,
    }
}

async fn import_archive_inner(
    repository_root: &Path,
    source_path: &Path,
    thumbnail_source: Option<&Path>,
    control: &ImportControl,
) -> Result<ImportOutcome, String> {
    control.report("analyze", true);
    control.check()?;
    let path_metadata = fs::symlink_metadata(source_path)
        .await
        .map_err(|error| format!("選択したファイルを確認できませんでした: {error}"))?;
    if path_metadata.file_type().is_symlink() {
        return Err("シンボリックリンクではなく、アーカイブ本体を選択してください。".to_string());
    }
    if !path_metadata.is_file() {
        return Err("インポート対象には通常ファイルを選択してください。".to_string());
    }

    let source_path = source_path
        .canonicalize()
        .map_err(|error| format!("選択したファイルの場所を確定できませんでした: {error}"))?;
    let filename = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            "ファイル名をUTF-8として扱えません。ファイル名を変更してから再試行してください。"
                .to_string()
        })?
        .to_string();
    let extension = source_path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "対応する拡張子のアーカイブを選択してください。".to_string())?;
    if ![
        "7z", "zip", "rar", "cbz", "cbr", "pdf", "epub", "azw3", "mkv", "mp4",
    ]
    .contains(&extension.as_str())
    {
        return Err(format!(
            "対応していないファイル形式です: .{extension}（7z、zip、rar、cbz、cbr、pdf、epub、azw3、mkv、mp4に対応）"
        ));
    }
    let is_video = matches!(extension.as_str(), "mkv" | "mp4");
    let thumbnail_source = if is_video {
        thumbnail_source
            .map(|path| validate_package_image_source(path, &source_path))
            .transpose()?
    } else {
        if thumbnail_source.is_some() {
            return Err("パッケージ画像を指定できるのは動画ファイルのみです。".to_string());
        }
        None
    };

    let lock_path = source_path.clone();
    let cancel = control.cancel.clone();
    let source_lock = tokio::task::spawn_blocking(move || {
        open_shared_locked_file_cancellable(&lock_path, &cancel)
    })
    .await
    .map_err(|error| format!("元ファイルのロック処理に失敗しました: {error}"))??;
    control.check()?;
    let source_metadata = source_lock
        .metadata()
        .map_err(|error| format!("元ファイルの情報を取得できませんでした: {error}"))?;
    if !source_metadata.is_file() {
        return Err("インポート対象には通常ファイルを選択してください。".to_string());
    }

    let mut header_file = source_lock
        .try_clone()
        .map_err(|error| format!("アーカイブのヘッダーを読み込めませんでした: {error}"))?;
    let mut header = [0_u8; 80];
    let header_length = if extension == "azw3" {
        header_file
            .read_exact(&mut header)
            .map_err(|error| format!("アーカイブのヘッダーを読み込めませんでした: {error}"))?;
        80
    } else {
        header_file
            .read(&mut header[..16])
            .map_err(|error| format!("アーカイブのヘッダーを読み込めませんでした: {error}"))?
    };
    validate_signature(&extension, &header[..header_length])?;

    let hash_file = source_lock
        .try_clone()
        .map_err(|error| format!("アーカイブのハッシュ計算を開始できませんでした: {error}"))?;
    control.report("hash", true);
    let cancel = control.cancel.clone();
    let archive_id = tokio::task::spawn_blocking(move || sha256sum_file(hash_file, &cancel))
        .await
        .map_err(|error| format!("SHA-256計算処理に失敗しました: {error}"))??;
    control.check()?;
    let file_size = source_metadata.len();

    let database_path = repository_root.join("database/library.sqlite3");
    let existing_archive = find_archive(&database_path, &archive_id)?;
    if let Some(relative_path) = existing_archive {
        return Ok(ImportOutcome::Duplicate {
            archive_id,
            relative_path,
        });
    }

    let count_path = source_path.clone();
    let count_format = extension.clone();
    let cancel = control.cancel.clone();
    let use_worker = control.use_worker;
    control.report("analyze", true);
    let page_count = match tokio::task::spawn_blocking(move || {
        if use_worker {
            let output = run_worker("count", &count_path, &count_format, Path::new(""), &cancel)?;
            serde_json::from_slice(&output.stdout)
                .map_err(|error| format!("ページ数の結果を読み取れませんでした: {error}"))
        } else {
            crate::thumbnails::count_pages(&count_path, &count_format)
        }
    })
    .await
    {
        Ok(Ok(count)) => count,
        Ok(Err(error)) if error == CANCELLED => return Err(error),
        Ok(Err(error)) => {
            return Err(format!(
                "ページ数を取得できなかったため、インポートを中止しました: {error}"
            ));
        }
        Err(error) => {
            return Err(format!(
                "ページ数の取得処理に失敗したため、インポートを中止しました: {error}"
            ));
        }
    };
    control.check()?;

    let thumbnail_relative_path = if is_video && thumbnail_source.is_none() {
        None
    } else {
        Some(format!(
            "thumbnails/{}/{}.webp",
            &archive_id[..2],
            archive_id
        ))
    };
    let thumbnail_destination = thumbnail_relative_path
        .as_deref()
        .map(|relative| repository_root.join(relative));
    let thumbnail_staging_path = if thumbnail_relative_path.is_some() {
        let thumbnail_staging_directory = repository_root.join("thumbnails/.staging");
        if let Err(error) = fs::create_dir_all(&thumbnail_staging_directory).await {
            return Err(format!(
                "サムネイル用一時ディレクトリを作成できませんでした: {error}"
            ));
        }
        let staging =
            thumbnail_staging_directory.join(format!("{}.webp.part", next_staging_name()));
        let output_path = staging.clone();
        let thumbnail_source = thumbnail_source.clone();
        let thumbnail_archive_path = source_path.clone();
        let thumbnail_format = extension.clone();
        let cancel = control.cancel.clone();
        let use_worker = control.use_worker;
        control.report("thumbnail", true);
        let generated_thumbnail = tokio::task::spawn_blocking(move || match thumbnail_source {
            Some(image_path) => {
                if use_worker {
                    run_worker("image", &image_path, "", &output_path, &cancel).map(|_| ())
                } else {
                    crate::thumbnails::create_thumbnail_from_file(&image_path, &output_path)
                }
            }
            None => {
                if use_worker {
                    run_worker(
                        "cover",
                        &thumbnail_archive_path,
                        &thumbnail_format,
                        &output_path,
                        &cancel,
                    )
                    .map(|_| ())
                } else {
                    crate::thumbnails::create_thumbnail(
                        &thumbnail_archive_path,
                        &thumbnail_format,
                        &output_path,
                    )
                }
            }
        })
        .await;
        match generated_thumbnail {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if error == CANCELLED {
                    remove_cancelled_staging(&staging).await?;
                    return Err(error);
                }
                remove_if_exists(&staging).await;
                return Err(format!(
                    "パッケージ画像または表紙サムネイルを作成できなかったため、インポートを中止しました: {error}"
                ));
            }
            Err(error) => {
                remove_if_exists(&staging).await;
                return Err(format!("サムネイル生成処理に失敗しました: {error}"));
            }
        }
        Some(staging)
    } else {
        None
    };

    if let Err(error) = control.check() {
        if let Some(staging) = &thumbnail_staging_path {
            remove_cancelled_staging(staging).await?;
        }
        return Err(error);
    }

    if !metadata_matches(
        &source_metadata,
        &fs::symlink_metadata(&source_path).await.ok(),
    ) {
        if let Some(staging) = &thumbnail_staging_path {
            remove_if_exists(staging).await;
        }
        return Err(
            "処理中に元ファイルの場所または内容が変わったため、インポートを中止しました。"
                .to_string(),
        );
    }

    let relative_path = format!("archives/{}/{}", &archive_id[..2], filename);
    let destination = repository_root.join(&relative_path);
    let destination_directory = destination
        .parent()
        .ok_or_else(|| "アーカイブの保存先を作成できませんでした。".to_string())?;
    if let Err(error) = fs::create_dir_all(destination_directory).await {
        if let Some(staging) = &thumbnail_staging_path {
            remove_if_exists(staging).await;
        }
        return Err(format!("アーカイブの保存先を作成できませんでした: {error}"));
    }
    let archive_staging_path = repository_root
        .join("archives/.staging")
        .join(next_staging_name());
    control.report("copy", true);
    let destination_created = match install_archive(
        &source_path,
        &destination,
        &archive_staging_path,
        &archive_id,
        &control.cancel,
    )
    .await
    {
        Ok(created) => created,
        Err(error) => {
            if let Some(staging) = &thumbnail_staging_path {
                if error == CANCELLED {
                    remove_cancelled_staging(staging).await?;
                } else {
                    remove_if_exists(staging).await;
                }
            }
            remove_empty_directory(destination_directory).await;
            return Err(error);
        }
    };
    let source_is_destination = source_path == destination
        || fs::canonicalize(&destination)
            .await
            .is_ok_and(|path| path == source_path);

    if control.cancel.load(Ordering::SeqCst) {
        let staging_error = if let Some(staging) = &thumbnail_staging_path {
            remove_cancelled_staging(staging).await.err()
        } else {
            None
        };
        let archive_error = rollback_archive(&destination, destination_created).await;
        let errors = [staging_error, archive_error]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        if !errors.is_empty() {
            return Err(format!("{CANCELLED} {errors}"));
        }
        return Err(CANCELLED.to_string());
    }

    let thumbnail_created = if let (Some(staging), Some(thumbnail_destination)) =
        (&thumbnail_staging_path, &thumbnail_destination)
    {
        let thumbnail_directory = thumbnail_destination
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| repository_root.join("thumbnails"));
        if let Err(error) = fs::create_dir_all(&thumbnail_directory).await {
            remove_if_exists(staging).await;
            let rollback = rollback_archive(&destination, destination_created).await;
            return Err(format!(
                "サムネイルの保存先を作成できませんでした: {error}{}",
                rollback
                    .map(|message| format!(" {message}"))
                    .unwrap_or_default()
            ));
        }
        match place_thumbnail(staging, thumbnail_destination).await {
            Ok(created) => Some((thumbnail_destination.clone(), created)),
            Err(error) => {
                remove_if_exists(staging).await;
                let rollback = rollback_archive(&destination, destination_created).await;
                remove_empty_directory(&thumbnail_directory).await;
                return Err(format!(
                    "サムネイルを保存できませんでした: {error}{}",
                    rollback
                        .map(|message| format!(" {message}"))
                        .unwrap_or_default()
                ));
            }
        }
    } else {
        None
    };

    if control.cancel.load(Ordering::SeqCst) {
        let archive_error = rollback_archive(&destination, destination_created).await;
        let thumbnail_error = if let Some((path, created)) = thumbnail_created {
            rollback_archive(&path, created).await
        } else {
            None
        };
        let errors = [archive_error, thumbnail_error]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        return if errors.is_empty() {
            Err(CANCELLED.to_string())
        } else {
            Err(format!("{CANCELLED} {errors}"))
        };
    }
    control.report("finalize", false);
    if let Err(error) = register_archive(
        &database_path,
        &archive_id,
        &filename,
        &relative_path,
        thumbnail_relative_path.as_deref(),
        &extension,
        file_size,
        page_count,
    ) {
        let archive_rollback_error = rollback_archive(&destination, destination_created).await;
        let thumbnail_rollback_error = if let Some((path, created)) = thumbnail_created {
            rollback_archive(&path, created).await
        } else {
            None
        };
        let rollback_message = [archive_rollback_error, thumbnail_rollback_error]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        if !rollback_message.is_empty() {
            return Err(format!("{error} {rollback_message}"));
        }
        return Err(error);
    }

    if source_is_destination {
        return Ok(ImportOutcome::Imported {
            archive_id,
            relative_path,
            file_size,
            source_removed: false,
            warning: Some("元ファイルは既にリポジトリの保存先にあります。".to_string()),
        });
    }

    let current_metadata = fs::symlink_metadata(&source_path).await.ok();
    if !metadata_matches(&source_metadata, &current_metadata) {
        return Ok(ImportOutcome::Imported {
            archive_id,
            relative_path,
            file_size,
            source_removed: false,
            warning: Some(
                "アーカイブは登録されましたが、元ファイルの場所または内容が変わったため、元ファイルは削除していません。"
                    .to_string(),
            ),
        });
    }

    match fs::remove_file(&source_path).await {
        Ok(()) => Ok(ImportOutcome::Imported {
            archive_id,
            relative_path,
            file_size,
            source_removed: true,
            warning: None,
        }),
        Err(error) => Ok(ImportOutcome::Imported {
            archive_id,
            relative_path,
            file_size,
            source_removed: false,
            warning: Some(format!(
                "アーカイブは登録されましたが、元ファイルを削除できませんでした。元のファイルが残っています: {error}"
            )),
        }),
    }
}

fn metadata_matches(expected: &std::fs::Metadata, actual: &Option<std::fs::Metadata>) -> bool {
    actual.as_ref().is_some_and(|actual| {
        expected.dev() == actual.dev()
            && expected.ino() == actual.ino()
            && expected.len() == actual.len()
            && expected.modified().ok() == actual.modified().ok()
    })
}

#[cfg(test)]
fn open_shared_locked_file(path: &Path) -> Result<StdFile, String> {
    open_shared_locked_file_cancellable(path, &AtomicBool::new(false))
}

fn open_shared_locked_file_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<StdFile, String> {
    let file = StdFile::open(path)
        .map_err(|error| format!("元ファイルを読み取り専用で開けませんでした: {error}"))?;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if result == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock
            && error.kind() != std::io::ErrorKind::Interrupted
        {
            return Err(format!(
                "元ファイルの共有ロックを取得できませんでした: {error}"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn sha256sum_file(mut file: StdFile, cancel: &AtomicBool) -> Result<String, String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("SHA-256計算の準備に失敗しました: {error}"))?;
    let mut command = Command::new("sha256sum");
    command.stdin(Stdio::from(file));
    let output = run_cancellable_command(command, cancel, "sha256sum")?;
    if !output.status.success() {
        return Err(format!(
            "sha256sumに失敗しました: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let digest = output
        .stdout
        .get(..64)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .filter(|digest| digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "sha256sumの出力を解釈できませんでした。".to_string())?;
    Ok(digest.to_ascii_lowercase())
}

async fn hash_file(path: &Path, cancel: Arc<AtomicBool>) -> Result<String, String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = StdFile::open(&path)
            .map_err(|error| format!("保存済みアーカイブを開けませんでした: {error}"))?;
        sha256sum_file(file, &cancel).map_err(|error| {
            if error == CANCELLED {
                error
            } else {
                format!("保存済みアーカイブを検証できませんでした: {error}")
            }
        })
    })
    .await
    .map_err(|error| format!("保存済みアーカイブの検証処理に失敗しました: {error}"))?
}

async fn install_archive(
    source: &Path,
    destination: &Path,
    staging: &Path,
    archive_id: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, String> {
    match fs::hard_link(source, destination).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_existing_archive(destination, archive_id, cancel.clone()).await
        }
        Err(link_error) => {
            let staging_directory = staging
                .parent()
                .ok_or_else(|| "インポート用一時ディレクトリが不正です。".to_string())?;
            fs::create_dir_all(staging_directory)
                .await
                .map_err(|error| {
                    format!("インポート用一時ディレクトリを作成できませんでした: {error}")
                })?;
            if let Err(copy_error) = copy_with_cp(source, staging, cancel.clone()).await {
                if copy_error == CANCELLED {
                    remove_cancelled_staging(staging).await?;
                    return Err(copy_error);
                }
                remove_if_exists(staging).await;
                return Err(format!(
                    "元ファイルを保存先へ直接配置できませんでした ({link_error})。代替コピーにも失敗しました: {copy_error}"
                ));
            }
            match fs::hard_link(staging, destination).await {
                Ok(()) => {
                    if let Err(error) = fs::remove_file(staging).await {
                        let rollback = fs::remove_file(destination).await;
                        let rollback_message = rollback
                            .err()
                            .map(|rollback_error| {
                                format!(" 保存先の取り消しにも失敗しました: {rollback_error}")
                            })
                            .unwrap_or_default();
                        return Err(format!(
                            "アーカイブの一時ファイルを整理できませんでした: {error}{rollback_message}"
                        ));
                    }
                    Ok(true)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    remove_if_exists(staging).await;
                    validate_existing_archive(destination, archive_id, cancel.clone()).await
                }
                Err(error) => {
                    remove_if_exists(staging).await;
                    Err(format!("アーカイブを保存先へ配置できませんでした: {error}"))
                }
            }
        }
    }
}

async fn validate_existing_archive(
    destination: &Path,
    archive_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<bool, String> {
    match hash_file(destination, cancel).await {
        Ok(existing_hash) if existing_hash == archive_id => Ok(false),
        Ok(_) => Err("同じ分散ディレクトリに同名で内容の異なるアーカイブが既にあります。ファイル名はリネームしないため、元ファイルの名前を変更してからインポートしてください。".to_string()),
        Err(error) if error == CANCELLED => Err(error),
        Err(error) => Err(format!(
            "保存先にファイルがありますが内容を検証できませんでした: {error}"
        )),
    }
}

async fn copy_with_cp(
    source: &Path,
    destination: &Path,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new("cp");
        command
            .arg("--reflink=auto")
            .arg("--no-preserve=mode")
            .arg("--")
            .arg(&source)
            .arg(&destination);
        let output = run_cancellable_command(command, &cancel, "cp")?;
        if output.status.success() {
            let copied_file = StdFile::options()
                .write(true)
                .open(&destination)
                .map_err(|error| format!("コピーしたアーカイブを開けませんでした: {error}"))?;
            copied_file.sync_all().map_err(|error| {
                format!("コピーしたアーカイブをディスクへ保存できませんでした: {error}")
            })
        } else {
            Err(format!(
                "cpに失敗しました: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    })
    .await
    .map_err(|error| format!("アーカイブのコピー処理に失敗しました: {error}"))?
}

async fn place_thumbnail(staging: &Path, destination: &Path) -> Result<bool, String> {
    match fs::hard_link(staging, destination).await {
        Ok(()) => {
            if let Err(error) = fs::remove_file(staging).await {
                let rollback = fs::remove_file(destination).await;
                let rollback_message = rollback
                    .err()
                    .map(|rollback_error| {
                        format!(" サムネイル配置の取り消しにも失敗しました: {rollback_error}")
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "サムネイル一時ファイルを整理できませんでした: {error}{rollback_message}"
                ));
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_if_exists(staging).await;
            let existing_path = destination.to_path_buf();
            tokio::task::spawn_blocking(move || {
                crate::thumbnails::validate_existing_thumbnail(&existing_path)
            })
            .await
            .map_err(|error| format!("既存サムネイルの検証に失敗しました: {error}"))??;
            Ok(false)
        }
        Err(_link_error) if destination.exists() => {
            remove_if_exists(staging).await;
            let existing_path = destination.to_path_buf();
            tokio::task::spawn_blocking(move || {
                crate::thumbnails::validate_existing_thumbnail(&existing_path)
            })
            .await
            .map_err(|error| format!("既存サムネイルの検証に失敗しました: {error}"))??;
            Ok(false)
        }
        Err(link_error) => {
            if let Err(copy_error) = copy_staged_file(staging, destination).await {
                return Err(format!(
                    "サムネイルの配置に失敗しました ({link_error}): {copy_error}"
                ));
            }
            if let Err(error) = fs::remove_file(staging).await {
                let rollback = fs::remove_file(destination).await;
                let rollback_message = rollback
                    .err()
                    .map(|rollback_error| {
                        format!(" サムネイル配置の取り消しにも失敗しました: {rollback_error}")
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "サムネイル一時ファイルを整理できませんでした: {error}{rollback_message}"
                ));
            }
            Ok(true)
        }
    }
}

async fn rollback_archive(path: &Path, created: bool) -> Option<String> {
    if !created {
        return None;
    }
    let result = match fs::remove_file(path).await {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "作成したファイルを取り消せませんでした ({}): {error}",
            path.display()
        )),
    };
    if let Some(parent) = path.parent() {
        remove_empty_directory(parent).await;
    }
    result
}

// 空でない場合は削除に失敗するため、他のファイルは巻き込まない。
async fn remove_empty_directory(path: &Path) {
    let _ = fs::remove_dir(path).await;
}

async fn copy_staged_file(source: &Path, destination: &Path) -> Result<(), String> {
    let mut staged_file = File::open(source)
        .await
        .map_err(|error| format!("一時アーカイブを開けませんでした: {error}"))?;
    let mut destination_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await
        .map_err(|error| format!("保存先ファイルを安全に作成できませんでした: {error}"))?;

    let result = async {
        tokio::io::copy(&mut staged_file, &mut destination_file)
            .await
            .map_err(|error| format!("アーカイブを保存先へコピーできませんでした: {error}"))?;
        destination_file
            .sync_all()
            .await
            .map_err(|error| format!("アーカイブをディスクへ保存できませんでした: {error}"))
    }
    .await;

    drop(destination_file);
    if result.is_err() {
        remove_if_exists(destination).await;
    }
    result
}

fn validate_package_image_source(
    path: &Path,
    video_path: &Path,
) -> Result<std::path::PathBuf, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("指定されたパッケージ画像を確認できませんでした: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(
            "パッケージ画像にはシンボリックリンクではない通常ファイルを選択してください。"
                .to_string(),
        );
    }
    if metadata.len() > 64 * 1024 * 1024 {
        return Err("パッケージ画像のファイルサイズが上限（64 MiB）を超えています。".to_string());
    }

    let image_path = path
        .canonicalize()
        .map_err(|error| format!("パッケージ画像の場所を確定できませんでした: {error}"))?;
    let image_stem = image_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| "パッケージ画像のファイル名を読み取れません。".to_string())?;
    let image_parent = image_path
        .parent()
        .ok_or_else(|| "パッケージ画像の場所を確認できません。".to_string())?;
    let video_stem = video_path.file_stem().and_then(|stem| stem.to_str());
    let video_parent = video_path.parent();
    if Some(image_stem) != video_stem || Some(image_parent) != video_parent {
        return Err(
            "パッケージ画像のファイル名（拡張子を除く）は動画と一致させてください。".to_string(),
        );
    }
    let extension = image_path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "対応する画像形式（PNG、WebP、JPEGなど）を選択してください。".to_string())?;
    if !matches!(
        extension.as_str(),
        "png" | "webp" | "jpg" | "jpeg" | "gif" | "bmp"
    ) {
        return Err(format!(
            "対応していないパッケージ画像形式です: .{extension}"
        ));
    }
    if !image_parent.is_dir() {
        return Err("パッケージ画像の保存場所が不正です。".to_string());
    }
    Ok(image_path)
}

fn validate_signature(extension: &str, header: &[u8]) -> Result<(), String> {
    let is_valid = match extension {
        "pdf" => header.starts_with(b"%PDF-"),
        "7z" => header.starts_with(&[0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c]),
        "zip" | "cbz" => {
            header.starts_with(b"PK\x03\x04")
                || header.starts_with(b"PK\x05\x06")
                || header.starts_with(b"PK\x07\x08")
        }
        "rar" | "cbr" => {
            header.starts_with(b"Rar!\x1a\x07\x00") || header.starts_with(b"Rar!\x1a\x07\x01\x00")
        }
        "epub" => {
            header.starts_with(b"PK\x03\x04")
                || header.starts_with(b"PK\x05\x06")
                || header.starts_with(b"PK\x07\x08")
        }
        "azw3" => header.get(60..68) == Some(b"BOOKMOBI"),
        "mkv" => header.starts_with(b"\x1a\x45\xdf\xa3"),
        "mp4" => header.len() >= 12 && header.get(4..8) == Some(b"ftyp"),
        _ => false,
    };

    if is_valid {
        Ok(())
    } else {
        Err(format!(
            "拡張子 .{extension} とファイルのヘッダーが一致しません。ファイル形式と破損の有無を確認してください。"
        ))
    }
}

fn find_archive(database_path: &Path, archive_id: &str) -> Result<Option<String>, String> {
    let connection = Connection::open(database_path)
        .map_err(|error| format!("ライブラリDBを開けませんでした: {error}"))?;
    connection
        .query_row(
            "SELECT relative_path FROM archives WHERE archive_id = ?1 OR converted_from = ?1",
            [archive_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| format!("重複チェックに失敗しました: {error}"))
}

fn register_archive(
    database_path: &Path,
    archive_id: &str,
    filename: &str,
    relative_path: &str,
    thumbnail_relative_path: Option<&str>,
    format: &str,
    file_size: u64,
    page_count: Option<u64>,
) -> Result<(), String> {
    let file_size = i64::try_from(file_size)
        .map_err(|_| "アーカイブのサイズがDBで扱える範囲を超えています。".to_string())?;
    let page_count = page_count
        .map(i64::try_from)
        .transpose()
        .map_err(|_| "ページ数がDBで扱える範囲を超えています。".to_string())?;
    let mut connection = Connection::open(database_path)
        .map_err(|error| format!("ライブラリDBを開けませんでした: {error}"))?;
    let transaction = connection
        .transaction()
        .map_err(|error| format!("DB登録を開始できませんでした: {error}"))?;
    transaction
        .execute(
            "INSERT INTO archives (
                archive_id, original_filename, original_path, relative_path,
                format, file_size, thumbnail_relative_path, imported_at, page_count
            ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?7)",
            params![
                archive_id,
                filename,
                relative_path,
                format,
                file_size,
                thumbnail_relative_path,
                page_count
            ],
        )
        .map_err(|error| format!("アーカイブ情報をDBへ登録できませんでした: {error}"))?;
    let (classifications, authors, series) = parse_filename_tags(filename);
    for (category, names) in [
        ("classification", classifications),
        ("author", authors),
        ("series", series),
    ] {
        for name in names {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO tags (name, category) VALUES (?1, ?2)",
                    params![name, category],
                )
                .map_err(|error| format!("タグを作成できませんでした: {error}"))?;
            transaction
                .execute(
                    "INSERT OR IGNORE INTO archive_tags (archive_id, tag_id)
                     SELECT ?1, id FROM tags WHERE name = ?2 AND category = ?3",
                    params![archive_id, name, category],
                )
                .map_err(|error| format!("タグを付けられませんでした: {error}"))?;
        }
    }

    transaction
        .commit()
        .map_err(|error| format!("アーカイブ情報の登録を確定できませんでした: {error}"))
}

const MAX_TAG_NAME_CHARS: usize = 100;

// ファイル名先頭に連続するタグ表記を分類・作者・シリーズごとに解析する。
fn parse_filename_tags(filename: &str) -> (Vec<&str>, Vec<&str>, Vec<&str>) {
    let valid = |name: &str| !name.is_empty() && name.chars().count() <= MAX_TAG_NAME_CHARS;
    let mut classifications = Vec::new();
    let mut authors = Vec::new();
    let mut series = Vec::new();
    let mut remaining = filename.trim_start();

    loop {
        let Some(open) = remaining.chars().next() else {
            break;
        };
        let (close, tags) = match open {
            '(' => (')', &mut classifications),
            '[' => (']', &mut authors),
            '{' => ('}', &mut series),
            _ => break,
        };
        let Some((name, rest)) = remaining[open.len_utf8()..].split_once(close) else {
            break;
        };
        let name = name.trim();
        if valid(name) {
            tags.push(name);
        }
        remaining = rest.trim_start();
    }

    (classifications, authors, series)
}

fn next_staging_name() -> String {
    let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{timestamp}-{sequence}.part", std::process::id())
}

async fn remove_if_exists(path: &Path) {
    if let Err(error) = fs::remove_file(path).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "一時ファイルを削除できませんでした ({}): {error}",
                path.display()
            );
        }
    }
}

async fn remove_cancelled_staging(path: &Path) -> Result<(), String> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "中断したインポートの一時ファイルを削除できませんでした ({}): {error}",
            path.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_filename_tags;
    use super::validate_signature;
    use super::{import_archive, ImportOutcome};

    #[test]
    fn parses_multiple_filename_tags_from_the_prefix() {
        assert_eq!(
            parse_filename_tags("(一般コミック)[山田太郎]タイトル.zip"),
            (vec!["一般コミック"], vec!["山田太郎"], Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("(コミック)タイトル.zip"),
            (vec!["コミック"], Vec::<&str>::new(), Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("[作者名]タイトル.zip"),
            (Vec::<&str>::new(), vec!["作者名"], Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("(分類1)(分類2)[作者1][作者2]{シリーズ1}{シリーズ2} タイトル.zip"),
            (
                vec!["分類1", "分類2"],
                vec!["作者1", "作者2"],
                vec!["シリーズ1", "シリーズ2"]
            )
        );
        assert_eq!(
            parse_filename_tags("{シリーズ}[作者](分類) タイトル.zip"),
            (vec!["分類"], vec!["作者"], vec!["シリーズ"])
        );
        assert_eq!(
            parse_filename_tags("タイトル(分類)[作者].zip"),
            (Vec::<&str>::new(), Vec::<&str>::new(), Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("(コミック) [作者名] とらのあな限定 小冊子.zip"),
            (vec!["コミック"], vec!["作者名"], Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("( コミック )  [ 作者名 ] { シリーズ }タイトル.zip"),
            (vec!["コミック"], vec!["作者名"], vec!["シリーズ"])
        );
        assert_eq!(
            parse_filename_tags("()[作者]{}x.zip"),
            (Vec::<&str>::new(), vec!["作者"], Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("[]{}x.zip"),
            (Vec::<&str>::new(), Vec::<&str>::new(), Vec::<&str>::new())
        );
        assert_eq!(
            parse_filename_tags("(分類)[ ]{シリーズ}x.zip"),
            (vec!["分類"], Vec::<&str>::new(), vec!["シリーズ"])
        );
    }

    #[test]
    fn validates_pdf_header() {
        assert!(validate_signature("pdf", b"%PDF-1.7").is_ok());
        assert!(validate_signature("pdf", b"not a PDF").is_err());
    }

    #[test]
    fn validates_epub_and_azw3_container_headers() {
        assert!(validate_signature("epub", b"PK\x03\x04rest").is_ok());
        assert!(validate_signature("epub", b"not an EPUB").is_err());
        let mut azw3_header = [0; 80];
        azw3_header[60..68].copy_from_slice(b"BOOKMOBI");
        assert!(validate_signature("azw3", &azw3_header).is_ok());
        assert!(validate_signature("azw3", b"not an AZW3").is_err());
    }

    #[test]
    fn validates_video_container_headers() {
        assert!(validate_signature("mkv", b"\x1a\x45\xdf\xa3rest").is_ok());
        assert!(validate_signature("mkv", b"not Matroska").is_err());
        assert!(validate_signature("mp4", b"\0\0\0\x18ftypisom").is_ok());
        assert!(validate_signature("mp4", b"\0\0\0\x18moovisom").is_err());
    }

    use crate::database;
    use image::{ImageEncoder, RgbImage};
    use sha2::{Digest, Sha256};
    use std::{
        io::{Cursor, Write},
        path::Path,
    };
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn initialize_repository(root: &Path) {
        for directory in ["archives", "thumbnails", "database"] {
            std::fs::create_dir_all(root.join(directory)).expect("create repository directory");
        }
        database::initialize(&root.join("database/library.sqlite3"))
            .expect("initialize repository database");
    }

    fn cbz_bytes(color: [u8; 3]) -> Vec<u8> {
        let image = RgbImage::from_pixel(16, 24, image::Rgb(color));
        let mut png = Cursor::new(Vec::new());
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode test cover");

        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("cover.png", SimpleFileOptions::default())
            .expect("start cover entry");
        zip.write_all(png.get_ref()).expect("write cover entry");
        zip.finish().expect("finish test archive").into_inner()
    }

    #[test]
    fn cancellation_stops_and_reaps_child_process() {
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let child_cancel = cancel.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut command = std::process::Command::new("sleep");
            command.arg("30");
            ready_tx.send(()).expect("ready");
            super::run_cancellable_command(command, &child_cancel, "test child")
        });
        ready_rx.recv().expect("started");
        std::thread::sleep(std::time::Duration::from_millis(100));
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            thread.join().expect("thread").unwrap_err(),
            super::CANCELLED
        );
    }

    #[tokio::test]
    async fn cancellation_before_registration_rolls_back_owned_files() {
        let repository = tempfile::tempdir().expect("repository");
        let source_directory = tempfile::tempdir().expect("source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("comic.cbz");
        std::fs::write(&source_path, cbz_bytes([120, 80, 200])).expect("archive");
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress_cancel = cancel.clone();
        let control = super::ImportControl {
            cancel,
            progress: std::sync::Arc::new(move |progress| {
                if progress.phase == "copy" {
                    progress_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }),
            use_worker: false,
        };
        let outcome =
            super::import_archive_controlled(repository.path(), &source_path, None, &control)
                .await
                .expect("cancel import");
        assert!(matches!(outcome, ImportOutcome::Cancelled));
        assert!(source_path.is_file());
        let connection =
            rusqlite::Connection::open(repository.path().join("database/library.sqlite3"))
                .expect("database");
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM archives", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 0);
        assert_eq!(
            std::fs::read_dir(repository.path().join("archives"))
                .expect("archives")
                .count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(repository.path().join("thumbnails/.staging"))
                .expect("staging")
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn cancellation_during_finalization_keeps_committed_import() {
        let repository = tempfile::tempdir().expect("repository");
        let source_directory = tempfile::tempdir().expect("source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("comic.cbz");
        std::fs::write(&source_path, cbz_bytes([120, 80, 200])).expect("archive");
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress_cancel = cancel.clone();
        let control = super::ImportControl {
            cancel,
            progress: std::sync::Arc::new(move |progress| {
                if progress.phase == "finalize" {
                    assert!(!progress.cancellable);
                    progress_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }),
            use_worker: false,
        };
        let outcome =
            super::import_archive_controlled(repository.path(), &source_path, None, &control)
                .await
                .expect("complete import");
        assert!(matches!(outcome, ImportOutcome::Imported { .. }));
        assert!(!source_path.exists());
    }

    #[tokio::test]
    async fn imports_archive_with_hash_sharding_and_original_filename() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("My Comic.CBZ");
        std::fs::write(&source_path, cbz_bytes([120, 80, 200])).expect("write source archive");

        let outcome = import_archive(repository.path(), &source_path)
            .await
            .expect("import archive");

        let ImportOutcome::Imported {
            archive_id,
            relative_path,
            source_removed,
            ..
        } = outcome
        else {
            panic!("expected archive to be imported");
        };
        assert_eq!(
            relative_path,
            format!("archives/{}/My Comic.CBZ", &archive_id[..2])
        );
        assert!(!source_path.exists());
        assert!(source_removed);
        assert!(repository.path().join(relative_path).exists());
    }

    #[tokio::test]
    async fn imports_video_without_thumbnail_and_preserves_filename_tags() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let nested_group =
            crate::library::create_tag_group(repository.path(), "author", "Nested", None)
                .expect("create nested author group");
        rusqlite::Connection::open(repository.path().join("database/library.sqlite3"))
            .expect("open database")
            .execute(
                "INSERT INTO tags (name, category, group_id) VALUES ('作家', 'author', ?1)",
                [nested_group.id],
            )
            .expect("create pre-existing grouped tag");
        let source_path = source_directory
            .path()
            .join("(動画)(同人) [作家][原作] {シリーズA}{シリーズB} サンプル.MKV");
        std::fs::write(&source_path, b"\x1a\x45\xdf\xa3\x93\x42\x82\x88matroska")
            .expect("write sample Matroska file");

        let ImportOutcome::Imported {
            archive_id,
            source_removed,
            ..
        } = import_archive(repository.path(), &source_path)
            .await
            .expect("import video")
        else {
            panic!("expected video to be imported");
        };
        assert!(source_removed);
        assert!(!source_path.exists());

        let connection =
            rusqlite::Connection::open(repository.path().join("database/library.sqlite3"))
                .expect("open database");
        let (format, page_count, thumbnail): (String, Option<u64>, Option<String>) = connection
            .query_row(
                "SELECT format, page_count, thumbnail_relative_path
                 FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read video metadata");
        assert_eq!(format, "mkv");
        assert_eq!(page_count, None);
        assert_eq!(thumbnail, None);
        let group_id: Option<i64> = connection
            .query_row(
                "SELECT group_id FROM tags WHERE category = 'author' AND name = '作家'",
                [],
                |row| row.get(0),
            )
            .expect("read existing grouped tag");
        assert_eq!(group_id, Some(nested_group.id));
        let mut statement = connection
            .prepare(
                "SELECT category, name FROM archive_tags
                 JOIN tags ON tags.id = archive_tags.tag_id
                 WHERE archive_id = ?1 ORDER BY category",
            )
            .expect("prepare tag query");
        let mut tags: Vec<(String, String)> = statement
            .query_map([archive_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query tags")
            .collect::<Result<_, _>>()
            .expect("collect tags");
        tags.sort();
        assert_eq!(
            tags,
            vec![
                ("author".to_string(), "作家".to_string()),
                ("author".to_string(), "原作".to_string()),
                ("classification".to_string(), "動画".to_string()),
                ("classification".to_string(), "同人".to_string()),
                ("series".to_string(), "シリーズA".to_string()),
                ("series".to_string(), "シリーズB".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn imports_video_with_same_stem_package_image() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("[作家] サンプル.mp4");
        let image_path = source_directory.path().join("[作家] サンプル.PNG");
        std::fs::write(&source_path, b"\0\0\0\x18ftypisom0000").expect("write sample MP4 file");
        let image = RgbImage::from_pixel(32, 48, image::Rgb([40, 100, 180]));
        image::codecs::png::PngEncoder::new(
            std::fs::File::create(&image_path).expect("create package image"),
        )
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .expect("encode package image");

        let ImportOutcome::Imported { archive_id, .. } = super::import_archive_with_thumbnail(
            repository.path(),
            &source_path,
            Some(&image_path),
        )
        .await
        .expect("import video with package image") else {
            panic!("expected video to be imported");
        };
        assert!(image_path.exists(), "package image must remain in place");
        let thumbnail = repository.path().join(format!(
            "thumbnails/{}/{}.webp",
            &archive_id[..2],
            archive_id
        ));
        assert!(
            thumbnail.exists(),
            "thumbnail should be generated from image"
        );
        assert!(std::fs::read(thumbnail)
            .expect("read thumbnail")
            .starts_with(b"RIFF"));
    }

    #[tokio::test]
    async fn imports_pdf_with_page_count_and_first_page_thumbnail() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("Comic.pdf");
        std::fs::write(
            &source_path,
            crate::thumbnails::test_pdf_bytes(&["1 0 0", "0 0 1"]),
        )
        .expect("write source PDF");

        let ImportOutcome::Imported {
            archive_id,
            relative_path,
            source_removed,
            ..
        } = import_archive(repository.path(), &source_path)
            .await
            .expect("import PDF")
        else {
            panic!("expected PDF to be imported");
        };
        assert!(source_removed);
        assert!(!source_path.exists());
        assert!(repository.path().join(relative_path).exists());

        let connection =
            rusqlite::Connection::open(repository.path().join("database/library.sqlite3"))
                .expect("open database");
        let (format, page_count, thumbnail): (String, u64, String) = connection
            .query_row(
                "SELECT format, page_count, thumbnail_relative_path
                 FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read imported PDF");
        assert_eq!(format, "pdf");
        assert_eq!(page_count, 2);
        crate::thumbnails::validate_existing_thumbnail(&repository.path().join(thumbnail))
            .expect("validate imported PDF thumbnail");
    }

    #[tokio::test]
    async fn imports_epub_cover_without_assigning_a_page_count() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let image = RgbImage::from_pixel(32, 48, image::Rgb([120, 80, 200]));
        let mut png = Cursor::new(Vec::new());
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode EPUB cover");
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, contents) in [
            (
                "META-INF/container.xml",
                br#"<container><rootfiles><rootfile full-path="book.opf"/></rootfiles></container>"#
                    .as_slice(),
            ),
            (
                "book.opf",
                br#"<package><manifest><item id="cover" href="cover.png" media-type="image/png" properties="cover-image"/></manifest></package>"#
                    .as_slice(),
            ),
            ("cover.png", png.get_ref().as_slice()),
        ] {
            zip.start_file(name, SimpleFileOptions::default())
                .expect("start EPUB entry");
            zip.write_all(contents).expect("write EPUB entry");
        }
        let source_path = source_directory.path().join("Book.epub");
        std::fs::write(
            &source_path,
            zip.finish().expect("finish EPUB").into_inner(),
        )
        .expect("write source EPUB");

        let ImportOutcome::Imported {
            archive_id,
            relative_path,
            source_removed,
            ..
        } = import_archive(repository.path(), &source_path)
            .await
            .expect("import EPUB")
        else {
            panic!("expected EPUB to be imported");
        };
        assert!(source_removed);
        assert!(!source_path.exists());
        assert!(repository.path().join(relative_path).exists());

        let connection =
            rusqlite::Connection::open(repository.path().join("database/library.sqlite3"))
                .expect("open database");
        let (format, page_count, thumbnail): (String, Option<u64>, String) = connection
            .query_row(
                "SELECT format, page_count, thumbnail_relative_path
                 FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read imported EPUB");
        assert_eq!(format, "epub");
        assert_eq!(page_count, None);
        crate::thumbnails::validate_existing_thumbnail(&repository.path().join(thumbnail))
            .expect("validate imported EPUB thumbnail");
    }

    #[tokio::test]
    async fn duplicate_hash_is_not_registered_twice_or_removed_from_source() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let first_source = source_directory.path().join("first.cbz");
        let second_source = source_directory.path().join("renamed.zip");
        let archive_bytes = cbz_bytes([120, 80, 200]);
        std::fs::write(&first_source, &archive_bytes).expect("write first archive");
        std::fs::write(&second_source, &archive_bytes).expect("write second archive");

        let first = import_archive(repository.path(), &first_source)
            .await
            .expect("import first archive");
        let duplicate = import_archive(repository.path(), &second_source)
            .await
            .expect("check duplicate archive");

        let ImportOutcome::Imported { archive_id, .. } = first else {
            panic!("expected first archive to be imported");
        };
        let ImportOutcome::Duplicate {
            archive_id: duplicate_id,
            ..
        } = duplicate
        else {
            panic!("expected duplicate archive");
        };
        assert_eq!(archive_id, duplicate_id);
        assert!(second_source.exists());
        assert!(!repository.path().join("archives/.staging").exists());
        let database_path = repository.path().join("database/library.sqlite3");
        assert_eq!(database::initialize(&database_path).expect("count"), 1);
        let connection = rusqlite::Connection::open(database_path).expect("open database");
        let thumbnail_path: String = connection
            .query_row(
                "SELECT thumbnail_relative_path FROM archives WHERE archive_id = ?1",
                [&archive_id],
                |row| row.get(0),
            )
            .expect("read thumbnail path");
        assert_eq!(
            thumbnail_path,
            format!("thumbnails/{}/{archive_id}.webp", &archive_id[..2])
        );
        crate::thumbnails::validate_existing_thumbnail(&repository.path().join(thumbnail_path))
            .expect("validate registered WebP thumbnail");
    }

    #[test]
    fn source_file_is_opened_read_only_with_a_shared_lock() {
        use std::os::fd::AsRawFd;

        let directory = tempfile::tempdir().expect("temporary source");
        let source_path = directory.path().join("archive.cbz");
        std::fs::write(&source_path, b"archive").expect("write source");
        let shared_lock = super::open_shared_locked_file(&source_path).expect("shared lock");
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&source_path)
            .expect("open writer");

        let lock_result = unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(lock_result, -1);
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );

        drop(shared_lock);
        assert_eq!(
            unsafe { libc::flock(writer.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
    }

    #[tokio::test]
    async fn rejects_a_different_archive_with_the_same_name_in_the_same_prefix() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let archive_bytes = cbz_bytes([80, 120, 200]);
        let archive_id = format!("{:x}", Sha256::digest(&archive_bytes));
        let existing_path = repository
            .path()
            .join(format!("archives/{}/Comic.cbz", &archive_id[..2]));
        std::fs::create_dir_all(existing_path.parent().expect("prefix directory"))
            .expect("create prefix directory");
        std::fs::write(&existing_path, b"different existing archive").expect("write existing");
        let source_path = source_directory.path().join("Comic.cbz");
        std::fs::write(&source_path, &archive_bytes).expect("write source archive");

        let error = import_archive(repository.path(), &source_path)
            .await
            .expect_err("reject name collision");

        assert!(error.contains("同名"));
        assert!(source_path.exists());
        assert_eq!(
            std::fs::read(existing_path).expect("existing file is untouched"),
            b"different existing archive"
        );
        assert_eq!(
            database::initialize(&repository.path().join("database/library.sqlite3"))
                .expect("count registered archives"),
            0
        );
    }

    #[tokio::test]
    async fn failed_cover_extraction_leaves_no_empty_prefix_directories() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("readme.txt", SimpleFileOptions::default())
            .expect("start entry");
        zip.write_all(b"no images").expect("write entry");
        let source_path = source_directory.path().join("NoImage.cbz");
        std::fs::write(&source_path, zip.finish().expect("finish").into_inner())
            .expect("write archive");

        import_archive(repository.path(), &source_path)
            .await
            .expect_err("reject archive without cover");

        assert!(source_path.exists());
        for directory in ["archives", "thumbnails"] {
            let prefixes: Vec<_> = std::fs::read_dir(repository.path().join(directory))
                .expect("read directory")
                .map(|entry| entry.expect("entry").file_name())
                .filter(|name| name != ".staging")
                .collect();
            assert!(prefixes.is_empty(), "{directory}: {prefixes:?}");
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_files_without_moving_them() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("notes.txt");
        std::fs::write(&source_path, b"not an archive").expect("write unsupported file");

        let error = import_archive(repository.path(), &source_path)
            .await
            .expect_err("reject unsupported file");

        assert!(error.contains("対応していない"));
        assert!(source_path.exists());
    }

    #[tokio::test]
    async fn rejects_a_file_with_a_mismatched_archive_signature() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let source_path = source_directory.path().join("renamed.cbz");
        std::fs::write(&source_path, b"not a zip archive").expect("write invalid archive");

        let error = import_archive(repository.path(), &source_path)
            .await
            .expect_err("reject mismatched signature");

        assert!(error.contains("ヘッダーが一致しません"));
        assert!(source_path.exists());
        assert_eq!(
            database::initialize(&repository.path().join("database/library.sqlite3"))
                .expect("count registered archives"),
            0
        );
    }

    #[tokio::test]
    async fn recovers_a_matching_file_left_before_database_registration() {
        let repository = tempfile::tempdir().expect("temporary repository");
        let source_directory = tempfile::tempdir().expect("temporary source");
        initialize_repository(repository.path());
        let archive_bytes = cbz_bytes([120, 80, 200]);
        let archive_id = format!("{:x}", Sha256::digest(&archive_bytes));
        let relative_path = format!("archives/{}/Comic.cbz", &archive_id[..2]);
        let orphan_path = repository.path().join(&relative_path);
        std::fs::create_dir_all(orphan_path.parent().expect("orphan parent"))
            .expect("create orphan directory");
        std::fs::write(&orphan_path, &archive_bytes).expect("write orphan");

        let source_path = source_directory.path().join("Comic.cbz");
        std::fs::write(&source_path, &archive_bytes).expect("write import source");
        let outcome = import_archive(repository.path(), &source_path)
            .await
            .expect("recover orphan and register archive");

        assert!(matches!(outcome, ImportOutcome::Imported { .. }));
        assert!(!source_path.exists());
        assert_eq!(
            database::initialize(&repository.path().join("database/library.sqlite3"))
                .expect("count registered archives"),
            1
        );
        assert_eq!(
            std::fs::read(orphan_path).expect("read recovered archive"),
            archive_bytes
        );
    }
}
