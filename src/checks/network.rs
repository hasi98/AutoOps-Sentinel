//! Checks that connect to something over the network.
use super::{outcome, unhealthy};
use crate::{
    config::{Http, Tcp, Tls},
    model::{Outcome, now},
};
use reqwest::{Client, Url, redirect::Policy};
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use std::{
    error::Error,
    net::IpAddr,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Instant,
};
use tokio::{net::TcpStream, time};
use x509_parser::prelude::{FromDer, GeneralName, X509Certificate};

const MAX_BODY: usize = 1024 * 1024;

pub async fn http(cfg: &Http) -> Outcome {
    let Ok(url) = Url::parse(&cfg.url) else {
        return unhealthy("invalid url");
    };
    let shown = public_url(&url);
    // Loading the system's root certificates is slow, so clients are kept; connections are not.
    static FOLLOW: LazyLock<Result<Client, String>> = LazyLock::new(|| client(Policy::default()));
    static STAY: LazyLock<Result<Client, String>> = LazyLock::new(|| client(Policy::none()));
    let wants_redirect = cfg
        .expect_status
        .iter()
        .any(|status| (300..400).contains(status));
    let client = match if wants_redirect { &*STAY } else { &*FOLLOW } {
        Ok(client) => client,
        Err(e) => return unhealthy(format!("{shown}: {e}")),
    };

    let begin = Instant::now();
    let failed = |e: reqwest::Error| {
        let reason = if e.is_timeout() {
            format!("timed out after {:?}", cfg.timeout.std())
        } else {
            root_cause(&e.without_url())
        };
        unhealthy(format!("{shown}: {reason}"))
    };
    let mut response = match client.get(url).timeout(cfg.timeout.std()).send().await {
        Ok(response) => response,
        Err(e) => return failed(e),
    };
    let status = response.status();
    let mut healthy = if cfg.expect_status.is_empty() {
        status.is_success() || status.is_redirection()
    } else {
        cfg.expect_status.contains(&status.as_u16())
    };
    let mut note = if healthy { "" } else { ", unexpected status" };
    if healthy && !cfg.contains.is_empty() {
        let mut body = Vec::new();
        while body.len() < MAX_BODY {
            match response.chunk().await {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(e) => return failed(e),
            }
        }
        body.truncate(MAX_BODY);
        if !String::from_utf8_lossy(&body).contains(&cfg.contains) {
            healthy = false;
            note = ", expected text not found";
        }
    }
    let ms = millis(begin);
    outcome(
        healthy,
        format!("{shown} returned {} in {ms:.0}ms{note}", status.as_u16()),
        Some(ms),
    )
}

