//! macOS network mutations share a single authorization prompt and DNS backup.
//! The platform-independent planners are also exercised on non-Apple CI.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod command;
mod dns;
mod proxy;

use crate::utils::dirs;
use anyhow::{Context as _, Result, bail};
use serde_yaml_ng::Mapping;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use sysproxy::{Autoproxy, Sysproxy};
use tokio::sync::Mutex;

// Serialize setup, TUN reloads, proxy guard and exit. Remember the service we
// enabled so disconnecting Wi-Fi does not leave its local proxy behind.
static PROXY_SERVICE: Mutex<Option<String>> = Mutex::const_new(None);

pub(crate) fn needs_dns(config: &Mapping) -> bool {
    let tun = config
        .get("tun")
        .and_then(|tun| tun.get("enable"))
        .and_then(|v| v.as_bool());
    let dns = config.get("dns");
    tun == Some(true)
        && dns.and_then(|d| d.get("enable")).and_then(|v| v.as_bool()) != Some(false)
        && dns.and_then(|d| d.get("enhanced-mode")).and_then(|v| v.as_str()) == Some("fake-ip")
}

fn service_for_device<'a>(order: &'a str, device: &str) -> Option<&'a str> {
    let mut service = None;
    for line in order.lines().map(str::trim) {
        if let Some((number, name)) = line.strip_prefix('(').and_then(|line| line.split_once(") ")) {
            service = number.parse::<u32>().ok().map(|_| name);
        } else if let Some((_, interface)) = line.rsplit_once("Device: ")
            && interface.strip_suffix(')') == Some(device)
        {
            return service;
        }
    }
    None
}

static MONITOR_ARMED: AtomicBool = AtomicBool::new(false);
static PAUSE_REAPPLY: AtomicBool = AtomicBool::new(false);
static NETWORK_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[cfg(target_os = "macos")]
pub(crate) fn watch_primary_service() {
    use macos_service_monitor::NetworkServiceMonitor;
    static MONITOR: parking_lot::Mutex<Option<NetworkServiceMonitor>> = parking_lot::Mutex::new(None);
    let mut guard = MONITOR.lock();
    if guard.is_some() {
        return;
    }
    match NetworkServiceMonitor::start(|| NETWORK_CHANGED.notify_one()) {
        Ok(monitor) => {
            *guard = Some(monitor);
            MONITOR_ARMED.store(true, Ordering::Release);
            tauri::async_runtime::spawn(reapply_on_network_change());
        }
        Err(err) => {
            clash_verge_logging::logging!(warn, clash_verge_logging::Type::Network, "无法监听网络服务变化: {err}")
        }
    }
}

async fn reapply_on_network_change() {
    use crate::{
        config::{CONFIG_UPDATE_LOCK, Config},
        core::{CoreManager, handle::Handle, manager::RunningMode, sysopt::Sysopt},
    };
    use tokio::time::{Duration, sleep, timeout};
    loop {
        NETWORK_CHANGED.notified().await;
        // Coalesce bursts during wake, interface handoff, and route installation.
        while timeout(Duration::from_millis(600), NETWORK_CHANGED.notified())
            .await
            .is_ok()
        {}
        while !crate::utils::resolve::is_resolve_done() && !Handle::global().is_exiting() {
            sleep(Duration::from_millis(300)).await;
        }
        let _settings = CONFIG_UPDATE_LOCK.lock().await;
        if Handle::global().is_exiting() {
            return;
        }
        if PAUSE_REAPPLY.load(Ordering::Acquire)
            || matches!(*CoreManager::global().get_running_mode(), RunningMode::NotRunning)
        {
            continue;
        }
        let verge = Config::verge().await.data_arc();
        let dns = Config::runtime()
            .await
            .data_arc()
            .config
            .as_ref()
            .is_some_and(needs_dns);
        let result = if dns && verge.enable_tun_mode == Some(true) {
            sync(None, Some(true)).await
        } else if verge.enable_system_proxy == Some(true) {
            Sysopt::global().update_sysproxy().await
        } else {
            continue;
        };
        if let Err(err) = result {
            PAUSE_REAPPLY.store(true, Ordering::Release);
            Handle::notice_message(
                "set_config::error",
                format!("网络切换后恢复设置失败，已暂停自动重试：{err:#}"),
            );
        }
    }
}

