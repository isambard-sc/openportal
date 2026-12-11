// SPDX-FileCopyrightText: © 2024 Christopher Woods <Christopher.Woods@bristol.ac.uk>
// SPDX-License-Identifier: MIT

use anyhow::Result;

use crate::config::ServiceConfig;
use crate::error::Error;
use crate::{client, server};

///
/// Install rustls's `aws-lc-rs` provider as the process's default, which is what
/// `wss://` connections to a peer use.
///
/// Unlike `ring`, it offers the hybrid post-quantum key exchange
/// X25519MLKEM768, first (rustls's `prefer-post-quantum`), and falls back to
/// X25519 with a TLS endpoint that does not support it. This only changes which
/// groups the TLS handshake can offer, between an agent and the proxy that
/// terminates TLS in front of its peer. OpenPortal's own messages are still
/// protected by the pre-shared symmetric keys alone, and nothing is added to
/// its protocol - see `docs/specifications/security-model.md` §2.6.
///
/// Calling this again is harmless. It fails if a different provider - one
/// that does not prefer X25519MLKEM768 - was installed first.
///
pub fn install_crypto_provider() -> Result<(), Error> {
    let prefers_post_quantum = |provider: &rustls::crypto::CryptoProvider| {
        provider.kx_groups.first().map(|group| group.name())
            == Some(rustls::NamedGroup::X25519MLKEM768)
    };

    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // losing a race with another caller is fine - it is checked below
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }

    match rustls::crypto::CryptoProvider::get_default() {
        Some(provider) if prefers_post_quantum(provider) => Ok(()),
        Some(provider) => {
            tracing::error!(
                "A TLS provider offering {:?} was installed before OpenPortal's - \
                 it would not negotiate a post-quantum key exchange",
                provider
                    .kx_groups
                    .iter()
                    .map(|g| g.name())
                    .collect::<Vec<_>>()
            );
            Err(Error::NotExists(
                "Could not install the aws-lc-rs TLS provider: another was installed first"
                    .to_owned(),
            ))
        }
        None => Err(Error::NotExists(
            "Could not install the aws-lc-rs TLS provider".to_owned(),
        )),
    }
}

pub async fn run(config: ServiceConfig) -> Result<(), Error> {
    install_crypto_provider()?;

    let mut server_handles = vec![];
    let mut client_handles = vec![];

    tracing::info!(
        "Communication layer: {} version {}",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION")
    );

    if !config.clients().is_empty() {
        let my_config = config.clone();
        server_handles.push(tokio::spawn(async move { server::run(my_config).await }));
    }

    for server in config.servers() {
        // relayed servers (reached only via a blind relay proxy, see
        // `crate::relay`) have no real URL to dial directly - they are
        // bootstrapped separately, over the real connection to the proxy
        // itself (which is a normal, direct `servers` entry in its own
        // right, and so is dialled here as usual).
        if server.proxy().is_some() {
            continue;
        }

        let my_config = config.clone();
        client_handles.push(tokio::spawn(async move {
            client::run(my_config.clone(), server.to_peer()).await
        }));
    }

    if server_handles.is_empty() && client_handles.is_empty() {
        tracing::warn!("No servers or clients to run.");
    }

    if !server_handles.is_empty() {
        tracing::info!("Number of expected clients: {}", config.clients().len());
    }

    if !client_handles.is_empty() {
        tracing::info!("Number of expected servers: {}", client_handles.len());
    }

    for handle in server_handles {
        let _ = handle.await?;
    }

    for handle in client_handles {
        let _ = handle.await?;
    }

    tracing::info!("All handles joined.");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServiceConfig;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run() -> Result<()> {
        // this tests that the service can be configured and will run
        // (it will exit immediately as there are no clients or servers)
        let config = ServiceConfig::new(
            "test_server",
            "http://localhost",
            "127.0.0.1",
            &5544,
            &None,
            &None,
        )?;
        run(config).await?;

        Ok(())
    }
}

#[cfg(test)]
mod tls_tests {
    use super::*;
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::{ClientConfig, NamedGroup, RootCertStore, ServerConfig};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Run a TLS server on localhost that offers only `server_groups`, connect
    /// to it as a `wss://` connection does - a `ClientConfig` built from the
    /// process's default provider, which is how tokio-tungstenite builds one -
    /// and return the key exchange the two negotiated.
    async fn negotiate(
        server_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> NamedGroup {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_der = cert.cert.der().clone();
        let key_der: PrivateKeyDer<'static> =
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into();

        let mut server_provider = default_provider();
        server_provider.kx_groups = server_groups;

        let server_config = ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut buffer = [0u8; 4];
            tls.read_exact(&mut buffer).await.unwrap();
            tls.write_all(&buffer).await.unwrap();
            tls.flush().await.unwrap();
        });

        let mut roots = RootCertStore::empty();
        roots.add(cert_der).unwrap();

        // `builder()` takes the process's default provider
        let client_config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
        let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut tls = connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();

        // the connection works, not just the handshake
        tls.write_all(b"ping").await.unwrap();
        let mut echo = [0u8; 4];
        tls.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"ping");

        server.await.unwrap();

        tls.get_ref()
            .1
            .negotiated_key_exchange_group()
            .unwrap()
            .name()
    }

    /// The agents' HTTPS calls (Slurm REST, FreeIPA, the bridge's signal URL,
    /// the Python client) go through reqwest, built without a TLS provider of
    /// its own, so it uses the one installed here. Against a server that offers
    /// *only* X25519MLKEM768, the request succeeds only if reqwest offered it.
    #[tokio::test]
    async fn test_https_client_negotiates_post_quantum() {
        install_crypto_provider().unwrap();

        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_der = cert.cert.der().clone();
        let key_der: PrivateKeyDer<'static> =
            PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into();

        let mut server_provider = default_provider();
        server_provider.kx_groups = vec![kx_group::X25519MLKEM768];

        let server_config = ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let group = tls
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap()
                .name();

            // read the request headers, then answer
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                tls.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            tls.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .unwrap();
            tls.shutdown().await.unwrap();
            group
        });

        let client = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_der(&cert_der).unwrap())
            .build()
            .unwrap();

        let body = client
            .get(format!("https://localhost:{}/", port))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();

        assert_eq!(body, "ok");
        assert_eq!(server.await.unwrap(), NamedGroup::X25519MLKEM768);
    }

    #[test]
    fn test_provider_prefers_post_quantum() {
        install_crypto_provider().unwrap();
        // a second call is harmless
        install_crypto_provider().unwrap();

        let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
        assert_eq!(
            provider.kx_groups.first().map(|g| g.name()),
            Some(NamedGroup::X25519MLKEM768)
        );
    }

    #[tokio::test]
    async fn test_post_quantum_key_exchange_with_classical_fallback() {
        install_crypto_provider().unwrap();

        // a proxy that supports it (Caddy 2.10+, nginx with OpenSSL 3.5+)
        assert_eq!(
            negotiate(default_provider().kx_groups).await,
            NamedGroup::X25519MLKEM768
        );

        // a proxy that offers only classical groups still connects
        assert_eq!(negotiate(vec![kx_group::X25519]).await, NamedGroup::X25519);
        assert_eq!(
            negotiate(vec![kx_group::SECP256R1]).await,
            NamedGroup::secp256r1
        );
    }
}
