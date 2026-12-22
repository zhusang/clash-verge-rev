use super::CmdResult;
use crate::feat;
use crate::utils::dirs;
use crate::{
    cmd::StringifyErr as _,
    config::{CONFIG_UPDATE_LOCK, ClashInfo, Config},
    constants,
    core::{CoreManager, handle, validate::CoreConfigValidator},
};
use clash_verge_logging::{Type, logging, logging_error};
use compact_str::CompactString;
use serde_yaml_ng::Mapping;
use smartstring::alias::String;
use tokio::fs;

/// 复制Clash环境变量
#[tauri::command]
pub async fn copy_clash_env() -> CmdResult {
    feat::copy_clash_env().await;
    Ok(())
}

/// 获取Clash信息
#[tauri::command]
pub async fn get_clash_info() -> CmdResult<ClashInfo> {
    Ok(Config::clash().await.data_arc().get_client_info())
}

/// 修改Clash配置
#[tauri::command]
pub async fn patch_clash_config(payload: Mapping) -> CmdResult {
    feat::patch_clash(&payload).await.stringify_err()
}

/// 修改Clash模式
#[tauri::command]
pub async fn patch_clash_mode(payload: String) -> CmdResult {
    feat::change_clash_mode(payload).await.stringify_err()
}

/// 切换Clash核心
#[tauri::command]
pub async fn change_clash_core(clash_core: String) -> CmdResult<Option<String>> {
    logging!(info, Type::Config, "changing core to {clash_core}");

    match CoreManager::global().change_core(&clash_core).await {
        Ok(_) => {
            handle::Handle::notice_message("config_core::change_success", clash_core);
            handle::Handle::refresh_clash();
            Ok(None)
        }
        Err(err) => {
            let error_msg: String = err;
            logging!(error, Type::Core, "failed to change core: {error_msg}");
            handle::Handle::notice_message("config_core::change_error", error_msg.clone());
            Ok(Some(error_msg))
        }
    }
}

/// 启动核心
#[tauri::command]
pub async fn start_core() -> CmdResult {
    let result = CoreManager::global().start_core().await.stringify_err();
    if result.is_ok() {
        handle::Handle::refresh_clash();
    }
    result
}

/// 关闭核心
#[tauri::command]
pub async fn stop_core() -> CmdResult {
    logging_error!(Type::Core, crate::config::profiles_save_file_safe().await);
    let result = CoreManager::global().stop_core().await.stringify_err();
    if result.is_ok() {
        handle::Handle::refresh_clash();
    }
    result
}

/// 重启核心
#[tauri::command]
pub async fn restart_core() -> CmdResult {
    logging_error!(Type::Core, crate::config::profiles_save_file_safe().await);
    let result = CoreManager::global().restart_core().await.stringify_err();
    if result.is_ok() {
        handle::Handle::refresh_clash();
    }
    result
}

/// 通过应用生命周期管理器升级内核，避免内核自行重启后脱离服务管理。
#[tauri::command]
pub async fn upgrade_clash_core() -> CmdResult {
    CoreManager::global().upgrade_core().await.map_err(|err| {
        logging!(error, Type::Core, "内核升级失败: {err:#}");
        format!("{err:#}").into()
    })
}

/// 测试URL延迟
#[tauri::command]
pub async fn test_delay(url: String) -> CmdResult<u32> {
    let result = match feat::test_delay(url).await {
        Ok(delay) => delay,
        Err(e) => {
            logging!(error, Type::Cmd, "{}", e);
            10000u32
        }
    };
    Ok(result)
}

/// 保存DNS配置到单独文件
#[tauri::command]
pub async fn get_dns_override_state() -> CmdResult<crate::config::dns::DnsState> {
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    crate::config::dns::current_state().await.stringify_err()
}

fn stage_dns(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    let mut file = tempfile::Builder::new().suffix(".yaml").tempfile_in(path)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    Ok(file)
}

