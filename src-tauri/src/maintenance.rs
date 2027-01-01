use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

const MAX_REPORTED_FILES: usize = 5;
const MANIFEST: &str = "repository.json";
const DATABASE: &str = "database/library.sqlite3";

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VerificationReport {
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OrphanArchive {
    pub relative_path: String,
    pub file_size: u64,
    pub identity: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrphanDeletionSummary {
    pub deleted: usize,
    pub failures: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrphanMoveSummary {
    pub moved: usize,
    pub failures: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackupSummary {
    pub destination: String,
    pub archive_count: u64,
    pub file_count: u64,
    pub deleted_count: u64,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackupPlan {
    pub incremental: bool,
    pub copy_count: u64,
    pub delete_count: u64,
}

pub(crate) fn is_safe_relative(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn describe_missing(label: &str, missing: &[String]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let samples = missing
        .iter()
        .take(MAX_REPORTED_FILES)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    let more = if missing.len() > MAX_REPORTED_FILES {
        " ほか"
    } else {
        ""
    };
    Some(format!(
        "{label}が{}件見つかりません（{samples}{more}）。コピー元のリポジトリから該当ファイルをコピーし直してください。",
        missing.len()
    ))
}

pub(crate) fn checked_file(root: &Path, relative: &str) -> Result<bool, String> {
    checked_file_with(root, relative, |path| fs::metadata(path))
}

fn checked_file_with(
    root: &Path,
    relative: &str,
    metadata: impl FnOnce(&Path) -> std::io::Result<fs::Metadata>,
) -> Result<bool, String> {
    if !is_safe_relative(relative) {
        return Err(format!("リポジトリ内の参照パスが不正です（{relative}）。"));
    }
    let path = root.join(relative);
    match metadata(&path) {
        Ok(metadata) => {
            let canonical = fs::canonicalize(&path)
                .map_err(|error| format!("{relative} を確認できませんでした: {error}"))?;
            if !canonical.starts_with(root) {
                return Err(format!("{relative} がリポジトリの外を参照しています。"));
            }
            Ok(metadata.is_file())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut ancestor = path.parent();
            while let Some(parent) = ancestor {
                match fs::canonicalize(parent) {
                    Ok(canonical) if canonical.starts_with(root) => return Ok(false),
                    Ok(_) => return Err(format!("{relative} がリポジトリの外を参照しています。")),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        ancestor = parent.parent();
                    }
                    Err(error) => {
                        return Err(format!("{relative} を確認できませんでした: {error}"))
                    }
                }
            }
            Err(format!(
                "{relative} の親ディレクトリを確認できませんでした。"
            ))
        }
        Err(error) => Err(format!(
            "{relative} を確認できませんでした: {error}。修復を中止してください。"
        )),
    }
}

// 既存DBを更新する前に、破損や参照先へのI/Oエラーを検出する。
pub(crate) fn preflight(root: &Path, cancel: &std::sync::atomic::AtomicBool) -> Result<(), String> {
    if !checked_file(root, DATABASE)? {
        return Err("リポジトリのDBが見つかりません。".to_string());
    }
    let connection = Connection::open_with_flags(
        root.join(DATABASE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("DBを読み取り専用で開けませんでした: {error}"))?;
    let integrity: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| format!("DBの整合性を確認できませんでした: {error}"))?;
    if integrity != "ok" {
        return Err(format!(
            "DBの整合性チェックで問題が見つかりました: {integrity}"
        ));
    }
    let mut statement = connection
        .prepare("SELECT relative_path, thumbnail_relative_path FROM archives")
        .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;
    for row in rows {
        crate::repository::check_cancel(cancel)?;
        let (archive, thumbnail) =
            row.map_err(|error| format!("アーカイブ情報を読み取れませんでした: {error}"))?;
        checked_file(root, &archive)?;
        if let Some(thumbnail) = thumbnail {
            checked_file(root, &thumbnail)?;
        }
    }
    Ok(())
}

fn cleanup_staging_debris(root: &Path, report: &mut VerificationReport) {
    match has_pending_conversion_recovery(root) {
        Ok(false) => {}
        Ok(true) => {
            report.warnings.push(
                "未解決の変換回復情報があるため、一時ファイルを削除せず保護しました。".to_string(),
            );
            return;
        }
        Err(error) => {
            report
                .warnings
                .push(format!("一時ファイルを保護しました: {error}"));
            return;
        }
    }
    for relative_directory in ["archives/.staging", "thumbnails/.staging"] {
        let staging_directory = root.join(relative_directory);
        let parent = staging_directory
            .parent()
            .expect("staging directory has parent");
        let safe_directory = |path: &Path| -> Result<Option<bool>, std::io::Error> {
            match fs::symlink_metadata(path) {
                Ok(metadata) => Ok(Some(metadata.file_type().is_dir())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        };
        match (safe_directory(parent), safe_directory(&staging_directory)) {
            (Ok(Some(true)), Ok(Some(true))) => {}
            (Ok(None), Ok(None)) | (Ok(Some(true)), Ok(None)) => continue,
            (Err(error), _) | (_, Err(error)) => {
                report.warnings.push(format!(
                    "起動時に一時退避先 {relative_directory} を確認できませんでした: {error}"
                ));
                continue;
            }
            _ => {
                report.warnings.push(format!(
                    "一時退避先 {relative_directory} が通常のディレクトリではないため、削除せず保護しました。"
                ));
                continue;
            }
        }
        let entries = match fs::read_dir(&staging_directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                report.warnings.push(format!(
                    "起動時に一時退避先 {relative_directory} を確認できませんでした: {error}"
                ));
                continue;
            }
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    report.warnings.push(format!(
                        "起動時に一時退避先 {relative_directory} の項目を確認できませんでした: {error}"
                    ));
                    continue;
                }
            };
            let path = entry.path();
            let name = entry.file_name();
            if name
                .to_str()
                .is_none_or(|name| name.ends_with(".unmanage.part") || name.ends_with(".backup"))
            {
                report.warnings.push(format!(
                    "復旧に必要な可能性がある一時ファイル {} は削除せず保護しました。内容を確認してください。",
                    path.display()
                ));
                continue;
            }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    report.warnings.push(format!(
                        "起動時に一時ファイル {} の状態を確認できませんでした: {error}",
                        path.display()
                    ));
                    continue;
                }
            };
            if metadata.is_dir() {
                report.warnings.push(format!(
                    "一時退避先のディレクトリ {} は削除せず保護しました。内容を確認してください。",
                    path.display()
                ));
                continue;
            }
            let removed = fs::remove_file(&path);
            if let Err(error) = removed {
                report.warnings.push(format!(
                    "起動時に一時ファイル {} を削除できませんでした: {error}",
                    path.display()
                ));
            }
        }
    }
}

fn archive_directory(root: &Path) -> Result<PathBuf, String> {
    let path = root.join("archives");
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("アーカイブディレクトリを確認できませんでした: {error}"))?;
    if !metadata.file_type().is_dir() {
        return Err("アーカイブディレクトリが通常のディレクトリではありません。".to_string());
    }
    Ok(path)
}

fn orphan_identity(metadata: &fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

fn is_archive_prefix(name: &str) -> bool {
    name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn list_orphan_archives(root: &Path) -> Result<Vec<OrphanArchive>, String> {
    let archive_root = archive_directory(root)?;
    let connection = Connection::open_with_flags(
        root.join(DATABASE),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("DBを読み取れませんでした: {error}"))?;
    let mut statement = connection
        .prepare("SELECT relative_path, thumbnail_relative_path FROM archives")
        .map_err(|error| format!("登録済みファイルを確認できませんでした: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|error| format!("登録済みファイルを確認できませんでした: {error}"))?;
    let mut referenced = HashSet::new();
    for row in rows {
        let (archive, thumbnail) =
            row.map_err(|error| format!("登録済みファイルを読み取れませんでした: {error}"))?;
        for relative in std::iter::once(archive).chain(thumbnail) {
            if !is_safe_relative(&relative) {
                return Err(format!("リポジトリ内の参照パスが不正です（{relative}）。"));
            }
            match fs::canonicalize(root.join(&relative)) {
                Ok(path) if path.starts_with(root) => {
                    referenced.insert(path);
                }
                Ok(_) => return Err(format!("{relative} がリポジトリの外を参照しています。")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{relative} を確認できませんでした: {error}")),
            }
        }
    }

    let prefixes = fs::read_dir(&archive_root)
        .map_err(|error| format!("アーカイブを一覧できませんでした: {error}"))?;
    let mut orphans = Vec::new();
    for prefix in prefixes {
        let prefix =
            prefix.map_err(|error| format!("ディレクトリを確認できませんでした: {error}"))?;
        let name = prefix.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_archive_prefix(name) {
            continue;
        }
        let kind = prefix.file_type().map_err(|error| {
            format!(
                "{} を確認できませんでした: {error}",
                prefix.path().display()
            )
        })?;
        if !kind.is_dir() {
            return Err(format!(
                "archives/{name} は通常のディレクトリではありません。"
            ));
        }
        let entries = fs::read_dir(prefix.path())
            .map_err(|error| format!("archives/{name} を読み取れませんでした: {error}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("ファイルを確認できませんでした: {error}"))?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
                format!("{} を確認できませんでした: {error}", entry.path().display())
            })?;
            if !metadata.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if referenced.contains(&path) {
                continue;
            }
            let filename = entry.file_name();
            let filename = filename
                .to_str()
                .ok_or_else(|| format!("{} のファイル名を表示できません。", path.display()))?;
            orphans.push(OrphanArchive {
                relative_path: format!("archives/{name}/{filename}"),
                file_size: metadata.len(),
                identity: orphan_identity(&metadata),
            });
        }
    }
    orphans.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(orphans)
}

fn has_pending_conversion_recovery(root: &Path) -> Result<bool, String> {
    let recovery = root.join("database/.conversion-recovery");
    match fs::read_dir(&recovery) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry
                    .map_err(|error| format!("変換回復情報を確認できませんでした: {error}"))?;
                if entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    return Ok(true);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("変換回復情報を確認できませんでした: {error}")),
    }
    Ok(false)
}

fn checked_orphan_path(
    root: &Path,
    item: &OrphanArchive,
    current: &HashMap<String, OrphanArchive>,
) -> Result<PathBuf, String> {
    if current.get(&item.relative_path) != Some(item) {
        return Err(
            "確認後にファイルまたはDBの状態が変わりました。再確認してください。".to_string(),
        );
    }
    archive_directory(root)?;
    let path = root.join(&item.relative_path);
    let parent = path.parent().ok_or("ファイルの場所が不正です。")?;
    if !fs::symlink_metadata(parent)
        .map_err(|error| format!("親ディレクトリを確認できませんでした: {error}"))?
        .file_type()
        .is_dir()
    {
        return Err("親ディレクトリが変更されました。".to_string());
    }
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("ファイルを確認できませんでした: {error}"))?;
    if !metadata.file_type().is_file() || orphan_identity(&metadata) != item.identity {
        return Err("確認後にファイルが変更されました。再確認してください。".to_string());
    }
    Ok(path)
}

pub fn delete_orphan_archives(
    root: &Path,
    selected: &[OrphanArchive],
) -> Result<OrphanDeletionSummary, String> {
    if has_pending_conversion_recovery(root)? {
        return Err(
            "未解決の変換回復情報があるため削除できません。先に復旧してください。".to_string(),
        );
    }
    let current: HashMap<_, _> = list_orphan_archives(root)?
        .into_iter()
        .map(|item| (item.relative_path.clone(), item))
        .collect();
    let mut summary = OrphanDeletionSummary {
        deleted: 0,
        failures: Vec::new(),
    };
    for item in selected {
        let result = (|| {
            let path = checked_orphan_path(root, item, &current)?;
            fs::remove_file(path).map_err(|error| format!("削除できませんでした: {error}"))
        })();
        match result {
            Ok(()) => summary.deleted += 1,
            Err(error) => summary
                .failures
                .push(format!("{}: {error}", item.relative_path)),
        }
    }
    Ok(summary)
}

pub fn move_orphan_archives(
    root: &Path,
    download_directory: &Path,
    selected: &[OrphanArchive],
) -> Result<OrphanMoveSummary, String> {
    if has_pending_conversion_recovery(root)? {
        return Err(
            "未解決の変換回復情報があるため移動できません。先に復旧してください。".to_string(),
        );
    }
    let downloads = fs::canonicalize(download_directory)
        .map_err(|error| format!("ダウンロードフォルダを確認できませんでした: {error}"))?;
    if !downloads.is_dir() {
        return Err("ダウンロードフォルダがディレクトリではありません。".to_string());
    }
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("リポジトリを確認できませんでした: {error}"))?;
    if downloads.starts_with(&canonical_root) {
        return Err("リポジトリ内のダウンロードフォルダには移動できません。".to_string());
    }
    let current: HashMap<_, _> = list_orphan_archives(root)?
        .into_iter()
        .map(|item| (item.relative_path.clone(), item))
        .collect();
    let mut summary = OrphanMoveSummary {
        moved: 0,
        failures: Vec::new(),
    };
    let mut seen = HashSet::new();
    for item in selected
        .iter()
        .filter(|item| seen.insert(&item.relative_path))
    {
        match move_orphan_archive(root, &downloads, item, &current) {
            Ok(()) => summary.moved += 1,
            Err(error) => summary
                .failures
                .push(format!("{}: {error}", item.relative_path)),
        }
    }
    Ok(summary)
}

fn move_orphan_archive(
    root: &Path,
    downloads: &Path,
    item: &OrphanArchive,
    current: &HashMap<String, OrphanArchive>,
) -> Result<(), String> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let source = checked_orphan_path(root, item, current)?;
    let filename = source.file_name().ok_or("ファイル名が不正です。")?;
    let destination = downloads.join(filename);
    match fs::symlink_metadata(&destination) {
        Ok(_) => {
            return Err(
                "ダウンロードフォルダに同名ファイルがあるため、上書きせず中止しました。"
                    .to_string(),
            )
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("ダウンロード先を確認できませんでした: {error}")),
    }
    let mut input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&source)
        .map_err(|error| format!("元ファイルを開けませんでした: {error}"))?;
    if orphan_identity(
        &input
            .metadata()
            .map_err(|error| format!("元ファイルを確認できませんでした: {error}"))?,
    ) != item.identity
    {
        return Err("確認後にファイルが変更されました。再確認してください。".to_string());
    }
    let (temporary, mut output) = loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = downloads.join(format!(
            ".fairy-orphan-{}-{sequence}.part",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "ダウンロード用一時ファイルを作成できませんでした: {error}"
                ))
            }
        }
    };
    let copy_result = (|| {
        std::io::copy(&mut input, &mut output)
            .and_then(|_| output.sync_all())
            .map_err(|error| format!("ダウンロードフォルダへコピーできませんでした: {error}"))?;
        if orphan_identity(
            &input
                .metadata()
                .map_err(|error| format!("元ファイルを確認できませんでした: {error}"))?,
        ) != item.identity
        {
            return Err("コピー中に元ファイルが変更されました。".to_string());
        }
        checked_orphan_path(root, item, current)?;
        fs::hard_link(&temporary, &destination).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                "ダウンロードフォルダに同名ファイルがあるため、上書きせず中止しました。".to_string()
            } else {
                format!("ダウンロードフォルダへ配置できませんでした: {error}")
            }
        })?;
        Ok(())
    })();
    drop(output);
    if let Err(error) = copy_result {
        let cleanup = cleanup_file_note(&temporary, "ダウンロード用一時ファイル");
        return Err(format!("{error}{cleanup}"));
    }
    if let Err(error) = fs::remove_file(&temporary) {
        return Err(format!("コピーは {} に作成されましたが、一時ファイルを削除できませんでした: {error}。元ファイルは残っています。", destination.display()));
    }
    if let Err(error) = fs::File::open(downloads).and_then(|directory| directory.sync_all()) {
        return Err(format!("コピーは {} に作成されましたが、保存先を確定できませんでした: {error}。元ファイルは残っています。", destination.display()));
    }
    if let Err(error) = checked_orphan_path(root, item, current) {
        return Err(format!(
            "コピーは {} に作成されましたが、{error} 元ファイルは削除していません。",
            destination.display()
        ));
    }
    fs::remove_file(&source).map_err(|error| {
        format!(
            "コピーは {} に作成されましたが、元ファイルを削除できませんでした: {error}",
            destination.display()
        )
    })?;
    Ok(())
}

