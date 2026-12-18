use clash_verge_logging::{Type, logging};

/// Resolve DNS from the final validated configuration, including any DNS override.
/// This must finish before publishing a new TUN configuration to the core.
#[cfg(target_os = "macos")]
pub(crate) async fn sync_runtime(mode_change: bool) -> anyhow::Result<()> {
    use crate::{config::Config, core::sysopt::Sysopt, utils::macos_network};
    let runtime = Config::runtime().await.latest_arc();
    let public_dns = runtime.config.as_ref().is_some_and(macos_network::needs_dns);
    let result = if mode_change {
        Sysopt::global().update_network(Some(public_dns)).await
    } else {
        macos_network::sync(None, Some(public_dns)).await
    };
    result.map_err(|err| {
        let action = if public_dns {
            "设置 TUN 的系统 DNS"
        } else {
            "恢复系统 DNS"
        };
        anyhow::anyhow!("{action}或切换代理失败：{err:#}")
    })
}

/// 跨平台清理/刷新系统 DNS 状态与缓存（供一键修复使用）
#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(clippy::unused_async))]
pub async fn flush_system_dns() {
    #[cfg(target_os = "macos")]
    {
        // The mode switch owns DNS restoration. A cache flush must not undo an active TUN.
        match tokio::process::Command::new("/usr/bin/dscacheutil")
            .arg("-flushcache")
            .status()
            .await
        {
            Ok(status) if status.success() => {
                logging!(info, Type::Network, "flushed macOS DNS cache successfully");
            }
            Ok(status) => {
                logging!(
                    warn,
                    Type::Network,
                    "dscacheutil -flushcache exited with: {:?}",
                    status.code()
                );
            }
            Err(err) => {
                logging!(warn, Type::Network, "failed to flush macOS DNS cache: {err}");
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        match tokio::process::Command::new("ipconfig")
            .arg("/flushdns")
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .await
        {
            Ok(status) if status.success() => {
                logging!(info, Type::Network, "flushed Windows DNS cache successfully");
            }
            Ok(status) => {
                logging!(
                    warn,
                    Type::Network,
                    "ipconfig /flushdns exited with: {:?}",
                    status.code()
                );
            }
            Err(err) => {
                logging!(warn, Type::Network, "failed to flush Windows DNS cache: {err}");
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        logging!(debug, Type::Network, "flush_system_dns noop on this platform");
    }
}
