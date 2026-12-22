//! Windows service IPC v2.8.2. Only an authenticated session may change a running core.
use super::{bundle::collect_runtime_bundle, owner::current_owner_credentials};
use crate::{
    config::{Config, IVerge},
    core::logger::Logger,
    utils::dirs,
};
use anyhow::{Context as _, Result, ensure};
use clash_verge_service_ipc::{
    self as ipc,
    management::{self, CoreSource},
};
use compact_str::CompactString;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};

static SESSION: Mutex<Option<ipc::OwnerSessionProof>> = Mutex::new(None);

pub(super) fn clear_session() {
    *SESSION.lock() = None;
}

fn compatible(info: &ipc::ProtocolInfo) -> bool {
    info.build_version == ipc::VERSION
        && info.supports_client(ipc::ProtocolVersion::current(), ipc::MIN_REQUIRED_SERVICE_REVISION)
}

fn owned_registration(image: &str, install_dir: &Path, protected: &Path, marker: Option<&str>) -> bool {
    let image = image.trim();
    let image = image
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .unwrap_or(image);
    let legacy = install_dir.join(r"resources\clash-verge-service.exe");
    image.eq_ignore_ascii_case(&legacy.to_string_lossy())
        || (image.eq_ignore_ascii_case(&protected.to_string_lossy())
            && marker.is_some_and(|path| path.eq_ignore_ascii_case(&install_dir.to_string_lossy())))
}

