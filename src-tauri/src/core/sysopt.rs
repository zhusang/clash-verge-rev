use crate::{
    config::{Config, IVerge},
    core::handle::Handle,
    singleton,
};
use anyhow::Result;
use clash_verge_logging::{Type, logging};
use parking_lot::RwLock;
use smartstring::alias::String;
use std::{sync::Arc, time::Duration};
use sysproxy::{Autoproxy, Sysproxy};
use tokio::{sync::Mutex as TokioMutex, task::JoinHandle};

pub struct Sysopt {
    update_lock: TokioMutex<()>,
    inner_proxy: Arc<RwLock<(Sysproxy, Autoproxy)>>,
    guard: RwLock<Option<JoinHandle<()>>>,
}

impl Default for Sysopt {
    fn default() -> Self {
        Self {
            update_lock: TokioMutex::new(()),
            inner_proxy: Arc::new(RwLock::new((Sysproxy::default(), Autoproxy::default()))),
            guard: RwLock::new(None),
        }
    }
}

#[cfg(target_os = "windows")]
static DEFAULT_BYPASS: &str = "localhost;127.*;192.168.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;<local>";
#[cfg(target_os = "linux")]
static DEFAULT_BYPASS: &str = "localhost,127.0.0.1,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,::1";
#[cfg(target_os = "macos")]
static DEFAULT_BYPASS: &str =
    "127.0.0.1,192.168.0.0/16,10.0.0.0/8,172.16.0.0/12,localhost,*.local,*.crashlytics.com,<local>";

fn get_bypass(verge: &IVerge) -> String {
    let use_default = verge.use_default_bypass.unwrap_or(true);
    let custom_bypass = verge.system_proxy_bypass.as_deref().unwrap_or_default();

    if custom_bypass.is_empty() {
        DEFAULT_BYPASS.into()
    } else if use_default {
        format!("{DEFAULT_BYPASS},{custom_bypass}").into()
    } else {
        custom_bypass.into()
    }
}

singleton!(Sysopt, SYSOPT);

impl Sysopt {
    fn new() -> Self {
        Self::default()
    }

    fn stop_guard(&self) {
        let task = self.guard.write().take();
        if let Some(task) = task {
            task.abort();
        }
    }

