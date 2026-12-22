use super::{PrfOption, prfitem::PrfItem};
use crate::config::{CONFIG_UPDATE_LOCK, Config, with_encryption};
use crate::utils::{dirs, help};
use anyhow::{Context as _, Result, bail};
use clash_verge_logging::{Type, logging};
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Mapping;
use sha2::{Digest as _, Sha256};
use smartstring::alias::String;
use std::{collections::HashSet, path::Path};
use tokio::fs;

/// Define the `profiles.yaml` schema
#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct IProfiles {
    /// same as PrfConfig.current
    pub current: Option<String>,

    /// profile list
    pub items: Option<Vec<PrfItem>>,
}

pub struct IProfilePreview<'a> {
    pub uid: &'a String,
    pub name: &'a String,
    pub is_current: bool,
}

// Take CONFIG_UPDATE_LOCK first when a mutation also changes the active runtime.
pub(crate) static PROFILE_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexRevision {
    Unreadable,
    Missing,
    Loaded([u8; 32]),
}
static REVISION: parking_lot::Mutex<IndexRevision> = parking_lot::Mutex::new(IndexRevision::Unreadable);

pub(crate) fn index_writable() -> bool {
    *REVISION.lock() != IndexRevision::Unreadable
}

fn revision(path: &Path) -> Result<IndexRevision> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(IndexRevision::Loaded(Sha256::digest(bytes).into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(IndexRevision::Missing),
        Err(e) => Err(e.into()),
    }
}

fn check_revision(path: &Path, expected: IndexRevision) -> Result<()> {
    anyhow::ensure!(
        expected != IndexRevision::Unreadable && revision(path)? == expected,
        "订阅索引不可读或已被其他程序更改，请先恢复或重新加载订阅"
    );
    Ok(())
}

fn ensure_writable() -> Result<()> {
    check_revision(&dirs::profiles_path()?, *REVISION.lock())
}

fn replace_snapshot(path: &Path, expected: IndexRevision, bytes: &[u8]) -> Result<IndexRevision> {
    use std::io::Write as _;
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("缺少索引目录")?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    check_revision(path, expected)?;
    tmp.persist(path)?;
    Ok(IndexRevision::Loaded(Sha256::digest(bytes).into()))
}

fn extensions(item: &PrfItem) -> impl Iterator<Item = &String> {
    item.option
        .iter()
        .flat_map(|o| [&o.merge, &o.script, &o.rules, &o.proxies, &o.groups])
        .flatten()
}

macro_rules! patch {
    ($lv: expr, $rv: expr, $key: tt) => {
        if ($rv.$key).is_some() {
            $lv.$key = $rv.$key.to_owned();
        }
    };
}