/// DinoVPN and upstream share an SCM name. Never take ownership of a
/// registration just because its protocol or its executable name matches.
pub(super) fn check_registration(allow_missing: bool) -> Result<()> {
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
    };
    let machine = RegKey::predef(HKEY_LOCAL_MACHINE);
    let key = match machine.open_subkey(r"SYSTEM\CurrentControlSet\Services\clash_verge_service") {
        Ok(key) => key,
        Err(err) if allow_missing && err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let image: String = key.get_value("ImagePath")?;
    let marker: Option<String> = key.get_value("DinoVPNInstallDir").ok().or_else(|| {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\DinoVPN\Service")
            .ok()?
            .get_value("InstallDir")
            .ok()
    });
    let root: String = machine
        .open_subkey(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders")?
        .get_value("Common AppData")?;
    let protected = Path::new(&root).join(r"clash-verge-service\bin\clash-verge-service.exe");
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("缺少应用目录")?;
    ensure!(
        owned_registration(&image, dir, &protected, marker.as_deref()),
        "同名服务属于其他安装或归属不明，已保留现有服务"
    );
    Ok(())
}

pub(super) async fn check_version() -> Result<()> {
    check_registration(false)?;
    let response = ipc::get_version().await.context("请在设置中修复 Windows 服务")?;
    ensure!(
        response.code == 0 && response.data.as_ref().is_some_and(compatible),
        "Windows 服务版本不兼容，请在设置中修复服务"
    );
    Ok(())
}

// A failed or timed-out Start request may already have created a privileged
// process. Require a positive idle response before handing over to a sidecar.
pub(crate) async fn idle() -> bool {
    ipc::inspect_installation(&[])
        .await
        .is_ok_and(|status| compatible(&status.protocol) && !status.core_busy)
}

pub(crate) fn legacy_pipe_idle() -> bool {
    matches!(tokio::net::windows::named_pipe::ClientOptions::new().open(r"\\.\pipe\verge-mihomo"),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
}

pub(crate) async fn verify_approved_core(core: &str) -> Result<()> {
    ensure!(IVerge::VALID_CLASH_CORES.contains(&core), "不支持的内核");
    let path = std::env::current_exe()?.with_file_name(format!("{core}.exe"));
    let digest = tokio::task::spawn_blocking(move || management::sha256_file(&path)).await??;
    let requirements = [ipc::CoreRequirement {
        name: format!("{core}.exe"),
        sha256: Some(digest),
    }];
    let status = ipc::inspect_installation(&requirements).await?;
    ensure!(
        status.satisfies(&requirements),
        "服务中的内核与当前版本不一致，请修复 Windows 服务"
    );
    Ok(())
}

// Record only an explicit successful installation. NSIS also checks the product
// registration and the protected service ImagePath before upgrading it.
pub(crate) fn mark_installation(installed: bool) -> Result<()> {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(r"Software\DinoVPN\Service")?;
    if installed {
        let exe = std::env::current_exe()?;
        let dir = exe.parent().context("缺少应用目录")?;
        key.set_value("InstallDir", &dir.as_os_str())?;
    } else {
        let _ = key.delete_value("InstallDir");
    }
    Ok(())
}

fn core_source(path: &Path) -> Result<CoreSource> {
    let name = path.file_name().and_then(|v| v.to_str()).context("缺少内核文件名")?;
    ensure!(
        name.strip_suffix(".exe")
            .is_some_and(|name| IVerge::VALID_CLASH_CORES.contains(&name)),
        "不支持的内核"
    );
    Ok(CoreSource {
        name: name.to_owned(),
        path: path.to_owned(),
    })
}

fn install(cores: &[CoreSource], core_only: bool) -> Result<()> {
    let installer = dirs::service_path()?.with_file_name("clash-verge-service-install.exe");
    management::install(&installer, cores, core_only, None, "DinoVPN Service")
}

pub(super) fn install_service() -> Result<()> {
    check_registration(true)?;
    let exe = std::env::current_exe()?;
    let cores = IVerge::VALID_CLASH_CORES
        .iter()
        .map(|name| core_source(&exe.with_file_name(format!("{name}.exe"))))
        .collect::<Result<Vec<_>>>()?;
    install(&cores, false)?;
    clear_session();
    mark_installation(true)?;
    Ok(())
}

pub(crate) async fn stage_approved_core(binary: &Path) -> Result<()> {
    check_registration(false)?;
    let source = core_source(binary)?;
    tokio::task::spawn_blocking(move || install(&[source], true)).await?
}

async fn runtime(config_file: &Path) -> Result<ipc::RuntimeBundle> {
    let core = Config::verge().await.latest_arc().get_valid_clash_core();
    let path = std::env::current_exe()?.with_file_name(format!("{core}.exe"));
    let plan = collect_runtime_bundle(config_file).await?;
    Ok(ipc::RuntimeBundle {
        yaml: serde_yaml_ng::to_string(&plan.config)?,
        assets: plan
            .assets
            .into_iter()
            .map(|a| ipc::RuntimeAsset {
                source: a.source,
                destination: a.destination,
            })
            .collect(),
        remote_providers: plan
            .remote_providers
            .into_iter()
            .map(|p| ipc::RemoteProvider {
                destination: p.destination,
                url: p.url,
            })
            .collect(),
        core_path: core_source(&path)?.path.to_string_lossy().into_owned(),
    })
}

pub(super) async fn start_with_existing_service(config_file: &Path) -> Result<()> {
    let core = Config::verge().await.latest_arc().get_valid_clash_core();
    verify_approved_core(&core).await?;
    let credentials = current_owner_credentials()?;
    let mut token = [0u8; 32];
    getrandom::fill(&mut token).map_err(|_| anyhow::anyhow!("无法生成服务会话令牌"))?;
    let request = ipc::StartClashRequest {
        runtime: runtime(config_file).await?,
        proposed_session_token: hex::encode(token),
        macos_proxy: None,
    };
    let response = ipc::start_clash(&credentials, &request).await?;
    ensure!(
        response.code == 0,
        "服务拒绝启动内核 ({}), 请检查服务和内核版本",
        response.code
    );
    let result = response.data.context("服务未返回会话")?;
    *SESSION.lock() = Some(ipc::OwnerSessionProof {
        generation: result.session.generation,
        token: request.proposed_session_token,
    });
    if let Ok(config) = Logger::global().service_writer_config()
        && update_writer(&config).await.is_err()
    {
        clash_verge_logging::logging!(warn, clash_verge_logging::Type::Service, "无法更新服务日志配置");
    }
    Ok(())
}

pub(crate) async fn stage_runtime(path: &Path) -> Result<Option<PathBuf>> {
    let proof = SESSION.lock().clone().context("缺少服务会话")?;
    let response = ipc::stage_runtime(&current_owner_credentials()?, &proof, &runtime(path).await?).await?;
    ensure!(response.code == 0, "服务拒绝更新运行配置 ({})", response.code);
    match response.data.context("未收到服务配置路径")? {
        ipc::StageRuntimeOutcome::Staged { config_path } => Ok(Some(config_path.into())),
        ipc::StageRuntimeOutcome::RestartRequired { .. } => Ok(None),
    }
}

pub(crate) async fn update_writer(config: &ipc::WriterConfig) -> Result<()> {
    let Some(proof) = SESSION.lock().clone() else {
        return Ok(());
    };
    let result = ipc::update_writer(&current_owner_credentials()?, &proof, config).await?;
    ensure!(result.code == 0, "服务拒绝更新日志配置 ({})", result.code);
    Ok(())
}

pub(crate) async fn get_clash_logs_by_service() -> Result<Vec<CompactString>> {
    let response = ipc::get_clash_logs(&current_owner_credentials()?).await?;
    ensure!(response.code == 0, "服务拒绝读取日志 ({})", response.code);
    Ok(response.data.unwrap_or_default().into_iter().map(Into::into).collect())
}

pub(crate) async fn stop_core_by_service() -> Result<()> {
    // The installer may have already stopped the old service during a repair.
    let Some(proof) = SESSION.lock().clone() else {
        return Ok(());
    };
    let response = ipc::stop_clash(&current_owner_credentials()?, &proof).await?;
    ensure!(response.code == 0, "服务拒绝停止内核 ({})", response.code);
    clear_session();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_requires_matching_install_dir_or_legacy_service_path() {
        let app = Path::new(r"C:\Program Files\DinoVPN");
        let protected = Path::new(r"C:\ProgramData\clash-verge-service\bin\clash-verge-service.exe");
        assert!(owned_registration(
            r#""C:\Program Files\DinoVPN\resources\clash-verge-service.exe""#,
            app,
            protected,
            None
        ));
        assert!(owned_registration(
            &protected.to_string_lossy(),
            app,
            protected,
            app.to_str()
        ));
        assert!(!owned_registration(&protected.to_string_lossy(), app, protected, None));
        assert!(!owned_registration(
            &protected.to_string_lossy(),
            app,
            protected,
            Some(r"C:\Other")
        ));
        assert!(!owned_registration(
            r"C:\Other\resources\clash-verge-service.exe",
            app,
            protected,
            app.to_str()
        ));
    }

    #[test]
    fn requires_matching_release_and_protocol() {
        let mut info = ipc::ProtocolInfo::current();
        assert!(compatible(&info));
        info.build_version = "2.2.0".into();
        assert!(!compatible(&info));
        info = ipc::ProtocolInfo::current();
        info.protocol.revision = ipc::MIN_REQUIRED_SERVICE_REVISION - 1;
        assert!(!compatible(&info));
        info = ipc::ProtocolInfo::current();
        info.min_client_revision += 100;
        assert!(!compatible(&info));
    }
    #[test]
    fn only_approve_supported_core_names() {
        assert!(core_source(Path::new("verge-mihomo.exe")).is_ok());
        assert!(core_source(Path::new("verge-mihomo-alpha.exe")).is_ok());
        assert!(core_source(Path::new("other.exe")).is_err());
    }
}
