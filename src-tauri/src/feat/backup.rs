use crate::{
    config::{Config, IClashTemp, IProfiles, IVerge},
    core::backup,
    utils::{
        dirs::{PathBufExec as _, app_home_dir, local_backup_dir, verge_path},
        help,
    },
};
use anyhow::{Result, anyhow};
use chrono::Utc;
use clash_verge_logging::{Type, logging};
use reqwest_dav::list_cmd::ListFile;
use serde::Serialize;
use smartstring::alias::String;
use std::path::{Path, PathBuf};
use tokio::fs;

#[derive(Debug, Serialize)]
pub struct LocalBackupFile {
    pub filename: String,
    pub path: String,
    pub last_modified: String,
    pub content_length: u64,
}

/// Load restored verge.yaml from disk, merge back WebDAV creds, save, and sync memory.
/// Also reload other restored configs so restarts won't overwrite them.
async fn finalize_restored_verge_config(
    webdav_url: Option<String>,
    webdav_username: Option<String>,
    webdav_password: Option<String>,
) -> Result<IVerge> {
    // Do NOT silently fallback to defaults; a broken/missing verge.yaml means restore failed.
    // Propagate the error so the UI/user can react accordingly.
    let mut restored = help::read_yaml::<IVerge>(&verge_path()?).await?;
    restored.webdav_url = webdav_url;
    restored.webdav_username = webdav_username;
    restored.webdav_password = webdav_password;
    restored.save_file().await?;

    let restored_clash = IClashTemp::new().await;
    let restored_profiles = IProfiles::load_index().await?;
    let clash_draft = Config::clash().await;
    clash_draft.edit_draft(|d| {
        *d = restored_clash.clone();
    });
    clash_draft.apply();

    let profiles_draft = Config::profiles().await;
    profiles_draft.edit_draft(|d| {
        *d = restored_profiles.clone();
    });
    profiles_draft.apply();

    let verge_draft = Config::verge().await;
    verge_draft.edit_draft(|d| {
        *d = restored.clone();
    });
    verge_draft.apply();

    Ok(restored)
}

/// Only files emitted by create_backup may enter the app directory. In
/// particular the service owner token must never be imported from a backup.
fn stage_backup(archive: &Path, staging: &Path) -> Result<Vec<PathBuf>> {
    use crate::{constants::files::DNS_CONFIG, utils::dirs};
    use std::{collections::HashSet, io::Read as _};
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
    let mut remaining = 1024_u64 * 1024 * 1024;
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let profiles = staging.join("profiles");
    std::fs::create_dir(&profiles)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name()?.into_owned();
        anyhow::ensure!(
            !entry.is_symlink() && entry.enclosed_name().is_some() && seen.insert(name.to_lowercase()),
            "无效或重复的备份条目"
        );
        if name == "profiles/" && entry.is_dir() {
            continue;
        }
        let path = if let Some(file) = name.strip_prefix("profiles/") {
            dirs::profile_path_in(&profiles, file)?
        } else {
            anyhow::ensure!(
                [dirs::VERGE_CONFIG, dirs::CLASH_CONFIG, dirs::PROFILE_YAML, DNS_CONFIG].contains(&name.as_str()),
                "不支持的备份条目"
            );
            staging.join(&name)
        };
        anyhow::ensure!(entry.is_file() && entry.size() <= remaining, "备份条目类型或大小异常");
        let mut dest = std::fs::File::create_new(path)?;
        let size = std::io::copy(&mut entry.by_ref().take(remaining + 1), &mut dest)?;
        anyhow::ensure!(size == entry.size() && size <= remaining, "备份文件大小异常");
        remaining -= size;
        files.push(PathBuf::from(name));
    }
    for config in [dirs::VERGE_CONFIG, dirs::CLASH_CONFIG, dirs::PROFILE_YAML] {
        let data = std::fs::read(staging.join(config))?;
        serde_yaml_ng::from_slice::<serde_yaml_ng::Mapping>(&data).map_err(|_| anyhow!("备份配置格式无效"))?;
    }
    Ok(files)
}

struct RestoreTransaction {
    previous: tempfile::TempDir,
    published: Vec<(PathBuf, Option<PathBuf>)>,
    committed: bool,
}