// 読み込み時の検証。問題があってもリポジトリは開き、内容と対処方法を警告として返す。
pub fn verify(root: &Path) -> Result<VerificationReport, String> {
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let mut report = VerificationReport::default();

    cleanup_staging_debris(root, &mut report);

    let integrity: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|error| format!("DBの整合性を確認できませんでした: {error}"))?;
    if integrity != "ok" {
        report.warnings.push(format!(
            "DBの整合性チェックで問題が見つかりました（{integrity}）。バックアップからリポジトリを復元してください。"
        ));
    }

    let mut statement = connection
        .prepare("SELECT relative_path, thumbnail_relative_path FROM archives")
        .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;

    let mut missing_archives = Vec::new();
    let mut missing_thumbnails = Vec::new();
    for row in rows {
        let (archive, thumbnail) =
            row.map_err(|error| format!("アーカイブ情報を読み取れませんでした: {error}"))?;
        if !checked_file(root, &archive)? {
            missing_archives.push(archive);
        }
        if let Some(thumbnail) = thumbnail {
            if !checked_file(root, &thumbnail)? {
                missing_thumbnails.push(thumbnail);
            }
        }
    }

    report
        .warnings
        .extend(describe_missing("アーカイブ", &missing_archives));
    report
        .warnings
        .extend(describe_missing("サムネイル", &missing_thumbnails));
    match list_orphan_archives(root) {
        Ok(orphans) if !orphans.is_empty() => {
            let samples = orphans
                .iter()
                .take(MAX_REPORTED_FILES)
                .map(|item| item.relative_path.as_str())
                .collect::<Vec<_>>()
                .join("、");
            let more = if orphans.len() > MAX_REPORTED_FILES {
                " ほか"
            } else {
                ""
            };
            report.warnings.push(format!(
                "未登録のアーカイブファイルが{}件見つかりました（{samples}{more}）。内容を確認してから削除できます。",
                orphans.len()
            ));
        }
        Err(error) => report
            .warnings
            .push(format!("未登録ファイルを確認できませんでした: {error}")),
        _ => {}
    }
    Ok(report)
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RegenerateSummary {
    pub regenerated: u64,
    pub failed: u64,
    pub first_failure: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UnmanageSummary {
    pub moved: u64,
    pub failed: u64,
    pub failures: Vec<String>,
    pub warnings: Vec<String>,
}

struct ArchiveRecord {
    relative_path: String,
    format: String,
}

fn is_archive_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn archive_record(connection: &Connection, archive_id: &str) -> Result<ArchiveRecord, String> {
    if !is_archive_id(archive_id) {
        return Err("アーカイブIDが不正です。".to_string());
    }
    connection
        .query_row(
            "SELECT relative_path, format FROM archives WHERE archive_id = ?1",
            [archive_id],
            |row| {
                Ok(ArchiveRecord {
                    relative_path: row.get(0)?,
                    format: row.get(1)?,
                })
            },
        )
        .map_err(|_| "対象のアーカイブが見つかりません。".to_string())
}

fn archive_file(root: &Path, record: &ArchiveRecord) -> Result<PathBuf, String> {
    if !is_safe_relative(&record.relative_path) {
        return Err("アーカイブの保存先パスが不正です。".to_string());
    }
    let path = root.join(&record.relative_path);
    if !path.is_file() {
        return Err(format!(
            "アーカイブ本体が見つかりません（{}）。コピー元から復元してください。",
            record.relative_path
        ));
    }
    Ok(path)
}

fn canonical_path_within(root: &Path, path: &Path, label: &str) -> Result<PathBuf, String> {
    let canonical_root = fs::canonicalize(root)
        .map_err(|error| format!("リポジトリの場所を確認できませんでした: {error}"))?;
    let canonical_path = fs::canonicalize(path)
        .map_err(|error| format!("{label}を確認できませんでした: {error}"))?;
    if !canonical_path.starts_with(canonical_root) {
        return Err(format!("{label}がリポジトリの外を参照しています。"));
    }
    Ok(canonical_path)
}

fn cleanup_file_note(path: &Path, label: &str) -> String {
    match fs::remove_file(path) {
        Ok(()) => String::new(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => format!(" {label}も削除できませんでした: {error}"),
    }
}

pub fn archive_for_open(root: &Path, archive_id: &str) -> Result<(PathBuf, String), String> {
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = archive_record(&connection, archive_id)?;
    let path = archive_file(root, &record)?;
    Ok((path, record.format))
}

pub fn list_cover_candidates(root: &Path, archive_id: &str) -> Result<Vec<String>, String> {
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = archive_record(&connection, archive_id)?;
    crate::thumbnails::list_images(&archive_file(root, &record)?, &record.format)
}

pub fn unmanage_archives(
    root: &Path,
    download_directory: &Path,
    archive_ids: &[String],
) -> Result<UnmanageSummary, String> {
    if !download_directory.is_dir() {
        return Err(format!(
            "ダウンロードフォルダが見つからないか、フォルダではありません（{}）。",
            download_directory.display()
        ));
    }

    let mut summary = UnmanageSummary {
        moved: 0,
        failed: 0,
        failures: Vec::new(),
        warnings: Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    for archive_id in archive_ids.iter().filter(|id| seen.insert(id.as_str())) {
        match unmanage_archive(root, download_directory, archive_id) {
            Ok((filename, warning)) => {
                summary.moved += 1;
                if let Some(warning) = warning {
                    summary.warnings.push(format!("{filename}: {warning}"));
                }
            }
            Err(error) => {
                summary.failed += 1;
                summary.failures.push(error);
            }
        }
    }
    Ok(summary)
}

fn unmanage_archive(
    root: &Path,
    download_directory: &Path,
    archive_id: &str,
) -> Result<(String, Option<String>), String> {
    let mut connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(|error| format!("SQLite外部キー制約を有効にできませんでした: {error}"))?;

    if !is_archive_id(archive_id) {
        return Err("アーカイブIDが不正です。".to_string());
    }
    let archive_record = connection
        .query_row(
            "SELECT original_filename, relative_path, thumbnail_relative_path
                 FROM archives WHERE archive_id = ?1",
            [archive_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| format!("アーカイブ情報を読み取れませんでした: {error}"))?
        .ok_or_else(|| "対象のアーカイブが見つかりません。".to_string())?;
    let (filename, relative_path, thumbnail_relative_path): (String, String, Option<String>) =
        archive_record;
    if !is_safe_relative(&relative_path) {
        return Err(format!("{filename}: アーカイブの保存先パスが不正です。"));
    }
    let filename_path = Path::new(&filename);
    if filename.is_empty()
        || filename_path.file_name().and_then(|name| name.to_str()) != Some(filename.as_str())
        || filename_path.components().count() != 1
    {
        return Err(format!("{filename}: ファイル名が不正です。"));
    }

    let archive_source = root.join(&relative_path);
    canonical_path_within(root, &archive_source, "アーカイブ")?;
    let source_metadata = fs::symlink_metadata(&archive_source)
        .map_err(|error| format!("{filename}: アーカイブを確認できませんでした: {error}"))?;
    if !source_metadata.file_type().is_file() {
        return Err(format!(
            "{filename}: アーカイブが通常ファイルではありません。"
        ));
    }

    let thumbnail_source = match thumbnail_relative_path {
        Some(relative) => {
            if !is_safe_relative(&relative) {
                return Err(format!("{filename}: サムネイルの保存先パスが不正です。"));
            }
            let path = root.join(relative);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    canonical_path_within(root, &path, "サムネイル")?;
                    Some(path)
                }
                Ok(_) => {
                    return Err(format!(
                        "{filename}: サムネイルが通常ファイルではありません。"
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(format!(
                        "{filename}: サムネイルを確認できませんでした: {error}"
                    ))
                }
            }
        }
        None => None,
    };

    let destination = download_directory.join(&filename);
    let temporary_download = download_directory.join(format!(".{archive_id}.unmanage.part"));
    let mut input = fs::File::open(&archive_source)
        .map_err(|error| format!("{filename}: アーカイブを開けませんでした: {error}"))?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_download)
        .map_err(|error| {
            format!("{filename}: ダウンロード用一時ファイルを作成できませんでした: {error}")
        })?;
    if let Err(error) = std::io::copy(&mut input, &mut output).and_then(|_| output.sync_all()) {
        drop(output);
        let cleanup_note = cleanup_file_note(&temporary_download, "ダウンロード用一時ファイル");
        return Err(format!(
            "{filename}: ダウンロードフォルダへコピーできませんでした: {error}{cleanup_note}"
        ));
    }
    drop(output);
    if let Err(error) = fs::hard_link(&temporary_download, &destination) {
        let cleanup_note = cleanup_file_note(&temporary_download, "ダウンロード用一時ファイル");
        let reason = if error.kind() == std::io::ErrorKind::AlreadyExists {
            "同名ファイルがすでにあるため、上書きせずに中止しました。".to_string()
        } else {
            format!("ダウンロードフォルダへ配置できませんでした: {error}")
        };
        return Err(format!("{filename}: {reason}{cleanup_note}"));
    }
    if let Err(error) = fs::remove_file(&temporary_download) {
        let temporary_cleanup = cleanup_file_note(&temporary_download, "一時ファイル");
        let destination_cleanup = cleanup_file_note(&destination, "ダウンロード先のコピー");
        return Err(format!(
            "{filename}: 一時ファイルを整理できませんでした: {error}{temporary_cleanup}{destination_cleanup}"
        ));
    }

    let archive_staging_directory = root.join("archives/.staging");
    let thumbnail_staging_directory = root.join("thumbnails/.staging");
    if let Err(error) = fs::create_dir_all(&archive_staging_directory) {
        let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
        return Err(format!(
            "{filename}: 一時退避先を作成できませんでした: {error}{cleanup_note}"
        ));
    }
    if let Err(error) =
        canonical_path_within(root, &archive_staging_directory, "アーカイブ一時退避先")
    {
        let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
        return Err(format!("{filename}: {error}{cleanup_note}"));
    }
    let archive_staging = archive_staging_directory.join(format!("{archive_id}.unmanage.part"));
    if archive_staging.exists() {
        let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
        return Err(format!(
            "{filename}: 以前の一時退避ファイルが残っているため処理できません。{cleanup_note}"
        ));
    }
    if let Err(error) = fs::rename(&archive_source, &archive_staging) {
        let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
        return Err(format!(
            "{filename}: 管理リポジトリから退避できませんでした: {error}{cleanup_note}"
        ));
    }

    let thumbnail_staging = if let Some(source) = thumbnail_source.as_ref() {
        if let Err(error) = fs::create_dir_all(&thumbnail_staging_directory) {
            let restore = fs::rename(&archive_staging, &archive_source);
            let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
            return Err(format!(
                "{filename}: サムネイルの一時退避先を作成できませんでした: {error}{}{cleanup_note}",
                restore
                    .err()
                    .map(|error| format!(" アーカイブの復元にも失敗しました: {error}"))
                    .unwrap_or_default()
            ));
        }
        if let Err(error) =
            canonical_path_within(root, &thumbnail_staging_directory, "サムネイル一時退避先")
        {
            let restore = fs::rename(&archive_staging, &archive_source);
            let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
            let restore_note = restore
                .err()
                .map(|error| format!(" アーカイブの復元にも失敗しました: {error}"))
                .unwrap_or_default();
            return Err(format!("{filename}: {error}{restore_note}{cleanup_note}"));
        }
        let staging = thumbnail_staging_directory.join(format!("{archive_id}.unmanage.part"));
        if staging.exists() {
            let restore = fs::rename(&archive_staging, &archive_source);
            let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
            return Err(format!(
                "{filename}: 以前のサムネイル一時退避ファイルが残っているため処理できません。{}{cleanup_note}",
                restore
                    .err()
                    .map(|error| format!(" アーカイブの復元にも失敗しました: {error}"))
                    .unwrap_or_default()
            ));
        }
        if let Err(error) = fs::rename(source, &staging) {
            let restore = fs::rename(&archive_staging, &archive_source);
            let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
            return Err(format!(
                "{filename}: サムネイルを退避できませんでした: {error}{}{cleanup_note}",
                restore
                    .err()
                    .map(|error| format!(" アーカイブの復元にも失敗しました: {error}"))
                    .unwrap_or_default()
            ));
        }
        Some(staging)
    } else {
        None
    };

    let remove_result = (|| {
        let transaction = connection
            .transaction()
            .map_err(|error| format!("アーカイブ削除を開始できませんでした: {error}"))?;
        let removed = transaction
            .execute("DELETE FROM archives WHERE archive_id = ?1", [archive_id])
            .map_err(|error| format!("アーカイブ情報を削除できませんでした: {error}"))?;
        if removed != 1 {
            return Err(
                "対象のアーカイブが見つからないため、DBから削除できませんでした。".to_string(),
            );
        }

        transaction
            .execute(
                "DELETE FROM tags
                 WHERE NOT EXISTS (
                     SELECT 1 FROM archive_tags WHERE archive_tags.tag_id = tags.id
                 )",
                [],
            )
            .map_err(|error| format!("未使用のタグを整理できませんでした: {error}"))?;
        transaction
            .commit()
            .map_err(|error| format!("アーカイブ削除を確定できませんでした: {error}"))
    })();

    if let Err(error) = remove_result {
        let thumbnail_restore = thumbnail_staging
            .as_ref()
            .map(|staging| {
                let source = thumbnail_source.as_ref().expect("staged thumbnail source");
                fs::rename(staging, source)
            })
            .transpose();
        let archive_restore = fs::rename(&archive_staging, &archive_source);
        let cleanup_note = cleanup_file_note(&destination, "ダウンロード先のコピー");
        let restore_errors = thumbnail_restore
            .err()
            .into_iter()
            .chain(archive_restore.err())
            .map(|error| error.to_string())
            .collect::<Vec<_>>();
        let restore_note = if restore_errors.is_empty() {
            String::new()
        } else {
            format!(
                " ファイルの復元にも失敗しました: {}",
                restore_errors.join("、")
            )
        };
        return Err(format!("{filename}: {error}{restore_note}{cleanup_note}"));
    }

    let mut warnings = Vec::new();
    if let Err(error) = fs::remove_file(&archive_staging) {
        warnings.push(format!(
            "管理リポジトリ内の一時ファイルを削除できませんでした: {error}"
        ));
    }
    if let Some(staging) = thumbnail_staging {
        if let Err(error) = fs::remove_file(staging) {
            warnings.push(format!(
                "管理リポジトリ内のサムネイル一時ファイルを削除できませんでした: {error}"
            ));
        }
    }
    Ok((
        filename,
        (!warnings.is_empty()).then(|| warnings.join("、")),
    ))
}

// entry_name が None なら自動抽出の規則、Some なら利用者が選んだ画像から作り直す。
// 新しいサムネイルを完成させてから置き換えるため、失敗しても既存のサムネイルは変わらない。
pub fn regenerate_thumbnail(
    root: &Path,
    archive_id: &str,
    entry_name: Option<&str>,
) -> Result<(), String> {
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = archive_record(&connection, archive_id)?;
    if matches!(record.format.as_str(), "mkv" | "mp4") {
        return Err(
            "動画のサムネイルは、動画と同名のパッケージ画像を選択してください。".to_string(),
        );
    }
    let archive_path = archive_file(root, &record)?;

    let staging_directory = root.join("thumbnails/.staging");
    fs::create_dir_all(&staging_directory)
        .map_err(|error| format!("サムネイル用一時ディレクトリを作成できませんでした: {error}"))?;
    let staging = staging_directory.join(format!("{archive_id}.regenerate.part"));
    let created = match entry_name {
        Some(entry) => crate::thumbnails::create_thumbnail_from_entry(
            &archive_path,
            &record.format,
            entry,
            &staging,
        ),
        None => crate::thumbnails::create_thumbnail(&archive_path, &record.format, &staging),
    };
    if let Err(error) = created {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }

    let relative = format!("thumbnails/{}/{}.webp", &archive_id[..2], archive_id);
    let destination = root.join(&relative);
    let placed = fs::create_dir_all(destination.parent().unwrap_or(root))
        .and_then(|_| fs::rename(&staging, &destination));
    if let Err(error) = placed {
        let _ = fs::remove_file(&staging);
        return Err(format!("サムネイルを保存できませんでした: {error}"));
    }
    connection
        .execute(
            "UPDATE archives SET thumbnail_relative_path = ?1 WHERE archive_id = ?2",
            rusqlite::params![relative, archive_id],
        )
        .map_err(|error| format!("サムネイル情報をDBへ記録できませんでした: {error}"))?;
    Ok(())
}

pub fn set_package_image(root: &Path, archive_id: &str, image_path: &Path) -> Result<(), String> {
    let mut connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let record = archive_record(&connection, archive_id)?;
    if !matches!(record.format.as_str(), "mkv" | "mp4") {
        return Err("パッケージ画像を設定できるのは動画ファイルのみです。".to_string());
    }

    let staging_directory = root.join("thumbnails/.staging");
    fs::create_dir_all(&staging_directory)
        .map_err(|error| format!("サムネイル用一時ディレクトリを作成できませんでした: {error}"))?;
    let staging = staging_directory.join(format!("{archive_id}.package.part"));
    if let Err(error) = crate::thumbnails::create_thumbnail_from_file(image_path, &staging) {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }

    let relative = format!("thumbnails/{}/{}.webp", &archive_id[..2], archive_id);
    let destination = root.join(&relative);
    if let Err(error) = fs::create_dir_all(destination.parent().unwrap_or(root)) {
        let _ = fs::remove_file(&staging);
        return Err(format!("サムネイルの保存先を作成できませんでした: {error}"));
    }
    let transaction = connection.transaction().map_err(|error| {
        let _ = fs::remove_file(&staging);
        format!("パッケージ画像のDB更新を開始できませんでした: {error}")
    })?;
    if let Err(error) = transaction.execute(
        "UPDATE archives SET thumbnail_relative_path = ?1 WHERE archive_id = ?2",
        rusqlite::params![relative, archive_id],
    ) {
        let _ = fs::remove_file(&staging);
        return Err(format!(
            "パッケージ画像の参照をDBへ記録できませんでした: {error}"
        ));
    }
    let had_previous = match fs::symlink_metadata(&destination) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            let _ = fs::remove_file(&staging);
            return Err(format!("既存のサムネイルを確認できませんでした: {error}"));
        }
    };
    let backup = staging_directory.join(format!(
        "{archive_id}.package.{}.{}.backup",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    if had_previous {
        if let Err(error) = fs::rename(&destination, &backup) {
            let _ = fs::remove_file(&staging);
            return Err(format!("既存のサムネイルを保護できませんでした: {error}"));
        }
    }
    if let Err(error) = fs::rename(&staging, &destination) {
        let restore = if had_previous {
            fs::rename(&backup, &destination).err()
        } else {
            None
        };
        let _ = fs::remove_file(&staging);
        return Err(format!(
            "パッケージ画像をサムネイルとして保存できませんでした: {error}{}",
            restore
                .map(|error| format!(" 既存画像の復元にも失敗しました: {error}"))
                .unwrap_or_default()
        ));
    }
    if let Err(error) = transaction.commit() {
        let remove = fs::remove_file(&destination).err();
        let restore = if had_previous {
            fs::rename(&backup, &destination).err()
        } else {
            None
        };
        return Err(format!(
            "パッケージ画像のDB更新を確定できませんでした: {error}{}{}",
            remove
                .map(|error| format!(" 新しいサムネイルも削除できませんでした: {error}"))
                .unwrap_or_default(),
            restore
                .map(|error| format!(" 既存画像の復元にも失敗しました: {error}"))
                .unwrap_or_default()
        ));
    }
    if had_previous {
        if let Err(error) = fs::remove_file(&backup) {
            eprintln!("旧パッケージ画像の一時バックアップを削除できませんでした: {error}");
        }
    }
    Ok(())
}

// サムネイルが未登録、またはファイルが欠けているアーカイブを、自動抽出の規則で作り直す。
pub fn regenerate_missing_thumbnails(root: &Path) -> Result<RegenerateSummary, String> {
    let ids = {
        let connection = Connection::open(root.join(DATABASE))
            .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
        let mut statement = connection
            .prepare("SELECT archive_id, format, thumbnail_relative_path FROM archives")
            .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|error| format!("アーカイブ情報を確認できませんでした: {error}"))?;
        let mut ids = Vec::new();
        for row in rows {
            let (id, format, thumbnail) =
                row.map_err(|error| format!("アーカイブ情報を読み取れませんでした: {error}"))?;
            if matches!(format.as_str(), "mkv" | "mp4") {
                continue;
            }
            let present = thumbnail
                .as_deref()
                .is_some_and(|path| is_safe_relative(path) && root.join(path).is_file());
            if !present {
                ids.push(id);
            }
        }
        ids
    };

    let mut summary = RegenerateSummary {
        regenerated: 0,
        failed: 0,
        first_failure: None,
    };
    for id in ids {
        match regenerate_thumbnail(root, &id, None) {
            Ok(()) => summary.regenerated += 1,
            Err(error) => {
                summary.failed += 1;
                summary
                    .first_failure
                    .get_or_insert(format!("{}…: {error}", &id[..8.min(id.len())]));
            }
        }
    }
    Ok(summary)
}

fn is_inside(path: &Path, parent: &Path) -> bool {
    path.starts_with(parent)
}

fn copy_tree(
    source: &Path,
    destination: &Path,
    copied: &mut u64,
    reporter: &mut Reporter,
) -> Result<(), String> {
    fs::create_dir_all(destination)
        .map_err(|error| format!("{} を作成できませんでした: {error}", destination.display()))?;
    let entries = fs::read_dir(source)
        .map_err(|error| format!("{} を読み取れませんでした: {error}", source.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("ファイル一覧を読み取れませんでした: {error}"))?;
        let name = entry.file_name();
        // 一時ファイル置き場は未完了の作業データなので含めない。
        if name == ".staging" {
            continue;
        }
        let target = destination.join(&name);
        let file_type = entry
            .file_type()
            .map_err(|error| format!("ファイル種別を確認できませんでした: {error}"))?;
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target, copied, reporter)?;
        } else if file_type.is_file() {
            copy_file(&entry.path(), &target, reporter)?;
            *copied += 1;
        }
    }
    Ok(())
}

