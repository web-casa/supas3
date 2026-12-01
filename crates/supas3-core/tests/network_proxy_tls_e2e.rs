// SPDX-License-Identifier: AGPL-3.0-or-later
//! Real socket-level E2E tests for Module 6.3:
//! - Self-signed private CA + local TLS S3 endpoint (`rustls::ServerConnection`)
//! - Authenticated local HTTP CONNECT proxy (`Proxy-Authorization: Basic ...`)
//! - `NO_PROXY` bypass verification
//! - Immediate connection-pool eviction on `save_network_settings` hot-swap
//! - `transfer::web` SSRF & custom-CA isolation guarantee

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use supas3_core::commands::network::{
    get_network_settings, save_network_settings, ProxyPasswordAction,
};
use supas3_core::commands::{buckets, profiles};
use supas3_core::credentials::{
    with_profile, Addressing, Compatibility, CredentialType, Profile, Provider, SecretState,
};
use supas3_core::s3::network::{NetworkSettings, ProxyMode};
use supas3_core::{Core, CoreOptions};

struct GeneratedPki {
    ca_cert_pem: PathBuf,
    server_cert_pem: PathBuf,
    server_key_pem: PathBuf,
}

fn generate_ephemeral_pki(dir: &Path) -> Option<GeneratedPki> {
    if Command::new("openssl").arg("version").output().is_err() {
        return None;
    }
    let ca_key = dir.join("ca.key");
    let ca_cert = dir.join("ca.pem");
    let srv_key = dir.join("server.key");
    let srv_csr = dir.join("server.csr");
    let srv_cert = dir.join("server.pem");
    let ca_cfg = dir.join("ca.cnf");
    let csr_cfg = dir.join("csr.cnf");
    let ext_cfg = dir.join("san.cnf");

    // Self-contained OpenSSL/LibreSSL configs isolate tests from the host's
    // default `openssl.cnf` (macOS LibreSSL's `/etc/ssl/openssl.cnf` sets
    // `x509_extensions = v3_ca`, which collides with `-addext` and produces
    // duplicate `basicConstraints` OIDs rejected by `rustls-webpki`).
    std::fs::write(
        &ca_cfg,
        "[req]\ndistinguished_name=dn\nx509_extensions=v3_ca\nprompt=no\n[dn]\nCN=supas3-test-ca\n[v3_ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
    )
    .unwrap();
    std::fs::write(
        &csr_cfg,
        "[req]\ndistinguished_name=dn\nprompt=no\n[dn]\nCN=127.0.0.1\n",
    )
    .unwrap();
    std::fs::write(
        &ext_cfg,
        "[v3_req]\nsubjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();

    // 1. Self-signed root CA
    let st = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            ca_key.to_str().unwrap(),
            "-out",
            ca_cert.to_str().unwrap(),
            "-days",
            "2",
            "-config",
            ca_cfg.to_str().unwrap(),
            "-extensions",
            "v3_ca",
        ])
        .status()
        .ok()?;
    assert!(st.success(), "openssl CA generation failed");

    // 2. Leaf key + CSR
    let st = Command::new("openssl")
        .args([
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            srv_key.to_str().unwrap(),
            "-out",
            srv_csr.to_str().unwrap(),
            "-config",
            csr_cfg.to_str().unwrap(),
        ])
        .status()
        .ok()?;
    assert!(st.success(), "openssl CSR generation failed");

    // 3. Sign leaf cert with CA + IP SAN
    let st = Command::new("openssl")
        .args([
            "x509",
            "-req",
            "-in",
            srv_csr.to_str().unwrap(),
            "-CA",
            ca_cert.to_str().unwrap(),
            "-CAkey",
            ca_key.to_str().unwrap(),
            "-CAcreateserial",
            "-out",
            srv_cert.to_str().unwrap(),
            "-days",
            "2",
            "-extfile",
            ext_cfg.to_str().unwrap(),
            "-extensions",
            "v3_req",
        ])
        .status()
        .ok()?;
    assert!(st.success(), "openssl leaf signing failed");

    Some(GeneratedPki {
        ca_cert_pem: ca_cert,
        server_cert_pem: srv_cert,
        server_key_pem: srv_key,
    })
}

struct MockTlsS3Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
}

impl Drop for MockTlsS3Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
    }
}

