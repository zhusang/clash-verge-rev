use clash_verge_logging::{Type, logging};

pub async fn set_public_dns(dns_server: String) {
    use crate::{core::handle, utils::dirs};
    use tauri_plugin_shell::ShellExt as _;
    let app_handle = handle::Handle::app_handle();

    logging!(info, Type::Config, "try to set system dns");
    let resource_dir = match dirs::app_resources_dir() {
        Ok(dir) => dir,
        Err(e) => {
            logging!(error, Type::Config, "Failed to get resource directory: {}", e);
            return;
        }
    };
    let script = resource_dir.join("set_dns.sh");
    if !script.exists() {
        logging!(error, Type::Config, "set_dns.sh not found");
        return;
    }
    let script = script.to_string_lossy().into_owned();
    match app_handle
        .shell()
        .command("bash")
        .args([script, dns_server])
        .current_dir(resource_dir)
        .status()
        .await
    {
        Ok(status) => {
            if status.success() {
                logging!(info, Type::Config, "set system dns successfully");
            } else {
                let code = status.code().unwrap_or(-1);
                logging!(error, Type::Config, "set system dns failed: {code}");
            }
        }
        Err(err) => {
            logging!(error, Type::Config, "set system dns failed: {err}");
        }
    }
}

#[cfg(target_os = "macos")]
pub async fn restore_public_dns() {
    use crate::{core::handle, utils::dirs};
    use tauri_plugin_shell::ShellExt as _;
    let app_handle = handle::Handle::app_handle();
    logging!(info, Type::Config, "try to unset system dns");
    let resource_dir = match dirs::app_resources_dir() {
        Ok(dir) => dir,
        Err(e) => {
            logging!(error, Type::Config, "Failed to get resource directory: {}", e);
            return;
        }
    };
    let script = resource_dir.join("unset_dns.sh");
    if !script.exists() {
        logging!(error, Type::Config, "unset_dns.sh not found");
        return;
    }
    let script = script.to_string_lossy().into_owned();
    match app_handle
        .shell()
        .command("bash")
        .args([script])
        .current_dir(resource_dir)
        .status()
        .await
    {
        Ok(status) => {
            if status.success() {
                logging!(info, Type::Config, "unset system dns successfully");
            } else {
                let code = status.code().unwrap_or(-1);
                logging!(error, Type::Config, "unset system dns failed: {code}");
            }
        }
        Err(err) => {
            logging!(error, Type::Config, "unset system dns failed: {err}");
        }
    }
}

/// 跨平台清理/刷新系统 DNS 状态与缓存（供一键修复使用）
#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(clippy::unused_async))]
pub async fn flush_system_dns() {
    #[cfg(target_os = "macos")]
    {
        restore_public_dns().await;
        match tokio::process::Command::new("dscacheutil")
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