pub(crate) const BACKUP_CANCELLED: &str = "バックアップを中断しました。";
const SYNC_PART: &str = ".backup-sync.part";
const SYNC_DATABASE: &str = "database/library.sqlite3.sync";

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupProgress {
    pub phase: &'static str,
    pub done_files: u64,
    pub total_files: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub current_name: Option<String>,
    pub cancellable: bool,
}

struct Reporter<'a> {
    cancel: &'a AtomicBool,
    send: &'a mut dyn FnMut(BackupProgress),
    current: BackupProgress,
    sent_at: Instant,
}

impl<'a> Reporter<'a> {
    fn new(cancel: &'a AtomicBool, send: &'a mut dyn FnMut(BackupProgress)) -> Self {
        Self {
            cancel,
            send,
            current: BackupProgress::default(),
            sent_at: Instant::now(),
        }
    }

    fn phase(&mut self, phase: &'static str, total_files: u64, total_bytes: u64) {
        self.current = BackupProgress {
            phase,
            total_files,
            total_bytes,
            cancellable: true,
            ..BackupProgress::default()
        };
        self.flush();
    }

    // 以降は中断すると不整合が残るため、中断ボタンを無効にする。
    fn commit(&mut self, phase: &'static str, total_files: u64) {
        self.phase(phase, total_files, 0);
        self.current.cancellable = false;
        self.flush();
    }

    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err(BACKUP_CANCELLED.to_string())
        } else {
            Ok(())
        }
    }

    fn start_file(&mut self, path: &Path) {
        self.current.current_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        self.update();
    }

    fn finish_file(&mut self) {
        self.current.done_files += 1;
        self.update();
    }

    fn add_bytes(&mut self, bytes: u64) {
        self.current.done_bytes += bytes;
        self.update();
    }

    fn update(&mut self) {
        if self.sent_at.elapsed() >= Duration::from_millis(100) {
            self.flush();
        }
    }

    fn flush(&mut self) {
        (self.send)(self.current.clone());
        self.sent_at = Instant::now();
    }
}

