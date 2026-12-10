//! Connection providers decide how a cluster's API server is reached.
//!
//! Every cluster session owns one provider. The Kubernetes layer never knows how
//! the cluster is reached: it asks the provider for a local proxy URL and hands it
//! to kube-rs. `Direct` returns no proxy and connects straight to the kubeconfig
//! server. Later providers (Tailscale tsnet, NetBird embed, Cloudflare
//! `cloudflared access tcp`) only need to expose a local SOCKS5 or HTTP proxy.

use std::borrow::Cow;
use std::fmt;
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
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyUrl(String);

/// Splits a URL (or malformed URL-like string) into `(scheme_prefix, authority, suffix)`.
///
/// Only recognises `"://"` as a scheme separator when it precedes any `/`, `?`, `#`,
/// or `@` and has a valid RFC 3986 scheme name, so an embedded URL inside a query or
/// path never hides earlier credentials.
fn split_url(s: &str) -> (&str, &str, &str) {
    let scheme_end = s.find("://").filter(|&i| {
        let scheme = &s[..i];
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    });
    let (prefix, rest) = match scheme_end {
        Some(i) => (&s[..i + 3], &s[i + 3..]),
        None => ("", s),
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, suffix) = rest.split_at(auth_end);
    (prefix, authority, suffix)
}

/// Redacts any userinfo credentials (`user:pass@`) and query string (`?...`)
/// from a proxy URL so `Debug` output and parse errors never leak secrets.
fn redact_url(s: &str) -> Cow<'_, str> {
    let (prefix, authority, suffix) = split_url(s);
    let redacted_auth = authority.rsplit_once('@').map(|(_, host)| host);
    let (path_and_query, frag) = suffix
        .find('#')
        .map_or((suffix, ""), |f| suffix.split_at(f));
    let redacted_query = path_and_query.find('?').map(|q| &path_and_query[..q]);
    if redacted_auth.is_none() && redacted_query.is_none() {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    out.push_str(prefix);
    match redacted_auth {
        Some(host) => {
            out.push_str("***@");
            out.push_str(host);
        }
        None => out.push_str(authority),
    }
    match redacted_query {
        Some(path) => {
            out.push_str(path);
            out.push_str("?***");
            out.push_str(frag);
        }
        None => out.push_str(suffix),
    }
    Cow::Owned(out)
}

impl fmt::Debug for ProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProxyUrl")
            .field(&redact_url(&self.0))
            .finish()
    }
}

impl ProxyUrl {
    /// Accepts `socks5://`, `socks5h://`, `http://` and `https://` URLs.
    pub fn parse(s: &str) -> Result<Self, ProviderError> {
        let (prefix, authority, _) = split_url(s);
        let ok = matches!(prefix, "socks5://" | "socks5h://" | "http://" | "https://");
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        if ok && !host.is_empty() {
            Ok(Self(s.to_string()))
        } else {
            Err(ProviderError::Other(format!(
                "unsupported proxy URL: {}",
                redact_url(s)
            )))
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
        assert!(ProxyUrl::parse("http://user:pass@").is_err());
    }

    #[test]
    fn proxy_url_redacts_credentials_in_debug_and_errors() {
        let plain = ProxyUrl::parse("socks5://127.0.0.1:1055").unwrap();
        assert_eq!(
            format!("{plain:?}"),
            r#"ProxyUrl("socks5://127.0.0.1:1055")"#
        );

        let with_creds =
            ProxyUrl::parse("http://alice:s3cr3t@127.0.0.1:8080/p?token=xyz#top").unwrap();
        let dbg = format!("{with_creds:?}");
        assert!(
            !dbg.contains("alice") && !dbg.contains("s3cr3t") && !dbg.contains("xyz"),
            "{dbg}"
        );
        assert_eq!(dbg, r#"ProxyUrl("http://***@127.0.0.1:8080/p?***#top")"#);
        assert_eq!(
            with_creds.as_str(),
            "http://alice:s3cr3t@127.0.0.1:8080/p?token=xyz#top"
        );

        // `@` inside a password still redacts up to the host, while `@` in a path is left alone.
        let at_in_pass = ProxyUrl::parse("socks5h://u:p@ss@127.0.0.1:1055").unwrap();
        assert_eq!(
            format!("{at_in_pass:?}"),
            r#"ProxyUrl("socks5h://***@127.0.0.1:1055")"#
        );
        let at_in_path = ProxyUrl::parse("http://127.0.0.1:8080/a@b").unwrap();
        assert_eq!(
            format!("{at_in_path:?}"),
            r#"ProxyUrl("http://127.0.0.1:8080/a@b")"#
        );
        // `?` inside a fragment is not a query string.
        let q_in_frag = ProxyUrl::parse("http://127.0.0.1:8080/p#frag?a=b").unwrap();
        assert_eq!(
            format!("{q_in_frag:?}"),
            r#"ProxyUrl("http://127.0.0.1:8080/p#frag?a=b")"#
        );

        let err = ProxyUrl::parse("ftp://alice:s3cr3t@proxy:21?k=v")
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains("alice") && !err.contains("s3cr3t") && !err.contains("k=v"),
            "{err}"
        );
        assert!(err.contains("ftp://***@proxy:21?***"), "{err}");

        // Embedded `://` in query or path must not bypass earlier redaction.
        let embedded_q = ProxyUrl::parse("bad?token=s3cr3t&cb=http://host")
            .unwrap_err()
            .to_string();
        assert!(!embedded_q.contains("s3cr3t"), "{embedded_q}");
        assert!(embedded_q.contains("bad?***"), "{embedded_q}");

        let embedded_auth = ProxyUrl::parse("alice:s3cr3t@bad/cb=http://host")
            .unwrap_err()
            .to_string();
        assert!(
            !embedded_auth.contains("alice") && !embedded_auth.contains("s3cr3t"),
            "{embedded_auth}"
        );
        assert!(
            embedded_auth.contains("***@bad/cb=http://host"),
            "{embedded_auth}"
        );
    }
}
