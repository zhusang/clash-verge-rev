use super::CoreManager;
use crate::{
    config::{CONFIG_UPDATE_LOCK, Config, ConfigType, runtime::IRuntime},
    constants::timing,
    core::{handle, validate::CoreConfigValidator},
    utils::{dirs, help},
};
use anyhow::Result;
use clash_verge_logging::{Type, logging};
use smartstring::alias::String;
use std::{collections::HashSet, time::Instant};

#[derive(Clone, Copy, Default)]
pub(crate) struct ConfigUpdate {
    pub mode_change: bool,
    pub restart: bool,
}

impl CoreManager {
    pub async fn use_default_config(&self, error_key: &str, error_msg: &str) -> Result<()> {
        use crate::constants::files::RUNTIME_CONFIG;

        let runtime_path = dirs::app_home_dir()?.join(RUNTIME_CONFIG);
        let clash_config = &Config::clash().await.latest_arc().0;

        Config::runtime().await.edit_draft(|d| {
            *d = IRuntime {
                config: Some(clash_config.to_owned()),
                exists_keys: HashSet::new(),
                chain_logs: Default::default(),
            }
        });

        help::save_yaml(&runtime_path, &clash_config, Some("# DinoVPN Runtime")).await?;
        handle::Handle::notice_message(error_key, error_msg);
        Ok(())
    }

    pub async fn update_config(&self) -> Result<(bool, String)> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        if handle::Handle::global().is_exiting() {
            return Ok((true, String::new()));
        }

        if !self.should_update_config() {
            return Ok((true, String::new()));
        }

        Config::generate().await?;
        self.apply_validated_config(ConfigUpdate::default()).await
    }

    fn should_update_config(&self) -> bool {
        let now = Instant::now();
        let last = self.get_last_update();

        if let Some(last_time) = last
            && now.duration_since(*last_time) < timing::CONFIG_UPDATE_DEBOUNCE
        {
            return false;
        }

        self.set_last_update(now);
        true
    }

    pub async fn update_proxy_chain(&self, proxy_chain: Option<serde_yaml_ng::Value>) -> Result<(bool, String)> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        anyhow::ensure!(!handle::Handle::global().is_exiting(), "应用正在退出，已取消更新代理链");
        Config::runtime()
            .await
            .edit_draft(|d| d.update_proxy_chain_config(proxy_chain));
        self.apply_validated_config(ConfigUpdate::default()).await
    }

    /// The caller holds CONFIG_UPDATE_LOCK. Explicit settings changes bypass the profile reload debounce.
    pub(crate) async fn update_settings(&self, update: ConfigUpdate) -> Result<()> {
        anyhow::ensure!(!handle::Handle::global().is_exiting(), "应用正在退出，已取消更新配置");
        Config::generate().await?;
        let (valid, message) = self.apply_validated_config(update).await?;
        if !valid {
            let kind = if update.mode_change { "TUN 配置" } else { "配置" };
            anyhow::bail!("{kind}验证失败: {message}");
        }
        Ok(())
    }

    async fn apply_validated_config(&self, update: ConfigUpdate) -> Result<(bool, String)> {
        let validation = CoreConfigValidator::global().validate_config().await;
        if !matches!(validation, Ok((true, _))) {
            Config::runtime().await.discard();
            return validation;
        }
        #[cfg(target_os = "macos")]
        if let Err(err) = crate::utils::resolve::dns::sync_runtime(update.mode_change).await {
            Config::runtime().await.discard();
            return Err(err);
        }
        let applied = self.apply_config(update.restart).await;
        let reload_previous = applied.is_ok();
        let result = match applied {
            Ok(()) => Self::verify_tun(update.mode_change).await,
            Err(e) => Err(e),
        };
        if let Err(err) = result {
            Config::runtime().await.discard();
            if let Err(save_err) = Config::generate_file(ConfigType::Run).await {
                logging!(error, Type::Config, "恢复原运行配置文件失败: {save_err:#}");
            }
            #[cfg(target_os = "macos")]
            {
                if update.mode_change {
                    Config::verge().await.discard();
                }
                if let Err(rollback) = crate::utils::resolve::dns::sync_runtime(update.mode_change).await {
                    logging!(error, Type::Network, "回滚系统网络设置失败: {rollback:#}");
                    anyhow::bail!("{err:#}，恢复网络设置失败: {rollback:#}");
                }
                if update.mode_change {
                    crate::core::sysopt::Sysopt::global().refresh_guard().await;
                }
            }
            if reload_previous && let Err(rollback) = self.apply_config(false).await {
                anyhow::bail!("{err:#}，恢复原运行配置失败: {rollback:#}");
            }
            return Err(err);
        }
        Config::runtime().await.apply();
        crate::feat::refresh_profile_selection();
        logging!(info, Type::Core, "Configuration applied");
        Ok((true, String::new()))
    }

    async fn verify_tun(mode_change: bool) -> Result<()> {
        use std::time::Duration;
        let runtime = Config::runtime().await.latest_arc();
        let Some(tun) = runtime.config.as_ref().and_then(|v| v.get("tun")) else {
            return Ok(());
        };
        let expected = tun.get("enable").and_then(|v| v.as_bool()).unwrap_or(false);
        if !mode_change && !expected {
            return Ok(());
        }
        let mtu = tun.get("mtu").and_then(|v| v.as_u64());
        let check = async {
            loop {
                if let Ok(config) = handle::Handle::mihomo().await.get_base_config().await
                    && tun_matches(expected, mtu, config.tun.enable, config.tun.mtu)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(4), check)
            .await
            .map_err(|_| anyhow::anyhow!("内核 TUN 状态与配置不一致，已取消本次更改"))
    }

    async fn apply_config(&self, restart: bool) -> Result<()> {
        if !restart {
            let run_path = Config::generate_file(ConfigType::Run).await?;
            #[cfg(windows)]
            let run_path = if matches!(*self.get_running_mode(), super::RunningMode::Service) {
                let Some(staged) = crate::core::service::stage_runtime(&run_path).await? else {
                    return self.restart_core_locked().await;
                };
                staged
            } else {
                run_path
            };
            let path = dirs::path_to_str(&run_path)?;
            let reload = handle::Handle::mihomo().await.reload_config(true, path).await;
            match reload {
                Ok(()) => return Ok(()),
                Err(err) => logging!(
                    warn,
                    Type::Core,
                    "Failed to reload configuration, restarting core: {err}"
                ),
            }
        }
        self.restart_core_locked().await
    }
}

fn tun_matches(expected: bool, mtu: Option<u64>, enabled: bool, actual_mtu: Option<u32>) -> bool {
    expected == enabled
        && (!enabled
            || match (mtu, actual_mtu) {
                (Some(wanted), Some(actual)) if wanted > 0 && actual > 0 => wanted == u64::from(actual),
                _ => true,
            })
}

#[test]
fn tun_acknowledgement_rejects_wrong_mode_and_explicit_mtu() {
    assert!(!tun_matches(true, Some(1500), false, None));
    assert!(!tun_matches(false, None, true, None));
    assert!(!tun_matches(true, Some(1420), true, Some(1500)));
    assert!(tun_matches(true, Some(1420), true, Some(1420)));
    assert!(tun_matches(false, Some(1500), false, None));
}