// 大きなファイルの途中でも中断と進捗表示ができるように、区切ってコピーする。
fn copy_file(source: &Path, target: &Path, reporter: &mut Reporter) -> Result<(), String> {
    let copy_error = |error| format!("{} をコピーできませんでした: {error}", source.display());
    let mut input = fs::File::open(source).map_err(copy_error)?;
    let permissions = input.metadata().map_err(copy_error)?.permissions();
    let mut output = fs::File::create(target).map_err(copy_error)?;
    reporter.start_file(source);
    loop {
        reporter.check()?;
        let copied = std::io::copy(&mut (&mut input).take(8 * 1024 * 1024), &mut output)
            .map_err(copy_error)?;
        if copied == 0 {
            break;
        }
        reporter.add_bytes(copied);
    }
    output.set_permissions(permissions).map_err(copy_error)?;
    reporter.finish_file();
    Ok(())
}

struct SyncPlan {
    copies: Vec<PathBuf>,
    deletions: Vec<PathBuf>,
}

fn list_files(
    root: &Path,
    relative: &Path,
    reject_links: bool,
    files: &mut HashMap<PathBuf, u64>,
) -> Result<(), String> {
    let directory = root.join(relative);
    let read_error = |error| format!("{} を読み取れませんでした: {error}", directory.display());
    for entry in fs::read_dir(&directory).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        if entry.file_name() == ".staging" {
            continue;
        }
        let path = relative.join(entry.file_name());
        let file_type = entry.file_type().map_err(read_error)?;
        if file_type.is_dir() {
            list_files(root, &path, reject_links, files)?;
        } else if file_type.is_file() {
            files.insert(path, entry.metadata().map_err(read_error)?.len());
        } else if reject_links {
            return Err(format!(
                "バックアップ先にリンクなどの通常ではない項目があります: {}",
                root.join(path).display()
            ));
        }
    }
    Ok(())
}

