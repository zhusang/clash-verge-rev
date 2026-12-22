use super::{CoreManager, RunningMode};
#[cfg(windows)]
use crate::cmd::StringifyErr as _;
use crate::config::{CONFIG_UPDATE_LOCK, Config, IVerge};
use crate::core::handle::Handle;
use crate::core::manager::CLASH_LOGGER;
use crate::core::service::{SERVICE_MANAGER, ServiceStatus};
use crate::core::traffic_usage::TrafficUsageCollector;
use anyhow::{Result, ensure};
use clash_verge_logging::{Type, logging};
use scopeguard::defer;
use smartstring::alias::String;
use tauri_plugin_clash_verge_sysinfo;
use tokio::time::{Duration, timeout};

impl CoreManager {
    pub async fn start_core(&self) -> Result<()> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        let _guard = self.lifecycle_lock.lock().await;
        #[cfg(windows)]
        {
            let result = self.start_core_inner().await;
            let service_ready = matches!(SERVICE_MANAGER.lock().await.current(), ServiceStatus::Ready);
            if let Err(err) = &result
                && service_ready
                && !Config::verge().await.latest_arc().enable_tun_mode.unwrap_or(false)
                && crate::core::service::idle().await
                && crate::core::service::legacy_pipe_idle()
                && !Handle::global().is_exiting()
            {
                super::upgrade::wait_for_shutdown().await?;
                Handle::notice_message(
                    "set_config::error",
                    format!("服务启动失败，已切换至独立内核，请修复服务。{err}"),
                );
                self.start_core_by_sidecar().await?;
                self.after_core_process();
                crate::feat::refresh_profile_selection();
                return Ok(());
            }
            result
        }
        #[cfg(unix)]
        self.start_core_inner().await
    }

    pub(super) async fn start_core_inner(&self) -> Result<()> {
        ensure!(!Handle::global().is_exiting(), "应用正在退出，不能启动核心");
        self.prepare_startup().await?;
        ensure!(!Handle::global().is_exiting(), "应用正在退出，已取消启动核心");
        defer! {
            self.after_core_process();
        }

        let started = match *self.get_running_mode() {
            RunningMode::Service => self.start_core_by_service().await,
            RunningMode::NotRunning | RunningMode::Sidecar => self.start_core_by_sidecar().await,
        };
        if started.is_ok() {
            crate::feat::refresh_profile_selection();
        } else {
            self.set_running_mode(RunningMode::NotRunning);
        }
        started
    }

    pub async fn stop_core(&self) -> Result<()> {
        let _guard = self.lifecycle_lock.lock().await;
        self.stop_core_inner().await
    }

    /// 退出期间串行关闭 TUN 和核心，避免与启动、重启操作交错。
    pub async fn shutdown_for_exit(&self) -> Result<()> {
        let _guard = self.lifecycle_lock.lock().await;
        let disable_tun = serde_json::json!({ "tun": { "enable": false } });
        match timeout(Duration::from_secs(2), async {
            Handle::mihomo().await.patch_base_config(&disable_tun).await
        })
        .await
        {
            Ok(Ok(())) => logging!(info, Type::Core, "TUN模式已关闭"),
            Ok(Err(e)) => logging!(warn, Type::Core, "关闭TUN请求失败，将通过停止核心释放虚拟网卡: {e}"),
            Err(_) => logging!(warn, Type::Core, "关闭TUN请求超时，将通过停止核心释放虚拟网卡"),
        }

        self.stop_core_inner().await?;
        // 即使停止请求返回成功，也等待控制管道释放，不能只根据内存状态判断。
        super::upgrade::wait_for_shutdown().await?;
        self.set_running_mode(RunningMode::NotRunning);
        Ok(())
    }

    pub(super) async fn stop_core_inner(&self) -> Result<()> {
        CLASH_LOGGER.clear_logs().await;
        // The connections stream dies with the core; persist what we have first.
        let collector = TrafficUsageCollector::global();
        collector.stop_subscription();
        collector.flush_now().await;
        defer! {
            self.after_core_process();
        }

        match *self.get_running_mode() {
            RunningMode::Service => self.stop_core_by_service().await,
            RunningMode::Sidecar => self.stop_core_by_sidecar(),
            RunningMode::NotRunning => Ok(()),
        }
    }

    pub async fn restart_core(&self) -> Result<()> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        self.restart_core_locked().await
    }

    // Starting the core reads the latest runtime draft. Only use it after DNS authorization.
    pub(super) async fn restart_core_locked(&self) -> Result<()> {
        let _guard = self.lifecycle_lock.lock().await;
        ensure!(!Handle::global().is_exiting(), "应用正在退出，不能重启核心");
        logging!(info, Type::Core, "Restarting core");
        self.stop_core_inner().await?;
        super::upgrade::wait_for_shutdown().await?;
        self.start_core_inner().await?;
        super::upgrade::wait_for_ready(None).await
    }

    pub async fn change_core(&self, clash_core: &String) -> Result<(), String> {
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        if !IVerge::VALID_CLASH_CORES.contains(&clash_core.as_str()) {
            return Err("无效的内核名称".into());
        }
        #[cfg(windows)]
        if matches!(SERVICE_MANAGER.lock().await.current(), ServiceStatus::Ready) {
            crate::core::service::verify_approved_core(clash_core)
                .await
                .stringify_err()?;
        }
        let verge = Config::verge().await;
        verge.edit_draft(|d| d.clash_core = Some(clash_core.clone()));
        let result: Result<()> = async {
            self.restart_core_locked().await?;
            verge.latest_arc().save_file().await
        }
        .await;
        if let Err(err) = result {
            verge.discard();
            if let Err(rollback) = self.restart_core_locked().await {
                return Err(format!("切换内核失败，原内核恢复失败。{err} / {rollback}").into());
            }
            return Err(format!("切换内核失败，已恢复原内核。{err}").into());
        }
        verge.apply();
        Ok(())
    }

    async fn prepare_startup(&self) -> Result<()> {
        #[cfg(target_os = "windows")]
        self.wait_for_service_if_needed().await;

        let value = SERVICE_MANAGER.lock().await.current();
        let mode = match value {
            ServiceStatus::Ready => RunningMode::Service,
            _ => RunningMode::Sidecar,
        };

        #[cfg(windows)]
        if mode == RunningMode::Sidecar {
            ensure!(
                crate::core::service::legacy_pipe_idle(),
                "旧版内核仍在运行，请先退出旧客户端或修复服务"
            );
            super::upgrade::wait_for_shutdown().await?;
        }
        self.set_running_mode(mode);
        Ok(())
    }

    fn after_core_process(&self) {
        let app_handle = Handle::app_handle();
        let mode = self.get_running_mode();
        tauri_plugin_clash_verge_sysinfo::set_app_core_mode(app_handle, mode.to_string());
        TrafficUsageCollector::global().notify_core_state(!matches!(*mode, RunningMode::NotRunning));
    }

    #[cfg(target_os = "windows")]
    async fn wait_for_service_if_needed(&self) {
        use crate::{config::Config, constants::timing, core::service};
        use backon::{ConstantBuilder, Retryable as _};

        let needs_service = Config::verge().await.latest_arc().enable_tun_mode.unwrap_or(false);

        if !needs_service {
            return;
        }

        let max_times = timing::SERVICE_WAIT_MAX.as_millis() / timing::SERVICE_WAIT_INTERVAL.as_millis();
        let backoff = ConstantBuilder::default()
            .with_delay(timing::SERVICE_WAIT_INTERVAL)
            .with_max_times(max_times as usize);

        let _ = (|| async {
            let mut manager = SERVICE_MANAGER.lock().await;

            if matches!(manager.current(), ServiceStatus::Ready) {
                return Ok(());
            }

            // If the service IPC path is not ready yet, treat it as transient and retry.
            // Running init/refresh too early can mark service state unavailable and break later config reloads.
            if !service::is_service_ipc_path_exists() {
                return Err(anyhow::anyhow!("Service IPC not ready"));
            }

            manager.init().await?;
            let _ = manager.refresh().await;

            if matches!(manager.current(), ServiceStatus::Ready) {
                Ok(())
            } else {
                Err(anyhow::anyhow!("Service not ready"))
            }
        })
        .retry(backoff)
        .await;
    }
}
