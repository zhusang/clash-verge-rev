use crate::{
    cmd,
    config::{Config, PrfItem, PrfOption, profiles::ProfileDownload},
    core::{handle, tray},
};
use anyhow::{Result, bail};
use clash_verge_logging::{Type, logging, logging_error};
use smartstring::alias::String;

/// Toggle proxy profile
pub async fn toggle_proxy_profile(profile_index: String) {
    logging_error!(
        Type::Config,
        cmd::patch_profiles_config_by_profile_index(profile_index).await
    );
}

pub async fn switch_proxy_node(group_name: &str, proxy_name: &str) {
    let settings = crate::config::CONFIG_UPDATE_LOCK.lock().await;
    for _ in 0..2 {
        let mihomo = handle::Handle::mihomo().await;
        if mihomo.select_node_for_group(group_name, proxy_name).await.is_err() {
            continue;
        }
        drop(mihomo);
        let save_failed = group_name == "GLOBAL" && crate::config::record_global_choice(proxy_name).await.is_err();
        drop(settings);
        if save_failed {
            handle::Handle::notice_message("set_config::error", "无法保存全局代理选择");
        }
        handle::Handle::refresh_proxy();
        let _ = tray::Tray::global().update_menu().await;
        return;
    }
    drop(settings);
    handle::Handle::notice_message("set_config::error", "切换代理失败");
}

/// Only fetch outside the write locks. Select the active profile again at commit time.
pub async fn update_profile(
    uid: &String,
    option: Option<&PrfOption>,
    auto_refresh: bool,
    ignore_auto_update: bool,
    manual: bool,
) -> Result<()> {
    let profiles = Config::profiles().await.data_arc();
    let current = profiles.get_item(uid)?;
    if current.itype.as_deref() != Some("remote")
        || (!ignore_auto_update && current.option.as_ref().and_then(|o| o.allow_auto_update) == Some(false))
    {
        logging!(debug, Type::Config, "[订阅更新] 跳过 {uid}");
        return Ok(());
    }
    let Some(url) = current.url.as_ref() else {
        bail!("订阅地址缺失")
    };
    let download = ProfileDownload::begin(current, url)?;
    let opts = PrfOption::merge(current.option.as_ref(), option).unwrap_or_default();
    let (mut local, mut system) = (opts.clone(), opts.clone());
    local.self_proxy = Some(true);
    local.with_proxy = Some(false);
    system.self_proxy = Some(false);
    system.with_proxy = Some(true);
    let mut last_error = None;
    for (attempt, request) in [opts, local, system].iter().enumerate() {
        let item = match PrfItem::fetch_update(url, Some(request)).await {
            Ok(item) => item,
            Err(err) => {
                logging!(warn, Type::Config, "[订阅更新] 下载失败: {err}");
                let too_large = err.is::<crate::utils::network::ProfileTooLarge>();
                last_error = Some(err);
                if too_large {
                    break;
                }
                continue;
            }
        };
        if download.commit(uid, item, auto_refresh).await.inspect_err(|err| {
            if manual {
                handle::Handle::notice_message("update_failed", err.to_string());
            }
        })? {
            handle::Handle::refresh_clash();
        }
        if attempt > 0 {
            handle::Handle::notice_message("update_with_clash_proxy", current.name.clone().unwrap_or_default());
        }
        crate::core::Timer::global().refresh().await?;
        return Ok(());
    }
    let error = last_error.unwrap_or_else(|| anyhow::anyhow!("订阅下载失败"));
    if manual {
        handle::Handle::notice_message("update_failed_even_with_clash", error.to_string());
    }
    Err(error)
}

pub async fn update_profile_strict(uid: &String, auto_refresh: bool) -> Result<()> {
    update_profile(uid, None, auto_refresh, true, false).await
}

/// 增强配置
pub async fn enhance_profiles() -> Result<(bool, String)> {
    crate::core::CoreManager::global().update_config().await
}
