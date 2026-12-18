use super::command::{Write, read};
use anyhow::{Result, bail, ensure};
use std::collections::BTreeSet;
use sysproxy::{Autoproxy, Sysproxy};

const MANUAL: [(&str, &str, &str); 3] = [
    ("-getwebproxy", "-setwebproxy", "-setwebproxystate"),
    ("-getsecurewebproxy", "-setsecurewebproxy", "-setsecurewebproxystate"),
    (
        "-getsocksfirewallproxy",
        "-setsocksfirewallproxy",
        "-setsocksfirewallproxystate",
    ),
];

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| line.strip_prefix(key)).map(str::trim)
}

fn enabled(text: &str) -> Result<bool> {
    match field(text, "Enabled:") {
        Some("Yes" | "On" | "1") => Ok(true),
        Some("No" | "Off" | "0") => Ok(false),
        _ => bail!("无法读取 macOS 代理开关状态"),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Settings {
    manual: [Sysproxy; 3],
    pac: Autoproxy,
    bypass: BTreeSet<String>,
}

fn endpoint(text: &str) -> Result<Sysproxy> {
    let proxy = Sysproxy {
        enable: enabled(text)?,
        host: field(text, "Server:").unwrap_or_default().to_owned(),
        port: field(text, "Port:").and_then(|s| s.parse().ok()).unwrap_or_default(),
        bypass: String::new(),
    };
    ensure!(
        !proxy.enable || (!proxy.host.is_empty() && proxy.port != 0),
        "无法读取 macOS 代理地址"
    );
    Ok(proxy)
}

fn same_endpoint(a: &Sysproxy, b: &Sysproxy) -> bool {
    a.host == b.host && a.port == b.port
}

impl Settings {
    fn parse([http, https, socks]: [&str; 3], automatic: &str, bypass: &str) -> Result<Self> {
        Ok(Self {
            manual: [endpoint(http)?, endpoint(https)?, endpoint(socks)?],
            pac: Autoproxy {
                enable: enabled(automatic)?,
                url: field(automatic, "URL:").unwrap_or_default().to_owned(),
            },
            bypass: bypass
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with("There aren't any bypass domains set on "))
                .map(str::to_owned)
                .collect(),
        })
    }

    async fn read(service: &str, with_bypass: bool) -> Result<Self> {
        let query = |flag: &'static str| async move { read(&[flag, service]).await };
        let (http, https, socks, pac) = tokio::try_join!(
            query(MANUAL[0].0),
            query(MANUAL[1].0),
            query(MANUAL[2].0),
            query("-getautoproxyurl"),
        )?;
        let bypass = if with_bypass {
            query("-getproxybypassdomains").await?
        } else {
            String::new()
        };
        Self::parse([&http, &https, &socks], &pac, &bypass)
    }

    fn target(&self, (sys, pac): &(Sysproxy, Autoproxy)) -> Self {
        let mut target = self.clone();
        if pac.enable {
            target.pac.clone_from(pac);
        } else if sys.enable || (!pac.url.is_empty() && self.pac.url == pac.url) {
            target.pac.enable = false;
        }
        for proxy in &mut target.manual {
            if sys.enable {
                proxy.host.clone_from(&sys.host);
                proxy.port = sys.port;
                proxy.enable = true;
            } else if pac.enable || (sys.port != 0 && same_endpoint(proxy, sys)) {
                proxy.enable = false;
            }
        }
        if sys.enable {
            target.bypass = sys
                .bypass
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
        target
    }

    fn changes(&self, service: &str, target: &Self) -> Vec<Write> {
        let mut changes = Vec::new();
        if self.pac.enable && !target.pac.enable {
            changes.push(Write::new("-setautoproxystate", service, &["off"]));
        }
        for (((_, set, state), current), desired) in MANUAL.into_iter().zip(&self.manual).zip(&target.manual) {
            if desired.enable && !same_endpoint(current, desired) {
                changes.push(Write::new(set, service, &[&desired.host, &desired.port.to_string()]));
            }
            if current.enable != desired.enable || (desired.enable && !same_endpoint(current, desired)) {
                changes.push(Write::new(state, service, &[if desired.enable { "on" } else { "off" }]));
            }
        }
        if self.bypass != target.bypass {
            let mut domains = target.bypass.iter().map(String::as_str).collect::<Vec<_>>();
            if domains.is_empty() {
                domains.push("Empty");
            }
            changes.push(Write::new("-setproxybypassdomains", service, &domains));
        }
        if target.pac.enable && self.pac != target.pac {
            changes.push(Write::new("-setautoproxyurl", service, &[&target.pac.url]));
            changes.push(Write::new("-setautoproxystate", service, &["on"]));
        }
        changes
    }
}

pub(super) struct Plan {
    service: String,
    before: Settings,
    target: Settings,
    with_bypass: bool,
    pub(super) changes: Vec<Write>,
}

impl Plan {
    pub(super) async fn prepare(service: &str, desired: &(Sysproxy, Autoproxy)) -> Result<Self> {
        let with_bypass = desired.0.enable;
        let before = Settings::read(service, with_bypass).await?;
        let target = before.target(desired);
        let changes = before.changes(service, &target);
        Ok(Self {
            service: service.to_owned(),
            before,
            target,
            with_bypass,
            changes,
        })
    }

    async fn current(&self) -> Result<Settings> {
        Settings::read(&self.service, self.with_bypass).await
    }

    pub(super) async fn verify(&self) -> Result<()> {
        if !self.changes.is_empty() {
            let current = self.current().await?;
            ensure!(
                current.changes(&self.service, &self.target).is_empty(),
                "macOS 代理设置未生效，请检查网络管理策略"
            );
        }
        Ok(())
    }

    // Only undo settings still matching our write. A different endpoint may
    // have been installed by another app while the prompt was open.
    pub(super) async fn rollback(&self) -> Result<Vec<Write>> {
        if self.changes.is_empty() {
            return Ok(Vec::new());
        }
        let current = self.current().await?;
        let mut restore = current.clone();
        for ((proxy, target), before) in restore
            .manual
            .iter_mut()
            .zip(&self.target.manual)
            .zip(&self.before.manual)
        {
            if before != target && same_endpoint(proxy, target) {
                proxy.clone_from(before);
            }
        }
        if self.before.pac != self.target.pac && current.pac.url == self.target.pac.url {
            restore.pac.clone_from(&self.before.pac);
        }
        if self.before.bypass != self.target.bypass && current.bypass == self.target.bypass {
            restore.bypass.clone_from(&self.before.bypass);
        }
        Ok(current.changes(&self.service, &restore))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(
        service: &str,
        desired: &(Sysproxy, Autoproxy),
        manual: [&str; 3],
        pac: &str,
        bypass: &str,
    ) -> Result<Vec<Write>> {
        let before = Settings::parse(manual, pac, bypass)?;
        Ok(before.changes(service, &before.target(desired)))
    }

    const OFF: &str = "Enabled: No";
    const OURS: &str = "Enabled: Yes\nServer: 127.0.0.1\nPort: 3067";
    const FOREIGN: &str = "Enabled: Yes\nServer: 127.0.0.1\nPort: 8080";
    const PAC: &str = "URL: http://127.0.0.1:33331/commands/pac\nEnabled: Yes";

    fn target() -> (Sysproxy, Autoproxy) {
        (
            Sysproxy {
                host: "127.0.0.1".into(),
                port: 3067,
                bypass: "*.local,localhost".into(),
                enable: false,
            },
            Autoproxy {
                url: "http://127.0.0.1:33331/commands/pac".into(),
                enable: false,
            },
        )
    }

    #[test]
    fn cleanup_skips_inactive_and_unrelated_proxies() -> Result<()> {
        assert!(plan("Wi-Fi", &target(), [OFF; 3], OFF, "")?.is_empty());
        assert!(
            plan(
                "Wi-Fi",
                &target(),
                [FOREIGN; 3],
                "URL: https://example.org/pac\nEnabled: Yes",
                ""
            )?
            .is_empty()
        );
        assert_eq!(
            plan("Wi-Fi", &target(), [OFF, OURS, FOREIGN], PAC, "")?,
            vec![
                Write::new("-setautoproxystate", "Wi-Fi", &["off"]),
                Write::new("-setsecurewebproxystate", "Wi-Fi", &["off"]),
            ]
        );
        Ok(())
    }

    #[test]
    fn proxy_modes_are_idempotent_and_malformed_state_is_not_success() -> Result<()> {
        let mut desired = target();
        desired.0.enable = true;
        assert!(plan("Wi-Fi", &desired, [OURS; 3], OFF, "*.local\nlocalhost")?.is_empty());
        desired.0.enable = false;
        desired.1.enable = true;
        assert!(plan("Wi-Fi", &desired, [OFF; 3], PAC, "")?.is_empty());
        assert!(plan("Wi-Fi", &desired, [OFF; 3], "error", "").is_err());
        Ok(())
    }
}