async fn active_service() -> Result<Option<String>> {
    let order = command::read(&["-listnetworkserviceorder"]).await?;
    if let Ok(device) = command::default_interface().await
        && !device.starts_with("utun")
        && let Some(service) = service_for_device(&order, &device)
    {
        return Ok(Some(service.to_owned()));
    }
    // While TUN owns the default route, resolve the underlying active service.
    let info = command::network_info().await?;
    let interfaces = info
        .lines()
        .find_map(|line| line.trim().strip_prefix("Network interfaces:"));
    if interfaces.is_none() && !info.contains("No network information available") {
        bail!("无法识别 macOS 活动网络接口");
    }
    let devices: Vec<_> = interfaces
        .into_iter()
        .flat_map(str::split_whitespace)
        .filter(|device| !device.starts_with("utun"))
        .collect();
    if devices.is_empty() {
        return Ok(None);
    }
    devices
        .into_iter()
        .find_map(|device| service_for_device(&order, device))
        .map(str::to_owned)
        .map(Some)
        .context("未找到活动网络接口对应的 macOS 网络服务")
}

pub(crate) async fn sync(proxy: Option<&(Sysproxy, Autoproxy)>, public_dns: Option<bool>) -> Result<()> {
    let mut previous = PROXY_SERVICE.lock().await;
    let path = dirs::app_home_dir()?.join(".macos-dns.json");
    let result = Box::pin(sync_settings(&path, &mut previous, proxy, public_dns)).await;
    drop(previous);
    if result.is_ok() {
        PAUSE_REAPPLY.store(false, Ordering::Release);
    }
    result
}