impl IProfiles {
    async fn read_index(path: &Path) -> Result<(Self, IndexRevision)> {
        let data = match fs::read(path).await {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Self::default(), IndexRevision::Missing)),
            Err(e) => return Err(e.into()),
        };
        let mut profiles = with_encryption(|| async { serde_yaml_ng::from_slice::<Self>(&data) })
            .await
            .map_err(|_| anyhow::anyhow!("订阅索引格式无效"))?;
        if profiles.current.is_none() && profiles.items.is_none() {
            let mapping = serde_yaml_ng::from_slice::<Mapping>(&data)?;
            anyhow::ensure!(
                mapping.contains_key("items") || mapping.contains_key("current"),
                "无法识别的订阅索引"
            );
        }
        let mut ids = HashSet::new();
        for item in profiles.items.get_or_insert_with(Vec::new) {
            let uid = item.uid.get_or_insert_with(|| help::get_uid("d").into());
            anyhow::ensure!(ids.insert(uid.clone()), "订阅索引包含重复标识");
        }
        anyhow::ensure!(
            profiles.current.as_ref().is_none_or(|uid| ids.contains(uid)),
            "当前订阅未在索引中找到"
        );
        Ok((profiles, IndexRevision::Loaded(Sha256::digest(&data).into())))
    }

    pub(crate) async fn validate_backup(path: &Path) -> Result<()> {
        let (profiles, revision) = Self::read_index(path).await?;
        anyhow::ensure!(matches!(revision, IndexRevision::Loaded(_)), "备份中缺少订阅索引");
        for item in profiles.items.iter().flatten() {
            if let Some(file) = &item.file {
                let root = path.parent().context("缺少备份目录")?.join("profiles");
                anyhow::ensure!(dirs::profile_path_in(&root, file)?.is_file(), "备份中缺少订阅文件");
            }
        }
        Ok(())
    }

    pub async fn load_index() -> Result<Self> {
        let (profiles, rev) = Self::read_index(&dirs::profiles_path()?).await?;
        *REVISION.lock() = rev;
        Ok(profiles)
    }

    pub async fn new() -> Self {
        Self::load_index().await.unwrap_or_else(|_| {
            *REVISION.lock() = IndexRevision::Unreadable;
            logging!(error, Type::Config, "无法读取订阅索引，已禁止覆盖");
            Self::default()
        })
    }

    // Callers hold PROFILE_WRITE_LOCK across the entire read/modify/save operation.
    pub async fn save_file(&self) -> Result<()> {
        let yaml = with_encryption(|| async { serde_yaml_ng::to_string(self) }).await?;
        let bytes = format!("# Profiles Config for DinoVPN\n\n{yaml}");
        let mut rev = REVISION.lock();
        *rev = replace_snapshot(&dirs::profiles_path()?, *rev, bytes.as_bytes())?;
        Ok(())
    }

    /// 只修改current，valid和chain
    pub fn patch_config(&mut self, patch: &Self) {
        if self.items.is_none() {
            self.items = Some(vec![]);
        }

        if let Some(current) = &patch.current
            && let Some(items) = self.items.as_ref()
        {
            let some_uid = Some(current);
            if items.iter().any(|e| e.uid.as_ref() == some_uid) {
                self.current = some_uid.cloned();
            }
        }
    }

    pub const fn get_current(&self) -> Option<&String> {
        self.current.as_ref()
    }

    /// get items ref
    pub const fn get_items(&self) -> Option<&Vec<PrfItem>> {
        self.items.as_ref()
    }

    /// find the item by the uid
    pub fn get_item(&self, uid: impl AsRef<str>) -> Result<&PrfItem> {
        let uid_str = uid.as_ref();

        if let Some(items) = self.items.as_ref() {
            for each in items.iter() {
                if let Some(uid_val) = &each.uid
                    && uid_val.as_str() == uid_str
                {
                    return Ok(each);
                }
            }
        }

        bail!("failed to get the profile item \"uid:{}\"", uid_str);
    }

    /// append new item
    /// if the file_data is some
    /// then should save the data to file
    pub async fn append_item(&mut self, item: &mut PrfItem) -> Result<()> {
        let uid = &item.uid;
        if uid.is_none() {
            bail!("the uid should not be null");
        }

        anyhow::ensure!(!self.items.iter().flatten().any(|i| i.uid == *uid), "订阅标识已存在");
        // save the file data
        // move the field value after save
        if let Some(file_data) = item.file_data.take() {
            if item.file.is_none() {
                bail!("the file should not be null");
            }

            let file = item
                .file
                .clone()
                .ok_or_else(|| anyhow::anyhow!("file field is required when file_data is provided"))?;
            let path = dirs::profile_path(&file)?;

            // Restore the index entry for an existing global script without resetting its content.
            if !matches!(uid.as_deref(), Some("Merge" | "Script")) || !path.try_exists()? {
                use tokio::io::AsyncWriteExt as _;
                let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&path).await?;
                output.write_all(file_data.as_bytes()).await?;
            }
        }

        if self.current.is_none() && (item.itype == Some("remote".into()) || item.itype == Some("local".into())) {
            self.current = uid.to_owned();
        }

        if self.items.is_none() {
            self.items = Some(vec![]);
        }

        if let Some(items) = self.items.as_mut() {
            items.push(item.to_owned());
        }

        Ok(())
    }

    /// reorder items
    pub async fn reorder(&mut self, active_id: &String, over_id: &String) -> Result<()> {
        let mut items = self.items.take().unwrap_or_default();
        let mut old_index = None;
        let mut new_index = None;

        for (i, _) in items.iter().enumerate() {
            if items[i].uid.as_ref() == Some(active_id) {
                old_index = Some(i);
            }
            if items[i].uid.as_ref() == Some(over_id) {
                new_index = Some(i);
            }
        }

        let (old_idx, new_idx) = match (old_index, new_index) {
            (Some(old), Some(new)) => (old, new),
            _ => return Ok(()),
        };
        let item = items.remove(old_idx);
        items.insert(new_idx, item);
        self.items = Some(items);
        self.save_file().await
    }

    /// update the item value
    pub async fn patch_item(&mut self, uid: &String, item: &PrfItem) -> Result<()> {
        let mut items = self.items.take().unwrap_or_default();

        for each in items.iter_mut() {
            if each.uid.as_ref() == Some(uid) {
                patch!(each, item, itype);
                patch!(each, item, name);
                patch!(each, item, desc);
                patch!(each, item, file);
                patch!(each, item, url);
                patch!(each, item, selected);
                patch!(each, item, extra);
                patch!(each, item, updated);
                patch!(each, item, option);

                self.items = Some(items);
                return self.save_file().await;
            }
        }

        self.items = Some(items);
        bail!("failed to find the profile item \"uid:{uid}\"")
    }

    /// be used to update the remote item
    /// only patch `updated` `extra` `file_data`
    async fn validate_current_at(&self, root: &Path) -> Result<()> {
        if let Some(current) = &self.current {
            let item = self.get_item(current)?;
            anyhow::ensure!(
                matches!(item.itype.as_deref(), Some("local" | "remote")),
                "无法切换到扩展文件"
            );
            let path = dirs::profile_path_in(root, item.file.as_deref().context("缺少订阅文件名")?)?;
            let data = fs::read(path).await.context("无法读取候选订阅，已保留原文件")?;
            serde_yaml_ng::from_slice::<Mapping>(&data)
                .map_err(|_| anyhow::anyhow!("候选订阅格式错误，已保留原文件"))?;
        }
        Ok(())
    }

    // Plan only. Never touch the disk until both the runtime and index commit.
    fn plan_delete(&mut self, uid: &String) -> Result<(bool, Vec<String>)> {
        let target = self.get_item(uid)?;
        anyhow::ensure!(
            matches!(target.itype.as_deref(), Some("remote" | "local")),
            "不能直接删除扩展或全局配置"
        );
        let linked: HashSet<_> = extensions(target).cloned().collect();
        let items = self.items.as_mut().context("缺少订阅列表")?;
        let referenced: HashSet<_> = items
            .iter()
            .filter(|i| i.uid.as_ref() != Some(uid))
            .flat_map(extensions)
            .cloned()
            .collect();
        anyhow::ensure!(!referenced.contains(uid), "订阅仍被引用");
        let mut files = Vec::new();
        items.retain(|item| {
            let Some(id) = &item.uid else { return true };
            let owned_extension = matches!(
                item.itype.as_deref(),
                Some("script" | "merge" | "rules" | "groups" | "proxies")
            ) && !matches!(id.as_str(), "Script" | "Merge")
                && linked.contains(id)
                && !referenced.contains(id);
            if id != uid && !owned_extension {
                return true;
            }
            if let Some(name) = &item.file {
                files.push(name.clone());
            }
            false
        });
        files.retain(|file| {
            !["Merge.yaml", "Script.js"]
                .iter()
                .any(|protected| file.eq_ignore_ascii_case(protected))
                && !items
                    .iter()
                    .filter_map(|i| i.file.as_ref())
                    .any(|other| other.to_lowercase() == file.to_lowercase())
        });
        let active = self.current.as_ref() == Some(uid);
        if active {
            self.current = items
                .iter()
                .find(|i| matches!(i.itype.as_deref(), Some("remote" | "local")))
                .and_then(|i| i.uid.clone());
        }
        Ok((active, files))
    }

    /// 获取current指向的订阅内容
    pub async fn current_mapping(&self) -> Result<Mapping> {
        match (self.current.as_ref(), self.items.as_ref()) {
            (Some(current), Some(items)) => {
                if let Some(item) = items.iter().find(|e| e.uid.as_ref() == Some(current)) {
                    let file_path = match item.file.as_ref() {
                        Some(file) => dirs::profile_path(&file)?,
                        None => bail!("failed to get the file field"),
                    };
                    return help::read_mapping(&file_path).await;
                }
                bail!("failed to find the current profile \"uid:{current}\"");
            }
            _ => Ok(Mapping::new()),
        }
    }

    /// 判断profile是否是current指向的
    pub fn is_current_profile_index(&self, index: &String) -> bool {
        self.current.as_ref() == Some(index)
    }

    /// 获取所有的profiles(uid，名称, 是否为 current)
    pub fn profiles_preview(&self) -> Option<Vec<IProfilePreview<'_>>> {
        self.items.as_ref().map(|items| {
            items
                .iter()
                .filter_map(|e| {
                    if let (Some(uid), Some(name)) = (e.uid.as_ref(), e.name.as_ref()) {
                        let is_current = self.is_current_profile_index(uid);
                        let preview = IProfilePreview { uid, name, is_current };
                        Some(preview)
                    } else {
                        None
                    }
                })
                .collect()
        })
    }

    /// 通过 uid 获取名称
    pub fn get_name_by_uid(&self, uid: &String) -> Option<&String> {
        if let Some(items) = &self.items {
            for item in items {
                if item.uid.as_ref() == Some(uid) {
                    return item.name.as_ref();
                }
            }
        }
        None
    }
}

