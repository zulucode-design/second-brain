//! How the app's HTTP clients set up TLS.
//!
//! reqwest is built with `rustls-no-provider`: rustls runs on `ring`, the provider this module
//! installs, and checks a server's certificate against the operating system's certificate list
//! through `rustls-platform-verifier`. Three things follow from that, and this module owns
//! each of them:
//!
//! - reqwest panics when it builds any client before a crypto provider is installed, for plain
//!   HTTP too. [`install_crypto_provider`] installs one, and each entry point calls it before it
//!   can build a client: `run()`, and the sync watchdog, whose process never calls `run()`.
//! - On Linux, building a client that checks certificates reads the system's list, and fails
//!   when it finds none; on Windows the list is consulted during each handshake instead. Clients
//!   that only talk plain HTTP to this machine come from [`local_client_builder`] and
//!   [`local_blocking_client_builder`], which never use it.
//! - A refused certificate is buried in the error's chain, where it reads as a failure to connect.
//!   [`untrusted_certificate`] finds it, so a feature can say that the certificate was not trusted
//!   rather than that the server could not be reached.

use std::error::Error;

/// Install `ring` as rustls's crypto provider for this process, unless one is installed already.
///
/// Calling it again is harmless, and so is two threads calling it at once: `install_default`
/// lets exactly one install succeed and returns an error, never a panic, to every other.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A client that checks certificates against the operating system's list. See [`build_failure`] for
/// when there is none.
// guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
#[expect(clippy::disallowed_methods, reason = "this is the helper")]
pub fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

/// [`client_builder`] for the blocking client.
// guard-allow weakened-guard: the attribute gives the reason, and fails once the call is gone
#[expect(clippy::disallowed_methods, reason = "this is the helper")]
pub fn blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
}

/// A client for plain HTTP to a service on this machine, such as the bundled Syncthing.
///
/// It trusts no certificate: `tls_certs_only` with an empty list gives it an empty root store in
/// place of the platform verifier, so building it never reads the system's list and works on a
/// system that has none. An HTTPS request through it always fails.
pub fn local_client_builder() -> reqwest::ClientBuilder {
    client_builder().tls_certs_only([])
}

/// [`local_client_builder`] for the blocking client.
pub fn local_blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    blocking_client_builder().tls_certs_only([])
}

/// Why a client could not be built, for the message its caller shows.
///
/// reqwest's own text for every such failure is "builder error". The reason, such as a system
/// with no certificates to check HTTPS against, is only in its source chain.
pub fn build_failure(error: &reqwest::Error) -> String {
    let mut reasons = Vec::new();
    let mut source = error.source();
    while let Some(cause) = source {
        reasons.push(cause.to_string());
        source = cause.source();
    }
    if reasons.is_empty() {
        error.to_string()
    } else {
        reasons.join(": ")
    }
}

/// rustls's reason, when `error` comes from a server certificate this app refused to trust.
///
/// reqwest reports such a failure as a failure to connect, since it happens in the TLS handshake
/// before any request is sent. rustls's error sits inside the handshake's I/O errors, and an I/O
/// error's `source()` skips the error it wraps, so each one is opened here by hand.
pub fn untrusted_certificate<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a rustls::Error> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(tls @ rustls::Error::InvalidCertificate(_)) =
            error.downcast_ref::<rustls::Error>()
        {
            return Some(tls);
        }
        current = match error.downcast_ref::<std::io::Error>() {
            Some(io) => io.get_ref().map(|inner| inner as &(dyn Error + 'static)),
            None => error.source(),
        };
    }
    None
}

/// Where rustls-platform-verifier logs, on every platform it checks certificates on.
const VERIFIER_LOG_MODULE: &str = "rustls_platform_verifier::verification";

