//! Parent-death cleanup for the bundled Syncthing process.
//!
//! The sidecar lifecycle owns when Syncthing runs. This narrow helper owns only the process
//! boundary needed when the operating system terminates the app without its normal shutdown.

use std::time::Duration;

const WATCHDOG_FLAG: &str = "--helix-sync-watchdog";
const WATCHDOG_API_KEY: &str = "HELIX_SYNC_WATCHDOG_API_KEY";

/// Run the hidden watchdog mode before initializing Tauri.
pub(crate) fn run_if_requested() -> bool {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(WATCHDOG_FLAG) {
        return false;
    }
    let parsed = args
        .get(2)
        .and_then(|value| value.parse::<u32>().ok())
        .zip(args.get(3).and_then(|value| value.parse::<u32>().ok()))
        .zip(args.get(4).and_then(|value| value.parse::<u16>().ok()));
    let api_key = std::env::var(WATCHDOG_API_KEY).ok();
    let Some(((parent_pid, sidecar_pid), gui_port)) = parsed else {
        return true;
    };
    let Some(api_key) = api_key.filter(|value| !value.is_empty()) else {
        return true;
    };

    while process_is_alive(parent_pid) && process_is_alive(sidecar_pid) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if process_is_alive(parent_pid) {
        return true;
    }
    shut_down_syncthing(sidecar_pid, gui_port, &api_key);
    true
}

/// Ask Syncthing to shut down through its API, and end its process if it does not.
///
/// It ends the process too when no client can be built, so Syncthing never outlives the app.
fn shut_down_syncthing(sidecar_pid: u32, gui_port: u16, api_key: &str) {
    let endpoint = format!("http://127.0.0.1:{gui_port}/rest/system/shutdown");
    if let Ok(client) = shutdown_client() {
        for _ in 0..40 {
            if client
                .post(&endpoint)
                .header("X-API-Key", api_key)
                .send()
                .map(|response| response.status().is_success())
                .unwrap_or(false)
            {
                return;
            }
            if !process_is_alive(sidecar_pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    terminate_process(sidecar_pid);
}

/// The client the watchdog asks Syncthing to shut down with.
///
/// The watchdog process returns before `run()`, so this installs the crypto provider itself:
/// reqwest panics on a client built without one. It talks plain HTTP to loopback, so the client
/// reads no certificates, and a system without any still has Syncthing shut down.
fn shutdown_client() -> Result<reqwest::blocking::Client, reqwest::Error> {
    crate::tls::install_crypto_provider();
    crate::tls::local_blocking_client_builder()
        .timeout(Duration::from_millis(250))
        .build()
}

pub(crate) fn spawn(sidecar_pid: u32, gui_port: u16, api_key: &str) -> Result<(), String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("Could not locate the sidecar watchdog: {error}"))?;
    std::process::Command::new(executable)
        .args([
            WATCHDOG_FLAG,
            &std::process::id().to_string(),
            &sidecar_pid.to_string(),
            &gui_port.to_string(),
        ])
        .env(WATCHDOG_API_KEY, api_key)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not start the sidecar watchdog: {error}"))
}

#[cfg(unix)]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: signal zero performs existence/permission checking and changes no process.
    unsafe { kill(pid as i32, 0) == 0 }
}

#[cfg(unix)]
fn terminate_process(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: the PID came directly from the child handle owned by this app instance.
    let _ = unsafe { kill(pid as i32, 15) };
}

#[cfg(windows)]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    type Handle = *mut std::ffi::c_void;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    // SAFETY: the handle is checked for null, used only for a zero-time wait, then closed.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        let _ = CloseHandle(handle);
        alive
    }
}

#[cfg(windows)]
fn terminate_process(pid: u32) {
    type Handle = *mut std::ffi::c_void;
    const PROCESS_TERMINATE: u32 = 0x0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }
    // SAFETY: the handle is checked for null, targets the recorded child PID, then is closed.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

#[cfg(not(any(unix, windows)))]
fn terminate_process(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::shut_down_syncthing;
    use crate::tls::test_support::{in_fresh_process, run_in_fresh_process};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The watchdog process does nothing before it builds its client: no `run()`, so no crypto
    /// provider. This runs that sequence in a process of its own, and on Linux with no system
    /// certificates either.
    #[test]
    fn the_watchdog_shuts_syncthing_down_in_a_process_that_installed_nothing() {
        const TEST: &str = "sync_watchdog::tests::the_watchdog_shuts_syncthing_down_in_a_process_that_installed_nothing";
        if !in_fresh_process(TEST) {
            let empty = std::env::temp_dir().join(format!("no-certs-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&empty).unwrap();
            let missing = empty.join("missing.pem");
            // rustls-platform-verifier reads these instead of the system's list on Linux, and
            // ignores them on Windows.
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
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_none(),
            "nothing may install a provider before the watchdog does"
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stand-in Syncthing");
        let port = listener.local_addr().unwrap().port();
        let (sender, requests) = mpsc::channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept the shutdown request");
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let _ = reader
                .into_inner()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = sender.send(head);
        });

        // This process stands in for Syncthing's, so a shutdown that failed would end the test
        // process rather than another one.
        shut_down_syncthing(std::process::id(), port, "test-api-key");

        let request = requests
            .recv_timeout(Duration::from_secs(5))
            .expect("the shutdown request arrived");
        assert!(
            request.starts_with("POST /rest/system/shutdown HTTP/1.1"),
            "{request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("x-api-key: test-api-key"),
            "{request}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            reqwest::blocking::Client::builder().build().is_err(),
            "this process was meant to have no system certificates"
        );
    }
}