pub async fn profiles_append_item_with_filedata_safe(item: &PrfItem, file_data: Option<String>) -> Result<()> {
    let item = &mut PrfItem::from(item, file_data).await?;
    profiles_append_item_safe(item).await
}

pub async fn profiles_append_item_safe(item: &mut PrfItem) -> Result<()> {
    let remote = item.itype.as_deref() == Some("remote");
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    Config::profiles()
        .await
        .with_data_modify(|mut profiles| async move {
            profiles.append_item(item).await?;
            profiles.save_file().await?;
            Ok((profiles, ()))
        })
        .await?;
    drop(_guard);
    if remote {
        crate::core::Timer::global().refresh().await?;
    }
    Ok(())
}

pub async fn profiles_patch_item_safe(index: &String, item: &PrfItem) -> Result<()> {
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    Config::profiles()
        .await
        .with_data_modify(|mut profiles| async move {
            profiles.patch_item(index, item).await?;
            Ok((profiles, ()))
        })
        .await
}

async fn commit_profiles(next: IProfiles, reload: bool) -> Result<()> {
    commit_with_download(next, reload, None).await
}

struct PendingFile {
    path: std::path::PathBuf,
    previous: Option<Vec<u8>>,
    installed: IndexRevision,
}

impl PendingFile {
    fn install(path: std::path::PathBuf, expected: IndexRevision, data: &[u8]) -> Result<Self> {
        let previous = match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let installed = replace_snapshot(&path, expected, data)?;
        Ok(Self {
            path,
            previous,
            installed,
        })
    }

