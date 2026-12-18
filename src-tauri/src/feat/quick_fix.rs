use crate::{
    config::{CONFIG_UPDATE_LOCK, Config, IVerge},
    core::{CoreManager, handle, manager::ConfigUpdate},
    feat,
    utils::resolve::dns,
};
use anyhow::Result;
use clash_verge_logging::{Type, logging};
use futures::future::select_ok;
use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig as _};
use serde::Serialize;
use smartstring::alias::String as SmartString;
use socket2::{Domain, Protocol, SockAddr, Socket, Type as SockType};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::OnceLock,
    time::Duration,
};
use tokio::{net::TcpStream, sync::Mutex, time::timeout};

/// 直连连通性探测目标（纯 IP，避免依赖系统 DNS）
const DIRECT_PROBE_TARGETS: &[SocketAddr] = &[
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(223, 5, 5, 5), 443)),
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(119, 29, 29, 29), 53)),
];

/// 端到端（DNS + TCP）探测目标，用于验证 TUN 接管后整体链路是否真正可用
const E2E_PROBE_HOSTS: &[(&str, u16)] = &[("alidns.com", 443), ("www.baidu.com", 443)];

const DIRECT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const E2E_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 防止并发重复触发一键修复导致状态互相踩踏
static QUICK_FIX_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuickFixStatus {
    Ok,
    InterfaceSwitched,
    FallbackToSysproxy,
    NoNetwork,
    PartialProfileFailed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct QuickFixResult {
    pub status: QuickFixStatus,
    pub interface_name: Option<String>,
    pub message: Option<String>,
}

struct HealOutcome {
    default_route_healthy: bool,
    tun_temporarily_disabled: bool,
    switched_interface: Option<String>,
    no_network: bool,
}

/// 一键修复主入口（跨平台：macOS / Windows / Linux）
pub async fn quick_fix(profile_uid: Option<String>) -> Result<QuickFixResult> {
    let lock = QUICK_FIX_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().await;

    logging!(info, Type::Network, "[一键修复] 开始执行网络与内核诊断修复");

    let was_tun_enabled = Config::verge().await.latest_arc().enable_tun_mode.unwrap_or(false);
    let had_pinned_iface = Config::clash().await.latest_arc().get_interface_name();
    let profile_uid = profile_uid.filter(|s| !s.trim().is_empty());

    let heal = diagnose_and_heal_network(was_tun_enabled, had_pinned_iface.as_deref()).await?;
    if heal.no_network {
        return Ok(QuickFixResult {
            status: QuickFixStatus::NoNetwork,
            interface_name: None,
            message: None,
        });
    }

    let profile_err = update_profile_and_restart_core(
        profile_uid.as_deref(),
        heal.default_route_healthy,
        was_tun_enabled,
        heal.tun_temporarily_disabled,
    )
    .await?;

    handle::Handle::refresh_clash();
    handle::Handle::refresh_verge();

    if was_tun_enabled && !verify_tun_or_fallback().await? {
        return Ok(QuickFixResult {
            status: QuickFixStatus::FallbackToSysproxy,
            interface_name: heal.switched_interface,
            message: profile_err,
        });
    }

    Ok(build_final_result(heal.switched_interface, profile_err))
}

async fn diagnose_and_heal_network(was_tun_enabled: bool, had_pinned_iface: Option<&str>) -> Result<HealOutcome> {
    let initial_healthy = probe_end_to_end(E2E_PROBE_TIMEOUT).await;
    logging!(
        info,
        Type::Network,
        "[一键修复] 初始检测结果: healthy={}, tun={}, pinned_iface={:?}",
        initial_healthy,
        was_tun_enabled,
        had_pinned_iface
    );

    if initial_healthy {
        return Ok(HealOutcome {
            default_route_healthy: true,
            tun_temporarily_disabled: false,
            switched_interface: None,
            no_network: false,
        });
    }

    // 1. 先止血：关闭可能异常的 TUN + 清理/刷新系统 DNS
    let mut tun_temporarily_disabled = false;
    if was_tun_enabled {
        logging!(info, Type::Network, "[一键修复] 检测到网络异常，临时关闭 TUN 模式止血");
        let disable_tun = IVerge {
            enable_tun_mode: Some(false),
            ..IVerge::default()
        };
        if let Err(err) = feat::patch_verge(&disable_tun, false).await {
            logging!(warn, Type::Network, "[一键修复] 临时关闭 TUN 失败: {err}");
        } else {
            tun_temporarily_disabled = true;
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    }

    dns::flush_system_dns().await;

    // 2. 探测默认路由直连是否恢复
    if probe_direct_default(DIRECT_PROBE_TIMEOUT).await {
        logging!(info, Type::Network, "[一键修复] 止血后默认路由直连已恢复");
        if had_pinned_iface.is_some() {
            logging!(
                info,
                Type::Network,
                "[一键修复] 清除旧的固定出站网卡 {:?}，恢复 auto-detect-interface",
                had_pinned_iface
            );
            apply_outbound_interface(None).await?;
        }
        return Ok(HealOutcome {
            default_route_healthy: true,
            tun_temporarily_disabled,
            switched_interface: None,
            no_network: false,
        });
    }

    // 3. 默认路由不通时，并发探测所有候选物理网卡
    logging!(
        info,
        Type::Network,
        "[一键修复] 默认路由仍不可用，开始逐个物理网卡绑定探测"
    );
    if let Some(good_iface) = probe_working_interface(DIRECT_PROBE_TIMEOUT).await {
        logging!(
            info,
            Type::Network,
            "[一键修复] 探测到可用物理网卡: {}, 自动绑定为出站网卡",
            good_iface
        );
        apply_outbound_interface(Some(&good_iface)).await?;
        return Ok(HealOutcome {
            default_route_healthy: false,
            tun_temporarily_disabled,
            switched_interface: Some(good_iface),
            no_network: false,
        });
    }

    logging!(warn, Type::Network, "[一键修复] 所有物理网卡均无法连通外网");
    if tun_temporarily_disabled {
        let restore_tun = IVerge {
            enable_tun_mode: Some(true),
            ..IVerge::default()
        };
        let _ = feat::patch_verge(&restore_tun, false).await;
    }

    Ok(HealOutcome {
        default_route_healthy: false,
        tun_temporarily_disabled: false,
        switched_interface: None,
        no_network: true,
    })
}

/// 更新订阅并重建内核：
/// - 默认路由健康时先更新订阅再统一重启核心（少一次重载）
/// - 刚切换物理网卡时先重启核心让核心从可用网卡出站，再借核心更新订阅
async fn update_profile_and_restart_core(
    profile_uid: Option<&str>,
    default_route_healthy: bool,
    was_tun_enabled: bool,
    tun_temporarily_disabled: bool,
) -> Result<Option<String>> {
    let mut profile_err = None;

    if default_route_healthy {
        if let Some(uid) = profile_uid {
            let smart_uid = SmartString::from(uid);
            if let Err(err) = feat::update_profile_strict(&smart_uid, false).await {
                logging!(warn, Type::Network, "[一键修复] 订阅更新失败: {err}");
                profile_err = Some(err.to_string());
            }
        }
        restore_tun_and_restart(was_tun_enabled, tun_temporarily_disabled).await?;
    } else {
        restore_tun_and_restart(was_tun_enabled, tun_temporarily_disabled).await?;
        if let Some(uid) = profile_uid {
            let smart_uid = SmartString::from(uid);
            if let Err(err) = feat::update_profile_strict(&smart_uid, true).await {
                logging!(warn, Type::Network, "[一键修复] 切换网卡后订阅更新仍失败: {err}");
                profile_err = Some(err.to_string());
            }
        }
    }

    Ok(profile_err)
}

/// 验证重建后的 TUN 是否端到端可用；若两次均不通则自动降级为系统代理并返回 `Ok(false)`
async fn verify_tun_or_fallback() -> Result<bool> {
    tokio::time::sleep(Duration::from_millis(800)).await;
    if probe_end_to_end(E2E_PROBE_TIMEOUT).await {
        return Ok(true);
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    if probe_end_to_end(E2E_PROBE_TIMEOUT).await {
        return Ok(true);
    }

    logging!(
        warn,
        Type::Network,
        "[一键修复] 重建 TUN 后端到端验证仍不通，自动降级为系统代理模式"
    );
    let fallback_patch = IVerge {
        enable_tun_mode: Some(false),
        enable_system_proxy: Some(true),
        ..IVerge::default()
    };
    feat::patch_verge(&fallback_patch, false).await?;
    dns::flush_system_dns().await;
    handle::Handle::refresh_verge();
    Ok(false)
}

fn build_final_result(switched_interface: Option<String>, profile_err: Option<String>) -> QuickFixResult {
    if let Some(err_msg) = profile_err {
        return QuickFixResult {
            status: QuickFixStatus::PartialProfileFailed,
            interface_name: switched_interface,
            message: Some(err_msg),
        };
    }

    if let Some(iface) = switched_interface {
        return QuickFixResult {
            status: QuickFixStatus::InterfaceSwitched,
            interface_name: Some(iface),
            message: None,
        };
    }

    QuickFixResult {
        status: QuickFixStatus::Ok,
        interface_name: None,
        message: None,
    }
}

async fn apply_outbound_interface(iface: Option<&str>) -> Result<()> {
    Config::clash().await.edit_draft(|d| d.set_outbound_interface(iface));
    Config::clash().await.apply();
    let clash_data = Config::clash().await.data_arc();
    clash_data.save_config().await?;
    handle::Handle::refresh_clash();
    Ok(())
}

async fn restore_tun_and_restart(was_tun_enabled: bool, tun_temporarily_disabled: bool) -> Result<()> {
    if was_tun_enabled && tun_temporarily_disabled {
        logging!(info, Type::Network, "[一键修复] 恢复开启 TUN 模式");
        let enable_tun = IVerge {
            enable_tun_mode: Some(true),
            ..IVerge::default()
        };
        feat::patch_verge(&enable_tun, false).await?;
        return CoreManager::global().restart_core().await;
    }
    let _settings = CONFIG_UPDATE_LOCK.lock().await;
    CoreManager::global()
        .update_settings(ConfigUpdate {
            restart: true,
            ..ConfigUpdate::default()
        })
        .await
}

/// 并发探测默认路由下的纯 IP TCP 连通性
async fn probe_direct_default(dur: Duration) -> bool {
    let tasks: Vec<_> = DIRECT_PROBE_TARGETS
        .iter()
        .copied()
        .map(|addr| {
            Box::pin(async move {
                match timeout(dur, TcpStream::connect(addr)).await {
                    Ok(Ok(_)) => Ok(()),
                    _ => Err(()),
                }
            })
        })
        .collect();

    select_ok(tasks).await.is_ok()
}

/// 并发探测端到端链路（系统 DNS 解析 + TCP 握手）
async fn probe_end_to_end(dur: Duration) -> bool {
    let tasks: Vec<_> = E2E_PROBE_HOSTS
        .iter()
        .copied()
        .map(|(host, port)| {
            Box::pin(async move {
                match timeout(dur, TcpStream::connect((host, port))).await {
                    Ok(Ok(_)) => Ok(()),
                    _ => Err(()),
                }
            })
        })
        .collect();

    select_ok(tasks).await.is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateInterface {
    name: String,
    index: u32,
    ipv4: Ipv4Addr,
}

/// 判断是否为有效的物理/常规出站 IPv4 地址（排除回环、链路本地、Fake-IP 段）
const fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() || ip.is_broadcast() {
        return false;
    }
    // 排除 Clash Fake-IP / RFC2544 基准测试网段 (198.18.0.0/15)
    let octets = ip.octets();
    !(octets[0] == 198 && (octets[1] == 18 || octets[1] == 19))
}

/// 按平台特征过滤虚拟网卡，避免误绑定到 TUN / Hyper-V / VMware / 桥接等接口
fn is_virtual_interface_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }

    #[cfg(target_os = "macos")]
    {
        const MAC_VIRTUAL_PREFIXES: &[&str] = &[
            "lo", "utun", "awdl", "llw", "bridge", "anpi", "gif", "stf", "ap", "ipsec", "ppp", "vmnet", "vmenet",
        ];
        MAC_VIRTUAL_PREFIXES.iter().any(|p| lower.starts_with(p))
    }

    #[cfg(target_os = "windows")]
    {
        const WIN_VIRTUAL_KEYWORDS: &[&str] = &[
            "loopback",
            "wintun",
            "mihomo",
            "meta",
            "clash",
            "vethernet",
            "vmware",
            "virtualbox",
            "vbox",
            "zerotier",
            "tailscale",
            "wireguard",
            "openvpn",
            "tap-",
            "tun",
            "hyper-v",
            "wsl",
            "docker",
            "npcap",
        ];
        WIN_VIRTUAL_KEYWORDS.iter().any(|kw| lower.contains(kw))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        const LINUX_VIRTUAL_PREFIXES: &[&str] = &[
            "lo",
            "tun",
            "tap",
            "utun",
            "wg",
            "docker",
            "br-",
            "veth",
            "virbr",
            "vmnet",
            "tailscale",
            "zt",
            "meta",
        ];
        LINUX_VIRTUAL_PREFIXES.iter().any(|p| lower.starts_with(p))
    }
}

fn filter_candidate_interfaces(interfaces: Vec<NetworkInterface>) -> Vec<CandidateInterface> {
    let mut candidates = Vec::new();
    for iface in interfaces {
        if iface.internal || is_virtual_interface_name(&iface.name) {
            continue;
        }
        let ipv4 = iface.addr.iter().find_map(|addr| match addr {
            Addr::V4(v4) if is_usable_ipv4(v4.ip) => Some(v4.ip),
            _ => None,
        });
        if let Some(ip) = ipv4 {
            candidates.push(CandidateInterface {
                name: iface.name,
                index: iface.index,
                ipv4: ip,
            });
        }
    }
    candidates
}

/// 并发在所有候选物理网卡上绑定接口探测，返回首个能连通公网的网卡名称
async fn probe_working_interface(dur: Duration) -> Option<String> {
    let interfaces = match NetworkInterface::show() {
        Ok(list) => list,
        Err(err) => {
            logging!(warn, Type::Network, "[一键修复] 枚举网络接口失败: {err}");
            return None;
        }
    };

    let candidates = filter_candidate_interfaces(interfaces);
    if candidates.is_empty() {
        logging!(warn, Type::Network, "[一键修复] 未找到带有效 IPv4 的候选物理网卡");
        return None;
    }

    logging!(
        info,
        Type::Network,
        "[一键修复] 候选物理网卡: {:?}",
        candidates
            .iter()
            .map(|c| (&c.name, c.index, c.ipv4))
            .collect::<Vec<_>>()
    );

    let tasks: Vec<_> = candidates
        .into_iter()
        .map(|cand| {
            Box::pin(async move {
                let res = tokio::task::spawn_blocking(move || {
                    let ok = probe_single_interface(&cand, dur);
                    (cand.name, ok)
                })
                .await;
                match res {
                    Ok((name, true)) => Ok(name),
                    _ => Err(()),
                }
            })
        })
        .collect();

    select_ok(tasks).await.ok().map(|(name, _)| name)
}

fn bind_socket_to_interface(socket: &Socket, cand: &CandidateInterface) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(idx) = std::num::NonZeroU32::new(cand.index)
        && let Err(err) = socket.bind_device_by_index_v4(Some(idx))
    {
        logging!(
            debug,
            Type::Network,
            "[一键修复] bind_device_by_index_v4({}, idx={}) 失败: {err}",
            cand.name,
            cand.index
        );
    }

    #[cfg(target_os = "windows")]
    if cand.index != 0 {
        use std::os::windows::io::AsRawSocket as _;
        use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP, SOCKET, setsockopt};

        // MSDN 要求 IP_UNICAST_IF 传入网络字节序（big-endian）的接口索引
        let iface_be = cand.index.to_be();
        let raw_sock = socket.as_raw_socket() as SOCKET;
        let ret = unsafe {
            setsockopt(
                raw_sock,
                IPPROTO_IP,
                IP_UNICAST_IF,
                (&raw const iface_be).cast(),
                size_of::<u32>() as i32,
            )
        };
        if ret != 0 {
            logging!(
                debug,
                Type::Network,
                "[一键修复] Windows IP_UNICAST_IF({}, idx={}) 失败, ret={ret}",
                cand.name,
                cand.index
            );
        }
    }

    let local_addr = SockAddr::from(SocketAddrV4::new(cand.ipv4, 0));
    let _ = socket.bind(&local_addr);
}