fn require_real(path: &Path, directory: bool) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if (directory && metadata.is_dir()) || (!directory && metadata.is_file()) =>
        {
            Ok(())
        }
        _ => Err(format!(
            "バックアップ先の {} が見つからないか、通常の形式ではありません。空のディレクトリを選択してください。",
            path.display()
        )),
    }
}

type ArchiveIndex = (HashMap<PathBuf, String>, HashSet<String>, Vec<String>);

// DBの内容を、(相対パス → ID) と (ID・変換前ID) の集合として読み取る。
fn archive_index(connection: &Connection, with_converted: bool) -> rusqlite::Result<ArchiveIndex> {
    let converted = if with_converted {
        "converted_from"
    } else {
        "NULL"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT archive_id, relative_path, {converted}, thumbnail_relative_path FROM archives"
    ))?;
    let mut paths = HashMap::new();
    let mut ids = HashSet::new();
    let mut references = Vec::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let relative: String = row.get(1)?;
        references.push(relative.clone());
        references.extend(row.get::<_, Option<String>>(3)?);
        paths.insert(PathBuf::from(relative), id.clone());
        ids.extend(row.get::<_, Option<String>>(2)?);
        ids.insert(id);
    }
    Ok((paths, ids, references))
}

// 何も変更する前に、元が健全で、出力先が同じライブラリのバックアップであることを確かめる。
fn plan_sync(root: &Path, destination: &Path, reporter: &mut Reporter) -> Result<SyncPlan, String> {
    reporter.phase("checking", 0, 0);
    for (relative, directory) in [
        (MANIFEST, false),
        ("database", true),
        (DATABASE, false),
        ("archives", true),
        ("thumbnails", true),
    ] {
        require_real(&destination.join(relative), directory)?;
    }
    let read_manifest = |path: &Path| -> Result<serde_json::Value, String> {
        fs::read(path.join(MANIFEST))
            .map_err(|error| error.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
            .map_err(|error| format!("リポジトリ情報を読み取れませんでした: {error}"))
    };
    if read_manifest(root)? != read_manifest(destination)? {
        return Err(
            "バックアップ先のリポジトリ形式が異なります。空のディレクトリを選択してください。"
                .to_string(),
        );
    }

    let source = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let integrity: String = source
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| format!("DBの整合性を確認できませんでした: {error}"))?;
    if integrity != "ok" {
        return Err(format!(
            "元のDBが破損しているため、バックアップを変更せず中止しました: {integrity}"
        ));
    }
    let (source_paths, source_ids, references) = archive_index(&source, true)
        .map_err(|error| format!("アーカイブ情報を読み取れませんでした: {error}"))?;
    for relative in &references {
        reporter.check()?;
        if !checked_file(root, relative)? {
            return Err(format!(
                "元のファイルが欠けているため、バックアップを変更せず中止しました: {relative}"
            ));
        }
    }

    // 読み書きで開くことで、残っている未完了のジャーナルを先に解決する。
    let (previous_paths, _, _) = Connection::open_with_flags(
        destination.join(DATABASE),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|connection| archive_index(&connection, false))
    .map_err(|error| {
        format!("バックアップ先のDBを読み取れません。空のディレクトリを選択してください: {error}")
    })?;
    let known = previous_paths
        .values()
        .filter(|id| source_ids.contains(*id))
        .count();
    if known * 2 < previous_paths.len() {
        return Err(
            "バックアップ先は別のライブラリのようです。内容を削除しないよう中止しました。"
                .to_string(),
        );
    }

    let mut plan = SyncPlan {
        copies: Vec::new(),
        deletions: Vec::new(),
    };
    for directory in ["archives", "thumbnails"] {
        let mut current = HashMap::new();
        list_files(root, Path::new(directory), false, &mut current)?;
        let mut previous = HashMap::new();
        list_files(destination, Path::new(directory), true, &mut previous)?;
        for (path, size) in &current {
            reporter.check()?;
            let unchanged = previous.get(path) == Some(size)
                && if directory == "thumbnails" {
                    let read = |base: &Path| {
                        fs::read(base.join(path)).map_err(|error| {
                            format!("{} を読み取れませんでした: {error}", path.display())
                        })
                    };
                    read(root)? == read(destination)?
                } else {
                    previous_paths
                        .get(path)
                        .is_none_or(|id| source_paths.get(path) == Some(id))
                };
            if !unchanged {
                plan.copies.push(path.clone());
            }
        }
        plan.deletions.extend(
            previous
                .into_keys()
                .filter(|path| !current.contains_key(path)),
        );
    }
    Ok(plan)
}

// 一時ファイルへ書き切ってから置き換え、途中で失敗しても壊れたファイルを残さない。
fn copy_replacing(source: &Path, target: &Path, reporter: &mut Reporter) -> Result<(), String> {
    let parent = target.parent().ok_or("コピー先が不正です。")?;
    let temporary = parent.join(SYNC_PART);
    let replace_error = |error| format!("{} をコピーできませんでした: {error}", source.display());
    fs::create_dir_all(parent).map_err(replace_error)?;
    let result = copy_file(source, &temporary, reporter).and_then(|_| {
        fs::File::open(&temporary)
            .and_then(|file| file.sync_all())
            .and_then(|_| fs::rename(&temporary, target))
            .map_err(replace_error)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn sync_backup(
    root: &Path,
    destination: &Path,
    reporter: &mut Reporter,
) -> Result<BackupSummary, String> {
    let _guard = crate::repository::lock_repository(destination, true)?;
    let plan = plan_sync(root, destination, reporter)?;

    let snapshot = destination.join(SYNC_DATABASE);
    if let Err(error) = fs::remove_file(&snapshot) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("以前の一時DBを削除できませんでした: {error}"));
        }
    }
    reporter.phase("database", 0, 0);
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    connection
        .execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])
        .map_err(|error| format!("DBのバックアップに失敗しました: {error}"))?;
    let archive_count: u64 = connection
        .query_row("SELECT COUNT(*) FROM archives", [], |row| row.get(0))
        .map_err(|error| format!("アーカイブ数を確認できませんでした: {error}"))?;

    let mut total_bytes = 0;
    for path in &plan.copies {
        total_bytes += fs::metadata(root.join(path))
            .map_err(|error| format!("{} を確認できませんでした: {error}", path.display()))?
            .len();
    }
    reporter.phase("copying", plan.copies.len() as u64, total_bytes);
    let copied = plan
        .copies
        .iter()
        .try_for_each(|path| copy_replacing(&root.join(path), &destination.join(path), reporter));
    if let Err(error) = copied.and_then(|_| reporter.check()) {
        let _ = fs::remove_file(&snapshot);
        return Err(error);
    }
    reporter.commit("finalizing", 0);
    fs::File::open(&snapshot)
        .and_then(|file| file.sync_all())
        .and_then(|_| fs::rename(&snapshot, destination.join(DATABASE)))
        .map_err(|error| format!("バックアップのDBを更新できませんでした: {error}"))?;
    // DBが新しいファイルを参照するようになってから、不要なファイルを削除する。
    reporter.commit("deleting", plan.deletions.len() as u64);
    for path in &plan.deletions {
        reporter.start_file(path);
        let target = destination.join(path);
        // 中断で残った一時ファイルは、コピー時の置き換えで既に消えていることがある。
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "{} を削除できませんでした: {error}",
                    target.display()
                ))
            }
        }
        if let Some(parent) = target.parent() {
            // 空でない場合は失敗するため、他のファイルは巻き込まない。
            if parent.parent() != Some(destination) {
                let _ = fs::remove_dir(parent);
            }
        }
        reporter.finish_file();
    }

    Ok(BackupSummary {
        destination: destination.to_string_lossy().into_owned(),
        archive_count,
        file_count: plan.copies.len() as u64,
        deleted_count: plan.deletions.len() as u64,
    })
}