async fn sync_settings(
    path: &Path,
    previous: &mut Option<String>,
    proxy: Option<&(Sysproxy, Autoproxy)>,
    public_dns: Option<bool>,
) -> Result<()> {
    let enabling = proxy.is_some_and(|(sys, pac)| sys.enable || pac.enable);
    let active = if enabling || public_dns == Some(true) {
        match active_service().await? {
            Some(active) => Some(active),
            None if MONITOR_ARMED.load(Ordering::Acquire) => return Ok(()),
            None => bail!("当前无可用网络，无法应用网络设置"),
        }
    } else if proxy.is_some() {
        active_service().await.ok().flatten()
    } else {
        None
    };

    let mut proxies = Vec::new();
    if let Some(desired) = proxy {
        if let Some(old_service) = previous.as_deref()
            && Some(old_service) != active.as_deref()
        {
            let mut off = desired.clone();
            off.0.enable = false;
            off.1.enable = false;
            proxies.push(proxy::Plan::prepare(old_service, &off).await?);
        }
        if let Some(service) = active.as_deref() {
            proxies.push(proxy::Plan::prepare(service, desired).await?);
        }
    }

    let mut changes = proxies
        .iter()
        .flat_map(|plan| plan.changes.iter().cloned())
        .collect::<Vec<_>>();
    let dns = if let Some(enabled) = public_dns {
        let plan = dns::Plan::prepare(path, active.as_deref().filter(|_| enabled)).await?;
        // Check TUN DNS before turning off a working proxy. In the reverse
        // direction establish the proxy first, then restore the original DNS.
        if enabled {
            changes.splice(..0, plan.changes.iter().cloned());
        } else {
            changes.extend_from_slice(&plan.changes);
        }
        Some(plan)
    } else {
        None
    };
    let result: Result<()> = async {
        command::apply(&changes).await?;
        for plan in &proxies {
            plan.verify().await?;
        }
        if let Some(plan) = &dns {
            plan.finish(path).await?;
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        if let Err(recovery) = rollback(path, &proxies, dns.as_ref()).await {
            bail!("{err:#}，恢复原网络设置失败：{recovery:#}");
        }
        return Err(err);
    }
    if proxy.is_some() {
        *previous = active.filter(|_| enabling);
    }
    Ok(())
}

async fn rollback(path: &Path, proxies: &[proxy::Plan], dns: Option<&dns::Plan>) -> Result<()> {
    // Re-read first so cancelling an untouched batch never prompts a second time.
    let mut changes = Vec::new();
    let mut errors = Vec::new();
    // A service can disappear while the prompt is open. Still restore the others.
    if let Some(plan) = dns {
        match plan.rollback().await {
            Ok(writes) => changes.extend(writes),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    for plan in proxies.iter().rev() {
        match plan.rollback().await {
            Ok(writes) => changes.extend(writes),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    if let Err(err) = command::apply(&changes).await {
        errors.push(format!("{err:#}"));
    }
    if let Some(plan) = dns
        && let Err(err) = plan.finish_rollback(path).await
    {
        errors.push(format!("{err:#}"));
    }
    for plan in proxies {
        match plan.rollback().await {
            Ok(pending) if !pending.is_empty() => errors.push("系统代理回滚未生效".to_owned()),
            Err(err) => errors.push(format!("{err:#}")),
            _ => {}
        }
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("，"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use command::{MOCK_COMMAND, output};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    const ORDER: &str =
        "(1) Ethernet\n(Hardware Port: USB, Device: en4)\n(2) Office Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)";
    const OURS: &str = "Enabled: Yes\nServer: 127.0.0.1\nPort: 3067";
    const DISABLED: &str = "Enabled: No\nServer: 127.0.0.1\nPort: 3067";

    fn off() -> (Sysproxy, Autoproxy) {
        (
            Sysproxy {
                host: "127.0.0.1".into(),
                port: 3067,
                ..Sysproxy::default()
            },
            Autoproxy::default(),
        )
    }

    #[test]
    fn uses_network_service_name_not_hardware_label() {
        assert_eq!(service_for_device(ORDER, "en0"), Some("Office Wi-Fi"));
        assert_eq!(service_for_device(ORDER, "en1"), None);
    }

    #[test]
    fn considers_final_merged_tun_and_dns_settings() -> Result<()> {
        for (tun, dns, mode, expected) in [
            (true, true, "fake-ip", true),
            (true, true, "redir-host", false),
            (false, true, "fake-ip", false),
            (true, false, "fake-ip", false),
        ] {
            let config: Mapping = serde_yaml_ng::from_str(&format!(
                "tun: {{enable: {tun}}}\ndns: {{enable: {dns}, enhanced-mode: {mode}}}"
            ))?;
            assert_eq!(needs_dns(&config), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn offline_tun_is_distinct_from_unknown_physical_service() -> Result<()> {
        for (info, expected) in [
            ("Network interfaces: utun0", Ok(None)),
            ("Network interfaces: utun0 en4", Ok(Some("Ethernet"))),
            ("Network interfaces: en99", Err(())),
        ] {
            let runner = Box::new(move |program: &str, args: &[&str]| {
                let message = match (program, args[0]) {
                    ("/sbin/route", _) => "interface: utun0",
                    ("/usr/sbin/scutil", "--nwi") => info,
                    (_, "-listnetworkserviceorder") => ORDER,
                    _ => bail!("unexpected write"),
                };
                Ok(output(0, message))
            });
            let actual = MOCK_COMMAND.scope(runner, active_service()).await;
            assert_eq!(actual.as_ref().map(|v| v.as_deref()).map_err(|_| ()), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn authorized_switch_checks_dns_and_proxy_and_restores_dhcp_on_exit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dns.json");
        let prompts = Arc::new(AtomicUsize::new(0));
        let phase = Arc::clone(&prompts);
        let runner = Box::new(move |program: &str, args: &[&str]| {
            let step = phase.load(Ordering::SeqCst);
            let message = match (program, args[0]) {
                ("/sbin/route", _) => "interface: en0",
                (_, "-listnetworkserviceorder") => ORDER,
                (_, "-getdnsservers") if step == 1 => "114.114.114.114",
                (_, "-getdnsservers") => "There aren't any DNS Servers set on Office Wi-Fi.",
                (_, "-getsecurewebproxy") if step == 0 => OURS,
                (_, "-getsocksfirewallproxy") => "Enabled: Yes\nServer: 127.0.0.1\nPort: 8080",
                (_, "-getwebproxy" | "-getsecurewebproxy" | "-getautoproxyurl") => DISABLED,
                (_, "-setdnsservers") => return Ok(output(14, "Command requires admin privileges.")),
                ("/usr/bin/osascript", _) => {
                    if step == 0 {
                        assert!(args[2].contains("-setdnsservers 'Office Wi-Fi' '114.114.114.114'"));
                        assert!(args[2].contains("-setsecurewebproxystate 'Office Wi-Fi' 'off'"));
                    } else {
                        assert_eq!(args[2], "/usr/sbin/networksetup -setdnsservers 'Office Wi-Fi' 'Empty'");
                    }
                    assert!(!args[2].contains("-setsocks"));
                    phase.fetch_add(1, Ordering::SeqCst);
                    ""
                }
                _ => bail!("unexpected command: {args:?}"),
            };
            Ok(output(0, message))
        });
        MOCK_COMMAND
            .scope(runner, async {
                let mut previous = Some("Office Wi-Fi".to_owned());
                sync_settings(&path, &mut previous, Some(&off()), Some(true)).await?;
                assert!(path.exists());
                sync_settings(&path, &mut previous, None, Some(true)).await?;
                assert_eq!(prompts.load(Ordering::SeqCst), 1);
                sync_settings(&path, &mut previous, Some(&off()), Some(false)).await?;
                assert!(!path.exists());
                sync_settings(&path, &mut previous, Some(&off()), Some(false)).await?;
                assert_eq!(prompts.load(Ordering::SeqCst), 2);
                Ok(())
            })
            .await
    }

    #[tokio::test]
    async fn cancelled_switch_restores_dns_and_already_changed_proxy_without_prompt_loop() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dns.json");
        let public = Arc::new(AtomicBool::new(false));
        let http = Arc::new(AtomicBool::new(true));
        let prompts = Arc::new(AtomicUsize::new(0));
        let dns = Arc::clone(&public);
        let web = Arc::clone(&http);
        let count = Arc::clone(&prompts);
        let runner = Box::new(move |program: &str, args: &[&str]| {
            let message = match (program, args[0]) {
                ("/sbin/route", _) => "interface: utun5",
                ("/usr/sbin/scutil", "--nwi") => "Network interfaces: utun5 en0",
                (_, "-listnetworkserviceorder") => ORDER,
                (_, "-getdnsservers") => {
                    if dns.load(Ordering::SeqCst) {
                        "114.114.114.114"
                    } else {
                        "10.0.0.1"
                    }
                }
                (_, "-setdnsservers") => {
                    assert_eq!(args[1], "Office Wi-Fi");
                    dns.store(args[2] == "114.114.114.114", Ordering::SeqCst);
                    ""
                }
                (_, "-getwebproxy") => {
                    if web.load(Ordering::SeqCst) {
                        OURS
                    } else {
                        DISABLED
                    }
                }
                (_, "-getsecurewebproxy") => OURS,
                (_, "-getsocksfirewallproxy" | "-getautoproxyurl") => "Enabled: No",
                (_, "-setwebproxystate") => {
                    web.store(args[2] == "on", Ordering::SeqCst);
                    ""
                }
                (_, "-setsecurewebproxystate") => return Ok(output(14, "")),
                ("/usr/bin/osascript", _) => {
                    assert!(dns.load(Ordering::SeqCst));
                    assert!(!web.load(Ordering::SeqCst));
                    count.fetch_add(1, Ordering::SeqCst);
                    return Ok(output(1, "User canceled. (-128)"));
                }
                _ => bail!("unexpected command: {args:?}"),
            };
            Ok(output(0, message))
        });
        let mut previous = Some("Office Wi-Fi".to_owned());
        let result = MOCK_COMMAND
            .scope(runner, sync_settings(&path, &mut previous, Some(&off()), Some(true)))
            .await;
        assert!(result.is_err_and(|err| err.to_string().contains("取消管理员授权")));
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
        assert_eq!(previous.as_deref(), Some("Office Wi-Fi"));
        assert!(!public.load(Ordering::SeqCst));
        assert!(http.load(Ordering::SeqCst));
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn successful_command_without_dns_change_fails_verification() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dns.json");
        let runner = Box::new(|_: &str, args: &[&str]| {
            Ok(output(
                0,
                match args[0] {
                    "-n" => "interface: en0",
                    "-listnetworkserviceorder" => ORDER,
                    "-getdnsservers" => "10.0.0.1",
                    "-setdnsservers" => "",
                    _ => bail!("unexpected command: {args:?}"),
                },
            ))
        });
        let result = MOCK_COMMAND
            .scope(runner, sync_settings(&path, &mut None, None, Some(true)))
            .await;
        assert!(result.is_err_and(|err| err.to_string().contains("DNS 设置未生效")));
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_after_switching_networks_preserves_foreign_proxy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dns.json");
        let enabled = Arc::new(AtomicBool::new(true));
        let wifi = Arc::clone(&enabled);
        let runner = Box::new(move |_: &str, args: &[&str]| {
            Ok(output(
                0,
                match args[0] {
                    "-n" => "interface: en4",
                    "-listnetworkserviceorder" => ORDER,
                    "-getsocksfirewallproxy" if args[1] == "Ethernet" => "Enabled: Yes\nServer: 127.0.0.1\nPort: 8080",
                    "-getsocksfirewallproxy" if wifi.load(Ordering::SeqCst) => OURS,
                    "-setsocksfirewallproxystate" => {
                        assert_eq!(args[1..], ["Office Wi-Fi", "off"]);
                        wifi.store(false, Ordering::SeqCst);
                        ""
                    }
                    flag if flag.starts_with("-get") => "Enabled: No",
                    _ => bail!("unexpected command: {args:?}"),
                },
            ))
        });
        let mut previous = Some("Office Wi-Fi".to_owned());
        MOCK_COMMAND
            .scope(runner, sync_settings(&path, &mut previous, Some(&off()), Some(false)))
            .await?;
        assert!(previous.is_none());
        assert!(!enabled.load(Ordering::SeqCst));
        Ok(())
    }
}