    fn restore(pending: Option<Self>) -> Result<()> {
        let Some(file) = pending else { return Ok(()) };
        if let Some(bytes) = file.previous {
            replace_snapshot(&file.path, file.installed, &bytes).context("无法恢复原订阅文件")?;
        } else {
            check_revision(&file.path, file.installed)?;
            std::fs::remove_file(file.path)?;
        }
        Ok(())
    }
}

async fn commit_with_download(next: IProfiles, reload: bool, download: Option<PendingFile>) -> Result<()> {
    use crate::core::{CoreManager, manager::ConfigUpdate};
    if reload {
        // Startup tolerates missing profiles. An explicit switch or deletion must not.
        let candidate = async { next.validate_current_at(&dirs::app_profiles_dir()?).await }.await;
        if let Err(err) = candidate {
            PendingFile::restore(download)?;
            return Err(err);
        }
    }
    let profiles = Config::profiles().await;
    profiles.edit_draft(|d| *d = next);
    let manager = CoreManager::global();
    if reload && let Err(e) = manager.update_settings(ConfigUpdate::default()).await {
        profiles.discard();
        Config::runtime().await.discard();
        PendingFile::restore(download)?;
        // A failed service reload may have already stopped the previous core.
        if matches!(
            *manager.get_running_mode(),
            crate::core::manager::RunningMode::NotRunning
        ) && !crate::core::handle::Handle::global().is_exiting()
        {
            manager
                .update_settings(ConfigUpdate {
                    restart: true,
                    ..Default::default()
                })
                .await
                .context("切换失败，原订阅文件已保留，但内核未能恢复")?;
        }
        return Err(e);
    }
    if let Err(e) = profiles.latest_arc().save_file().await {
        profiles.discard();
        PendingFile::restore(download)?;
        if reload && manager.update_settings(ConfigUpdate::default()).await.is_err() {
            bail!("保存订阅索引和恢复运行配置失败，原文件已保留，请重启应用");
        }
        return Err(e);
    }
    profiles.apply();
    Ok(())
}