/// Whether the app's log keeps a record. It drops one kind only.
///
/// rustls-platform-verifier logs each certificate it refuses at error level, and on Linux that
/// line can name the host the certificate was for. Every feature already tells the person that
/// the certificate was not trusted, so the line is dropped. The same module's warnings, about
/// system certificates that could not be loaded, stay: they explain a real failure, and warn is
/// the only other level it logs at above debug.
pub fn keeps_log_record(metadata: &log::Metadata) -> bool {
    let target = metadata.target();
    let from_verifier = target
        .strip_prefix(VERIFIER_LOG_MODULE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"));
    !(from_verifier && metadata.level() == log::Level::Error)
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A local HTTPS server no system trusts, and a way to run a test in a process of its own.

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::Arc;
    use std::time::Duration;

    /// A self-signed certificate for `localhost`, made for these tests and trusted by no system.
    const CERTIFICATE: &str = include_str!("../test-fixtures/deps-reqwest013/localhost-cert.pem");
    /// Test key for `CERTIFICATE`, made for these tests only. It protects nothing.
    const TEST_KEY: &str = include_str!("../test-fixtures/deps-reqwest013/localhost-key.pem");

    /// Set in a process `run_in_fresh_process` starts, to the name of the test it runs.
    const FRESH_PROCESS: &str = "SECOND_BRAIN_FRESH_PROCESS_TEST";

    /// An HTTPS server on loopback that presents the self-signed certificate.
    ///
    /// It answers every connection until the test ends. For each one it reports whether a
    /// request arrived, which only happens when the client accepted the certificate.
    pub(crate) fn self_signed_server() -> (SocketAddr, Receiver<bool>) {
        let certificates = CertificateDer::pem_slice_iter(CERTIFICATE.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("read the test certificate");
        let key = PrivateKeyDer::from_pem_slice(TEST_KEY.as_bytes()).expect("read the test key");
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(certificates, key)
            .expect("server certificate"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("read test server address");
        let (sender, received) = mpsc::channel();
        // `localhost` can resolve to `::1` first, and Windows retries a refused loopback connect
        // for seconds, so the same port also listens there when it is free.
        if let Ok(ipv6) = TcpListener::bind(("::1", address.port())) {
            serve(ipv6, config.clone(), sender.clone());
        }
        serve(listener, config, sender);
        (address, received)
    }

    fn serve(listener: TcpListener, config: Arc<rustls::ServerConfig>, sender: Sender<bool>) {
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let config = config.clone();
                let sender = sender.clone();
                std::thread::spawn(move || {
                    let _ = sender.send(answer(stream, config));
                });
            }
        });
    }

    fn answer(stream: TcpStream, config: Arc<rustls::ServerConfig>) -> bool {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let Ok(connection) = rustls::ServerConnection::new(config) else {
            return false;
        };
        let mut tls = rustls::StreamOwned::new(connection, stream);
        let mut buffer = [0_u8; 2048];
        // The first read runs the handshake. A client that refuses the certificate ends it
        // there, and no request ever arrives.
        match tls.read(&mut buffer) {
            Ok(read) if read > 0 => {
                let _ = tls.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                true
            }
            _ => false,
        }
    }

    /// The `https://localhost` address of `server`, as a client would be given it.
    pub(crate) fn localhost_url(server: SocketAddr) -> String {
        format!("https://localhost:{}", server.port())
    }

    /// The error a blocking client from `safe_fetch::pinned_client` gets from the self-signed
    /// server.
    pub(crate) fn refused_certificate_error() -> reqwest::Error {
        super::install_crypto_provider();
        let (server, _received) = self_signed_server();
        crate::safe_fetch::pinned_client("localhost", &[server], Duration::from_secs(10))
            .build()
            .expect("build a client that checks certificates")
            .get(localhost_url(server))
            .send()
            .expect_err("a self-signed certificate must be refused")
    }

    /// Whether this process was started by `run_in_fresh_process` to run `test`.
    pub(crate) fn in_fresh_process(test: &str) -> bool {
        std::env::var_os(FRESH_PROCESS).is_some_and(|value| value == test)
    }

    /// Run `test`, given by its full path, again in a new process of this test binary with `env`
    /// set, and fail unless it passes there.
    ///
    /// The crypto provider is installed once per process and never removed, so only a new
    /// process can show what happens before anything installs it.
    pub(crate) fn run_in_fresh_process(test: &str, env: &[(&str, &std::ffi::OsStr)]) {
        let mut command =
            std::process::Command::new(std::env::current_exe().expect("locate the test binary"));
        command
            .args([test, "--exact", "--test-threads=1", "--nocapture"])
            .env(FRESH_PROCESS, test);
        for (name, value) in env {
            command.env(name, value);
        }
        let output = command.output().expect("start the test in a new process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{test} failed in a new process\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// `run_in_fresh_process`, in a process where the system has no certificates.
    ///
    /// On Linux the platform verifier loads certificates through rustls-native-certs, which reads
    /// `SSL_CERT_FILE` and `SSL_CERT_DIR` instead of the system's list when either is set, so
    /// pointing both at nothing leaves it none. The Windows verifier ignores both, so there the
    /// new process still has the system's certificates.
    pub(crate) fn run_without_system_certificates(test: &str) {
        struct RemoveOnDrop(std::path::PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let empty =
            RemoveOnDrop(std::env::temp_dir().join(format!("no-certs-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir_all(&empty.0).expect("create an empty certificate folder");
        let missing = empty.0.join("missing.pem");
        run_in_fresh_process(
            test,
            &[
                ("SSL_CERT_FILE", missing.as_os_str()),
                ("SSL_CERT_DIR", empty.0.as_os_str()),
            ],
        );
    }

    /// Fail unless this process really has no system certificates, so a test that needs none
    /// cannot pass for the wrong reason. Call it after the crypto provider is installed, and off
    /// the async runtime.
    #[cfg(target_os = "linux")]
    pub(crate) fn assert_no_system_certificates() {
        let error = reqwest::blocking::Client::builder()
            .build()
            .expect_err("this process was meant to have no system certificates");
        assert_ne!(super::build_failure(&error), "builder error", "{error:?}");
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::test_support::{assert_no_system_certificates, run_without_system_certificates};
    use super::test_support::{
        in_fresh_process, localhost_url, refused_certificate_error, run_in_fresh_process,
        self_signed_server,
    };
    use super::*;
    use std::time::Duration;

    #[test]
    fn installing_the_provider_twice_and_from_two_threads_at_once_does_not_panic() {
        const TEST: &str =
            "tls::tests::installing_the_provider_twice_and_from_two_threads_at_once_does_not_panic";
        if !in_fresh_process(TEST) {
            run_in_fresh_process(TEST, &[]);
            return;
        }
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_none(),
            "a new process starts with no provider"
        );
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    install_crypto_provider();
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("an install must not panic");
        }
        install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        reqwest::blocking::Client::builder()
            .build()
            .expect("a client builds once the provider is installed");
    }

    #[tokio::test]
    async fn a_server_with_a_self_signed_certificate_is_refused() {
        install_crypto_provider();
        let (server, received) = self_signed_server();
        // The builder every HTTPS client in the app starts from: the operating system's list.
        let error = reqwest::Client::builder()
            .resolve("localhost", server)
            .build()
            .expect("build a client that checks certificates")
            .get(localhost_url(server))
            .send()
            .await
            .expect_err("a self-signed certificate must be refused");

        assert!(untrusted_certificate(&error).is_some(), "{error:?}");
        // Refused in the handshake, so `is_connect()` is true, which Notion reads as a request
        // that was never sent.
        assert!(error.is_connect(), "{error:?}");
        assert!(!error.is_timeout(), "{error:?}");
        let answered = received
            .recv_timeout(Duration::from_secs(5))
            .expect("the server saw the connection");
        assert!(
            !answered,
            "no request may reach a server whose certificate was refused"
        );
    }

    #[test]
    fn a_pinned_client_refuses_a_self_signed_certificate_too() {
        // The blocking client clipping and the image proxy build through `safe_fetch`.
        let error = refused_certificate_error();
        assert!(untrusted_certificate(&error).is_some(), "{error:?}");
        assert!(error.is_connect(), "{error:?}");
    }

    #[test]
    fn a_closed_port_is_not_mistaken_for_a_refused_certificate() {
        install_crypto_provider();
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let error = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("https://{address}/"))
            .send()
            .expect_err("nothing listens there");
        assert!(untrusted_certificate(&error).is_none(), "{error:?}");
    }

    #[test]
    fn a_local_client_cannot_be_used_for_https() {
        // It trusts no certificate, so it can never stand in for a client that checks them.
        install_crypto_provider();
        let (server, _received) = self_signed_server();
        let error = local_blocking_client_builder()
            .resolve("localhost", server)
            .build()
            .expect("build a local client")
            .get(localhost_url(server))
            .send()
            .expect_err("a local client must refuse every certificate");
        assert!(untrusted_certificate(&error).is_some(), "{error:?}");
    }

    fn kept(target: &str, level: log::Level) -> bool {
        keeps_log_record(&log::Metadata::builder().target(target).level(level).build())
    }

    #[test]
    fn the_log_drops_the_verifiers_error_line_and_nothing_else() {
        for module in [
            "rustls_platform_verifier::verification::others",
            "rustls_platform_verifier::verification::windows",
        ] {
            assert!(!kept(module, log::Level::Error), "{module}");
            assert!(kept(module, log::Level::Warn), "{module}");
        }
        for target in [
            "app_lib::notion::publish",
            "reqwest::blocking::client",
            "rustls::common_state",
            "rustls_platform_verifier",
            "rustls_platform_verifier::verification_elsewhere",
        ] {
            assert!(kept(target, log::Level::Error), "{target}");
        }
    }

    /// Every record logged in this process, with whether the app's log keeps it.
    struct Captured(std::sync::Mutex<Vec<(String, log::Level, String, bool)>>);

    impl log::Log for Captured {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push((
                record.target().to_string(),
                record.level(),
                record.args().to_string(),
                keeps_log_record(record.metadata()),
            ));
        }

        fn flush(&self) {}
    }

    static CAPTURED: Captured = Captured(std::sync::Mutex::new(Vec::new()));

    /// Send every record from here on to `CAPTURED`, at the app's level. A process has one
    /// logger, so only a test in a process of its own may call this.
    fn capture_logs() {
        log::set_logger(&CAPTURED).expect("no other logger in this process");
        log::set_max_level(log::LevelFilter::Info);
    }

    fn captured() -> Vec<(String, log::Level, String, bool)> {
        CAPTURED.0.lock().unwrap().clone()
    }

    fn from_verifier(target: &str) -> bool {
        target.starts_with(VERIFIER_LOG_MODULE)
    }

    /// The verifier's own line for a refusal, as it really logs it, is the one record dropped.
    #[test]
    fn a_refused_certificate_leaves_no_verifier_line_in_the_log() {
        const TEST: &str = "tls::tests::a_refused_certificate_leaves_no_verifier_line_in_the_log";
        if !in_fresh_process(TEST) {
            run_in_fresh_process(TEST, &[]);
            return;
        }
        capture_logs();
        install_crypto_provider();
        let (server, _received) = self_signed_server();
        let error = tokio::runtime::Runtime::new().unwrap().block_on(async {
            reqwest::Client::builder()
                .resolve("localhost", server)
                .build()
                .expect("build a client that checks certificates")
                .get(localhost_url(server))
                .send()
                .await
                .expect_err("a self-signed certificate must be refused")
        });
        assert!(untrusted_certificate(&error).is_some(), "{error:?}");

        let records = captured();
        let refusals: Vec<_> = records
            .iter()
            .filter(|(target, level, message, _)| {
                from_verifier(target)
                    && *level == log::Level::Error
                    && message.starts_with("failed to verify TLS certificate")
            })
            .collect();
        assert!(!refusals.is_empty(), "no refusal was logged: {records:?}");
        let dropped: Vec<_> = records.iter().filter(|(.., kept)| !kept).collect();
        assert_eq!(
            dropped, refusals,
            "only the verifier's refusal may be dropped"
        );
    }

    /// Only Linux can be made to have no system certificates; see
    /// `run_without_system_certificates`.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_verifiers_warnings_about_unloadable_certificates_stay_in_the_log() {
        const TEST: &str =
            "tls::tests::the_verifiers_warnings_about_unloadable_certificates_stay_in_the_log";
        if !in_fresh_process(TEST) {
            run_without_system_certificates(TEST);
            return;
        }
        capture_logs();
        install_crypto_provider();
        reqwest::blocking::Client::builder()
            .build()
            .expect_err("with no certificates, a client that checks them cannot be built");

        let records = captured();
        let warnings: Vec<_> = records
            .iter()
            .filter(|(target, level, ..)| from_verifier(target) && *level == log::Level::Warn)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|(_, _, message, _)| message.starts_with("Error loading CA root certificate")),
            "the missing certificate file was not reported: {records:?}"
        );
        assert!(warnings.iter().all(|(.., kept)| *kept), "{warnings:?}");
    }

    /// Only Linux can be made to have no system certificates; see
    /// `run_without_system_certificates`.
    #[cfg(target_os = "linux")]
    #[test]
    fn local_clients_build_and_work_when_the_system_has_no_certificates() {
        const TEST: &str =
            "tls::tests::local_clients_build_and_work_when_the_system_has_no_certificates";
        if !in_fresh_process(TEST) {
            run_without_system_certificates(TEST);
            return;
        }
        install_crypto_provider();
        assert_no_system_certificates();

        let server = plain_http_server();
        let blocking = local_blocking_client_builder()
            .build()
            .expect("a local client needs no certificates");
        assert!(blocking
            .get(format!("http://{server}/"))
            .send()
            .unwrap()
            .status()
            .is_success());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let status = runtime.block_on(async {
            local_client_builder()
                .build()
                .expect("a local client needs no certificates")
                .get(format!("http://{server}/"))
                .send()
                .await
                .unwrap()
                .status()
        });
        assert!(status.is_success());
    }

    /// Answers every connection with an empty 200, over plain HTTP.
    #[cfg(target_os = "linux")]
    fn plain_http_server() -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut buffer = [0_u8; 2048];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        address
    }
}