fn existing_backup(root: &Path, destination: &Path) -> Result<Option<PathBuf>, String> {
    if !destination.join(MANIFEST).exists() {
        return Ok(None);
    }
    let destination = destination
        .canonicalize()
        .map_err(|error| format!("バックアップ先を確定できませんでした: {error}"))?;
    if is_inside(&destination, root) || is_inside(root, &destination) {
        return Err(
            "バックアップ先にリポジトリの内側、またはリポジトリを含む場所は選べません。"
                .to_string(),
        );
    }
    Ok(Some(destination))
}

pub fn plan_backup(
    root: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(BackupProgress),
) -> Result<BackupPlan, String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("リポジトリの場所を確定できませんでした: {error}"))?;
    let Some(destination) = existing_backup(&root, destination)? else {
        return Ok(BackupPlan::default());
    };
    let _guard = crate::repository::lock_repository(&destination, true)?;
    let plan = plan_sync(&root, &destination, &mut Reporter::new(cancel, progress))?;
    Ok(BackupPlan {
        incremental: true,
        copy_count: plan.copies.len() as u64,
        delete_count: plan.deletions.len() as u64,
    })
}

// リポジトリ全体を、そのまま別PCで開ける自己完結した形でコピーする。
// 以前のバックアップ先を指定した場合は、差分だけを同期する。
// 呼び出し側でインポートを止めた状態で呼ぶこと。
pub fn backup(
    root: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(BackupProgress),
) -> Result<BackupSummary, String> {
    let mut reporter = Reporter::new(cancel, progress);
    reporter.check()?;
    let root = root
        .canonicalize()
        .map_err(|error| format!("リポジトリの場所を確定できませんでした: {error}"))?;
    if let Some(destination) = existing_backup(&root, destination)? {
        return sync_backup(&root, &destination, &mut reporter);
    }
    if destination.exists() {
        let is_empty = fs::read_dir(destination)
            .map_err(|error| format!("バックアップ先を確認できませんでした: {error}"))?
            .next()
            .is_none();
        if !is_empty {
            return Err(
                "バックアップ先は空のディレクトリか、以前のバックアップを選択してください。"
                    .to_string(),
            );
        }
    }
    let created = !destination.exists();
    fs::create_dir_all(destination)
        .map_err(|error| format!("バックアップ先を作成できませんでした: {error}"))?;
    let destination = destination
        .canonicalize()
        .map_err(|error| format!("バックアップ先を確定できませんでした: {error}"))?;
    if is_inside(&destination, &root) || is_inside(&root, &destination) {
        if created {
            let _ = fs::remove_dir(&destination);
        }
        return Err(
            "バックアップ先にリポジトリの内側、またはリポジトリを含む場所は選べません。"
                .to_string(),
        );
    }

    let result = copy_repository(&root, &destination, &mut reporter);
    if result.is_err() {
        // 不完全なバックアップを有効なリポジトリに見せないため、作成した内容を片付ける。
        if let Ok(entries) = fs::read_dir(&destination) {
            for entry in entries.flatten() {
                let path = entry.path();
                let _ = if path.is_dir() {
                    fs::remove_dir_all(path)
                } else {
                    fs::remove_file(path)
                };
            }
        }
    }
    result
}

