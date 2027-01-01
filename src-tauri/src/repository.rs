use crate::database::{self, CURRENT_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::{
        fs::PermissionsExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tauri::{AppHandle, Manager};

const REPOSITORY_MANIFEST: &str = "repository.json";
const REPOSITORY_FORMAT_VERSION: u32 = 1;
const SAVED_PATH_FILE: &str = "repository-location";

fn health_marker(root: &Path) -> Result<PathBuf, String> {
    let uid = unsafe { libc::geteuid() };
    let directory = Path::new("/tmp").join(format!("fairy-comic-library-health-{uid}"));
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("障害状態の共有領域を作成できませんでした: {error}")),
    }
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("障害状態の共有領域を確認できませんでした: {error}"))?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err("障害状態の共有領域の所有者または権限が不正です。".to_string());
    }
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(directory.join(format!("{digest:x}.blocked")))
}

pub(crate) fn set_health_block(root: &Path) -> Result<(), String> {
    let path = health_marker(root)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| format!("障害状態を共有できませんでした: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("障害状態を保存できませんでした: {error}"))?;
    Ok(())
}

pub(crate) fn clear_health_block(root: &Path) -> Result<(), String> {
    match fs::remove_file(health_marker(root)?) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("障害状態を解除できませんでした: {error}")),
    }
}

pub(crate) fn ensure_healthy(root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(health_marker(root)?) {
        Ok(_) => Err("リポジトリで診断または修復が中断されたため更新を停止しています。データを保全し、点検後にリポジトリを開き直してください。".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("リポジトリの障害状態を確認できませんでした: {error}")),
    }
}

pub(crate) fn lock_repository(root: &Path, exclusive: bool) -> Result<File, String> {
    let directory = File::open(root)
        .map_err(|error| format!("リポジトリのロックを取得できませんでした: {error}"))?;
    let result = if exclusive {
        directory.lock()
    } else {
        directory.lock_shared()
    };
    result.map_err(|error| format!(
        "リポジトリは別の処理で使用中かロックできません。処理が終わってから再試行してください: {error}"
    ))?;
    Ok(directory)
}

pub(crate) fn lock_repository_for_import(root: &Path, cancel: &AtomicBool) -> Result<File, String> {
    let directory = File::open(root)
        .map_err(|error| format!("リポジトリのロックを取得できませんでした: {error}"))?;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(crate::importing::CANCELLED.to_string());
        }
        let result = unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(directory);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock
            && error.kind() != std::io::ErrorKind::Interrupted
        {
            return Err(format!("リポジトリのロックを取得できませんでした: {error}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format_version: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryStatus {
    pub path: String,
    pub schema_version: u32,
    pub archive_count: u64,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryOpenProgress {
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
    pub current_id: Option<String>,
}

pub fn open(path: &Path) -> Result<RepositoryStatus, String> {
    open_with_progress(path, &AtomicBool::new(false), &mut |_| {})
}

pub fn open_with_progress(
    path: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepositoryOpenProgress),
) -> Result<RepositoryStatus, String> {
    progress(RepositoryOpenProgress {
        phase: "opening",
        done: 0,
        total: 0,
        current_id: None,
    });
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("リポジトリのディレクトリを確認できませんでした: {error}"))?;
    if !metadata.is_dir() {
        return Err("リポジトリにはディレクトリを選択してください。".to_string());
    }
    let root = path
        .canonicalize()
        .map_err(|error| format!("リポジトリの場所を確定できませんでした: {error}"))?;
    let _guard = lock_repository(&root, true)?;
    let result = open_locked(&root, cancel, progress);
    match result {
        Ok(status) => {
            clear_health_block(&root)?;
            Ok(status)
        }
        Err(error) => {
            if let Err(mark_error) = set_health_block(&root) {
                return Err(format!(
                    "{error}。{mark_error}。すべてのアプリとMCPを停止してください"
                ));
            }
            Err(error)
        }
    }
}

pub(crate) fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        Err("リポジトリの確認を中断しました。".to_string())
    } else {
        Ok(())
    }
}