impl RestoreTransaction {
    fn publish(root: &Path, staged: &Path, files: &[PathBuf]) -> Result<Self> {
        let mut restore = Self {
            previous: tempfile::tempdir_in(root)?,
            published: Vec::new(),
            committed: false,
        };
        for relative in files {
            let dest = root.join(relative);
            let parent = dest.parent().ok_or_else(|| anyhow!("无效的备份路径"))?;
            anyhow::ensure!(
                parent.symlink_metadata()?.is_dir() && parent.canonicalize()?.starts_with(root.canonicalize()?),
                "无效的恢复目录"
            );
            let old = if dest.try_exists()? {
                anyhow::ensure!(dest.symlink_metadata()?.is_file(), "不允许替换非常规文件");
                let old = restore.previous.path().join(restore.published.len().to_string());
                std::fs::rename(&dest, &old)?;
                Some(old)
            } else {
                None
            };
            restore.published.push((dest.clone(), old));
            std::fs::rename(staged.join(relative), dest)?;
        }
        Ok(restore)
    }
}

impl Drop for RestoreTransaction {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (dest, old) in self.published.iter().rev() {
            if let Some(old) = old {
                if std::fs::rename(old, dest).is_err() {
                    self.previous.disable_cleanup(true);
                    logging!(
                        error,
                        Type::Backup,
                        "恢复原文件失败，已保留回滚目录 {:?}",
                        self.previous.path()
                    );
                }
            } else if dest.is_file() {
                let _ = std::fs::remove_file(dest);
            }
        }
    }
}

async fn restore_archive(
    archive: PathBuf,
    url: Option<String>,
    user: Option<String>,
    password: Option<String>,
) -> Result<()> {
    let home = app_home_dir()?;
    let staging = tempfile::tempdir_in(&home)?;
    let dir = staging.path().to_owned();
    let files = tokio::task::spawn_blocking(move || stage_backup(&archive, &dir)).await??;
    help::read_yaml::<IVerge>(&staging.path().join("verge.yaml")).await?;
    IProfiles::validate_backup(&staging.path().join("profiles.yaml")).await?;
    let restored = {
        let _settings = crate::config::CONFIG_UPDATE_LOCK.lock().await;
        let _profiles = crate::config::PROFILE_WRITE_LOCK.lock().await;
        let mut restore = RestoreTransaction::publish(&home, staging.path(), &files)?;
        let restored = finalize_restored_verge_config(url, user, password).await?;
        restore.committed = true;
        restored
    };
    // patch_verge takes CONFIG_UPDATE_LOCK itself.
    if let Err(err) = super::patch_verge(&restored, true).await {
        logging!(error, Type::Backup, "Failed to apply restored verge config: {err:#?}");
    }
    Ok(())
}

/// Create a backup and upload to WebDAV
pub async fn create_backup_and_upload_webdav() -> Result<()> {
    let (file_name, temp_file_path) = backup::create_backup().await.map_err(|err| {
        logging!(error, Type::Backup, "Failed to create backup: {err:#?}");
        err
    })?;

    if let Err(err) = backup::WebDavClient::global()
        .upload(temp_file_path.clone(), file_name)
        .await
    {
        logging!(error, Type::Backup, "Failed to upload to WebDAV: {err:#?}");
        // 上传失败时重置客户端缓存
        backup::WebDavClient::global().reset();
        return Err(err);
    }

    if let Err(err) = temp_file_path.remove_if_exists().await {
        logging!(warn, Type::Backup, "Failed to remove temp file: {err:#?}");
    }

    Ok(())
}

/// List WebDAV backups
pub async fn list_wevdav_backup() -> Result<Vec<ListFile>> {
    backup::WebDavClient::global().list().await.map_err(|err| {
        logging!(error, Type::Backup, "Failed to list WebDAV backup files: {err:#?}");
        err
    })
}

/// Delete WebDAV backup
pub async fn delete_webdav_backup(filename: String) -> Result<()> {
    backup::WebDavClient::global().delete(filename).await.map_err(|err| {
        logging!(error, Type::Backup, "Failed to delete WebDAV backup file: {err:#?}");
        err
    })
}

