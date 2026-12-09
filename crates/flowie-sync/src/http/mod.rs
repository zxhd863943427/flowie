//! The desktop's driver for the self-hosted backend (`flowie-server`): blocking HTTP, so it
//! runs on a plain thread beside the writer, with no async runtime.
//!
//! The protocol, shared with the server:
//! - `POST {base}/v1/zones/{zone}/modify` with `{"saves": [Envelope]}` answers
//!   `{"results": [SaveResult]}`;
//! - `GET {base}/v1/zones/{zone}/changes?since=&limit=&wait=` answers a [`ChangeBatch`],
//!   holding the request up to `wait` seconds while nothing is new.
//!
//! Every request carries `Authorization: Bearer <device token>`.

use std::sync::Arc;
use std::time::Duration;

pub use ureq;

use crate::engine::{Backend, ChangeBatch, SaveResult};
use crate::wire::{Envelope, ModifyRequest, ModifyResponse};

#[cfg(target_vendor = "apple")]
#[path = "tls_apple.rs"]
mod tls;
#[cfg(target_os = "windows")]
#[path = "tls_windows.rs"]
mod tls;
#[cfg(all(not(target_vendor = "apple"), not(target_os = "windows"), not(target_family = "wasm")))]
#[path = "tls_rustls.rs"]
mod tls;
#[cfg(target_family = "wasm")]
#[path = "tls_wasm.rs"]
mod tls;

/// `ureq::AgentBuilder::tls_connector` requires `T: Sized`, so bridge the `Arc<dyn TlsConnector>`
/// returned by the platform `tls` module.
struct SharedTls(Arc<dyn ureq::TlsConnector>);

impl ureq::TlsConnector for SharedTls {
    fn connect(&self, dns_name: &str, io: Box<dyn ureq::ReadWrite>) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        self.0.connect(dns_name, io)
    }
}

/// Build a blocking `ureq::Agent` wired with the platform's native TLS roots.
pub fn agent(connect_timeout: Duration, read_timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .tls_connector(Arc::new(SharedTls(tls::connector())))
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .build()
}

/// One outline (zone) on a self-hosted server.
pub struct HttpBackend {
    base: String,
    zone: String,
    token: String,
    agent: ureq::Agent,
    /// How long a pull may wait on the server for something new.
    pub wait: Duration,
}

impl HttpBackend {
    /// `base` is the server's URL (`https://sync.example.com`), `zone` the outline's name on
    /// it, `token` this device's token.
    pub fn new(base: &str, zone: &str, token: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .tls_connector(Arc::new(SharedTls(tls::connector())))
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(90))
            .build();
        HttpBackend {
            base: base.trim_end_matches('/').to_string(),
            zone: zone.to_string(),
            token: token.to_string(),
            agent,
            wait: Duration::ZERO,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/zones/{}/{path}", self.base, self.zone)
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.token)
    }
}

fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            format!("the server answered {code}: {}", body.trim())
        }
        ureq::Error::Transport(t) => format!("couldn't reach the server: {t}"),
    }
}

impl HttpBackend {
    fn blob_url(&self, name: &str) -> String {
        format!("{}/v1/blobs/{name}", self.base)
    }
}

impl Backend for HttpBackend {
    fn has_blob(&mut self, name: &str) -> Result<bool, String> {
        match self.agent.head(&self.blob_url(name)).set("Authorization", &self.auth()).call() {
            Ok(_) => Ok(true),
            Err(ureq::Error::Status(404, _)) => Ok(false),
            Err(e) => Err(describe(e)),
        }
    }

    fn put_blob(&mut self, name: &str, bytes: Vec<u8>) -> Result<(), String> {
        self.agent.put(&self.blob_url(name)).set("Authorization", &self.auth()).send_bytes(&bytes).map(drop).map_err(describe)
    }

    fn get_blob(&mut self, name: &str) -> Result<Option<Vec<u8>>, String> {
        match self.agent.get(&self.blob_url(name)).set("Authorization", &self.auth()).call() {
            Ok(response) => {
                use std::io::Read;
                let mut bytes = Vec::new();
                Read::take(response.into_reader(), 64 << 20).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                Ok(Some(bytes))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(e) => Err(describe(e)),
        }
    }

    fn modify(&mut self, saves: Vec<Envelope>) -> Result<Vec<SaveResult>, String> {
        let response: ModifyResponse = self
            .agent
            .post(&self.url("modify"))
            .set("Authorization", &self.auth())
            .send_json(ModifyRequest { saves })
            .map_err(describe)?
            .into_json()
            .map_err(|e| format!("the server's answer didn't parse: {e}"))?;
        Ok(response.results)
    }

    fn set_wait(&mut self, wait: Duration) {
        self.wait = wait;
    }

    fn changes(&mut self, cursor: Option<&str>, limit: usize) -> Result<ChangeBatch, String> {
        let mut request = self
            .agent
            .get(&self.url("changes"))
            .set("Authorization", &self.auth())
            .query("limit", &limit.to_string())
            .query("wait", &self.wait.as_secs().to_string());
        if let Some(cursor) = cursor {
            request = request.query("since", cursor);
        }
        request.call().map_err(describe)?.into_json().map_err(|e| format!("the server's answer didn't parse: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::*;

    #[test]
    fn tls_connector_constructs_and_rejects_non_tls_peer() {
        let connector = tls::connector();

        // A peer that immediately sends plain HTTP instead of a TLS ServerHello must fail
        // cleanly without panicking — for both a hostname and a bracketed IPv6 literal.
        for host in ["localhost", "[::1]"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                if let Ok((mut peer, _)) = listener.accept() {
                    let mut buf = [0u8; 256];
                    let _ = peer.read(&mut buf);
                    let _ = peer.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                }
            });

            let stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();

            assert!(connector.connect(host, Box::new(stream)).is_err(), "expected TLS handshake failure for {host}");
            server.join().unwrap();
        }
    }

    #[test]
    fn http_backend_handles_plain_http_and_tls_handshake_errors() {
        // Plain HTTP round-trip succeeds with the custom TLS connector installed.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"{"records":[],"cursor":"42","more":false}"#;
        let server = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = peer.read(&mut req);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            peer.write_all(response.as_bytes()).unwrap();
        });

        let mut backend = HttpBackend::new(&format!("http://{addr}"), "outline", "tok");
        let batch = backend.changes(None, 10).unwrap();
        assert_eq!(batch.cursor, "42");
        assert!(batch.records.is_empty());
        assert!(!batch.more);
        server.join().unwrap();

        // HTTPS against a non-TLS listener reports a transport error cleanly without panicking.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut peer, _)) = listener.accept() {
                let mut req = [0u8; 256];
                let _ = peer.read(&mut req);
                let _ = peer.write_all(b"not-tls-at-all\r\n");
            }
        });

        let mut tls_backend = HttpBackend::new(&format!("https://{addr}"), "outline", "tok");
        let err = tls_backend.changes(None, 10).unwrap_err();
        assert!(err.starts_with("couldn't reach the server:"), "unexpected error: {err}");
        server.join().unwrap();
    }
}
