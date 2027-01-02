use crate::{library, repository, services::LibraryService, AppState};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tauri::{AppHandle, Manager, State};

#[tauri::command]
pub async fn get_repository_status(
    app: AppHandle,
    state: State<'_, AppState>,
    on_progress: tauri::ipc::Channel<repository::RepositoryOpenProgress>,
) -> Result<Option<repository::RepositoryStatus>, String> {
    let _open_guard = state.repository_open_lock.lock().await;
    state
        .repository_cancel
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let cancel = state.repository_cancel.clone();
    let progress_app = app.clone();
    let current_path = state
        .repository_path
        .lock()
        .map_err(|_| {
            "リポジトリ状態を読み取れませんでした。アプリを再起動してください。".to_string()
        })?
        .clone();
    let saved_progress = on_progress.clone();
    let saved_status = tokio::task::spawn_blocking(
        move || -> Result<Option<repository::RepositoryStatus>, String> {
            repository::load_saved_repository_with_progress(
                &progress_app,
                &cancel,
                &mut |progress| {
                    let _ = saved_progress.send(progress);
                },
            )
        },
    )
    .await
    .map_err(|error| format!("リポジトリの確認に失敗しました: {error}"))
    .and_then(|result| result);
    let saved_status = match saved_status {
        Ok(status) => status,
        Err(error) => {
            *state.repository_path.lock().map_err(|_| {
                "リポジトリ状態を更新できませんでした。アプリを再起動してください。".to_string()
            })? = None;
            return Err(error);
        }
    };
    if let Some(status) = saved_status {
        *state.repository_path.lock().map_err(|_| {
            "リポジトリ状態を更新できませんでした。アプリを再起動してください。".to_string()
        })? = Some(PathBuf::from(&status.path));
        start_change_listener(&app, &state, &status.path)?;
        return Ok(Some(status));
    }

    let status = match current_path {
        Some(path) => {
            let cancel = state.repository_cancel.clone();
            let result = tokio::task::spawn_blocking(move || {
                repository::open_with_progress(&path, &cancel, &mut |progress| {
                    let _ = on_progress.send(progress);
                })
            })
            .await
            .map_err(|error| format!("リポジトリの確認に失敗しました: {error}"))
            .and_then(|result| result);
            match result {
                Ok(status) => Some(status),
                Err(error) => {
                    *state.repository_path.lock().map_err(|_| {
                        "リポジトリ状態を更新できませんでした。アプリを再起動してください。"
                            .to_string()
                    })? = None;
                    return Err(error);
                }
            }
        }
        None => None,
    };
    if let Some(status) = &status {
        start_change_listener(&app, &state, &status.path)?;
    }
    Ok(status)
}

#[tauri::command]
pub async fn open_repository(
    path: String,
    app: AppHandle,
    state: State<'_, AppState>,
    on_progress: tauri::ipc::Channel<repository::RepositoryOpenProgress>,
) -> Result<repository::RepositoryStatus, String> {
    let _open_guard = state.repository_open_lock.lock().await;
    state
        .repository_cancel
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let cancel = state.repository_cancel.clone();
    let path = PathBuf::from(path);
    let status = tokio::task::spawn_blocking(move || {
        repository::open_with_progress(&path, &cancel, &mut |progress| {
            let _ = on_progress.send(progress);
        })
    })
    .await
    .map_err(|error| format!("リポジトリを開く処理に失敗しました: {error}"))??;
    repository::save_selected_repository(&app, PathBuf::from(&status.path).as_path())?;
    *state.repository_path.lock().map_err(|_| {
        "リポジトリ状態を更新できませんでした。アプリを再起動してください。".to_string()
    })? = Some(PathBuf::from(&status.path));
    start_change_listener(&app, &state, &status.path)?;
    Ok(status)
}