#[tauri::command]
pub async fn save_dns_config(dns_config: Mapping) -> CmdResult {
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    let dir = dirs::app_home_dir().stringify_err()?;
    let path = dir.join(constants::files::DNS_CONFIG);
    let normalized = crate::enhance::normalize_dns_patch(dns_config).stringify_err()?;
    let text = serde_yaml_ng::to_string(&normalized).stringify_err()?;
    let staged = stage_dns(&dir, text.as_bytes()).stringify_err()?;
    let (valid, message) = CoreConfigValidator::validate_config_file(staged.path().to_str().unwrap_or_default(), None)
        .await
        .stringify_err()?;
    if !valid {
        return Err(message);
    }
    let state = crate::config::dns::current_state().await.stringify_err()?;
    let backup = match fs::read(&path).await {
        Ok(bytes) => Some(stage_dns(&dir, &bytes).stringify_err()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string().into()),
    };
    staged.persist(&path).stringify_err()?;
    if state.enabled {
        if let Err(err) = CoreManager::global().update_settings(Default::default()).await {
            if let Some(previous) = backup {
                previous.persist(&path).stringify_err()?;
            } else {
                fs::remove_file(&path).await.stringify_err()?;
            }
            return Err(err.to_string().into());
        }
        handle::Handle::refresh_clash();
    }
    Ok(())
}

#[tauri::command]
pub async fn apply_dns_config(apply: bool, uid: String, source: Option<String>) -> CmdResult {
    use crate::config::dns::{ProfileDnsSettings, current_state};
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    let state = current_state().await.stringify_err()?;
    if state.uid != uid || (apply && state.source != source) {
        return Err("当前订阅或 DNS 策略已变更，请重新确认".into());
    }
    if apply {
        let path = dirs::app_home_dir().stringify_err()?.join(constants::files::DNS_CONFIG);
        let contents = fs::read_to_string(path).await.stringify_err_log(|_| {
            logging!(warn, Type::Config, "无法读取 DNS 覆写文件");
        })?;
        let cfg = serde_yaml_ng::from_str(&contents).stringify_err()?;
        crate::enhance::normalize_dns_patch(cfg).stringify_err()?;
    }
    let verge = Config::verge().await;
    verge.edit_draft(|v| {
        if uid.is_empty() {
            v.enable_dns_settings = Some(apply);
        } else {
            v.profile_dns_settings.insert(
                uid,
                ProfileDnsSettings {
                    enabled: apply,
                    confirmation: source.filter(|_| apply),
                },
            );
        }
    });
    let manager = CoreManager::global();
    if let Err(err) = manager.update_settings(Default::default()).await {
        verge.discard();
        return Err(err.to_string().into());
    }
    if let Err(err) = verge.latest_arc().save_file().await {
        verge.discard();
        manager.update_settings(Default::default()).await.stringify_err()?;
        return Err(err.to_string().into());
    }
    verge.apply();
    handle::Handle::refresh_clash();
    handle::Handle::refresh_verge();
    Ok(())
}

#[tauri::command]
pub fn check_dns_config_exists() -> CmdResult<bool> {
    use crate::utils::dirs;

    let dns_path = dirs::app_home_dir().stringify_err()?.join(constants::files::DNS_CONFIG);

    Ok(dns_path.exists())
}

/// 获取DNS配置文件内容
#[tauri::command]
pub async fn get_dns_config_content() -> CmdResult<String> {
    use crate::utils::dirs;
    use tokio::fs;

    let dns_path = dirs::app_home_dir().stringify_err()?.join(constants::files::DNS_CONFIG);

    if !fs::try_exists(&dns_path).await.stringify_err()? {
        return Err("DNS config file not found".into());
    }

    let content = fs::read_to_string(&dns_path).await.stringify_err()?.into();
    Ok(content)
}

/// 验证DNS配置文件
#[tauri::command]
pub async fn validate_dns_config() -> CmdResult<(bool, String)> {
    let app_dir = dirs::app_home_dir().stringify_err()?;
    let dns_path = app_dir.join(constants::files::DNS_CONFIG);
    let dns_path_str = dns_path.to_str().unwrap_or_default();

    if !dns_path.exists() {
        return Ok((false, "DNS config file not found".into()));
    }

    CoreConfigValidator::validate_config_file(dns_path_str, None)
        .await
        .stringify_err()
}

#[tauri::command]
pub async fn get_clash_logs() -> CmdResult<Vec<CompactString>> {
    let logs = CoreManager::global().get_clash_logs().await.unwrap_or_default();
    Ok(logs)
}