fn copy_repository(
    root: &Path,
    destination: &Path,
    reporter: &mut Reporter,
) -> Result<BackupSummary, String> {
    reporter.phase("checking", 0, 0);
    let mut files = HashMap::new();
    for directory in ["archives", "thumbnails"] {
        list_files(root, Path::new(directory), false, &mut files)?;
    }
    reporter.phase("copying", files.len() as u64, files.values().sum());
    let mut copied = 0;
    copy_tree(
        &root.join("archives"),
        &destination.join("archives"),
        &mut copied,
        reporter,
    )?;
    copy_tree(
        &root.join("thumbnails"),
        &destination.join("thumbnails"),
        &mut copied,
        reporter,
    )?;
    reporter.phase("database", 0, 0);

    // 実行中のDBを単純コピーせず、SQLiteが一貫したスナップショットを書き出す。
    fs::create_dir_all(destination.join("database"))
        .map_err(|error| format!("バックアップ先を作成できませんでした: {error}"))?;
    let connection = Connection::open(root.join(DATABASE))
        .map_err(|error| format!("SQLiteデータベースを開けませんでした: {error}"))?;
    let database_target: PathBuf = destination.join(DATABASE);
    connection
        .execute(
            "VACUUM INTO ?1",
            [database_target.to_string_lossy().as_ref()],
        )
        .map_err(|error| format!("DBのバックアップに失敗しました: {error}"))?;
    let archive_count: u64 = connection
        .query_row("SELECT COUNT(*) FROM archives", [], |row| row.get(0))
        .map_err(|error| format!("アーカイブ数を確認できませんでした: {error}"))?;

    // 最後にリポジトリ情報を置き、途中で失敗したバックアップが有効なリポジトリに見えないようにする。
    reporter.check()?;
    reporter.commit("finalizing", 0);
    fs::copy(root.join(MANIFEST), destination.join(MANIFEST))
        .map_err(|error| format!("リポジトリ情報をコピーできませんでした: {error}"))?;

    Ok(BackupSummary {
        destination: destination.to_string_lossy().into_owned(),
        archive_count,
        file_count: copied,
        deleted_count: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::{regenerate_missing_thumbnails, set_package_image, unmanage_archives, verify};
    use crate::repository;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn backup(
        root: &std::path::Path,
        destination: &std::path::Path,
    ) -> Result<super::BackupSummary, String> {
        super::backup(root, destination, &AtomicBool::new(false), &mut |_| {})
    }

    #[test]
    fn cancelling_a_backup_keeps_the_previous_state() {
        let repo = repository_with_archive();
        let target = tempfile::tempdir().unwrap();
        let destination = target.path().join("copy");
        let cancel = AtomicBool::new(false);
        let mut cancel_on_copy = |progress: super::BackupProgress| {
            if progress.phase == "copying" {
                cancel.store(true, Ordering::SeqCst);
            }
        };
        let full = super::backup(repo.path(), &destination, &cancel, &mut cancel_on_copy);
        assert_eq!(full, Err(super::BACKUP_CANCELLED.to_string()));
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 0);

        backup(repo.path(), &destination).expect("backup");
        fs::write(repo.path().join("archives/new.zip"), "new").unwrap();
        cancel.store(false, Ordering::SeqCst);
        let sync = super::backup(repo.path(), &destination, &cancel, &mut cancel_on_copy);
        assert_eq!(sync, Err(super::BACKUP_CANCELLED.to_string()));
        assert!(!destination.join("archives/new.zip").exists());
        assert!(!destination.join(super::SYNC_DATABASE).exists());
        repository::open(&destination).expect("previous backup stays valid");
    }

    #[test]
    fn disk_errors_are_not_reported_as_missing_files() {
        let directory = tempfile::tempdir().expect("directory");
        for code in [libc::EIO, libc::EUCLEAN, libc::EACCES] {
            let error = super::checked_file_with(directory.path(), "archives/test", |_| {
                Err(std::io::Error::from_raw_os_error(code))
            })
            .expect_err("disk error must stop repair");
            assert!(error.contains(&format!("os error {code}")), "{error}");
        }
        assert!(
            !super::checked_file_with(directory.path(), "archives/test", |_| {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            })
            .expect("missing file")
        );
    }
    use image::{ImageEncoder, RgbImage};
    use rusqlite::Connection;
    use std::fs;

    fn repository_with_archive() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temporary directory");
        repository::open(directory.path()).expect("initialize");
        fs::create_dir_all(directory.path().join("archives/ab")).unwrap();
        fs::create_dir_all(directory.path().join("thumbnails/ab")).unwrap();
        fs::write(directory.path().join("archives/ab/book.cbz"), b"data").unwrap();
        fs::write(directory.path().join("thumbnails/ab/x.webp"), b"img").unwrap();
        Connection::open(directory.path().join("database/library.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format,
                    file_size, thumbnail_relative_path, imported_at)
                 VALUES (?1, 'book.cbz', 'archives/ab/book.cbz', 'cbz', 4,
                    'thumbnails/ab/x.webp', '2026-01-01T00:00:00Z')",
                ["ab".repeat(32)],
            )
            .unwrap();
        directory
    }

    #[test]
    fn verifies_clean_and_damaged_repositories() {
        let repo = repository_with_archive();
        assert!(verify(repo.path()).unwrap().warnings.is_empty());

        fs::remove_file(repo.path().join("thumbnails/ab/x.webp")).unwrap();
        fs::remove_file(repo.path().join("archives/ab/book.cbz")).unwrap();
        let warnings = verify(repo.path()).unwrap().warnings;
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("archives/ab/book.cbz"));
        assert!(warnings[1].contains("thumbnails/ab/x.webp"));
    }

    #[test]
    fn reports_orphans_and_deletes_only_selected_unchanged_files() {
        let repo = repository_with_archive();
        let root = repo.path();
        fs::write(root.join("archives/ab/first.zip"), b"first").unwrap();
        fs::write(root.join("archives/ab/second.zip"), b"second").unwrap();

        let warnings = repository::open(root).unwrap().warnings;
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("未登録のアーカイブファイルが2件")));
        let listed = super::list_orphan_archives(root).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].relative_path, "archives/ab/first.zip");
        fs::write(root.join("archives/ab/second.zip"), b"changed").unwrap();
        let result = super::delete_orphan_archives(root, &listed).unwrap();
        assert_eq!(result.deleted, 1);
        assert_eq!(result.failures.len(), 1);
        assert!(!root.join("archives/ab/first.zip").exists());
        assert!(root.join("archives/ab/second.zip").exists());
        assert!(root.join("archives/ab/book.cbz").exists());
    }

    #[test]
    fn moves_selected_orphans_without_overwriting_existing_downloads() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().unwrap();
        let root = repo.path();
        fs::write(root.join("archives/ab/move.zip"), b"move").unwrap();
        fs::write(root.join("archives/ab/collision.zip"), b"original").unwrap();
        fs::write(root.join("archives/ab/keep.zip"), b"keep").unwrap();
        fs::write(downloads.path().join("collision.zip"), b"existing").unwrap();

        let listed = super::list_orphan_archives(root).unwrap();
        let selected: Vec<_> = listed
            .into_iter()
            .filter(|item| !item.relative_path.ends_with("keep.zip"))
            .collect();
        let result = super::move_orphan_archives(root, downloads.path(), &selected).unwrap();
        assert_eq!(result.moved, 1);
        assert_eq!(result.failures.len(), 1);
        assert!(result.failures[0].contains("同名ファイル"));
        assert_eq!(
            fs::read(downloads.path().join("move.zip")).unwrap(),
            b"move"
        );
        assert!(!root.join("archives/ab/move.zip").exists());
        assert_eq!(
            fs::read(downloads.path().join("collision.zip")).unwrap(),
            b"existing"
        );
        assert_eq!(
            fs::read(root.join("archives/ab/collision.zip")).unwrap(),
            b"original"
        );
        assert!(root.join("archives/ab/keep.zip").exists());
        assert_eq!(fs::read_dir(downloads.path()).unwrap().count(), 2);
    }

    #[test]
    fn orphan_move_rejects_stale_registered_or_recovery_files() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().unwrap();
        let root = repo.path();
        fs::write(root.join("archives/ab/stale.zip"), b"stale").unwrap();
        let listed = super::list_orphan_archives(root).unwrap();
        fs::write(root.join("archives/ab/stale.zip"), b"changed").unwrap();
        let result = super::move_orphan_archives(root, downloads.path(), &listed).unwrap();
        assert_eq!(result.moved, 0);
        assert_eq!(result.failures.len(), 1);
        assert!(root.join("archives/ab/stale.zip").exists());

        let listed = super::list_orphan_archives(root).unwrap();
        Connection::open(root.join("database/library.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format, file_size, imported_at)
                 VALUES (?1, 'stale.zip', 'archives/ab/stale.zip', 'zip', 7, '2026')",
                ["cd".repeat(32)],
            )
            .unwrap();
        let result = super::move_orphan_archives(root, downloads.path(), &listed).unwrap();
        assert_eq!(result.moved, 0);
        assert_eq!(result.failures.len(), 1);
        let recovery = root.join("database/.conversion-recovery");
        fs::create_dir_all(&recovery).unwrap();
        fs::write(recovery.join("pending.json"), b"{}").unwrap();
        assert!(super::move_orphan_archives(root, downloads.path(), &listed).is_err());
        assert!(root.join("archives/ab/stale.zip").exists());
        assert_eq!(fs::read_dir(downloads.path()).unwrap().count(), 0);
    }

    #[test]
    fn orphan_move_rejects_downloads_inside_repository() {
        let repo = repository_with_archive();
        fs::write(repo.path().join("archives/ab/keep.zip"), b"keep").unwrap();
        let listed = super::list_orphan_archives(repo.path()).unwrap();
        let result =
            super::move_orphan_archives(repo.path(), &repo.path().join("archives/ab"), &listed);
        assert!(result.is_err());
        assert!(repo.path().join("archives/ab/keep.zip").exists());
    }

    #[test]
    fn protects_newly_registered_and_recovery_files() {
        let repo = repository_with_archive();
        let root = repo.path();
        fs::write(root.join("archives/ab/orphan.zip"), b"orphan").unwrap();
        let listed = super::list_orphan_archives(root).unwrap();

        let recovery = root.join("database/.conversion-recovery");
        fs::create_dir_all(&recovery).unwrap();
        fs::write(recovery.join("pending.json"), b"{}").unwrap();
        fs::create_dir_all(root.join("archives/.staging")).unwrap();
        fs::write(
            root.join("archives/.staging/pending.convert.part"),
            b"pending",
        )
        .unwrap();
        assert!(verify(root)
            .unwrap()
            .warnings
            .iter()
            .any(|warning| warning.contains("変換回復")));
        assert!(root.join("archives/.staging/pending.convert.part").exists());
        assert!(super::delete_orphan_archives(root, &listed).is_err());
        fs::remove_file(recovery.join("pending.json")).unwrap();

        Connection::open(root.join("database/library.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format, file_size, imported_at)
                 VALUES (?1, 'orphan.zip', 'archives/ab/orphan.zip', 'zip', 6, '2026')",
                ["cd".repeat(32)],
            )
            .unwrap();
        let result = super::delete_orphan_archives(root, &listed).unwrap();
        assert_eq!(result.deleted, 0);
        assert_eq!(result.failures.len(), 1);
        assert!(root.join("archives/ab/orphan.zip").exists());
    }

    #[test]
    fn skips_symlinks_and_protects_canonical_db_references() {
        use std::os::unix::fs::symlink;
        let repo = repository_with_archive();
        let root = repo.path();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("outside.zip"), b"outside").unwrap();
        symlink(
            outside.path().join("outside.zip"),
            root.join("archives/ab/outside.zip"),
        )
        .unwrap();
        fs::write(root.join("archives/ab/target.zip"), b"target").unwrap();
        symlink("target.zip", root.join("archives/ab/alias.zip")).unwrap();
        Connection::open(root.join("database/library.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format, file_size, imported_at)
                 VALUES (?1, 'alias.zip', 'archives/ab/alias.zip', 'zip', 6, '2026')",
                ["cd".repeat(32)],
            )
            .unwrap();
        assert!(super::list_orphan_archives(root).unwrap().is_empty());
        assert!(outside.path().join("outside.zip").exists());
        fs::remove_dir_all(root.join("archives/ab")).unwrap();
        symlink(outside.path(), root.join("archives/ab")).unwrap();
        assert!(super::list_orphan_archives(root).is_err());
        assert!(outside.path().join("outside.zip").exists());
    }

    #[test]
    fn staging_cleanup_preserves_recovery_files_and_external_directories() {
        use std::os::unix::fs::symlink;
        let repo = repository_with_archive();
        let root = repo.path();
        let staging = root.join("archives/.staging");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("a.unmanage.part"), b"original").unwrap();
        fs::write(staging.join("a.package.1.backup"), b"backup").unwrap();
        fs::write(staging.join("temporary.part"), b"temporary").unwrap();
        fs::create_dir(staging.join("unknown")).unwrap();
        fs::write(staging.join("unknown/data"), b"keep").unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("external.part"), b"external").unwrap();
        symlink(outside.path(), root.join("thumbnails/.staging")).unwrap();

        let report = verify(root).unwrap();
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("保護")));
        assert!(staging.join("a.unmanage.part").exists());
        assert!(staging.join("a.package.1.backup").exists());
        assert!(!staging.join("temporary.part").exists());
        assert!(staging.join("unknown/data").exists());
        assert!(outside.path().join("external.part").exists());
    }

    #[test]
    fn video_without_package_image_is_valid_and_can_be_assigned_one() {
        let repo = tempfile::tempdir().expect("temporary repository");
        repository::open(repo.path()).expect("initialize repository");
        let id = "cd".repeat(32);
        let relative = format!("archives/{}/video.mp4", &id[..2]);
        fs::create_dir_all(repo.path().join(format!("archives/{}", &id[..2]))).unwrap();
        fs::write(repo.path().join(&relative), b"video").unwrap();
        Connection::open(repo.path().join("database/library.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format,
                    file_size, thumbnail_relative_path, imported_at)
                 VALUES (?1, 'video.mp4', ?2, 'mp4', 5, NULL, '2026-01-01T00:00:00Z')",
                rusqlite::params![id, relative],
            )
            .unwrap();

        assert!(verify(repo.path()).unwrap().warnings.is_empty());
        let missing = regenerate_missing_thumbnails(repo.path()).unwrap();
        assert_eq!(missing.regenerated, 0);
        assert_eq!(missing.failed, 0);

        let image_path = repo.path().join("package.png");
        let image = RgbImage::from_pixel(32, 48, image::Rgb([20, 120, 200]));
        image::codecs::png::PngEncoder::new(fs::File::create(&image_path).unwrap())
            .write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        set_package_image(repo.path(), &id, &image_path).expect("set package image");
        let thumbnail = repo
            .path()
            .join(format!("thumbnails/{}/{}.webp", &id[..2], id));
        let saved = fs::read(&thumbnail).expect("read generated thumbnail");
        assert!(saved.starts_with(b"RIFF"));
        assert!(verify(repo.path()).unwrap().warnings.is_empty());

        let invalid_image = repo.path().join("invalid.txt");
        fs::write(&invalid_image, b"not an image").unwrap();
        assert!(set_package_image(repo.path(), &id, &invalid_image).is_err());
        assert_eq!(fs::read(thumbnail).unwrap(), saved);
    }

    #[test]
    fn moves_archive_and_removes_its_orphaned_metadata() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().expect("downloads directory");
        let id = "ab".repeat(32);
        let other_id = "cd".repeat(32);
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        connection
            .execute(
                "INSERT INTO tags (name, category) VALUES
                    ('shared author', 'author'), ('orphan series', 'series')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO archive_tags (archive_id, tag_id)
                 SELECT ?1, id FROM tags",
                [&id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO archives (archive_id, original_filename, relative_path, format,
                    file_size, imported_at)
                 VALUES (?1, 'other.cbz', 'archives/cd/other.cbz', 'cbz', 1,
                    '2026-01-01T00:00:00Z')",
                [&other_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO archive_tags (archive_id, tag_id)
                 SELECT ?1, id FROM tags WHERE name = 'shared author'",
                [&other_id],
            )
            .unwrap();
        drop(connection);

        let summary =
            unmanage_archives(repo.path(), downloads.path(), std::slice::from_ref(&id)).unwrap();

        assert_eq!(summary.moved, 1);
        assert_eq!(summary.failed, 0);
        assert!(downloads.path().join("book.cbz").exists());
        assert!(!repo.path().join("archives/ab/book.cbz").exists());
        assert!(!repo.path().join("thumbnails/ab/x.webp").exists());
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM archives", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            connection
                .query_row("SELECT name FROM tags", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "shared author"
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM archive_tags", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn moves_archive_after_migrating_legacy_search_index() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().expect("downloads directory");
        let id = "ab".repeat(32);
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        connection
            .execute_batch(
                "INSERT INTO tags (id, name, category) VALUES (7, 'Existing author', 'author');
                 INSERT INTO archive_tags SELECT archive_id, 7 FROM archives;
                 CREATE VIRTUAL TABLE search_index USING fts5(
                     archive_id UNINDEXED, content='archives', content_rowid='rowid',
                     original_filename, tag_name
                 );
                 INSERT INTO search_index (archive_id, original_filename, tag_name)
                 SELECT archive_id, original_filename, 'Existing author' FROM archives;
                 PRAGMA user_version = 10;",
            )
            .unwrap();
        drop(connection);
        repository::open(repo.path()).expect("migrate and open repository");
        let matches = crate::library::list_archives(
            repo.path(),
            &crate::library::ArchiveQuery {
                search: Some("isting auth".to_string()),
                ..Default::default()
            },
        )
        .expect("search migrated tag");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].archive_id, id);

        let summary =
            unmanage_archives(repo.path(), downloads.path(), std::slice::from_ref(&id)).unwrap();
        assert_eq!(
            (summary.moved, summary.failed),
            (1, 0),
            "{:?}",
            summary.failures
        );
        assert_eq!(
            fs::read(downloads.path().join("book.cbz")).unwrap(),
            b"data"
        );
        assert!(!repo.path().join("archives/ab/book.cbz").exists());
        assert!(!repo.path().join("thumbnails/ab/x.webp").exists());
    }

    #[test]
    fn restores_files_when_database_removal_fails() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().expect("downloads directory");
        let id = "ab".repeat(32);
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_archive_delete BEFORE DELETE ON archives
                 BEGIN SELECT RAISE(ABORT, 'delete rejected'); END;",
            )
            .unwrap();
        drop(connection);

        let summary =
            unmanage_archives(repo.path(), downloads.path(), std::slice::from_ref(&id)).unwrap();
        assert_eq!((summary.moved, summary.failed), (0, 1));
        assert!(summary.failures[0].contains("delete rejected"));
        assert_eq!(
            fs::read(repo.path().join("archives/ab/book.cbz")).unwrap(),
            b"data"
        );
        assert_eq!(
            fs::read(repo.path().join("thumbnails/ab/x.webp")).unwrap(),
            b"img"
        );
        assert!(!downloads.path().join("book.cbz").exists());
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM archives WHERE archive_id = ?1",
                    [&id],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn does_not_overwrite_downloads_or_remove_managed_archive_on_name_collision() {
        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().expect("downloads directory");
        fs::write(downloads.path().join("book.cbz"), b"keep").unwrap();
        let id = "ab".repeat(32);

        let summary =
            unmanage_archives(repo.path(), downloads.path(), std::slice::from_ref(&id)).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.failed, 1);
        assert!(summary.failures[0].contains("上書きせず"));
        assert_eq!(
            fs::read(downloads.path().join("book.cbz")).unwrap(),
            b"keep"
        );
        assert!(repo.path().join("archives/ab/book.cbz").exists());
        let connection = Connection::open(repo.path().join("database/library.sqlite3")).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM archives", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_archives_reached_through_a_symlink_outside_the_repository() {
        use std::os::unix::fs::symlink;

        let repo = repository_with_archive();
        let downloads = tempfile::tempdir().expect("downloads directory");
        let outside = tempfile::tempdir().expect("outside directory");
        fs::remove_file(repo.path().join("archives/ab/book.cbz")).unwrap();
        fs::remove_dir(repo.path().join("archives/ab")).unwrap();
        fs::write(outside.path().join("book.cbz"), b"outside").unwrap();
        symlink(outside.path(), repo.path().join("archives/ab")).unwrap();
        let id = "ab".repeat(32);

        let summary =
            unmanage_archives(repo.path(), downloads.path(), std::slice::from_ref(&id)).unwrap();

        assert_eq!(summary.moved, 0);
        assert_eq!(summary.failed, 1);
        assert!(summary.failures[0].contains("リポジトリの外"));
        assert_eq!(
            fs::read(outside.path().join("book.cbz")).unwrap(),
            b"outside"
        );
        assert!(!downloads.path().join("book.cbz").exists());
    }

    #[test]
    fn regenerates_missing_thumbnails_and_picks_a_cover() {
        use image::ImageEncoder;
        use std::io::Write;
        use zip::{write::SimpleFileOptions, ZipWriter};

        let png = |color: u8| {
            let image = image::RgbImage::from_pixel(40, 60, image::Rgb([color, 10, 10]));
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::codecs::png::PngEncoder::new(&mut bytes)
                .write_image(image.as_raw(), 40, 60, image::ExtendedColorType::Rgb8)
                .unwrap();
            bytes.into_inner()
        };
        let repo = repository_with_archive();
        let root = repo.path();
        let mut writer =
            ZipWriter::new(fs::File::create(root.join("archives/ab/book.cbz")).unwrap());
        for (name, color) in [("p1.png", 200_u8), ("p2.png", 50)] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&png(color)).unwrap();
        }
        writer.finish().unwrap();
        let id = "ab".repeat(32);

        fs::remove_file(root.join("thumbnails/ab/x.webp")).unwrap();
        let connection = Connection::open(root.join("database/library.sqlite3")).unwrap();
        connection
            .execute("UPDATE archives SET thumbnail_relative_path = NULL", [])
            .unwrap();
        drop(connection);

        let summary = super::regenerate_missing_thumbnails(root).unwrap();
        assert_eq!((summary.regenerated, summary.failed), (1, 0));
        let thumbnail = root.join(format!("thumbnails/ab/{id}.webp"));
        let automatic = fs::read(&thumbnail).unwrap();
        assert_eq!(
            super::regenerate_missing_thumbnails(root)
                .unwrap()
                .regenerated,
            0
        );

        assert_eq!(
            super::list_cover_candidates(root, &id).unwrap(),
            ["p1.png", "p2.png"]
        );
        super::regenerate_thumbnail(root, &id, Some("p2.png")).unwrap();
        assert_ne!(fs::read(&thumbnail).unwrap(), automatic);
        assert!(verify(root).unwrap().warnings.is_empty());

        assert!(super::regenerate_thumbnail(root, &id, Some("missing.png")).is_err());
        assert!(thumbnail.exists());
        assert!(super::regenerate_thumbnail(root, "zz", None).is_err());
    }

    #[test]
    fn regenerates_missing_pdf_thumbnail_from_the_first_page() {
        let repo = repository_with_archive();
        let root = repo.path();
        let id = "ab".repeat(32);
        fs::write(
            root.join("archives/ab/book.cbz"),
            crate::thumbnails::test_pdf_bytes(&["1 0 0", "0 0 1"]),
        )
        .unwrap();
        let connection = Connection::open(root.join("database/library.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE archives SET format = 'pdf', thumbnail_relative_path = NULL",
                [],
            )
            .unwrap();
        drop(connection);

        let summary = super::regenerate_missing_thumbnails(root).unwrap();
        assert_eq!((summary.regenerated, summary.failed), (1, 0));
        crate::thumbnails::validate_existing_thumbnail(&root.join(format!(
            "thumbnails/{}/{}.webp",
            &id[..2],
            id
        )))
        .unwrap();
    }

    #[test]
    fn backup_is_a_self_contained_repository() {
        let repo = repository_with_archive();
        let target = tempfile::tempdir().unwrap();
        let destination = target.path().join("copy");

        let summary = backup(repo.path(), &destination).expect("backup");
        assert_eq!(summary.archive_count, 1);
        assert_eq!(summary.file_count, 2);

        let restored = repository::open(&destination).expect("open backup");
        assert_eq!(restored.archive_count, 1);
        assert!(verify(&destination).unwrap().warnings.is_empty());
    }

    #[test]
    fn backup_to_an_existing_backup_syncs_only_differences() {
        let repo = repository_with_archive();
        let target = tempfile::tempdir().unwrap();
        let destination = target.path().join("copy");
        backup(repo.path(), &destination).expect("backup");
        fs::create_dir_all(destination.join("archives/zz")).unwrap();
        fs::write(destination.join("archives/zz/old.zip"), "old").unwrap();
        fs::write(destination.join("keep.txt"), "x").unwrap();
        fs::write(repo.path().join("archives/new.zip"), "new").unwrap();

        let plan = super::plan_backup(
            repo.path(),
            &destination,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .expect("plan");
        assert!(plan.incremental);
        assert_eq!((plan.copy_count, plan.delete_count), (1, 1));
        let summary = backup(repo.path(), &destination).expect("sync");
        assert_eq!((summary.file_count, summary.deleted_count), (1, 1));
        assert!(destination.join("archives/new.zip").exists());
        assert!(!destination.join("archives/zz").exists());
        assert!(destination.join("keep.txt").exists());
        repository::open(&destination).expect("open synced backup");
    }

    #[test]
    fn sync_leaves_the_backup_untouched_when_it_is_unsafe() {
        let repo = repository_with_archive();
        let target = tempfile::tempdir().unwrap();
        let destination = target.path().join("copy");
        backup(repo.path(), &destination).expect("backup");
        fs::write(destination.join("archives/extra"), "x").unwrap();

        let other = repository_with_archive();
        Connection::open(other.path().join(super::DATABASE))
            .unwrap()
            .execute("UPDATE archives SET archive_id = ?1", ["f".repeat(64)])
            .unwrap();
        assert!(backup(other.path(), &destination).is_err());

        fs::remove_dir_all(repo.path().join("archives")).unwrap();
        assert!(backup(repo.path(), &destination).is_err());
        assert!(destination.join("archives/extra").exists());
    }

    #[test]
    fn backup_rejects_non_empty_or_nested_destinations() {
        let repo = repository_with_archive();
        let target = tempfile::tempdir().unwrap();
        fs::write(target.path().join("keep.txt"), "x").unwrap();
        assert!(backup(repo.path(), target.path()).is_err());
        assert!(target.path().join("keep.txt").exists());

        let inside = repo.path().join("backup");
        assert!(backup(repo.path(), &inside).is_err());
    }
}