pub async fn switch_profiles(patch: &IProfiles) -> Result<()> {
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    let mut next = (*Config::profiles().await.data_arc()).clone();
    if let Some(uid) = &patch.current {
        next.get_item(uid)?;
    }
    next.patch_config(patch);
    commit_profiles(next, true).await
}

pub async fn profiles_delete_item_safe(index: &String) -> Result<bool> {
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    let mut next = (*Config::profiles().await.data_arc()).clone();
    let (active, files) = next.plan_delete(index)?;
    commit_profiles(next, active).await?;
    for file in files {
        // If another process changed the index, retain leftovers for manual recovery.
        if ensure_writable().is_err() {
            break;
        }
        if let Ok(path) = dirs::profile_path(&file)
            && let Err(e) = fs::remove_file(path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            logging!(warn, Type::Config, "已保留无法移除的订阅文件");
        }
    }
    Ok(active)
}

pub async fn profiles_reorder_safe(active_id: &String, over_id: &String) -> Result<()> {
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    Config::profiles()
        .await
        .with_data_modify(|mut profiles| async move {
            profiles.reorder(active_id, over_id).await?;
            Ok((profiles, ()))
        })
        .await
}

pub async fn profiles_save_file_safe() -> Result<()> {
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    Config::profiles().await.data_arc().save_file().await
}

/// A timer request can finish after a manual edit, deletion or a newer fetch.
pub struct ProfileDownload {
    file: String,
    revision: IndexRevision,
    url: String,
    option: Option<PrfOption>,
}

impl ProfileDownload {
    pub fn begin(item: &PrfItem, url: &String) -> Result<Self> {
        let file = item.file.clone().context("订阅缺少文件名")?;
        let path = dirs::profile_path(&file)?;
        Ok(Self {
            file,
            revision: revision(&path)?,
            url: url.clone(),
            option: item.option.clone(),
        })
    }

