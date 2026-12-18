use super::command::{Write, read};
use anyhow::{Context as _, Result, ensure};
use std::{collections::BTreeMap, io::ErrorKind, net::IpAddr, path::Path};
use tokio::fs;

const PUBLIC_DNS: &str = "114.114.114.114";
type Servers = Vec<IpAddr>;
type Backup = BTreeMap<String, Servers>;

fn parse_servers(output: &str) -> Result<Servers> {
    if output.starts_with("There aren't any DNS Servers set on ") {
        return Ok(Vec::new());
    }
    ensure!(!output.is_empty(), "读取系统 DNS 时返回空内容");
    output
        .split_whitespace()
        .map(|ip| ip.parse().context("无法识别原始 DNS 地址"))
        .collect()
}

async fn current(service: &str) -> Result<Servers> {
    parse_servers(&read(&["-getdnsservers", service]).await?)
}

fn is_public(servers: &[IpAddr]) -> bool {
    matches!(servers, [server] if server.to_string() == PUBLIC_DNS)
}

fn restore(service: &str, original: &[IpAddr]) -> Write {
    let servers = original.iter().map(ToString::to_string).collect::<Vec<_>>();
    if servers.is_empty() {
        Write::new("-setdnsservers", service, &["Empty"])
    } else {
        Write::new(
            "-setdnsservers",
            service,
            &servers.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }
}

async fn load(path: &Path) -> Result<Backup> {
    match fs::read(path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("读取原始 DNS 备份失败")?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Backup::new()),
        Err(e) => Err(e.into()),
    }
}

async fn save(path: &Path, backup: &Backup) -> Result<()> {
    if backup.is_empty() {
        return match fs::remove_file(path).await {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    let temp = path.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec(backup)?).await?;
    fs::rename(temp, path).await?;
    Ok(())
}

/// Only restore entries we actually changed and that are still pointing at our DNS.
/// Keep the original values until networksetup has succeeded, including across restarts.
pub(super) struct Plan {
    original_backup: Backup,
    before: Backup,
    after: Backup,
    pub(super) changes: Vec<Write>,
}

impl Plan {
    fn build(mut before: Backup, actual: &Backup, target: Option<&str>) -> Self {
        let original_backup = before.clone();
        let mut after = Backup::new();
        let mut changes = Vec::new();
        for (service, servers) in actual {
            if Some(service.as_str()) == target {
                if !is_public(servers) {
                    before.insert(service.clone(), servers.clone());
                    changes.push(Write::new("-setdnsservers", service, &[PUBLIC_DNS]));
                }
                if let Some(original) = before.get(service) {
                    after.insert(service.clone(), original.clone());
                }
            } else if is_public(servers)
                && let Some(original) = before.get(service)
            {
                changes.push(restore(service, original));
            }
        }
        Self {
            original_backup,
            before,
            after,
            changes,
        }
    }

    pub(super) async fn prepare(path: &Path, target: Option<&str>) -> Result<Self> {
        let backup = load(path).await?;
        let mut actual = Backup::new();
        for service in backup.keys().map(String::as_str).chain(target) {
            if !actual.contains_key(service) {
                actual.insert(service.to_owned(), current(service).await?);
            }
        }
        let plan = Self::build(backup, &actual, target);
        if plan.before != plan.original_backup {
            save(path, &plan.before).await.context("无法备份系统 DNS，已停止修改")?;
        }
        Ok(plan)
    }

    pub(super) async fn rollback(&self) -> Result<Vec<Write>> {
        let mut changes = Vec::new();
        for change in &self.changes {
            let service = change.service();
            let now = current(service).await?;
            let original = &self.before[service];
            if self.after.contains_key(service) {
                if is_public(&now) {
                    changes.push(restore(service, original));
                }
            } else if &now == original {
                changes.push(Write::new("-setdnsservers", service, &[PUBLIC_DNS]));
            }
        }
        Ok(changes)
    }

    pub(super) async fn finish_rollback(&self, path: &Path) -> Result<()> {
        ensure!(self.rollback().await?.is_empty(), "系统 DNS 回滚未生效，已保留恢复记录");
        if self.before != self.original_backup {
            save(path, &self.original_backup).await?;
        }
        Ok(())
    }

    pub(super) async fn finish(&self, path: &Path) -> Result<()> {
        for change in &self.changes {
            let service = change.service();
            let now = current(service).await?;
            if self.after.contains_key(service) {
                ensure!(is_public(&now), "系统 DNS 设置未生效，请检查网络管理策略");
            } else {
                ensure!(self.before.get(service) == Some(&now), "系统 DNS 恢复未生效");
            }
        }
        if self.after != self.before {
            save(path, &self.after).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_is_backed_up_once_and_restored_to_the_original_service() -> Result<()> {
        let original = Backup::from([("Wi-Fi".into(), parse_servers("10.0.0.1\n2001:db8::1")?)]);
        let active = Backup::from([("Wi-Fi".into(), parse_servers(PUBLIC_DNS)?)]);
        let first = Plan::build(Backup::new(), &original, Some("Wi-Fi"));
        assert_eq!(first.before, original);
        assert_eq!(first.changes.len(), 1);
        let repeat = Plan::build(first.after, &active, Some("Wi-Fi"));
        assert!(repeat.changes.is_empty());
        let off = Plan::build(repeat.after, &active, None);
        assert_eq!(
            off.changes,
            vec![Write::new("-setdnsservers", "Wi-Fi", &["10.0.0.1", "2001:db8::1"])]
        );
        assert!(off.after.is_empty());
        Ok(())
    }

    #[test]
    fn automatic_and_externally_modified_dns_are_preserved() -> Result<()> {
        let auto = parse_servers("There aren't any DNS Servers set on Wi-Fi.")?;
        assert_eq!(
            restore("Wi-Fi", &auto),
            Write::new("-setdnsservers", "Wi-Fi", &["Empty"])
        );
        assert!(parse_servers("unexpected error").is_err());
        let backup = Backup::from([("Wi-Fi".into(), auto)]);
        let changed = Backup::from([("Wi-Fi".into(), parse_servers("8.8.8.8")?)]);
        assert!(Plan::build(backup, &changed, None).changes.is_empty());
        assert!(Plan::build(Backup::new(), &changed, None).changes.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn backup_survives_failed_restore_and_is_removed_only_on_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dns.json");
        let original = Backup::from([("Wi-Fi".into(), Vec::new())]);
        save(&path, &original).await?;
        let pending = Plan::build(
            load(&path).await?,
            &Backup::from([("Wi-Fi".into(), parse_servers(PUBLIC_DNS)?)]),
            None,
        );
        assert_eq!(load(&path).await?, original);
        assert_eq!(pending.changes.len(), 1);
        save(&path, &pending.after).await?;
        assert!(!path.exists());
        Ok(())
    }
}
