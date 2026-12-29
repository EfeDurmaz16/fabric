//! TRIAL ONLY: iroh-relay with a self-signed root, as a user without a domain would run it.
#![expect(clippy::print_stdout, reason = "a trial tool reports on stdout")]

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use fabric_core::id::NodeId;
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig, Server,
    ServerConfig, TlsConfig,
};
use iroh_trial::{AnyError, arg, need};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

/// Admits the ids given with `--allow id,id`, or everyone, and prints what it learns.
#[derive(Debug)]
struct Allow(Option<Vec<NodeId>>);

impl AccessControl for Allow {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = NodeId::from_bytes(*request.endpoint_id().as_bytes());
        let allowed = self.0.as_ref().is_none_or(|ids| ids.contains(&id));
        println!("relay: connect id={id} allowed={allowed}");
        if allowed {
            Access::Allow
        } else {
            Access::Deny { reason: None }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), AnyError> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let ip: IpAddr = need("ip")?.parse()?;
    let port: u16 = need("port")?.parse()?;
    let dir = std::path::PathBuf::from(need("dir")?);
    let (cert_file, key_file) = (dir.join("relay.der"), dir.join("relay.key"));
    // Kept across restarts, so a restarted relay is the same relay to its nodes.
    if !cert_file.exists() {
        let key = rcgen::KeyPair::generate()?;
        let cert = rcgen::CertificateParams::new(vec![ip.to_string()])?.self_signed(&key)?;
        std::fs::write(&key_file, key.serialize_der())?;
        std::fs::write(&cert_file, cert.der())?;
    }
    let cert = rustls::pki_types::CertificateDer::from(std::fs::read(&cert_file)?);
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(std::fs::read(&key_file)?));
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;

    let https = SocketAddr::new(ip, port);
    let mut relay = RelayConfig::new(SocketAddr::new(ip, 0));
    relay.tls = Some(TlsConfig::new(
        https,
        CertConfig::Manual {
            server_config: tls.clone(),
        },
    ));
    relay.access = Arc::new(Allow(
        arg("allow")
            .map(|a| a.split(',').map(str::parse).collect::<Result<_, _>>())
            .transpose()?,
    ));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let mut quic = QuicConfig::new(https);
    quic.server_config = Some(tls);
    config.quic = Some(quic);
    let mut server = Server::spawn(config).await?;
    println!("relay: ready https://{https} quic={:?}", server.quic_addr());
    let _ended = server.join().await?;
    Ok(())
}