fn open_locked(
    root: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepositoryOpenProgress),
) -> Result<RepositoryStatus, String> {
    check_cancel(cancel)?;
    let manifest_path = root.join(REPOSITORY_MANIFEST);

    let existing = match std::fs::metadata(&manifest_path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("リポジトリ情報を確認できませんでした: {error}")),
    };
    if existing {
        let manifest: Manifest = serde_json::from_slice(
            &std::fs::read(&manifest_path)
                .map_err(|error| format!("リポジトリ情報を読み取れませんでした: {error}"))?,
        )
        .map_err(|error| format!("リポジトリ情報の形式が不正です: {error}"))?;
        if manifest.format_version != REPOSITORY_FORMAT_VERSION {
            return Err(format!(
                "リポジトリ形式のバージョン {} には対応していません（対応バージョン: {}）。",
                manifest.format_version, REPOSITORY_FORMAT_VERSION
            ));
        }
        crate::maintenance::preflight(root, cancel).map_err(|error| format!(
            "リポジトリの診断に失敗したため、更新と自動修復を停止しました: {error}。データを保全し、ファイルシステムを点検してください。"
        ))?;
        progress(RepositoryOpenProgress {
            phase: "diagnosing_recovery",
            done: 0,
            total: 0,
            current_id: None,
        });
        crate::conversion::preflight_recovery(root, cancel, &mut |diagnostic| {
            progress(RepositoryOpenProgress {
                phase: diagnostic.phase,
                done: diagnostic.done,
                total: diagnostic.total,
                current_id: diagnostic.current_id,
            });
        })
        .map_err(|error| {
            format!("変換回復情報の診断に失敗したため、更新と自動修復を停止しました: {error}")
        })?;
    } else {
        let mut entries = std::fs::read_dir(&root)
            .map_err(|error| format!("リポジトリの内容を確認できませんでした: {error}"))?;
        if entries
            .next()
            .transpose()
            .map_err(|error| format!("リポジトリの内容を確認できませんでした: {error}"))?
            .is_some()
        {
            return Err(
                "選択したディレクトリは空ではなく、Fairy Comic Libraryのリポジトリ情報もありません。別のディレクトリを選択してください。"
                    .to_string(),
            );
        }

        write_manifest(&manifest_path)?;
    }

    check_cancel(cancel)?;
    set_health_block(root)?;
    for directory in ["archives", "thumbnails", "database"] {
        std::fs::create_dir_all(root.join(directory)).map_err(|error| {
            format!("リポジトリ内に {directory}/ を作成できませんでした: {error}")
        })?;
    }

    let database_path = root.join("database/library.sqlite3");
    let archive_count = database::initialize(&database_path)?;
    check_cancel(cancel)?;
    let mut warnings = crate::conversion::repair_interrupted_conversions_with_progress(
        root,
        cancel,
        &mut |repair| {
            progress(RepositoryOpenProgress {
                phase: repair.phase,
                done: repair.done,
                total: repair.total,
                current_id: repair.current_id,
            });
        },
    )
    .map_err(|error| {
        format!(
            "自動修復を停止しました。データを保全し、ファイルシステムを点検してください: {error}"
        )
    })?;
    progress(RepositoryOpenProgress {
        phase: "verifying",
        done: 0,
        total: 0,
        current_id: None,
    });
    check_cancel(cancel)?;
    warnings.extend(crate::maintenance::verify(root)?.warnings);
    check_cancel(cancel)?;
    warnings.extend(crate::library::backfill_page_counts(root)?);
    progress(RepositoryOpenProgress {
        phase: "complete",
        done: 1,
        total: 1,
        current_id: None,
    });

    Ok(RepositoryStatus {
        path: root.to_string_lossy().into_owned(),
        schema_version: CURRENT_SCHEMA_VERSION,
        archive_count,
        warnings,
    })
}

pub fn load_saved_repository(app: &AppHandle) -> Result<Option<RepositoryStatus>, String> {
    load_saved_repository_with_progress(app, &AtomicBool::new(false), &mut |_| {})
}