/// Restore WebDAV backup
pub async fn restore_webdav_backup(filename: String) -> Result<()> {
    let verge = Config::verge().await;
    let verge_data = verge.latest_arc();
    let webdav_url = verge_data.webdav_url.clone();
    let webdav_username = verge_data.webdav_username.clone();
    let webdav_password = verge_data.webdav_password.clone();

    let download_dir = tempfile::tempdir()?;
    let backup_storage_path = download_dir.path().join("backup.zip");
    backup::WebDavClient::global()
        .download(filename, backup_storage_path.clone())
        .await
        .map_err(|err| {
            logging!(error, Type::Backup, "Failed to download WebDAV backup file: {err:#?}");
            err
        })?;

    restore_archive(backup_storage_path, webdav_url, webdav_username, webdav_password).await
}

/// Create a backup and save to local storage
pub async fn create_local_backup() -> Result<()> {
    create_local_backup_with_namer(|name| name.to_string().into())
        .await
        .map(|_| ())
}

pub async fn create_local_backup_with_namer<F>(namer: F) -> Result<String>
where
    F: FnOnce(&str) -> String,
{
    let (file_name, temp_file_path) = backup::create_backup().await.map_err(|err| {
        logging!(error, Type::Backup, "Failed to create local backup: {err:#?}");
        err
    })?;

    let backup_dir = local_backup_dir()?;
    let final_name = namer(file_name.as_str());
    let target_path = backup_dir.join(final_name.as_str());

    if let Err(err) = move_file(temp_file_path.clone(), target_path.clone()).await {
        logging!(error, Type::Backup, "Failed to move local backup file: {err:#?}");
        // 清理临时文件
        if let Err(clean_err) = temp_file_path.remove_if_exists().await {
            logging!(
                warn,
                Type::Backup,
                "Failed to remove temp backup file after move error: {clean_err:#?}"
            );
        }
        return Err(err);
    }

    Ok(final_name)
}

/// Import an existing backup file into the local backup directory
pub async fn import_local_backup(source: String) -> Result<String> {
    let source_path = PathBuf::from(source.as_str());
    if !source_path.exists() {
        return Err(anyhow!("Backup file not found: {source}"));
    }
    if !source_path.is_file() {
        return Err(anyhow!("Backup path is not a file: {source}"));
    }

    let ext = source_path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "zip" {
        return Err(anyhow!("Only .zip backup files are supported"));
    }

    let file_name = source_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("Invalid backup file name"))?;

    let backup_dir = local_backup_dir()?;
    let target_path = backup_dir.join(file_name);

    if target_path == source_path {
        // Already located in the backup directory
        return Ok(file_name.to_string().into());
    }

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    if target_path.exists() {
        return Err(anyhow!("Backup file already exists: {file_name}"));
    }

    fs::copy(&source_path, &target_path)
        .await
        .map_err(|err| anyhow!("Failed to import backup file: {err:#?}"))?;

    Ok(file_name.to_string().into())
}

async fn move_file(from: PathBuf, to: PathBuf) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).await?;
    }

    match fs::rename(&from, &to).await {
        Ok(_) => Ok(()),
        Err(rename_err) => {
            // Attempt copy + remove as fallback, covering cross-device moves
            logging!(
                warn,
                Type::Backup,
                "Failed to rename backup file directly, fallback to copy/remove: {rename_err:#?}"
            );
            fs::copy(&from, &to)
                .await
                .map_err(|err| anyhow!("Failed to copy backup file: {err:#?}"))?;
            fs::remove_file(&from)
                .await
                .map_err(|err| anyhow!("Failed to remove temp backup file: {err:#?}"))?;
            Ok(())
        }
    }
}

/// List local backups
pub async fn list_local_backup() -> Result<Vec<LocalBackupFile>> {
    let backup_dir = local_backup_dir()?;
    if !backup_dir.exists() {
        return Ok(vec![]);
    }

    let mut backups = Vec::new();
    let mut dir = fs::read_dir(&backup_dir).await?;
    while let Some(entry) = dir.next_entry().await? {
        let path = entry.path();
        let metadata = entry.metadata().await?;
        if !metadata.is_file() {
            continue;
        }

        let file_name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name,
            None => continue,
        };
        let last_modified = metadata
            .modified()
            .map(|time| chrono::DateTime::<Utc>::from(time).to_rfc3339())
            .unwrap_or_default();
        backups.push(LocalBackupFile {
            filename: file_name.into(),
            path: path.to_string_lossy().into(),
            last_modified: last_modified.into(),
            content_length: metadata.len(),
        });
    }

    backups.sort_by(|a, b| b.filename.cmp(&a.filename));
    Ok(backups)
}

