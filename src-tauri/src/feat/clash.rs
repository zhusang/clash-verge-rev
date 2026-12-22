use crate::{
    config::Config,
    core::{CoreManager, handle, tray},
    feat::prepare_exit,
    process::AsyncHandler,
};
use clash_verge_logging::{Type, logging};
use serde_yaml_ng::{Mapping, Value};
use smartstring::alias::String;

/// Restart the Clash core
pub async fn restart_clash_core() {
    match CoreManager::global().restart_core().await {
        Ok(_) => {
            handle::Handle::refresh_clash();
            handle::Handle::notice_message("set_config::ok", "ok");
        }
        Err(err) => {
            handle::Handle::notice_message("set_config::error", format!("{err}"));
            logging!(error, Type::Core, "{err}");
        }
    }
}

/// Restart the application
pub async fn restart_app() {
    logging!(debug, Type::System, "启动重启应用流程");
    if prepare_exit().await {
        handle::Handle::app_handle().request_restart();
    }
}

fn after_change_clash_mode() {
    AsyncHandler::spawn(move || async {
        let mihomo = handle::Handle::mihomo().await;
        match mihomo.get_connections().await {
            Ok(connections) => {
                if let Some(connections_array) = connections.connections {
                    for connection in connections_array {
                        let _ = mihomo.close_connection(&connection.id).await;
                    }
                    drop(mihomo);
                }
            }
            Err(err) => {
                logging!(error, Type::Core, "Failed to get connections: {err}");
            }
        }
    });
}

use tauri_plugin_mihomo::models::{ClashMode, Proxies, ProxyType};

fn global_target<'a>(proxies: &'a Proxies, saved: Option<&str>) -> Option<&'a str> {
    let global = proxies.proxies.get("GLOBAL")?;
    let choices = global.all.as_ref()?;
    let current = global.now.as_deref()?;
    if let Some(saved) = saved {
        return choices
            .iter()
            .find(|n| n.as_str() == saved && saved != current)
            .map(|n| n.as_str());
    }
    if !matches!(current, "DIRECT" | "REJECT") {
        return None;
    }
    let mut node = None;
    for name in choices {
        if matches!(
            name.as_str(),
            "GLOBAL" | "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
        ) {
            continue;
        }
        let Some(entry) = proxies.proxies.get(name) else {
            continue;
        };
        if entry.hidden == Some(true) {
            continue;
        }
        match entry.proxy_type {
            ProxyType::Selector | ProxyType::URLTest | ProxyType::Fallback | ProxyType::LoadBalance => {
                if entry.all.as_ref().is_some_and(|all| !all.is_empty()) {
                    return Some(name.as_str());
                }
            }
            ProxyType::Direct
            | ProxyType::Reject
            | ProxyType::RejectDrop
            | ProxyType::Compatible
            | ProxyType::Pass
            | ProxyType::PassRule
            | ProxyType::Dns
            | ProxyType::Unknown => {}
            _ if entry.all.is_none() && entry.alive => {
                node.get_or_insert(name.as_str());
            }
            _ => {}
        }
    }
    node
}

// Called with CONFIG_UPDATE_LOCK held, including after a profile change. A saved
// DIRECT/REJECT is intentional. Never infer user intent from a new core's defaults.
async fn select_global_exit() -> anyhow::Result<()> {
    let profiles = Config::profiles().await.latest_arc();
    let saved = profiles
        .current
        .as_ref()
        .and_then(|uid| profiles.get_item(uid).ok())
        .and_then(|item| item.selected.as_ref())
        .and_then(|entries| entries.iter().find(|v| v.name.as_deref() == Some("GLOBAL")))
        .and_then(|v| v.now.as_deref());
    let mihomo = handle::Handle::mihomo().await;
    let proxies = mihomo.get_proxies().await?;
    if let Some(target) = global_target(&proxies, saved) {
        mihomo.select_node_for_group("GLOBAL", target).await?;
    }
    Ok(())
}

fn restorable_node<'a>(proxies: &Proxies, choice: &'a crate::config::PrfSelected) -> Option<(&'a str, &'a str)> {
    let group = choice.name.as_deref()?;
    let name = choice.now.as_deref()?;
    let policy = proxies.proxies.get(group)?;
    if group == "GLOBAL"
        || policy.now.as_deref() == Some(name)
        || !matches!(
            policy.proxy_type,
            ProxyType::Selector | ProxyType::Fallback | ProxyType::URLTest | ProxyType::LoadBalance
        )
        || !policy.all.as_ref()?.iter().any(|item| item == name)
    {
        return None;
    }
    Some((group, name))
}