fn start_mock_tls_s3(cert_pem: &Path, key_pem: &Path) -> MockTlsS3Server {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_pem)
        .unwrap()
        .map(|c| c.unwrap())
        .collect();
    let key: PrivateKeyDer<'static> = PrivateKeyDer::from_pem_file(key_pem).unwrap();

    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let req_bg = requests.clone();

    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            if stop_bg.load(Ordering::Acquire) {
                break;
            }
            let cfg = config.clone();
            let req_cnt = req_bg.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let Ok(conn) = rustls::ServerConnection::new(cfg) else {
                    return;
                };
                let mut tls = rustls::StreamOwned::new(conn, stream);
                let mut buf = [0u8; 4096];
                let mut acc = Vec::new();
                loop {
                    match tls.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            acc.extend_from_slice(&buf[..n]);
                            if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                req_cnt.fetch_add(1, Ordering::AcqRel);
                let body = r#"<?xml version="1.0" encoding="UTF-8"?><ListAllMyBucketsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Owner><ID>owner</ID></Owner><Buckets><Bucket><Name>corp-tls-bucket</Name><CreationDate>2026-01-01T00:00:00.000Z</CreationDate></Bucket></Buckets></ListAllMyBucketsResult>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(resp.as_bytes());
                let _ = tls.flush();
            });
        }
    });

    MockTlsS3Server {
        addr,
        stop,
        requests,
    }
}

struct MockConnectProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    tunnels_accepted: Arc<AtomicUsize>,
    auth_rejections: Arc<AtomicUsize>,
}

impl Drop for MockConnectProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
    }
}

/// Minimal RFC 9110 HTTP CONNECT proxy requiring exact `Proxy-Authorization` header value.
fn start_mock_connect_proxy(expected_auth: String) -> MockConnectProxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let tunnels_accepted = Arc::new(AtomicUsize::new(0));
    let tunnels_bg = tunnels_accepted.clone();
    let auth_rejections = Arc::new(AtomicUsize::new(0));
    let rej_bg = auth_rejections.clone();

    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            let Ok((client, _)) = listener.accept() else {
                break;
            };
            if stop_bg.load(Ordering::Acquire) {
                break;
            }
            let expected = expected_auth.clone();
            let accepted = tunnels_bg.clone();
            let rejected = rej_bg.clone();
            std::thread::spawn(move || {
                let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = client.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(client.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                    return;
                }
                let mut auth_header = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                            auth_header = Some(v.trim().to_string());
                        }
                    }
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let mut client_write = client;
                if method != "CONNECT" {
                    let _ = client_write
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
                    return;
                }
                if auth_header.as_deref() != Some(expected.as_str()) {
                    rejected.fetch_add(1, Ordering::AcqRel);
                    let _ = client_write.write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    let _ = client_write.flush();
                    return;
                }
                let Ok(mut upstream) = TcpStream::connect(target) else {
                    let _ = client_write
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
                    return;
                };
                accepted.fetch_add(1, Ordering::AcqRel);
                let _ = client_write.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                let _ = client_write.flush();

                let mut c2u_read = reader.into_inner();
                let mut u2c_read = upstream.try_clone().unwrap();
                let mut u2c_write = client_write;
                let t1 = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c2u_read, &mut upstream);
                });
                let _ = std::io::copy(&mut u2c_read, &mut u2c_write);
                let _ = t1.join();
            });
        }
    });

    MockConnectProxy {
        addr,
        stop,
        tunnels_accepted,
        auth_rejections,
    }
}

