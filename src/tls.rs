//! The TLS provider of the whole process, installed before anything can
//! open a connection.

/// Makes aws-lc-rs the process-wide rustls `CryptoProvider`.
///
/// `reqwest` takes the installed provider when there is one and only then
/// its own: *ring*, in the 0.12 that QuickPlay's update check
/// (src/update.rs) and waveflow-core are built with. Without this call
/// every connection would be *ring*'s.
///
/// aws-lc-rs rather than *ring* for its key exchange: it offers the hybrid
/// X25519MLKEM768 first, which *ring* does not have (rustls deprecates it
/// as a provider for that since 0.23.48). WaveFlow Desktop installs the
/// same one, the same way.
///
/// A second call changes nothing: `install_default` refuses once a default
/// exists, and that refusal is dropped.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::{mpsc, Arc};

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::NamedGroup;

    use super::install_crypto_provider;

    /// The name the test certificate is made for (src/testdata, the pair
    /// WaveFlow's own tests use: self-signed, for this name only).
    const HOST: &str = "feeds.example.org";

    /// What the process default offers once installed, in order: the hybrid
    /// group first, so a server that has it picks it.
    #[test]
    fn the_installed_provider_offers_the_hybrid_key_exchange_first() {
        install_crypto_provider();
        let provider = rustls::crypto::CryptoProvider::get_default().expect("a default provider");
        let first = provider.kx_groups.first().expect("a key exchange group");
        assert_eq!(first.name(), NamedGroup::X25519MLKEM768);
    }

    /// A TLS server for one connection, on a thread of its own, that tells
    /// which key exchange group the handshake settled on.
    fn server_telling_its_key_exchange() -> (u16, mpsc::Receiver<Option<NamedGroup>>) {
        let cert = CertificateDer::from(include_bytes!("testdata/self-signed-cert.der").to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            include_bytes!("testdata/self-signed-key.der").to_vec(),
        ));
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (told, group) = mpsc::channel();
        std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, tcp);
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let _ = told.send(
                stream
                    .conn
                    .negotiated_key_exchange_group()
                    .map(|group| group.name()),
            );
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            let _ = stream.flush();
        });
        (port, group)
    }

    /// A `reqwest` client built once the provider is installed, as the
    /// update check builds its own, handshakes with it and not with the
    /// *ring* its features compile in: the hybrid group is one *ring*
    /// cannot agree on at all.
    #[test]
    fn a_reqwest_client_takes_the_installed_provider() {
        install_crypto_provider();
        let (port, group) = server_telling_its_key_exchange();
        let root = reqwest::Certificate::from_der(include_bytes!("testdata/self-signed-cert.der"))
            .unwrap();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .add_root_certificate(root)
            .resolve(HOST, ([127, 0, 0, 1], port).into())
            .build()
            .unwrap();
        let status = client
            .get(format!("https://{HOST}:{port}/"))
            .send()
            .unwrap()
            .status();
        assert_eq!(status, reqwest::StatusCode::NO_CONTENT);
        assert_eq!(group.recv().unwrap(), Some(NamedGroup::X25519MLKEM768));
    }
}
