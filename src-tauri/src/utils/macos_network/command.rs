use anyhow::{Context as _, Result, bail, ensure};
use std::{process::Output, time::Duration};
use tokio::{process::Command, time::timeout};

const NETWORKSETUP: &str = "/usr/sbin/networksetup";
// The AppleScript is fixed. Only the pre-quoted networksetup commands are passed as data.
const AUTHORIZE: &str = r#"on run argv
    do shell script (item 1 of argv) with administrator privileges with prompt "DinoVPN 需要管理员授权才能修改网络代理或 DNS 设置。"
end run"#;

#[cfg(test)]
tokio::task_local! {
    pub(super) static MOCK_COMMAND: Box<dyn Fn(&str, &[&str]) -> Result<Output> + Send + Sync>;
}

async fn run(program: &str, args: &[&str], seconds: u64) -> Result<Output> {
    #[cfg(test)]
    if let Ok(result) = MOCK_COMMAND.try_with(|command| command(program, args)) {
        return result;
    }
    timeout(
        Duration::from_secs(seconds),
        Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| format!("{program} 超时"))?
    .with_context(|| format!("无法运行 {program}"))
}

fn details(output: &Output) -> String {
    format!(
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .trim()
    .to_owned()
}

pub(super) async fn read(args: &[&str]) -> Result<String> {
    let output = run(NETWORKSETUP, args, 5).await?;
    ensure!(
        output.status.success(),
        "读取 macOS 网络设置失败 ({}): {}",
        args[0],
        details(&output)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

pub(super) async fn default_interface() -> Result<String> {
    for args in [&["-n", "get", "default"][..], &["-n", "get", "-inet6", "default"][..]] {
        let output = run("/sbin/route", args, 5).await?;
        if output.status.success()
            && let Some(iface) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .find_map(|line| line.trim().strip_prefix("interface:"))
        {
            return Ok(iface.trim().to_owned());
        }
    }
    bail!("找不到 macOS 默认网络接口，请检查网络连接")
}

pub(super) async fn network_info() -> Result<String> {
    let output = run("/usr/sbin/scutil", &["--nwi"], 5).await?;
    ensure!(output.status.success(), "无法查询 macOS 活动网络接口");
    Ok(String::from_utf8(output.stdout)?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Write {
    flag: &'static str,
    args: Vec<String>,
}

impl Write {
    pub(super) fn new(flag: &'static str, service: &str, values: &[&str]) -> Self {
        Self {
            flag,
            args: std::iter::once(service)
                .chain(values.iter().copied())
                .map(str::to_owned)
                .collect(),
        }
    }

    pub(super) fn service(&self) -> &str {
        &self.args[0]
    }

    fn shell_command(&self) -> String {
        let mut command = format!("{NETWORKSETUP} {}", self.flag);
        for arg in &self.args {
            command.push_str(" '");
            command.push_str(&arg.replace('\'', "'\\''"));
            command.push('\'');
        }
        command
    }
}

fn needs_admin(code: Option<i32>, message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    code == Some(14)
        || message.contains("requires admin privileges")
        || message.contains("requires administrator privileges")
        || message.contains("admin privileges required")
        || message.contains("permission denied")
        || message.contains("operation not permitted")
}

async fn authorize(changes: &[Write]) -> Result<()> {
    let commands = changes
        .iter()
        .map(Write::shell_command)
        .collect::<Vec<_>>()
        .join(" && ");
    let output = run("/usr/bin/osascript", &["-e", AUTHORIZE, &commands], 120).await?;
    if !output.status.success() {
        let message = details(&output);
        if message.contains("(-128)") || message.contains("(-60006)") {
            bail!("已取消管理员授权，未完成网络设置")
        }
        bail!("macOS 管理员授权或网络设置失败: {message}")
    }
    Ok(())
}

/// Try without privileges first. One prompt covers all remaining writes of this change.
pub(super) async fn apply(changes: &[Write]) -> Result<()> {
    for (index, change) in changes.iter().enumerate() {
        let args: Vec<_> = std::iter::once(change.flag)
            .chain(change.args.iter().map(String::as_str))
            .collect();
        let output = run(NETWORKSETUP, &args, 5).await?;
        let message = details(&output);
        if needs_admin(output.status.code(), &message) {
            return authorize(&changes[index..]).await;
        }
        if output.status.success() && !message.contains("** Error:") {
            continue;
        }
        bail!("macOS 网络设置失败 ({}，{}): {message}", change.flag, output.status)
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn output(code: u8, message: &str) -> Output {
    #[cfg(windows)]
    let status = <std::process::ExitStatus as std::os::windows::process::ExitStatusExt>::from_raw(u32::from(code));
    #[cfg(unix)]
    let status = <std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(i32::from(code) << 8);
    Output {
        status,
        stdout: message.as_bytes().to_vec(),
        stderr: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn admin_retry_batches_changes_and_propagates_cancellation() {
        let writes = [
            Write::new("-setwebproxystate", "Wi-Fi", &["off"]),
            Write::new("-setdnsservers", "Wi-Fi", &["114.114.114.114"]),
        ];
        for cancel in [true, false] {
            let runner = Box::new(move |program: &str, args: &[&str]| {
                if program == NETWORKSETUP {
                    assert_eq!(args[0], "-setwebproxystate");
                    return Ok(output(14, "Command requires admin privileges."));
                }
                assert_eq!(program, "/usr/bin/osascript");
                assert_eq!(args[1], AUTHORIZE);
                assert!(args[2].contains("-setwebproxystate"));
                assert!(args[2].contains("-setdnsservers"));
                Ok(if cancel {
                    output(1, "User canceled. (-128)")
                } else {
                    output(0, "")
                })
            });
            let result = MOCK_COMMAND.scope(runner, apply(&writes)).await;
            assert_eq!(result.is_ok(), !cancel);
            if let Err(err) = result {
                assert!(err.to_string().contains("取消管理员授权"));
            }
        }
    }

    #[tokio::test]
    async fn no_prompt_for_success_or_unrelated_failure() {
        for code in [0, 1] {
            let runner = Box::new(move |program: &str, _: &[&str]| {
                assert_eq!(program, NETWORKSETUP);
                Ok(output(code, ""))
            });
            let writes = [Write::new("-setautoproxystate", "Wi-Fi", &["off"])];
            assert_eq!(MOCK_COMMAND.scope(runner, apply(&writes)).await.is_ok(), code == 0);
        }
    }

    #[test]
    fn prompts_only_for_permission_errors() {
        assert!(needs_admin(Some(14), ""));
        assert!(needs_admin(Some(1), "** Error: Command requires admin privileges."));
        assert!(needs_admin(Some(1), "admin privileges required to modify system proxy"));
        assert!(needs_admin(Some(1), "Permission denied"));
        assert!(!needs_admin(Some(1), "Wi-Fi is not a recognized network service."));
    }

    #[test]
    fn treats_service_names_and_bypass_entries_as_literal_arguments() {
        let write = Write::new(
            "-setproxybypassdomains",
            "Sam's Wi-Fi",
            &["*.local", "$(example)", "a; b"],
        );
        assert_eq!(
            write.shell_command(),
            r"/usr/sbin/networksetup -setproxybypassdomains 'Sam'\''s Wi-Fi' '*.local' '$(example)' 'a; b'"
        );
    }
}