pub fn load_saved_repository_with_progress(
    app: &AppHandle,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(RepositoryOpenProgress),
) -> Result<Option<RepositoryStatus>, String> {
    let Some(path) = read_saved_path(app)? else {
        return Ok(None);
    };
    open_with_progress(&path, cancel, progress).map(Some)
}

pub fn save_selected_repository(app: &AppHandle, path: &Path) -> Result<(), String> {
    let config_directory = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("アプリ設定ディレクトリを取得できませんでした: {error}"))?;
    std::fs::create_dir_all(&config_directory)
        .map_err(|error| format!("アプリ設定ディレクトリを作成できませんでした: {error}"))?;

    let destination = config_directory.join(SAVED_PATH_FILE);
    let temporary = config_directory.join(format!("{SAVED_PATH_FILE}.tmp"));
    std::fs::write(&temporary, path.as_os_str().as_encoded_bytes())
        .map_err(|error| format!("リポジトリの設定を保存できませんでした: {error}"))?;
    std::fs::rename(&temporary, &destination)
        .map_err(|error| format!("リポジトリの設定を確定できませんでした: {error}"))
}

fn read_saved_path(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    let config_directory = app
        .path()
        .app_config_dir()
        .map_err(|error| format!("アプリ設定ディレクトリを取得できませんでした: {error}"))?;
    let saved_path = config_directory.join(SAVED_PATH_FILE);
    match std::fs::read(&saved_path) {
        Ok(bytes) => {
            let path = String::from_utf8(bytes)
                .map_err(|error| format!("保存済みリポジトリのパスが不正です: {error}"))?;
            Ok(Some(PathBuf::from(path)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "保存済みリポジトリの設定を読み取れませんでした: {error}"
        )),
    }
}

fn write_manifest(path: &Path) -> Result<(), String> {
    let manifest = Manifest {
        format_version: REPOSITORY_FORMAT_VERSION,
    };
    let serialized = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("リポジトリ情報を作成できませんでした: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serialized)
        .map_err(|error| format!("リポジトリ情報を保存できませんでした: {error}"))?;
    std::fs::rename(&temporary, path)
        .map_err(|error| format!("リポジトリ情報を確定できませんでした: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{clear_health_block, ensure_healthy, lock_repository, open};

    #[test]
    fn initializes_and_reopens_repository() {
        let directory = tempfile::tempdir().expect("temporary directory");

        let first = open(directory.path()).expect("initialize repository");
        let second = open(directory.path()).expect("reopen repository");

        assert_eq!(first.path, second.path);
        assert_eq!(
            first.schema_version,
            crate::database::CURRENT_SCHEMA_VERSION
        );
        assert_eq!(first.archive_count, 0);
        for relative_path in [
            "repository.json",
            "archives",
            "thumbnails",
            "database/library.sqlite3",
        ] {
            assert!(directory.path().join(relative_path).exists());
        }
    }

    #[test]
    fn startup_verification_removes_staging_debris() {
        let directory = tempfile::tempdir().expect("temporary directory");
        open(directory.path()).expect("initialize repository");

        for relative_directory in ["archives/.staging", "thumbnails/.staging"] {
            let staging_directory = directory.path().join(relative_directory);
            std::fs::create_dir_all(&staging_directory).expect("create staging directory");
            std::fs::write(staging_directory.join("leftover.part"), b"leftover")
                .expect("create staging file");
            std::fs::create_dir(staging_directory.join("leftover-directory"))
                .expect("create staging directory");
            std::fs::write(
                staging_directory.join("leftover-directory/nested.part"),
                b"nested",
            )
            .expect("create nested staging file");
        }

        let status = open(directory.path()).expect("reopen repository");
        assert!(status.warnings.is_empty());
        for relative_directory in ["archives/.staging", "thumbnails/.staging"] {
            let staging_directory = directory.path().join(relative_directory);
            assert!(staging_directory.is_dir());
            assert_eq!(
                std::fs::read_dir(staging_directory)
                    .expect("read staging directory")
                    .count(),
                0
            );
        }
    }

    #[test]
    fn refuses_to_initialize_non_empty_unmanaged_directory() {
        let directory = tempfile::tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("keep.txt"), "existing data")
            .expect("create existing file");

        let error = open(directory.path()).expect_err("refuse unmanaged directory");

        assert!(error.contains("空ではなく"));
        assert!(directory.path().join("keep.txt").exists());
        assert!(!directory.path().join("repository.json").exists());
        clear_health_block(directory.path()).expect("clear test marker");
    }

    #[test]
    fn does_not_recreate_a_missing_saved_repository() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let missing_path = directory.path().join("removed-repository");

        assert!(open(&missing_path).is_err());
        assert!(!missing_path.exists());
    }

    #[test]
    fn repair_lock_excludes_other_repository_operations() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let shared = lock_repository(directory.path(), false).expect("shared lock");
        let probe = std::fs::File::open(directory.path()).expect("probe");
        assert!(probe.try_lock().is_err());
        drop(shared);
        let exclusive = lock_repository(directory.path(), true).expect("exclusive lock");
        assert!(probe.try_lock_shared().is_err());
        drop(exclusive);
        assert!(probe.try_lock_shared().is_ok());
    }

    #[test]
    fn import_can_cancel_while_waiting_for_repository_lock() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let exclusive = lock_repository(directory.path(), true).expect("exclusive lock");
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let path = directory.path().to_path_buf();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            ready_tx.send(()).expect("ready");
            super::lock_repository_for_import(&path, &worker_cancel)
        });
        ready_rx.recv().expect("ready");
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            waiter.join().expect("waiter").unwrap_err(),
            crate::importing::CANCELLED
        );
        drop(exclusive);
    }

    #[test]
    fn blocking_lock_waits_do_not_starve_async_workers() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let exclusive = lock_repository(directory.path(), true).expect("exclusive lock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        for _ in 0..2 {
            let path = directory.path().to_path_buf();
            let ready_tx = ready_tx.clone();
            runtime.spawn(async move {
                ready_tx.send(()).expect("ready");
                let _guard =
                    tokio::task::block_in_place(|| lock_repository(&path, false)).expect("lock");
            });
        }
        for _ in 0..2 {
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("waiter");
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            tokio::task::spawn_blocking(|| ()).await.expect("blocking");
            done_tx.send(()).expect("done");
        });
        let resumed = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok();
        drop(exclusive);
        assert!(resumed, "lock waits starved the async runtime");
    }

    #[test]
    fn preflight_stops_before_repair_on_unreadable_reference() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().expect("temporary directory");
        open(directory.path()).expect("initialize");
        let path = directory.path().join("archives/loop");
        symlink("loop", &path).expect("symlink loop");
        let connection =
            rusqlite::Connection::open(directory.path().join("database/library.sqlite3"))
                .expect("database");
        connection.execute(
            "INSERT INTO archives (archive_id, original_filename, relative_path, format, file_size, imported_at)
             VALUES (?1, 'loop', 'archives/loop', 'cbz', 1, '2026')",
            ["a".repeat(64)],
        ).expect("insert");
        drop(connection);
        let error = open(directory.path()).expect_err("diagnosis must fail");
        assert!(error.contains("診断に失敗"), "{error}");
        assert!(std::fs::symlink_metadata(path).is_ok());
        assert!(ensure_healthy(directory.path()).is_err());
        std::fs::remove_file(directory.path().join("archives/loop")).expect("remove loop");
        open(directory.path()).expect("reopen after fixing fault");
        assert!(ensure_healthy(directory.path()).is_ok());
    }

    #[test]
    fn refuses_missing_file_under_external_symlink() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().expect("temporary directory");
        let outside = tempfile::tempdir().expect("outside directory");
        open(directory.path()).expect("initialize");
        symlink(outside.path(), directory.path().join("archives/external")).expect("symlink");
        let error =
            crate::maintenance::checked_file(directory.path(), "archives/external/missing.cbz")
                .expect_err("external parent must be rejected");
        assert!(error.contains("外を参照"), "{error}");
    }
}