    pub async fn commit(&self, index: &String, mut item: PrfItem, refresh: bool) -> Result<bool> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        let _guard = PROFILE_WRITE_LOCK.lock().await;
        ensure_writable()?;
        let mut next = (*Config::profiles().await.data_arc()).clone();
        let active = next.is_current_profile_index(index) && refresh;
        let current = next
            .items
            .iter_mut()
            .flatten()
            .find(|p| p.uid.as_ref() == Some(index))
            .context("待更新订阅已被删除")?;
        anyhow::ensure!(
            current.url.as_ref() == Some(&self.url)
                && current.file.as_ref() == Some(&self.file)
                && current.option == self.option,
            "订阅已修改，已丢弃过期的下载结果"
        );
        current.extra = item.extra;
        current.updated = item.updated;
        current.home = item.home.take();
        current.option = PrfOption::merge(current.option.as_ref(), item.option.as_ref());
        let data = item.file_data.take().context("订阅下载内容为空")?;
        let pending = PendingFile::install(dirs::profile_path(&self.file)?, self.revision, data.as_bytes())?;
        commit_with_download(next, active, Some(pending)).await?;
        Ok(active)
    }
}

pub async fn record_global_choice(proxy: &str) -> Result<()> {
    let _guard = PROFILE_WRITE_LOCK.lock().await;
    ensure_writable()?;
    Config::profiles()
        .await
        .with_data_modify(|mut profiles| async move {
            if let Some(uid) = &profiles.current
                && let Some(item) = profiles
                    .items
                    .iter_mut()
                    .flatten()
                    .find(|i| i.uid.as_ref() == Some(uid))
            {
                let entries = item.selected.get_or_insert_with(Vec::new);
                entries.retain(|entry| entry.name.as_deref() != Some("GLOBAL"));
                entries.push(super::PrfSelected {
                    name: Some("GLOBAL".into()),
                    now: Some(proxy.into()),
                });
                profiles.save_file().await?;
            }
            Ok((profiles, ()))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_download_commit_restores_previous_file_and_respects_concurrent_edits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("test.yaml");
        let rollback = PendingFile::install(path.clone(), IndexRevision::Missing, b"new")?;
        PendingFile::restore(Some(rollback))?;
        assert!(!path.exists());
        std::fs::write(&path, b"original")?;
        let rollback = PendingFile::install(path.clone(), revision(&path)?, b"new")?;
        PendingFile::restore(Some(rollback))?;
        assert_eq!(std::fs::read(&path)?, b"original");
        let rollback = PendingFile::install(path.clone(), revision(&path)?, b"new")?;
        std::fs::write(&path, b"manual")?;
        assert!(PendingFile::restore(Some(rollback)).is_err());
        assert_eq!(std::fs::read(&path)?, b"manual");
        Ok(())
    }

    fn item(id: &str, kind: &str, file: &str) -> PrfItem {
        PrfItem {
            uid: Some(id.into()),
            itype: Some(kind.into()),
            file: Some(file.into()),
            ..Default::default()
        }
    }

    #[test]
    fn deletion_preserves_shared_and_global_files_and_picks_next_profile() -> Result<()> {
        let mut a = item("a", "remote", "a.yaml");
        a.option = Some(PrfOption {
            script: Some("shared".into()),
            merge: Some("Merge".into()),
            rules: Some("rules".into()),
            groups: Some("b".into()),
            ..Default::default()
        });
        let mut b = item("b", "local", "b.yaml");
        b.option = Some(PrfOption {
            script: Some("shared".into()),
            ..Default::default()
        });
        let mut config = IProfiles {
            current: Some("a".into()),
            items: Some(vec![
                a,
                b,
                item("shared", "script", "s.js"),
                item("Merge", "merge", "Merge.yaml"),
                item("rules", "rules", "rules.yaml"),
                item("alias", "rules", "RULES.yaml"),
            ]),
        };
        let (active, files) = config.plan_delete(&"a".into())?;
        assert!(active);
        assert_eq!(config.current.as_deref(), Some("b"));
        assert!(config.get_item("shared").is_ok());
        assert!(config.get_item("Merge").is_ok());
        assert!(config.get_item("rules").is_err());
        assert_eq!(files, vec![String::from("a.yaml")]);
        assert!(config.plan_delete(&"Merge".into()).is_err());
        assert!(config.plan_delete(&"gone".into()).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_or_changed_index_cannot_erase_existing_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("profiles.yaml");
        let profile = root.path().join("a.yaml");
        fs::write(&profile, "original").await?;
        fs::write(&path, "items: [invalid").await?;
        assert!(IProfiles::read_index(&path).await.is_err());
        assert!(replace_snapshot(&path, IndexRevision::Unreadable, b"new").is_err());
        assert_eq!(fs::read_to_string(&path).await?, "items: [invalid");
        fs::write(&path, "current: a\nitems:\n  - {uid: a, type: remote, file: a.yaml}").await?;
        let (mut next, rev) = IProfiles::read_index(&path).await?;
        let (_, files) = next.plan_delete(&"a".into())?;
        assert_eq!(files.len(), 1);
        assert!(next.current.is_none());
        fs::write(&path, "items: []").await?;
        assert!(replace_snapshot(&path, rev, b"stale").is_err());
        assert_eq!(fs::read_to_string(&path).await?, "items: []");
        assert_eq!(fs::read_to_string(profile).await?, "original");
        Ok(())
    }

    #[tokio::test]
    async fn invalid_replacement_does_not_delete_active_profile() -> Result<()> {
        let root = tempfile::tempdir()?;
        let active = root.path().join("a.yaml");
        fs::write(&active, "proxies: []").await?;
        let original = IProfiles {
            current: Some("a".into()),
            items: Some(vec![item("a", "local", "a.yaml"), item("b", "remote", "b.yaml")]),
        };
        let mut next = original.clone();
        let (reload, _) = next.plan_delete(&"a".into())?;
        assert!(reload);
        assert!(next.validate_current_at(root.path()).await.is_err());
        fs::write(root.path().join("b.yaml"), "broken: [").await?;
        assert!(next.validate_current_at(root.path()).await.is_err());
        assert_eq!(original.current.as_deref(), Some("a"));
        assert_eq!(fs::read_to_string(&active).await?, "proxies: []");
        Ok(())
    }

    #[test]
    fn index_publishes_complete_snapshots() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("profiles.yaml");
        let revision = replace_snapshot(&path, IndexRevision::Missing, b"items: []")?;
        replace_snapshot(&path, revision, b"current: a")?;
        assert_eq!(std::fs::read_to_string(path)?, "current: a");
        assert_eq!(root.path().read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn profile_filenames_are_single_regular_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        for name in [
            "",
            "..",
            "../a.yaml",
            r"..\a.yaml",
            r"C:\a.yaml",
            "/tmp/x",
            "a:b",
            "NUL.yaml",
            "abc. ",
            "x~1.js",
        ] {
            assert!(dirs::profile_path_in(root.path(), name).is_err(), "{name}");
        }
        assert!(dirs::profile_path_in(root.path(), "my script.js").is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn timer_and_manual_writes_serialize_before_reading() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("profiles.yaml");
        fs::write(&path, "items: []").await?;
        let path_ref = &path;
        let write = |value: &'static str| async move {
            let _guard = PROFILE_WRITE_LOCK.lock().await;
            let (mut profiles, rev) = IProfiles::read_index(path_ref).await?;
            tokio::task::yield_now().await;
            profiles
                .items
                .get_or_insert_with(Vec::new)
                .push(item(value, "remote", &format!("{value}.yaml")));
            replace_snapshot(path_ref, rev, serde_yaml_ng::to_string(&profiles)?.as_bytes())
        };
        let (timer, manual) = tokio::join!(write("timer"), write("manual"));
        timer?;
        manual?;
        let (profiles, _) = IProfiles::read_index(&path).await?;
        assert!(profiles.get_item("timer").is_ok());
        assert!(profiles.get_item("manual").is_ok());
        Ok(())
    }
}