/// Delete local backup
pub async fn delete_local_backup(filename: String) -> Result<()> {
    let backup_dir = local_backup_dir()?;
    let target_path = crate::utils::dirs::profile_path_in(&backup_dir, &filename)?;
    if !target_path.exists() {
        logging!(warn, Type::Backup, "Local backup file not found: {}", filename);
        return Ok(());
    }
    target_path.remove_if_exists().await?;
    Ok(())
}

/// Restore local backup
pub async fn restore_local_backup(filename: String) -> Result<()> {
    let backup_dir = local_backup_dir()?;
    let target_path = crate::utils::dirs::profile_path_in(&backup_dir, &filename)?;
    if !target_path.exists() {
        return Err(anyhow!("Backup file not found: {}", filename));
    }

    let (webdav_url, webdav_username, webdav_password) = {
        let verge = Config::verge().await;
        let verge = verge.latest_arc();
        (
            verge.webdav_url.clone(),
            verge.webdav_username.clone(),
            verge.webdav_password.clone(),
        )
    };

    restore_archive(target_path, webdav_url, webdav_username, webdav_password).await
}

/// Export local backup file to user selected destination
pub async fn export_local_backup(filename: String, destination: String) -> Result<()> {
    let backup_dir = local_backup_dir()?;
    let source_path = crate::utils::dirs::profile_path_in(&backup_dir, &filename)?;
    if !source_path.exists() {
        return Err(anyhow!("Backup file not found: {}", filename));
    }

    let dest_path = PathBuf::from(destination.as_str());
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    fs::copy(&source_path, &dest_path)
        .await
        .map(|_| ())
        .map_err(|err| anyhow!("Failed to export backup file: {err:#?}"))?;
    Ok(())
}

#[cfg(test)]
mod restore_tests {
    use super::*;
    use std::{fs, io::Write as _};

    fn archive(path: &Path, extra: &str) -> Result<()> {
        let mut zip = zip::ZipWriter::new(fs::File::create(path)?);
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.add_directory("profiles/", opts)?;
        for (name, value) in [
            ("config.yaml", "mode: rule"),
            ("verge.yaml", "{}"),
            ("profiles.yaml", "items: []"),
            (extra, "example"),
        ] {
            zip.start_file(name, opts)?;
            zip.write_all(value.as_bytes())?;
        }
        zip.finish()?;
        Ok(())
    }

    #[test]
    fn stored_backup_restores_and_rolls_back_on_late_failure() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path();
        let staged = tempfile::tempdir_in(root)?;
        fs::create_dir(root.join("profiles"))?;
        let original = root.join("config.yaml");
        fs::write(&original, "old")?;
        let source = root.join("backup.zip");
        archive(&source, "profiles/Script.js")?;
        let files = stage_backup(&source, staged.path())?;
        {
            let _transaction = RestoreTransaction::publish(root, staged.path(), &files)?;
            assert_eq!(fs::read_to_string(&original)?, "mode: rule");
            assert!(root.join("profiles/Script.js").is_file());
        }
        assert_eq!(fs::read_to_string(&original)?, "old");
        assert!(!root.join("profiles/Script.js").exists());
        let staged = tempfile::tempdir_in(root)?;
        let files = stage_backup(&source, staged.path())?;
        let mut transaction = RestoreTransaction::publish(root, staged.path(), &files)?;
        transaction.committed = true;
        drop(transaction);
        assert_eq!(fs::read_to_string(original)?, "mode: rule");
        Ok(())
    }

    #[test]
    fn unexpected_backup_entries_never_publish() -> Result<()> {
        for name in [
            "../outside",
            "profiles/../verge.yaml",
            ".clash-verge-service-owner-token",
            "profiles/evil:stream",
        ] {
            let home = tempfile::tempdir()?;
            let staged = tempfile::tempdir_in(home.path())?;
            let archive_path = home.path().join("backup.zip");
            archive(&archive_path, name)?;
            assert!(stage_backup(&archive_path, staged.path()).is_err());
            assert!(!home.path().join("outside").exists());
        }
        Ok(())
    }
}
