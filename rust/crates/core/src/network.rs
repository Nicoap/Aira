use anyhow::{anyhow, Result};
use reqwest::ClientBuilder;

use crate::settings::{NetworkSettings, ProxyType};

/// Build an encoded proxy URL from the persisted network settings.
///
/// Returns `Ok(None)` when the proxy is disabled. SOCKS proxies use the
/// `socks5h` scheme so DNS resolution happens through the proxy as well.
pub fn proxy_url(settings: &NetworkSettings) -> Result<Option<String>> {
    if !settings.using_proxy {
        return Ok(None);
    }
    let host = settings.proxy_host.trim();
    if host.is_empty() {
        return Err(anyhow!("Адрес прокси не указан"));
    }
    if settings.proxy_port == 0 {
        return Err(anyhow!("Порт прокси не указан"));
    }

    let scheme = match settings.proxy_type {
        ProxyType::Http => "http",
        ProxyType::Socks => "socks5h",
    };
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let username = settings.proxy_username.trim();
    let auth = if username.is_empty() {
        String::new()
    } else {
        let user = percent_encode(username);
        let password = percent_encode(&settings.proxy_password);
        format!("{user}:{password}@")
    };
    Ok(Some(format!(
        "{scheme}://{auth}{host}:{}",
        settings.proxy_port
    )))
}

/// Build a `reqwest::ClientBuilder` configured with the app proxy settings.
pub fn client_builder(settings: &NetworkSettings) -> Result<ClientBuilder> {
    let mut builder = reqwest::Client::builder();
    if let Some(url) = proxy_url(settings)? {
        let proxy =
            reqwest::Proxy::all(&url).map_err(|e| anyhow!("Некорректные настройки прокси: {e}"))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder)
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ProxyType;

    fn settings(proxy_type: ProxyType) -> NetworkSettings {
        let mut s = NetworkSettings::default();
        s.using_proxy = true;
        s.proxy_type = proxy_type;
        s.proxy_host = "127.0.0.1".into();
        s.proxy_port = 8080;
        s
    }

    #[test]
    fn disabled_proxy_has_no_url() {
        let mut s = settings(ProxyType::Http);
        s.using_proxy = false;
        assert_eq!(proxy_url(&s).unwrap(), None);
    }

    #[test]
    fn http_proxy_with_credentials() {
        let mut s = settings(ProxyType::Http);
        s.proxy_username = "user name".into();
        s.proxy_password = "p@ss:word".into();
        assert_eq!(
            proxy_url(&s).unwrap().as_deref(),
            Some("http://user%20name:p%40ss%3Aword@127.0.0.1:8080")
        );
    }

    #[test]
    fn socks_proxy_uses_socks5h() {
        let s = settings(ProxyType::Socks);
        assert_eq!(
            proxy_url(&s).unwrap().as_deref(),
            Some("socks5h://127.0.0.1:8080")
        );
    }

    #[test]
    fn missing_host_is_rejected() {
        let mut s = settings(ProxyType::Http);
        s.proxy_host.clear();
        assert!(proxy_url(&s).is_err());
    }

    #[test]
    fn client_builder_accepts_proxy_settings() {
        let s = settings(ProxyType::Http);
        assert!(client_builder(&s).is_ok());
    }
}