    pub async fn refresh_guard(&self) {
        let _lock = self.update_lock.lock().await;
        self.stop_guard();
        if Handle::global().is_exiting() {
            return;
        }
        let verge = Config::verge().await.latest_arc();
        if !verge.enable_system_proxy.unwrap_or_default() || !verge.enable_proxy_guard.unwrap_or_default() {
            return;
        }
        let duration = Duration::from_secs(verge.proxy_guard_duration.unwrap_or(30).max(1));
        logging!(info, Type::Core, "启动系统代理守护，间隔: {}秒", duration.as_secs());
        *self.guard.write() = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(duration);
            loop {
                interval.tick().await;
                Self::global().guard_proxy().await;
            }
        }));
    }

    async fn guard_proxy(&self) {
        // 守护写入与关闭共用锁，关闭操作会等待已开始的守护写入完成。
        let _lock = self.update_lock.lock().await;
        if Handle::global().is_exiting() {
            return;
        }
        let desired = self.inner_proxy.read().clone();
        let (sys, auto) = &desired;
        let needs_update = (sys.enable && Sysproxy::get_system_proxy().is_ok_and(|actual| actual != *sys))
            || (auto.enable && Autoproxy::get_auto_proxy().is_ok_and(|actual| actual != *auto));
        if !needs_update {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Err(e) = crate::utils::macos_network::sync(Some(&desired), None).await {
            // A cancelled prompt must not come back every guard interval.
            logging!(warn, Type::Core, "恢复系统代理失败，暂停守护: {e:#}");
            Handle::notice_message("set_config::error", format!("恢复系统代理失败，已暂停守护：{e:#}"));
            self.stop_guard();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let result = if sys.enable {
                sys.set_system_proxy()
            } else {
                auto.set_auto_proxy()
            };
            if let Err(e) = result {
                logging!(warn, Type::Core, "恢复系统代理失败: {e}");
            }
        }
    }

    pub async fn update_sysproxy(&self) -> Result<()> {
        self.update_network(None).await
    }

    async fn configured_proxy(verge: &IVerge) -> (Sysproxy, Autoproxy) {
        let port = match verge.verge_mixed_port {
            Some(port) => port,
            None => Config::clash().await.latest_arc().get_mixed_port(),
        };
        let host = verge.proxy_host.as_deref().unwrap_or("127.0.0.1");
        let enabled = verge.enable_system_proxy.unwrap_or_default();
        let pac = verge.proxy_auto_config.unwrap_or_default();
        (
            Sysproxy {
                enable: enabled && !pac,
                host: host.to_owned(),
                port,
                bypass: get_bypass(verge).into(),
            },
            Autoproxy {
                enable: enabled && pac,
                url: format!("http://{host}:{}/commands/pac", IVerge::get_singleton_port()),
            },
        )
    }

    pub async fn update_network(&self, public_dns: Option<bool>) -> Result<()> {
        let _lock = self.update_lock.lock().await;
        anyhow::ensure!(!Handle::global().is_exiting(), "应用正在退出，已取消网络设置");
        let verge = Config::verge().await.latest_arc();
        let desired = Self::configured_proxy(&verge).await;

        #[cfg(target_os = "macos")]
        crate::utils::macos_network::sync(Some(&desired), public_dns).await?;
        #[cfg(not(target_os = "macos"))]
        {
            let _ = public_dns;
            let (sys, auto) = &desired;
            if sys.enable {
                auto.set_auto_proxy()?;
                sys.set_system_proxy()?;
            } else {
                sys.set_system_proxy()?;
                auto.set_auto_proxy()?;
            }
        }

        // Publish to the guard only after the OS accepted the change.
        *self.inner_proxy.write() = desired;
        if !verge.enable_proxy_guard.unwrap_or_default() || !verge.enable_system_proxy.unwrap_or_default() {
            self.stop_guard();
        }
        Ok(())
    }

    /// Reconcile only endpoints belonging to this app. Never take down another proxy on exit.
    pub async fn reset_sysproxy(&self) -> Result<()> {
        let _lock = self.update_lock.lock().await;
        let mut desired = self.inner_proxy.read().clone();
        #[cfg(target_os = "macos")]
        if desired.1.url.is_empty() {
            // Initialization may have failed before the guard received its first snapshot.
            desired = Self::configured_proxy(&Config::verge().await.data_arc()).await;
        }
        desired.0.enable = false;
        desired.1.enable = false;

        #[cfg(target_os = "macos")]
        // The aggregate sysproxy getter can hide an owned HTTP/HTTPS proxy behind a foreign SOCKS proxy.
        crate::utils::macos_network::sync(Some(&desired), Some(false)).await?;
        #[cfg(not(target_os = "macos"))]
        {
            let (sys, auto) = &desired;
            let sys_result = match Sysproxy::get_system_proxy() {
                Ok(actual) if owns_proxy(sys, &actual) => sys.set_system_proxy(),
                Err(err) if self.inner_proxy.read().0.enable => Err(err),
                _ => Ok(()),
            };
            let auto_result = match Autoproxy::get_auto_proxy() {
                Ok(actual) if owns_pac(auto, &actual) => auto.set_auto_proxy(),
                Err(err) if self.inner_proxy.read().1.enable => Err(err),
                _ => Ok(()),
            };
            sys_result?;
            auto_result?;
        }
        self.stop_guard();
        *self.inner_proxy.write() = desired;
        Ok(())
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn owns_proxy(expected: &Sysproxy, actual: &Sysproxy) -> bool {
    actual.enable && expected.port != 0 && actual.host == expected.host && actual.port == expected.port
}

#[cfg(any(not(target_os = "macos"), test))]
fn owns_pac(expected: &Autoproxy, actual: &Autoproxy) -> bool {
    actual.enable && !expected.url.is_empty() && actual.url == expected.url
}

#[cfg(test)]
mod tests {
    use super::{Autoproxy, Sysopt, Sysproxy, owns_pac, owns_proxy};

    #[test]
    fn reset_checks_the_live_host_port_and_pac_url() {
        let sys = Sysproxy {
            host: "127.0.0.1".into(),
            port: 3067,
            ..Sysproxy::default()
        };
        let mut actual = sys.clone();
        assert!(!owns_proxy(&sys, &actual));
        actual.enable = true;
        assert!(owns_proxy(&sys, &actual));
        actual.port = 7897;
        assert!(!owns_proxy(&sys, &actual));
        actual.port = sys.port;
        actual.host = "192.168.1.2".into();
        assert!(!owns_proxy(&sys, &actual));

        let pac = Autoproxy {
            enable: false,
            url: "http://127.0.0.1:33331/commands/pac".into(),
        };
        let mut actual = pac.clone();
        assert!(!owns_pac(&pac, &actual));
        actual.enable = true;
        assert!(owns_pac(&pac, &actual));
        actual.url = "http://example.com/pac".into();
        assert!(!owns_pac(&pac, &actual));
    }

    #[tokio::test]
    async fn stopping_guard_cancels_a_pending_task() {
        let sysopt = Sysopt::default();
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        *sysopt.guard.write() = Some(tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = sender.send(());
        }));
        sysopt.stop_guard();
        assert!(sysopt.guard.read().is_none());
        assert!(receiver.await.is_err());
        sysopt.stop_guard();
    }
}