fn probe_single_interface(cand: &CandidateInterface, dur: Duration) -> bool {
    for &target in DIRECT_PROBE_TARGETS {
        let Ok(socket) = Socket::new(Domain::IPV4, SockType::STREAM, Some(Protocol::TCP)) else {
            continue;
        };

        bind_socket_to_interface(&socket, cand);

        if socket.connect_timeout(&SockAddr::from(target), dur).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{QuickFixStatus, build_final_result, filter_candidate_interfaces, is_usable_ipv4};
    use crate::config::IClashTemp;
    use network_interface::{Addr, NetworkInterface, V4IfAddr};
    use std::net::Ipv4Addr;

    fn mock_iface(name: &str, index: u32, ip: Ipv4Addr, internal: bool) -> NetworkInterface {
        NetworkInterface {
            name: name.to_string(),
            mac_addr: None,
            addr: vec![Addr::V4(V4IfAddr {
                ip,
                broadcast: None,
                netmask: None,
            })],
            index,
            internal,
        }
    }

    #[test]
    fn test_is_usable_ipv4() {
        assert!(!is_usable_ipv4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::new(198, 19, 255, 1)));
        assert!(!is_usable_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(is_usable_ipv4(Ipv4Addr::new(192, 168, 1, 100)));
        assert!(is_usable_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
    }

    #[test]
    fn test_filter_candidate_interfaces_excludes_virtual_internal_and_fake_ip() {
        let fake = mock_iface("en0", 1, Ipv4Addr::new(198, 18, 0, 1), false);
        let loopback = mock_iface("en1", 2, Ipv4Addr::new(127, 0, 0, 1), false);
        let internal = mock_iface("en2", 5, Ipv4Addr::new(192, 168, 1, 9), true);
        let good = mock_iface("WLAN", 3, Ipv4Addr::new(192, 168, 3, 12), false);
        #[cfg(target_os = "windows")]
        let virt = mock_iface("vEthernet (WSL)", 4, Ipv4Addr::new(172, 20, 0, 1), false);
        #[cfg(target_os = "macos")]
        let virt = mock_iface("utun4", 4, Ipv4Addr::new(10, 8, 0, 2), false);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let virt = mock_iface("docker0", 4, Ipv4Addr::new(172, 17, 0, 1), false);

        let res = filter_candidate_interfaces(vec![fake, loopback, internal, virt, good]);
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].name, "WLAN");
        assert_eq!(res[0].ipv4, Ipv4Addr::new(192, 168, 3, 12));
    }

    #[test]
    fn test_clash_set_and_clear_outbound_interface() {
        let mut clash = IClashTemp::template();
        assert_eq!(clash.get_interface_name(), None);

        clash.set_outbound_interface(Some("en0"));
        assert_eq!(clash.get_interface_name().as_deref(), Some("en0"));
        assert_eq!(
            clash
                .0
                .get("tun")
                .and_then(|v| v.as_mapping())
                .and_then(|m| m.get("auto-detect-interface"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );

        clash.set_outbound_interface(None);
        assert_eq!(clash.get_interface_name(), None);
        assert_eq!(
            clash
                .0
                .get("tun")
                .and_then(|v| v.as_mapping())
                .and_then(|m| m.get("auto-detect-interface"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn test_build_final_result_priority() {
        let res = build_final_result(Some("en0".into()), Some("fetch err".into()));
        assert_eq!(res.status, QuickFixStatus::PartialProfileFailed);
        assert_eq!(res.interface_name.as_deref(), Some("en0"));
        assert_eq!(res.message.as_deref(), Some("fetch err"));

        let res = build_final_result(Some("en0".into()), None);
        assert_eq!(res.status, QuickFixStatus::InterfaceSwitched);
        assert_eq!(res.interface_name.as_deref(), Some("en0"));

        let res = build_final_result(None, None);
        assert_eq!(res.status, QuickFixStatus::Ok);
    }
}
