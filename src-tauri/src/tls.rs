//! How the app's HTTP clients set up TLS.
//!
//! reqwest is built with `rustls-no-provider`: rustls runs on `ring`, the crypto library the app
//! already uses, and checks a server's certificate against the operating system's certificate
//! list through `rustls-platform-verifier`. Two things follow from that, and this module owns
//! both of them:
//!
//! - reqwest panics when it builds any client before a crypto provider is installed, for plain
//!   HTTP too. [`install_crypto_provider`] installs one, and each entry point calls it first:
//!   `run()`, and the sync watchdog, which runs before `run()`.
//! - A client that checks certificates reads the system's list when it is built, and on Linux the
//!   build fails when it finds none. Clients that only talk plain HTTP to this machine come from
//!   [`local_client_builder`] and [`local_blocking_client_builder`], which never read it.

use std::error::Error;

/// Install `ring` as rustls's crypto provider for this process, unless one is installed already.
///
/// Calling it again is harmless, and so is two threads calling it at once: `install_default`
/// lets exactly one install succeed and returns an error, never a panic, to every other.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A client for plain HTTP to a service on this machine, such as the bundled Syncthing.
///
/// It trusts no certificate at all, so building it never reads the system's list: it builds on a
/// system that has none, and costs nothing to build. An HTTPS request through it always fails.
pub fn local_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_certs_only([])
}

/// [`local_client_builder`] for the blocking client.
pub fn local_blocking_client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().tls_certs_only([])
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

#[cfg(test)]
pub(crate) mod test_support {
    //! A way to run a test in a process of its own.

    /// Set in a process `run_in_fresh_process` starts, to the name of the test it runs.
    const FRESH_PROCESS: &str = "SECOND_BRAIN_FRESH_PROCESS_TEST";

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
}

#[cfg(test)]
mod tests {
    use super::test_support::{in_fresh_process, run_in_fresh_process};
    use super::*;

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

    /// The platform verifier reads `SSL_CERT_FILE` and `SSL_CERT_DIR` instead of the system's
    /// own list when either is set, which makes a system with no certificates. On Windows the
    /// list is the system store, which a test cannot empty.
    #[cfg(target_os = "linux")]
    #[test]
    fn local_clients_build_and_work_when_the_system_has_no_certificates() {
        const TEST: &str =
            "tls::tests::local_clients_build_and_work_when_the_system_has_no_certificates";
        if !in_fresh_process(TEST) {
            let empty = std::env::temp_dir().join(format!("no-certs-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&empty).unwrap();
            let missing = empty.join("missing.pem");
            run_in_fresh_process(
                TEST,
                &[
                    ("SSL_CERT_FILE", missing.as_os_str()),
                    ("SSL_CERT_DIR", empty.as_os_str()),
                ],
            );
            let _ = std::fs::remove_dir_all(&empty);
            return;
        }
        install_crypto_provider();
        let error = reqwest::blocking::Client::builder()
            .build()
            .expect_err("with no certificates, a client that checks them cannot be built");
        assert_ne!(build_failure(&error), "builder error", "{error:?}");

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
