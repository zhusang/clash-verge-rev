use super::CmdResult;
use crate::{cmd::StringifyErr as _, config::Config, core::CoreManager};
use anyhow::{Context as _, anyhow};
use serde_yaml_ng::Mapping;
use smartstring::alias::String;
use std::collections::{HashMap, HashSet};

/// 获取运行时配置
#[tauri::command]
pub async fn get_runtime_config() -> CmdResult<Option<Mapping>> {
    Ok(Config::runtime().await.latest_arc().config.clone())
}

/// 获取运行时YAML配置
#[tauri::command]
pub async fn get_runtime_yaml() -> CmdResult<String> {
    let runtime = Config::runtime().await;
    let runtime = runtime.latest_arc();

    let config = runtime.config.as_ref();
    config
        .ok_or_else(|| anyhow!("failed to parse config to yaml file"))
        .and_then(|config| {
            serde_yaml_ng::to_string(config)
                .context("failed to convert config to yaml")
                .map(|s| s.into())
        })
        .stringify_err()
}

/// 获取运行时存在的键
#[tauri::command]
pub async fn get_runtime_exists() -> CmdResult<HashSet<String>> {
    Ok(Config::runtime().await.latest_arc().exists_keys.clone())
}

/// 获取运行时日志
#[tauri::command]
pub async fn get_runtime_logs() -> CmdResult<HashMap<String, Vec<(String, String)>>> {
    Ok(Config::runtime().await.latest_arc().chain_logs.clone())
}

#[tauri::command]
pub async fn get_runtime_proxy_chain_config(proxy_chain_exit_node: String) -> CmdResult<String> {
    let runtime = Config::runtime().await;
    let runtime = runtime.latest_arc();

    let config = runtime
        .config
        .as_ref()
        .ok_or_else(|| anyhow!("failed to parse config to yaml file"))
        .stringify_err()?;

    if let Some(serde_yaml_ng::Value::Sequence(proxies)) = config.get("proxies") {
        let mut proxy_name = Some(Some(proxy_chain_exit_node.as_str()));
        let mut proxies_chain = Vec::new();

        while let Some(proxy) = proxies.iter().find(|proxy| {
            if let serde_yaml_ng::Value::Mapping(proxy_map) = proxy {
                proxy_map.get("name").map(|x| x.as_str()) == proxy_name && proxy_map.get("dialer-proxy").is_some()
            } else {
                false
            }
        }) {
            proxies_chain.push(proxy.to_owned());
            proxy_name = proxy.get("dialer-proxy").map(|x| x.as_str());
        }

        if let Some(entry_proxy) = proxies
            .iter()
            .find(|proxy| proxy.get("name").map(|x| x.as_str()) == proxy_name)
            && !proxies_chain.is_empty()
        {
            // 添加第一个节点
            proxies_chain.push(entry_proxy.to_owned());
        }

        proxies_chain.reverse();

        let mut config: HashMap<String, Vec<serde_yaml_ng::Value>> = HashMap::new();

        config.insert("proxies".into(), proxies_chain);

        serde_yaml_ng::to_string(&config)
            .context("YAML generation failed")
            .map(|s| s.into())
            .stringify_err()
    } else {
        Err("failed to get proxies or proxy-groups".into())
    }
}

/// 更新运行时链式代理配置
#[tauri::command]
pub async fn update_proxy_chain_config_in_runtime(proxy_chain_config: Option<serde_yaml_ng::Value>) -> CmdResult<()> {
    let (valid, message) = CoreManager::global()
        .update_proxy_chain(proxy_chain_config)
        .await
        .stringify_err()?;
    if !valid {
        return Err(message);
    }
    Ok(())
}

/// Return only group membership metadata, never provider URLs or credentials.
#[tauri::command]
pub async fn get_proxy_sources() -> HashMap<std::string::String, Vec<std::string::String>> {
    let runtime = Config::runtime().await.data_arc();
    runtime.config.as_ref().map(proxy_sources).unwrap_or_default()
}

fn proxy_sources(config: &Mapping) -> HashMap<std::string::String, Vec<std::string::String>> {
    let mut sources = HashMap::new();
    let providers = config.get("proxy-providers").and_then(|v| v.as_mapping());
    for group in config
        .get("proxy-groups")
        .and_then(|v| v.as_sequence())
        .into_iter()
        .flatten()
    {
        let Some(name) = group.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let mut names: Vec<_> = group
            .get("use")
            .and_then(|v| v.as_sequence())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if ["include-all", "include-all-providers"]
            .iter()
            .any(|key| group.get(*key).and_then(|v| v.as_bool()) == Some(true))
            && let Some(available) = providers
        {
            for key in available.keys().filter_map(|k| k.as_str()) {
                if !names.iter().any(|n| n == key) {
                    names.push(key.to_owned());
                }
            }
        }
        sources.insert(name.to_owned(), names);
    }
    sources
}

#[test]
fn provider_sources_are_group_scoped_and_ordered() -> anyhow::Result<()> {
    let config = serde_yaml_ng::from_str::<Mapping>(
        "proxy-providers: {A: {}, B: {}}\nproxy-groups: [{name: one, use: [B]}, {name: two, use: [A]}, {name: all, include-all-providers: true}]",
    )?;
    let sources = proxy_sources(&config);
    assert_eq!(sources["one"], ["B"]);
    assert_eq!(sources["two"], ["A"]);
    assert_eq!(sources["all"], ["A", "B"]);
    Ok(())
}