fn client(redirects: Policy) -> Result<Client, String> {
    Client::builder()
        .redirect(redirects)
        .pool_max_idle_per_host(0)
        .user_agent(concat!("autoops-sentinel/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| root_cause(&e))
}

/// Without credentials, query and fragment, which may hold secrets.
fn public_url(url: &Url) -> String {
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    format!(
        "{}://{}{port}{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.path()
    )
}

/// The innermost error, such as "Connection refused (os error 111)".
fn root_cause(error: &dyn Error) -> String {
    let mut cause = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

pub(super) fn millis(begin: Instant) -> f64 {
    begin.elapsed().as_secs_f64() * 1000.0
}

/// IPv6 addresses may be written with or without brackets.
pub(super) fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

pub(super) fn address(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub async fn tcp(cfg: &Tcp) -> Outcome {
    let host = bare_host(&cfg.host);
    let address = address(host, cfg.port);
    let begin = Instant::now();
    match time::timeout(cfg.timeout.std(), TcpStream::connect((host, cfg.port))).await {
        Ok(Ok(_)) => {
            let ms = millis(begin);
            outcome(true, format!("{address} connected in {ms:.0}ms"), Some(ms))
        }
        Ok(Err(e)) => unhealthy(format!("{address}: {e}")),
        Err(_) => unhealthy(format!(
            "{address}: timed out after {:?}",
            cfg.timeout.std()
        )),
    }
}

pub async fn tls(cfg: &Tls) -> Outcome {
    let host = bare_host(&cfg.host);
    let address = address(host, cfg.port);
    let capture = Arc::new(Capture {
        provider: provider(),
        leaf: Mutex::default(),
    });
    let handshake = time::timeout(
        cfg.timeout.std(),
        handshake(host, cfg.port, capture.clone()),
    )
    .await;
    let error = match handshake {
        Ok(result) => result.err(),
        Err(_) => Some(format!("timed out after {:?}", cfg.timeout.std())),
    };

    // The certificate arrives before the handshake ends, so it can be judged even if that fails.
    let leaf = capture
        .leaf
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(leaf) = leaf else {
        return unhealthy(format!(
            "{address}: {}",
            error.as_deref().unwrap_or("no certificate received")
        ));
    };
    let mut out = match X509Certificate::from_der(&leaf) {
        Ok((_, cert)) => judge_certificate(&cert, host, cfg.min_days_left, now()),
        Err(e) => unhealthy(format!("unreadable certificate: {e}")),
    };
    if let Some(error) = error {
        out.healthy = false;
        out.detail = format!("handshake failed: {error}; {}", out.detail);
    }
    out.detail = format!("{address}: {}", out.detail);
    out
}

/// Deprecated upstream for lacking post-quantum key exchange, which nothing here needs.
#[allow(deprecated)]
fn provider() -> CryptoProvider {
    ring::default_provider()
}

async fn handshake(host: &str, port: u16, capture: Arc<Capture>) -> Result<(), String> {
    let name = ServerName::try_from(host.to_owned()).map_err(|_| "invalid host name")?;
    let config = ClientConfig::builder_with_provider(Arc::new(capture.provider.clone()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(capture)
        .with_no_client_auth();
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    connector
        .connect(name, stream)
        .await
        .map(drop)
        .map_err(|e| e.to_string())
}

fn judge_certificate(cert: &X509Certificate, host: &str, min_days_left: i64, now: i64) -> Outcome {
    let validity = cert.validity();
    let expires = validity.not_after.timestamp();
    let days_left = (expires - now).div_euclid(86400);
    let date = chrono::DateTime::from_timestamp(expires, 0)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();

    let names = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| san.value.general_names.as_slice());
    let host_ok = names.unwrap_or_default().iter().any(|name| match name {
        GeneralName::DNSName(pattern) => dns_matches(pattern, host),
        GeneralName::IPAddress(bytes) => ip_matches(bytes, host),
        _ => false,
    });
    let started = validity.not_before.timestamp() <= now;

    let expiry = if expires < now {
        format!(
            "certificate expired {} days ago ({date})",
            (now - expires) / 86400
        )
    } else if !started {
        "certificate is not valid yet".into()
    } else {
        format!("certificate expires in {days_left} days ({date}), minimum {min_days_left}")
    };
    let host_note = if host_ok {
        "host name matches"
    } else {
        "certificate is for a different host name"
    };
    outcome(
        days_left >= min_days_left && started && host_ok,
        format!("{expiry}; {host_note}; issuer not checked"),
        Some(days_left as f64),
    )
}

/// A leading `*` stands for exactly one label.
fn dns_matches(pattern: &str, host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return false;
    }
    let host = host.trim_end_matches('.');
    match pattern.strip_prefix("*.") {
        Some(parent) => host
            .split_once('.')
            .is_some_and(|(label, rest)| !label.is_empty() && rest.eq_ignore_ascii_case(parent)),
        None => pattern.eq_ignore_ascii_case(host),
    }
}

fn ip_matches(san: &[u8], host: &str) -> bool {
    match host.parse() {
        Ok(IpAddr::V4(ip)) => san == ip.octets(),
        Ok(IpAddr::V6(ip)) => san == ip.octets(),
        Err(_) => false,
    }
}

/// Accepts any certificate and keeps it. Nothing is sent over these connections, and expired or
/// self-signed certificates still need their expiry date reported.
#[derive(Debug)]
struct Capture {
    provider: CryptoProvider,
    leaf: Mutex<Option<CertificateDer<'static>>>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.leaf.lock().unwrap_or_else(PoisonError::into_inner) = Some(leaf.clone().into_owned());
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::GoDuration;
    use rustls::pki_types::{PrivateKeyDer, pem::PemObject};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    /// Self-signed, valid during January 2020, for example.test, *.example.test and 127.0.0.1.
    const EXPIRED: &[u8] = include_bytes!("testdata/expired.pem");

    #[test]
    fn matches_dns_names() {
        for (pattern, host, expected) in [
            ("example.com", "EXAMPLE.com", true),
            ("example.com", "example.com.", true),
            ("example.com", "www.example.com", false),
            ("*.example.com", "www.example.com", true),
            ("*.example.com", "a.b.example.com", false),
            ("*.example.com", "example.com", false),
            ("*.example.com", ".example.com", false),
            ("*.0.0.1", "127.0.0.1", false),
        ] {
            assert_eq!(dns_matches(pattern, host), expected, "{pattern} {host}");
        }
    }

    #[test]
    fn matches_ip_addresses() {
        assert!(ip_matches(&[127, 0, 0, 1], "127.0.0.1"));
        assert!(!ip_matches(&[127, 0, 0, 1], "127.0.0.2"));
        assert!(ip_matches(
            &std::net::Ipv6Addr::LOCALHOST.octets(),
            "0:0::1"
        ));
        assert!(!ip_matches(&[127, 0, 0, 1], "localhost"));
    }

    #[test]
    fn judges_expiry_and_host() {
        let der = CertificateDer::from_pem_slice(EXPIRED).unwrap();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        let expires = cert.validity().not_after.timestamp();
        let judge = |host, now| judge_certificate(&cert, host, 14, now);
        let out = judge("www.example.test", expires - 14 * 86400);
        assert_eq!(
            (out.healthy, out.metric),
            (true, Some(14.0)),
            "{}",
            out.detail
        );
        assert!(!judge("example.test", expires - 14 * 86400 + 1).healthy);
        assert!(!judge("example.org", expires - 20 * 86400).healthy);
        assert!(!judge("example.test", expires - 400 * 86400).healthy);
        assert_eq!(judge("example.test", expires + 1).metric, Some(-1.0));
    }

    #[test]
    fn addresses_accept_ipv6() {
        assert_eq!(address(bare_host("[::1]"), 443), "[::1]:443");
        assert_eq!(address(bare_host("::1"), 443), "[::1]:443");
        assert_eq!(address("example.com", 443), "example.com:443");
    }

    #[tokio::test]
    async fn tls_reports_days_for_expired_self_signed() {
        let server = rustls::ServerConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(EXPIRED).unwrap()],
                PrivateKeyDer::from_pem_slice(EXPIRED).unwrap(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = tokio_rustls::TlsAcceptor::from(Arc::new(server))
                .accept(stream)
                .await;
        });
        let out = tls(&Tls {
            host: "127.0.0.1".into(),
            port,
            min_days_left: 14,
            timeout: GoDuration::secs(10),
        })
        .await;
        assert!(
            !out.healthy && out.metric.unwrap() < -2000.0,
            "{}",
            out.detail
        );
        assert!(
            out.detail.contains("expired") && out.detail.contains("host name matches"),
            "{}",
            out.detail
        );
        assert!(!out.detail.contains("handshake failed"), "{}", out.detail);
    }

    /// Answers every request with the same response.
    async fn serve(response: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.read(&mut [0; 4096]).await;
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    fn get(port: u16, expect_status: &[u16], contains: &str) -> Http {
        Http {
            url: format!("http://user:SECRET@127.0.0.1:{port}/health?key=SECRET"),
            expect_status: expect_status.into(),
            contains: contains.into(),
            timeout: GoDuration::secs(10),
        }
    }

    #[tokio::test]
    async fn http_checks_status_and_body() {
        let port =
            serve("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello").await;
        let out = http(&get(port, &[], "ell")).await;
        assert!(out.healthy && out.metric.is_some(), "{}", out.detail);
        assert!(
            out.detail
                .starts_with(&format!("http://127.0.0.1:{port}/health returned 200 in ")),
            "{}",
            out.detail
        );
        assert!(
            http(&get(port, &[], "bye"))
                .await
                .detail
                .ends_with("expected text not found")
        );
        assert!(
            http(&get(port, &[204], ""))
                .await
                .detail
                .ends_with("unexpected status")
        );
    }

    #[tokio::test]
    async fn http_does_not_follow_an_expected_redirect() {
        let port = serve("HTTP/1.1 301 Moved\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let out = http(&get(port, &[301], "")).await;
        assert!(out.healthy, "{}", out.detail);
        assert!(!http(&get(port, &[200], "")).await.healthy);
    }

    #[tokio::test]
    async fn refused_connections_are_readable_and_leak_nothing() {
        let port = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let out = http(&get(port, &[], "")).await;
        assert!(
            !out.healthy && !out.detail.contains("SECRET"),
            "{}",
            out.detail
        );
        assert!(out.detail.contains("os error"), "{}", out.detail);
        let out = tcp(&Tcp {
            host: "127.0.0.1".into(),
            port,
            timeout: GoDuration::secs(10),
        })
        .await;
        assert!(!out.healthy && out.metric.is_none(), "{}", out.detail);
    }
}
