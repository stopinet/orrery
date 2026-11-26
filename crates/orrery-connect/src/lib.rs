//! Connection providers decide how a cluster's API server is reached.
//!
//! Every cluster session owns one provider. The Kubernetes layer never knows how
//! the cluster is reached: it asks the provider for a local proxy URL and hands it
//! to kube-rs. `Direct` returns no proxy and connects straight to the kubeconfig
//! server. Later providers (Tailscale tsnet, NetBird embed, Cloudflare
//! `cloudflared access tcp`) only need to expose a local SOCKS5 or HTTP proxy.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

/// Boxed future returned by provider methods (keeps the trait object-safe).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    #[error("sign-in required: {0}")]
    SignInRequired(String),
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Other(String),
}

/// Provider lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderStatus {
    Stopped,
    Starting,
    Ready,
    /// The provider needs an interactive sign-in (`login()`).
    NeedsLogin(String),
    Failed(String),
}

/// A provider-supplied proxy, e.g. `socks5://127.0.0.1:1055` or
/// `http://127.0.0.1:8080`. kube-rs parses it into its own URI type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyUrl(String);

impl ProxyUrl {
    /// Accepts `socks5://`, `socks5h://`, `http://` and `https://` URLs.
    pub fn parse(s: &str) -> Result<Self, ProviderError> {
        let ok = ["socks5://", "socks5h://", "http://", "https://"]
            .iter()
            .any(|p| s.starts_with(p));
        let host = s.split("://").nth(1).unwrap_or("");
        if ok && !host.is_empty() {
            Ok(Self(s.to_string()))
        } else {
            Err(ProviderError::Other(format!("unsupported proxy URL: {s}")))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How a cluster is reached. All methods are cheap to call repeatedly.
pub trait ConnectionProvider: Send + Sync {
    /// Short display name (`Direct`, `Tailscale`, ...).
    fn name(&self) -> &str;
    /// Brings the provider up (e.g. starts a tunnel). Idempotent.
    fn start(&self) -> BoxFuture<'_, Result<(), ProviderError>>;
    /// Tears the provider down. Idempotent.
    fn stop(&self) -> BoxFuture<'_, ()>;
    fn status(&self) -> ProviderStatus;
    /// Interactive sign-in (browser SSO, device code, ...).
    fn login(&self) -> BoxFuture<'_, Result<(), ProviderError>>;
    /// The proxy kube-rs must use, or `None` to connect directly.
    fn proxy_url(&self) -> Option<ProxyUrl>;
}

/// Connects straight to the server in the kubeconfig (honouring a `proxy-url`
/// set on the kubeconfig cluster, which kube-rs reads itself).
pub struct Direct {
    status: Mutex<ProviderStatus>,
}

impl Direct {
    pub fn new() -> Self {
        Self {
            status: Mutex::new(ProviderStatus::Stopped),
        }
    }
}

impl Default for Direct {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionProvider for Direct {
    fn name(&self) -> &str {
        "Direct"
    }

    fn start(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async move {
            *self.status.lock().unwrap() = ProviderStatus::Ready;
            Ok(())
        })
    }

    fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            *self.status.lock().unwrap() = ProviderStatus::Stopped;
        })
    }

    fn status(&self) -> ProviderStatus {
        self.status.lock().unwrap().clone()
    }

    /// Credentials for direct connections come from the kubeconfig (including exec
    /// plugins, which kube-rs re-runs on the next connect), so there is nothing to do.
    fn login(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
        Box::pin(async { Ok(()) })
    }

    fn proxy_url(&self) -> Option<ProxyUrl> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_lifecycle() {
        let d = Direct::new();
        assert_eq!(d.status(), ProviderStatus::Stopped);
        d.start().await.unwrap();
        assert_eq!(d.status(), ProviderStatus::Ready);
        assert_eq!(d.proxy_url(), None);
        d.login().await.unwrap();
        d.stop().await;
        assert_eq!(d.status(), ProviderStatus::Stopped);
        let boxed: Box<dyn ConnectionProvider> = Box::new(Direct::new());
        assert_eq!(boxed.name(), "Direct");
    }

    #[test]
    fn proxy_urls() {
        assert!(ProxyUrl::parse("socks5://127.0.0.1:1055").is_ok());
        assert!(ProxyUrl::parse("http://localhost:8080").is_ok());
        assert!(ProxyUrl::parse("ftp://x").is_err());
        assert!(ProxyUrl::parse("socks5://").is_err());
    }
}