async fn restore_current_selection(global_mode: bool) -> anyhow::Result<()> {
    let profiles = Config::profiles().await.data_arc();
    let selected = profiles
        .current
        .as_ref()
        .and_then(|uid| profiles.get_item(uid).ok())
        .and_then(|item| item.selected.as_deref())
        .unwrap_or_default();
    if selected.iter().any(|entry| entry.name.as_deref() != Some("GLOBAL")) {
        let mihomo = handle::Handle::mihomo().await;
        let proxies = mihomo.get_proxies().await?;
        for (group, name) in selected.iter().filter_map(|choice| restorable_node(&proxies, choice)) {
            if let Err(err) = mihomo.select_node_for_group(group, name).await {
                logging!(warn, Type::Core, "无法恢复订阅节点选择: {err}");
            }
        }
    }
    if global_mode {
        select_global_exit().await?;
    }
    Ok(())
}

pub(crate) fn refresh_profile_selection() {
    AsyncHandler::spawn(|| async {
        for _ in 0..12 {
            let restored = {
                let _settings = crate::config::CONFIG_UPDATE_LOCK.lock().await;
                if handle::Handle::global().is_exiting() {
                    return;
                }
                let clash = Config::clash().await.data_arc();
                let global_mode = clash
                    .0
                    .get("mode")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.eq_ignore_ascii_case("global"));
                restore_current_selection(global_mode).await.is_ok()
            };
            if restored {
                handle::Handle::refresh_clash();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        handle::Handle::notice_message("set_config::error", "无法恢复订阅节点选择，请检查当前代理组");
    });
}

pub async fn change_clash_mode(mode: String) -> anyhow::Result<()> {
    let result = set_clash_mode(&mode).await;
    // Always re-read actual core state after a rejected request or persistence error.
    handle::Handle::refresh_clash();
    tray::Tray::global().update_menu_and_icon().await;
    result
}

async fn set_clash_mode(mode: &str) -> anyhow::Result<()> {
    let _settings = crate::config::CONFIG_UPDATE_LOCK.lock().await;
    let mode = mode.to_ascii_lowercase();
    anyhow::ensure!(
        matches!(mode.as_str(), "rule" | "direct" | "global"),
        "不支持的代理模式"
    );
    if mode == "global" {
        select_global_exit().await?;
    }
    let mihomo = handle::Handle::mihomo().await;
    mihomo.patch_base_config(&serde_json::json!({"mode":mode})).await?;
    let actual = match mihomo.get_base_config().await?.mode {
        ClashMode::Global => "global",
        ClashMode::Rule => "rule",
        ClashMode::Direct => "direct",
    };
    anyhow::ensure!(actual == mode, "内核未切换到请求的代理模式");
    let mut mapping = Mapping::new();
    mapping.insert(Value::from("mode"), Value::from(actual));
    let clash = Config::clash().await;
    clash.edit_draft(|d| d.patch_config(&mapping));
    clash.apply();
    clash.data_arc().save_config().await?;
    if Config::verge().await.data_arc().auto_close_connection.unwrap_or(false) {
        after_change_clash_mode();
    }
    Ok(())
}

pub async fn change_clash_mode_from_menu(mode: String) {
    if let Err(err) = change_clash_mode(mode).await {
        handle::Handle::notice_message("set_config::error", err.to_string());
    }
}

/// Test delay to a URL through proxy.
/// HTTPS: measures TLS handshake time. HTTP: measures HEAD round-trip time.
pub async fn test_delay(url: String) -> anyhow::Result<u32> {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;
    use tokio::time::Instant;

    let parsed = tauri::Url::parse(&url)?;
    let is_https = parsed.scheme() == "https";
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid URL: no host"))?
        .to_string();
    let port = parsed.port().unwrap_or(if is_https { 443 } else { 80 });

    let verge = Config::verge().await.latest_arc();
    let proxy_enabled = verge.enable_system_proxy.unwrap_or(false) || verge.enable_tun_mode.unwrap_or(false);
    let proxy_port = if proxy_enabled {
        Some(match verge.verge_mixed_port {
            Some(p) => p,
            None => Config::clash().await.data_arc().get_mixed_port(),
        })
    } else {
        None
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        let start = Instant::now();

        if is_https {
            let stream = match proxy_port {
                Some(pp) => {
                    let mut s = TcpStream::connect(format!("127.0.0.1:{pp}")).await?;
                    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes())
                        .await?;
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await?;
                    if !std::str::from_utf8(&buf[..n]).unwrap_or("").contains("200") {
                        return Err(anyhow::anyhow!("Proxy CONNECT failed"));
                    }
                    s
                }
                None => TcpStream::connect(format!("{host}:{port}")).await?,
            };
            let root_store = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config =
                rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                    .with_safe_default_protocol_versions()?
                    .with_root_certificates(root_store)
                    .with_no_client_auth();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let server_name = rustls::pki_types::ServerName::try_from(host.as_str())
                .map_err(|_| anyhow::anyhow!("Invalid DNS name: {host}"))?
                .to_owned();
            connector.connect(server_name, stream).await?;
        } else {
            let (mut stream, req) = match proxy_port {
                Some(pp) => (
                    TcpStream::connect(format!("127.0.0.1:{pp}")).await?,
                    format!("HEAD {url} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
                ),
                None => (
                    TcpStream::connect(format!("{host}:{port}")).await?,
                    format!("HEAD / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
                ),
            };
            stream.write_all(req.as_bytes()).await?;
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await?;
        }

        // frontend treats 0 as timeout
        Ok((start.elapsed().as_millis() as u32).max(1))
    })
    .await
    .unwrap_or(Ok(10000u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri_plugin_mihomo::models::Proxy;

    fn proxy(name: &str, kind: ProxyType) -> Proxy {
        Proxy {
            all: None,
            expected_status: None,
            fixed: None,
            hidden: None,
            icon: None,
            now: None,
            test_url: None,
            id: None,
            alive: true,
            history: vec![],
            extra: Default::default(),
            name: name.into(),
            udp: false,
            uot: false,
            proxy_type: kind,
            xudp: false,
            tfo: false,
            mptcp: false,
            smux: false,
            interface: Default::default(),
            dialer_proxy: Default::default(),
            routing_mark: 0,
            provider_name: None,
        }
    }

    fn proxies(current: &str) -> Proxies {
        let mut global = proxy("GLOBAL", ProxyType::Selector);
        global.all = Some(
            ["DIRECT", "REJECT", "HK", "Hidden", "Proxy"]
                .into_iter()
                .map(Into::into)
                .collect(),
        );
        global.now = Some(current.into());
        let mut group = proxy("Proxy", ProxyType::Selector);
        group.all = Some(vec!["HK".into()]);
        let mut hidden = proxy("Hidden", ProxyType::URLTest);
        hidden.hidden = Some(true);
        hidden.all = group.all.clone();
        Proxies {
            proxies: [global, group, hidden, proxy("HK", ProxyType::Vmess)]
                .into_iter()
                .map(|p| (p.name.clone(), p))
                .collect(),
        }
    }

    #[test]
    fn only_restore_nodes_available_in_the_committed_profile() {
        let data = proxies("DIRECT");
        let mut choice = crate::config::PrfSelected {
            name: Some("Proxy".into()),
            now: Some("HK".into()),
        };
        assert_eq!(restorable_node(&data, &choice), Some(("Proxy", "HK")));
        choice.now = Some("missing".into());
        assert_eq!(restorable_node(&data, &choice), None);
        choice.name = Some("GLOBAL".into());
        choice.now = Some("Proxy".into());
        assert_eq!(restorable_node(&data, &choice), None);
    }

    #[test]
    fn global_defaults_prefer_visible_groups_then_live_nodes() {
        let mut data = proxies("DIRECT");
        assert_eq!(global_target(&data, None), Some("Proxy"));
        data.proxies.remove("Proxy");
        assert_eq!(global_target(&data, None), Some("HK"));
        data.proxies.remove("HK");
        assert_eq!(global_target(&data, None), None);
    }

    #[test]
    fn explicit_direct_and_reject_are_never_overridden() {
        assert_eq!(global_target(&proxies("DIRECT"), Some("DIRECT")), None);
        assert_eq!(global_target(&proxies("REJECT"), Some("REJECT")), None);
        assert_eq!(global_target(&proxies("HK"), None), None);
        assert_eq!(global_target(&proxies("HK"), Some("DIRECT")), Some("DIRECT"));
        assert_eq!(global_target(&proxies("DIRECT"), Some("missing")), None);
    }
}