#[tokio::test]
async fn custom_ca_authenticated_connect_proxy_no_proxy_and_pool_eviction_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let Some(pki) = generate_ephemeral_pki(dir.path()) else {
        eprintln!("skipping TLS E2E: openssl CLI not found in PATH");
        return;
    };

    let s3_server = start_mock_tls_s3(&pki.server_cert_pem, &pki.server_key_pem);
    // "alice:secret" -> base64 "YWxpY2U6c2VjcmV0"
    let proxy = start_mock_connect_proxy("Basic YWxpY2U6c2VjcmV0".into());

    let core_dir = dir.path().join("app-config");
    let core = Core::init(CoreOptions {
        config_dir: core_dir,
        events: Arc::new(|_| {}),
    })
    .await
    .unwrap();

    let mut profile = Profile::new(
        "Corp TLS S3".into(),
        CredentialType::CustomEndpoint {
            endpoint_url: format!("https://{}", s3_server.addr),
            access_key_id: "AKIA_TEST".into(),
            secret_access_key: "SECRET_TEST".into(),
        },
        Some("us-east-1".into()),
    );
    profile.compat = Compatibility {
        provider: Provider::Minio,
        addressing: Addressing::Path,
        ..Compatibility::preset(Provider::Minio)
    };
    let saved = profiles::add_profile(profile, core.profiles())
        .await
        .unwrap();

    let list_once = || {
        let pid = saved.id.clone();
        let profiles = core.profiles();
        let s3 = core.s3();
        async move { with_profile(pid, buckets::list_buckets(profiles, s3)).await }
    };

    // 1. Direct without custom CA MUST FAIL TLS verification against self-signed CA.
    let err = list_once()
        .await
        .expect_err("self-signed TLS endpoint must fail without custom CA");
    assert!(
        !err.to_string().is_empty(),
        "expected TLS failure without custom CA"
    );

    // 2. Configure custom CA PEM -> pool evicted -> direct TLS list_buckets SUCCEEDS!
    let ca_path = pki.ca_cert_pem.display().to_string();
    let snap = save_network_settings(
        NetworkSettings {
            proxy_mode: ProxyMode::Direct,
            proxy_url: None,
            proxy_username: None,
            no_proxy: None,
            custom_ca_paths: vec![ca_path.clone()],
        },
        ProxyPasswordAction::Keep,
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap();
    assert_eq!(snap.ca_certificate_count, 1);

    let listed = list_once().await.expect("TLS must succeed with custom CA");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "corp-tls-bucket");
    assert_eq!(proxy.tunnels_accepted.load(Ordering::Acquire), 0);

    // 3. Switch to Manual authenticated HTTP CONNECT proxy -> pool evicted -> traffic routes through proxy!
    let snap = save_network_settings(
        NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some(format!("http://{}", proxy.addr)),
            proxy_username: Some("alice".into()),
            no_proxy: None,
            custom_ca_paths: vec![ca_path.clone()],
        },
        ProxyPasswordAction::Set {
            password: "secret".into(),
        },
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap();
    assert!(matches!(
        snap.password_state,
        SecretState::Saved | SecretState::SessionOnly
    ));

    let listed_via_proxy = list_once()
        .await
        .expect("TLS through authenticated CONNECT proxy must succeed");
    assert_eq!(listed_via_proxy.len(), 1);
    assert!(
        proxy.tunnels_accepted.load(Ordering::Acquire) >= 1,
        "request must traverse the configured HTTP CONNECT proxy"
    );

    // 4. Add NO_PROXY = "127.0.0.1" -> pool evicted -> request bypasses proxy!
    let before_bypass = proxy.tunnels_accepted.load(Ordering::Acquire);
    save_network_settings(
        NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some(format!("http://{}", proxy.addr)),
            proxy_username: Some("alice".into()),
            no_proxy: Some("127.0.0.1".into()),
            custom_ca_paths: vec![ca_path.clone()],
        },
        ProxyPasswordAction::Keep,
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap();

    let listed_bypass = list_once()
        .await
        .expect("NO_PROXY bypass must succeed directly");
    assert_eq!(listed_bypass.len(), 1);
    assert_eq!(
        proxy.tunnels_accepted.load(Ordering::Acquire),
        before_bypass,
        "NO_PROXY matching 127.0.0.1 must bypass the proxy"
    );

    // 5. Wrong proxy password (no NO_PROXY) -> pool evicted -> proxy rejects with 407!
    save_network_settings(
        NetworkSettings {
            proxy_mode: ProxyMode::Manual,
            proxy_url: Some(format!("http://{}", proxy.addr)),
            proxy_username: Some("alice".into()),
            no_proxy: None,
            custom_ca_paths: vec![ca_path.clone()],
        },
        ProxyPasswordAction::Set {
            password: "wrong-password".into(),
        },
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap();
    assert!(
        list_once().await.is_err(),
        "wrong proxy password must fail after pool eviction"
    );
    assert!(
        proxy.auth_rejections.load(Ordering::Acquire) >= 1,
        "proxy must have seen and rejected the wrong credential"
    );

    // 6. Switch back to Direct -> keychain password cleared & direct TLS works again!
    let back = save_network_settings(
        NetworkSettings {
            proxy_mode: ProxyMode::Direct,
            proxy_url: None,
            proxy_username: None,
            no_proxy: None,
            custom_ca_paths: vec![ca_path],
        },
        ProxyPasswordAction::Keep,
        core.profiles(),
        core.s3(),
    )
    .await
    .unwrap();
    assert_eq!(back.password_state, SecretState::NotNeeded);
    let queried = get_network_settings(core.profiles(), core.s3())
        .await
        .unwrap();
    assert_eq!(queried.password_state, SecretState::NotNeeded);
    assert_eq!(list_once().await.unwrap().len(), 1);
    assert!(s3_server.requests.load(Ordering::Acquire) >= 4);

    // 7. SSRF isolation: transfer::web must STILL block this local TLS endpoint!
    let web_err = supas3_core::transfer::web::request(
        &format!("https://{}/", s3_server.addr),
        reqwest::Method::GET,
        reqwest::header::HeaderMap::new(),
    )
    .await
    .expect_err("transfer::web must remain strictly blocked from loopback/private endpoints");
    assert!(web_err.to_string().contains("public internet"));

    let _ = profiles::delete_profile(saved.id, core.profiles()).await;
    assert_eq!(core.shutdown(Duration::from_secs(2)).await, 0);
}
