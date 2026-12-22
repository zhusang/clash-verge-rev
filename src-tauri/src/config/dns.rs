use super::{Config, IVerge};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest as _, Sha256};
use smartstring::alias::String;

const PROVIDER_DNS_FIELDS: [&str; 3] = [
    "proxy-server-nameserver",
    "proxy-server-nameserver-policy",
    "nameserver-policy",
];

pub(crate) fn dns_override_source(profile_uid: &str, config: &Mapping) -> Result<Option<String>> {
    let Some(dns) = config.get("dns").and_then(Value::as_mapping) else {
        return Ok(None);
    };
    let fields: Mapping = PROVIDER_DNS_FIELDS
        .iter()
        .filter_map(|key| {
            let value = dns.get(*key)?;
            let nonempty = match value {
                Value::Sequence(values) => !values.is_empty(),
                Value::Mapping(values) => !values.is_empty(),
                Value::String(value) => !value.trim().is_empty(),
                _ => false,
            };
            nonempty.then(|| (Value::from(*key), value.clone()))
        })
        .collect();
    if fields.is_empty() {
        return Ok(None);
    }

    let mut canonical = serde_json::to_value(fields)?;
    canonical.sort_all_objects();
    let mut digest = Sha256::new();
    digest.update(profile_uid.as_bytes());
    digest.update([0]);
    digest.update(serde_json::to_vec(&canonical)?);
    Ok(Some(format!("{:x}", digest.finalize()).into()))
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProfileDnsSettings {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DnsState {
    pub uid: String,
    pub enabled: bool,
    pub source: Option<String>,
}

impl IVerge {
    pub fn dns_state(&self, uid: &str, config: &Mapping) -> Result<DnsState> {
        let source = dns_override_source(uid, config)?;
        let saved = self.profile_dns_settings.get(uid);
        let requested = saved.map_or(self.enable_dns_settings.unwrap_or(false), |s| s.enabled);
        let enabled = requested && (source.is_none() || saved.and_then(|s| s.confirmation.as_ref()) == source.as_ref());
        Ok(DnsState {
            uid: uid.into(),
            enabled,
            source,
        })
    }
}

pub async fn current_state() -> Result<DnsState> {
    let profiles = Config::profiles().await.data_arc();
    let config = profiles.current_mapping().await?;
    Config::verge()
        .await
        .data_arc()
        .dns_state(profiles.current.as_deref().unwrap_or_default(), &config)
}

#[test]
fn confirmation_belongs_to_one_profile_and_its_dns_policy() -> Result<()> {
    let mut v = IVerge {
        enable_dns_settings: Some(true),
        ..Default::default()
    };
    let original: Mapping =
        serde_yaml_ng::from_str("dns: {nameserver-policy: {'+.example': 127.0.0.1}, nameserver: [1.1.1.1]}")?;
    let other: Mapping = serde_yaml_ng::from_str("dns: {nameserver-policy: {'+.example': 127.0.0.2}}")?;
    let state = v.dns_state("one", &original)?;
    assert!(!state.enabled);
    assert!(v.dns_state("two", &Mapping::new())?.enabled);
    v.profile_dns_settings.insert(
        "one".into(),
        ProfileDnsSettings {
            enabled: true,
            confirmation: state.source,
        },
    );
    let restored: IVerge = serde_yaml_ng::from_str(&serde_yaml_ng::to_string(&v)?)?;
    assert!(restored.dns_state("one", &original)?.enabled);
    assert!(!restored.dns_state("one", &other)?.enabled);
    assert!(!restored.dns_state("two", &original)?.enabled);
    Ok(())
}