#[tauri::command]
pub fn cancel_repository_open(state: State<'_, AppState>) {
    state
        .repository_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

fn start_change_listener(
    app: &AppHandle,
    state: &State<'_, AppState>,
    repository_path: &str,
) -> Result<(), String> {
    let path = PathBuf::from(repository_path);
    let mut active = state
        .sync_repository
        .lock()
        .map_err(|_| "MCP変更通知の状態を読み取れませんでした。".to_string())?;
    if active.as_ref() == Some(&path) {
        return Ok(());
    }
    crate::sync::start_listener(app.clone(), path.clone(), state.sync_generation.clone())?;
    *active = Some(path);
    Ok(())
}

#[tauri::command(async)]
pub fn get_change_revision(state: State<'_, AppState>) -> Result<i64, String> {
    current_service(&state)?.latest_change_revision()
}

#[tauri::command(async)]
pub fn list_changes_after(
    after_revision: i64,
    state: State<'_, AppState>,
) -> Result<Vec<crate::sync::ChangeRecord>, String> {
    current_service(&state)?.changes_after(after_revision)
}

#[tauri::command]
pub async fn import_archive(
    path: String,
    thumbnail_path: Option<String>,
    state: State<'_, AppState>,
    on_progress: tauri::ipc::Channel<crate::importing::ImportProgress>,
) -> Result<crate::importing::ImportOutcome, String> {
    let repository_path = state
        .repository_path
        .lock()
        .map_err(|_| {
            "リポジトリ状態を読み取れませんでした。アプリを再起動してください。".to_string()
        })?
        .clone()
        .ok_or_else(|| "先にアプリ管理リポジトリを選択してください。".to_string())?;

    let _ = on_progress.send(crate::importing::ImportProgress {
        phase: "waiting",
        cancellable: true,
    });
    let _import_guard = loop {
        if state
            .import_cancel
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(crate::importing::ImportOutcome::Cancelled);
        }
        match state.import_lock.try_lock() {
            Ok(guard) => break guard,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    };
    let cancel = state.import_cancel.clone();
    let lock_cancel = cancel.clone();
    let service = match tokio::task::spawn_blocking(move || {
        LibraryService::exclusive_for_import(repository_path, &lock_cancel)
    })
    .await
    .map_err(|error| format!("リポジトリのロック処理に失敗しました: {error}"))?
    {
        Ok(service) => service,
        Err(error) if error == crate::importing::CANCELLED => {
            return Ok(crate::importing::ImportOutcome::Cancelled);
        }
        Err(error) => return Err(error),
    };
    let control = crate::importing::ImportControl {
        cancel,
        progress: std::sync::Arc::new(move |progress| {
            let _ = on_progress.send(progress);
        }),
        use_worker: true,
    };
    let thumbnail_path = thumbnail_path.map(PathBuf::from);
    service
        .import_archive(&PathBuf::from(path), thumbnail_path.as_deref(), &control)
        .await
}

#[tauri::command]
pub fn begin_import_batch(state: State<'_, AppState>) {
    state
        .import_cancel
        .store(false, std::sync::atomic::Ordering::SeqCst);
}

#[tauri::command]
pub fn cancel_import(state: State<'_, AppState>) {
    state
        .import_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

fn current_service(state: &State<'_, AppState>) -> Result<LibraryService, String> {
    tokio::task::block_in_place(|| repository_service(state, false))
}

fn repository_service(
    state: &State<'_, AppState>,
    exclusive: bool,
) -> Result<LibraryService, String> {
    let root = state
        .repository_path
        .lock()
        .map_err(|_| {
            "リポジトリ状態を読み取れませんでした。アプリを再起動してください。".to_string()
        })?
        .clone()
        .ok_or_else(|| "先にアプリ管理リポジトリを選択してください。".to_string())?;
    if exclusive {
        LibraryService::exclusive(root)
    } else {
        LibraryService::locked(root)
    }
}

#[tauri::command(async)]
pub fn get_video_duration(archive_id: String, state: State<'_, AppState>) -> Result<u64, String> {
    current_service(&state)?.get_video_duration(&archive_id)
}

#[tauri::command(async)]
pub fn list_archives(
    query: library::ArchiveQuery,
    state: State<'_, AppState>,
) -> Result<Vec<library::ArchiveSummary>, String> {
    current_service(&state)?.list_archives(&query)
}

#[tauri::command(async)]
pub fn list_archive_page(
    query: library::ArchiveQuery,
    offset: u64,
    state: State<'_, AppState>,
) -> Result<library::ArchivePage, String> {
    current_service(&state)?.list_archive_page(&query, offset)
}

#[tauri::command(async)]
pub fn list_tags(state: State<'_, AppState>) -> Result<Vec<library::TagWithCount>, String> {
    current_service(&state)?.list_tags()
}

#[tauri::command(async)]
pub fn list_tag_groups(state: State<'_, AppState>) -> Result<Vec<library::TagGroup>, String> {
    current_service(&state)?.list_tag_groups()
}

#[tauri::command(async)]
pub fn create_tag_group(
    category: String,
    name: String,
    parent_id: Option<i64>,
    state: State<'_, AppState>,
) -> Result<library::TagGroup, String> {
    current_service(&state)?.create_tag_group(&category, &name, parent_id)
}

#[tauri::command(async)]
pub fn rename_tag_group(
    group_id: i64,
    name: String,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.rename_tag_group(group_id, &name, expected_revision)
}

#[tauri::command(async)]
pub fn delete_tag_group(
    group_id: i64,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.delete_tag_group(group_id, expected_revision)
}

#[tauri::command(async)]
pub fn move_tag(
    tag_id: i64,
    parent_id: Option<i64>,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.move_tag(tag_id, parent_id, expected_revision)
}

#[tauri::command(async)]
pub fn move_tag_group(
    group_id: i64,
    parent_id: Option<i64>,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.move_tag_group(group_id, parent_id, expected_revision)
}

#[tauri::command(async)]
pub fn set_favorite(
    archive_id: String,
    is_favorite: bool,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.set_favorite(&archive_id, is_favorite, expected_revision)
}

#[tauri::command(async)]
pub fn add_tag(
    archive_id: String,
    category: String,
    name: String,
    expected_revision: i64,
    state: State<'_, AppState>,
) -> Result<library::TagSummary, String> {
    current_service(&state)?.add_tag(&archive_id, &category, &name, expected_revision)
}

#[tauri::command(async)]
pub fn add_tag_to_archives(
    archive_ids: Vec<String>,
    category: String,
    name: String,
    expected_revisions: BTreeMap<String, i64>,
    state: State<'_, AppState>,
) -> Result<library::TagSummary, String> {
    current_service(&state)?.add_tag_to_archives(
        &archive_ids,
        &category,
        &name,
        &expected_revisions,
    )
}

#[tauri::command(async)]
pub fn remove_tag(
    archive_id: String,
    tag_id: i64,
    expected_revision: i64,
    expected_tag_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.remove_tag(
        &archive_id,
        tag_id,
        expected_revision,
        expected_tag_revision,
    )
}

#[tauri::command(async)]
pub fn remove_tag_from_archives(
    archive_ids: Vec<String>,
    tag_id: i64,
    expected_revisions: BTreeMap<String, i64>,
    expected_tag_revision: i64,
    state: State<'_, AppState>,
) -> Result<(), String> {
    current_service(&state)?.remove_tag_from_archives(
        &archive_ids,
        tag_id,
        &expected_revisions,
        expected_tag_revision,
    )
}

// 中断された場合は None を返す。
#[tauri::command]
pub async fn plan_backup(
    destination: String,
    state: State<'_, AppState>,
    on_progress: tauri::ipc::Channel<crate::maintenance::BackupProgress>,
) -> Result<Option<crate::maintenance::BackupPlan>, String> {
    // 中断フラグは一連のバックアップの開始時にだけ戻す。
    state
        .backup_cancel
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let cancel = state.backup_cancel.clone();
    let _import_guard = state.import_lock.lock().await;
    let service = tokio::task::block_in_place(|| repository_service(&state, true))?;
    let result = tokio::task::spawn_blocking(move || {
        service.plan_backup(&PathBuf::from(destination), &cancel, &mut |progress| {
            let _ = on_progress.send(progress);
        })
    })
    .await
    .map_err(|error| format!("バックアップ内容の確認に失敗しました: {error}"))?;
    unless_cancelled(result)
}

#[tauri::command]
pub async fn backup_repository(
    destination: String,
    state: State<'_, AppState>,
    on_progress: tauri::ipc::Channel<crate::maintenance::BackupProgress>,
) -> Result<Option<crate::maintenance::BackupSummary>, String> {
    // インポートと同時に走らせると、ファイルとDBの対応が崩れた状態でコピーしかねない。
    let _import_guard = state.import_lock.lock().await;
    let cancel = state.backup_cancel.clone();
    let service = tokio::task::block_in_place(|| repository_service(&state, true))?;
    let result = tokio::task::spawn_blocking(move || {
        service.backup_repository(&PathBuf::from(destination), &cancel, &mut |progress| {
            let _ = on_progress.send(progress);
        })
    })
    .await
    .map_err(|error| format!("バックアップ処理に失敗しました: {error}"))?;
    unless_cancelled(result)
}

#[tauri::command]
pub fn cancel_backup(state: State<'_, AppState>) {
    state
        .backup_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

fn unless_cancelled<T>(result: Result<T, String>) -> Result<Option<T>, String> {
    match result {
        Err(error) if error == crate::maintenance::BACKUP_CANCELLED => Ok(None),
        other => other.map(Some),
    }
}

#[tauri::command]
pub async fn unmanage_archives(
    archive_ids: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::maintenance::UnmanageSummary, String> {
    let download_directory = app
        .path()
        .download_dir()
        .map_err(|error| format!("ダウンロードフォルダを取得できませんでした: {error}"))?;
    with_exclusive_repository(&state, move |service| {
        service.unmanage_archives(&archive_ids, &download_directory)
    })
    .await
}

#[tauri::command]
pub async fn list_orphan_archives(
    state: State<'_, AppState>,
) -> Result<Vec<crate::maintenance::OrphanArchive>, String> {
    with_exclusive_repository(&state, |service| service.list_orphan_archives()).await
}

#[tauri::command]
pub async fn delete_orphan_archives(
    expected_repository: String,
    selected: Vec<crate::maintenance::OrphanArchive>,
    state: State<'_, AppState>,
) -> Result<crate::maintenance::OrphanDeletionSummary, String> {
    with_exclusive_repository(&state, move |service| {
        service.delete_orphan_archives(&PathBuf::from(expected_repository), &selected)
    })
    .await
}

#[tauri::command]
pub async fn move_orphan_archives(
    expected_repository: String,
    selected: Vec<crate::maintenance::OrphanArchive>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::maintenance::OrphanMoveSummary, String> {
    let download_directory = app
        .path()
        .download_dir()
        .map_err(|error| format!("ダウンロードフォルダを取得できませんでした: {error}"))?;
    with_exclusive_repository(&state, move |service| {
        service.move_orphan_archives(
            &PathBuf::from(expected_repository),
            &download_directory,
            &selected,
        )
    })
    .await
}

async fn with_exclusive_repository<T: Send + 'static>(
    state: &State<'_, AppState>,
    work: impl FnOnce(LibraryService) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    // インポート・バックアップと同時にサムネイルを差し替えないよう直列化する。
    let _guard = state.import_lock.lock().await;
    let service = tokio::task::block_in_place(|| repository_service(state, true))?;
    tokio::task::spawn_blocking(move || work(service))
        .await
        .map_err(|error| format!("処理に失敗しました: {error}"))?
}

#[tauri::command]
pub async fn regenerate_thumbnail(
    archive_id: String,
    entry_name: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    with_exclusive_repository(&state, move |service| {
        service.regenerate_thumbnail(&archive_id, entry_name.as_deref())
    })
    .await
}

#[tauri::command]
pub async fn set_package_image(
    archive_id: String,
    image_path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let image_path = PathBuf::from(image_path);
    with_exclusive_repository(&state, move |service| {
        service.set_package_image(&archive_id, &image_path)
    })
    .await
}

#[tauri::command]
pub async fn regenerate_missing_thumbnails(
    state: State<'_, AppState>,
) -> Result<crate::maintenance::RegenerateSummary, String> {
    with_exclusive_repository(&state, |service| service.regenerate_missing_thumbnails()).await
}

// ビューアーは同梱バイナリ（externalBin）として本体の実行ファイルと同じ場所に置かれる。
#[tauri::command(async)]
pub fn open_in_viewer(archive_id: String, state: State<'_, AppState>) -> Result<(), String> {
    current_service(&state)?.open_in_viewer(&archive_id)
}

#[tauri::command]
pub async fn list_cover_candidates(
    archive_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    with_exclusive_repository(&state, move |service| {
        service.list_cover_candidates(&archive_id)
    })
    .await
}

#[tauri::command]
pub async fn count_images_requiring_imagemagick(
    archive_id: String,
    state: State<'_, AppState>,
) -> Result<u64, String> {
    with_exclusive_repository(&state, move |service| {
        service.count_images_requiring_imagemagick(&archive_id)
    })
    .await
}

#[tauri::command]
pub async fn convert_archive(
    archive_id: String,
    avif_speed: u8,
    on_progress: tauri::ipc::Channel<crate::conversion::ConvertProgress>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::conversion::ConvertOutcome, String> {
    let cancel = state.convert_cancel.clone();
    with_exclusive_repository(&state, move |service| {
        let mut encode =
            |input: &std::path::Path, output: &std::path::Path, speed: u8| -> Result<(), String> {
                crate::conversion::run_avifenc(&app, input, output, speed)
            };
        service.convert_archive(
            &archive_id,
            avif_speed,
            &cancel,
            &mut encode,
            &mut |progress| {
                let _ = on_progress.send(progress);
            },
        )
    })
    .await
}

#[tauri::command]
pub fn cancel_conversion(state: State<'_, AppState>) {
    state
        .convert_cancel
        .store(true, std::sync::atomic::Ordering::SeqCst);
}
