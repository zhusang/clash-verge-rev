use crate::config::Config;
use anyhow::{Result, ensure};

use reqwest::{
    Client, Proxy, StatusCode,
    header::{HeaderMap, HeaderValue, USER_AGENT},
};
use smartstring::alias::String;
use std::time::Duration;
use sysproxy::Sysproxy;
use tauri::Url;

#[derive(Debug)]
pub struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl HttpResponse {
    pub const fn new(status: StatusCode, headers: HeaderMap, body: String) -> Self {
        Self { status, headers, body }
    }

    pub const fn status(&self) -> StatusCode {
        self.status
    }

    pub const fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn text_with_charset(&self) -> Result<&str> {
        Ok(&self.body)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ProxyType {
    None,
    Localhost,
    System,
}

pub struct NetworkManager;

impl Default for NetworkManager {
    fn default() -> Self {
        Self::new()
    }
}

impl NetworkManager {
    pub const fn new() -> Self {
        Self
    }

    fn build_client(
        &self,
        proxy_url: Option<std::string::String>,
        default_headers: HeaderMap,
        accept_invalid_certs: bool,
        timeout_secs: Option<u64>,
    ) -> Result<Client> {
        let mut builder = Client::builder()
            .use_rustls_tls()
            .redirect(reqwest::redirect::Policy::limited(10))
            .tcp_keepalive(Duration::from_secs(60))
            .pool_max_idle_per_host(0)
            .pool_idle_timeout(None);

        // 设置代理
        if let Some(proxy_str) = proxy_url {
            let proxy = Proxy::all(proxy_str)?;
            builder = builder.proxy(proxy);
        } else {
            builder = builder.no_proxy();
        }

        builder = builder.default_headers(default_headers);

        // SSL/TLS
        if accept_invalid_certs {
            builder = builder
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }

        // 超时设置
        if let Some(secs) = timeout_secs {
            builder = builder
                .timeout(Duration::from_secs(secs))
                .connect_timeout(Duration::from_secs(secs.min(30)));
        }

        Ok(builder.build()?)
    }

    pub async fn create_request(
        &self,
        proxy_type: ProxyType,
        timeout_secs: Option<u64>,
        user_agent: Option<String>,
        accept_invalid_certs: bool,
    ) -> Result<Client> {
        let proxy_url: Option<std::string::String> = match proxy_type {
            ProxyType::None => None,
            ProxyType::Localhost => {
                let port = {
                    let verge_port = Config::verge().await.data_arc().verge_mixed_port;
                    match verge_port {
                        Some(port) => port,
                        None => Config::clash().await.data_arc().get_mixed_port(),
                    }
                };
                Some(format!("http://127.0.0.1:{port}"))
            }
            ProxyType::System => {
                if let Ok(p @ Sysproxy { enable: true, .. }) = Sysproxy::get_system_proxy() {
                    Some(format!("http://{}:{}", p.host, p.port))
                } else {
                    None
                }
            }
        };

        let mut headers = HeaderMap::new();

        // 设置 User-Agent
        if let Some(ua) = user_agent {
            headers.insert(USER_AGENT, HeaderValue::from_str(ua.as_str())?);
        } else {
            headers.insert(
                USER_AGENT,
                HeaderValue::from_str(&format!("clash-verge/v{}", env!("CARGO_PKG_VERSION")))?,
            );
        }

        let client = self.build_client(proxy_url, headers, accept_invalid_certs, timeout_secs)?;

        Ok(client)
    }

    pub async fn get_with_interrupt(
        &self,
        url: &str,
        proxy_type: ProxyType,
        timeout_secs: Option<u64>,
        user_agent: Option<String>,
        accept_invalid_certs: bool,
    ) -> Result<HttpResponse> {
        let mut parsed = Url::parse(url)?;
        let credentials = (!parsed.username().is_empty() || parsed.password().is_some()).then(|| {
            let decode = |value: &str| {
                percent_encoding::percent_decode_str(value)
                    .decode_utf8_lossy()
                    .into_owned()
            };
            (decode(parsed.username()), decode(parsed.password().unwrap_or_default()))
        });
        parsed.set_username("").ok();
        parsed.set_password(None).ok();

        // 创建请求
        let client = self
            .create_request(proxy_type, timeout_secs, user_agent, accept_invalid_certs)
            .await?;

        let mut request_builder = client.get(parsed);

        if let Some((username, password)) = credentials {
            request_builder = request_builder.basic_auth(username, Some(password));
        }
        let mut response = request_builder.send().await.map_err(reqwest::Error::without_url)?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            return Ok(HttpResponse::new(status, headers, String::new()));
        }

        // Do not trust Content-Length. reqwest yields decompressed chunks for gzip.
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(reqwest::Error::without_url)? {
            ensure!(chunk.len() <= MAX_PROFILE_BYTES - body.len(), ProfileTooLarge);
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse::new(
            status,
            headers,
            std::string::String::from_utf8_lossy(&body).into_owned().into(),
        ))
    }
}

const MAX_PROFILE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("订阅解压后超过 8 MiB 限制")]
pub(crate) struct ProfileTooLarge;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    async fn fetch_gzip(data: &[u8]) -> Result<HttpResponse> {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(data)?;
        let body = gzip.finish()?;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(4)))?;
            let mut req = [0; 4096];
            let mut used = 0;
            while used < req.len() {
                let n = socket.read(&mut req[used..])?;
                used += n;
                if n == 0 || req[..used].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let req = std::string::String::from_utf8_lossy(&req[..used]);
            assert!(req.contains("Basic dXNlcjo="));
            assert!(req.starts_with("GET /path HTTP/"));
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            socket.write_all(&body)
        });
        let result = NetworkManager::new()
            .get_with_interrupt(
                &format!("http://us%65r:@{addr}/path"),
                ProxyType::None,
                Some(8),
                None,
                false,
            )
            .await;
        server.await??;
        result
    }

    #[tokio::test]
    async fn compressed_subscription_with_empty_password_is_decoded_and_bounded() -> Result<()> {
        assert_eq!(fetch_gzip(b"proxies: []").await?.text_with_charset()?, "proxies: []");
        assert!(
            fetch_gzip(&vec![b'a'; MAX_PROFILE_BYTES + 1])
                .await
                .is_err_and(|e| e.is::<ProfileTooLarge>())
        );
        Ok(())
    }
}
