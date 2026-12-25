//! App-owned lifecycle for the bundled Syncthing process.
//!
//! Callers cross a deliberately small interface: enable/disable and read status. Binary
//! resolution, private home/config, loopback control authentication, startup readiness,
//! crash supervision, and shutdown are implementation details kept here.

use crate::machine_local;
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

const SIDECAR_NAME: &str = "syncthing";
const SIDECAR_VERSION: &str = "2.1.5";
const STARTUP_ATTEMPTS: usize = 50;
const STARTUP_WAIT: Duration = Duration::from_millis(100);
const MAX_RESTARTS: u8 = 3;
const STABLE_RUN: Duration = Duration::from_secs(30);
// Scheduled batches run once an hour. Each batch holds the bulk-mutation lease, which pauses note
// writes, and runs a convergence cycle that takes a full pre-sync backup when changes are incoming
// (#14). Two personal machines need far less than every 5 minutes, and "Sync now" covers anything
// that cannot wait. An hour is a multiple of the earlier 5 minutes, so a machine on either build
// still meets the other at each aligned window.
const SYNC_INTERVAL: Duration = Duration::from_secs(60 * 60);
// A peer can report the previously known index as complete while a fresh scan is still in
// progress. Keep observing a clean cluster long enough for that scan to publish; any late index
// update makes the observation incomplete and resets the latch.
const SYNC_COMPLETION_STABLE_OBSERVATIONS: u8 = 30;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ControlState {
    version: u8,
    enabled: bool,
    api_key: String,
    gui_port: u16,
    #[serde(default)]
    peer: Option<Peer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Peer {
    device_id: String,
    name: String,
    tailscale_ip: String,
}

fn local_tailscale_ipv4() -> Result<std::net::Ipv4Addr, String> {
    #[cfg(target_os = "windows")]
    let candidates = {
        let mut candidates = vec![PathBuf::from("tailscale.exe")];
        if let Some(program_files) = std::env::var_os("ProgramFiles") {
            candidates.push(
                PathBuf::from(program_files)
                    .join("Tailscale")
                    .join("tailscale.exe"),
            );
        }
        candidates
    };
    #[cfg(not(target_os = "windows"))]
    let candidates = vec![PathBuf::from("tailscale")];
    let output = candidates
        .into_iter()
        .find_map(|executable| {
            std::process::Command::new(executable)
                .args(["ip", "-4"])
                .output()
                .ok()
        })
        .ok_or_else(|| "Tailscale is not installed or could not be found".to_string())?;
    if !output.status.success() {
        return Err("Tailscale is not connected. Connect it before pairing devices".to_string());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| tailscale_ipv4(line.trim()).ok())
        .ok_or_else(|| "Tailscale did not report a usable IPv4 address".to_string())
}

impl ControlState {
    fn new(vault_id: &str) -> Self {
        let prefix = vault_id
            .bytes()
            .filter(|byte| byte.is_ascii_hexdigit())
            .take(4)
            .fold(0_u16, |value, byte| {
                value
                    .wrapping_mul(16)
                    .wrapping_add((byte as char).to_digit(16).unwrap_or(0) as u16)
            });
        Self {
            version: 1,
            enabled: false,
            api_key: uuid::Uuid::new_v4().simple().to_string(),
            gui_port: 18_000 + prefix % 10_000,
            peer: None,
        }
    }
}

#[derive(Debug)]
struct Runtime {
    desired_running: bool,
    generation: u64,
    // How many Syncthing processes `start` has published; the current child is the last of them.
    // A batch tells its Syncthing from a later one by this, since a process id can be reused and
    // `generation` moves before `stop` takes the child (#224).
    launches: u64,
    child: Option<CommandChild>,
    vault_path: Option<PathBuf>,
    device_id: Option<String>,
    last_error: Option<String>,
    restart_count: u8,
    scheduler_generation: u64,
    last_terminal: Option<crate::bulk_mutation::BulkMutationTerminal>,
    // Syncthing processes told to stop whose exit nobody has seen yet. A close waits for them
    // before a stopped run lets go of the lease, since one may still be writing (#189).
    exiting: Vec<u32>,
}

pub struct SyncSidecar {
    runtime: Mutex<Runtime>,
    lifecycle: tokio::sync::Mutex<()>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    enabled: bool,
    running: bool,
    version: &'static str,
    device_id: Option<String>,
    error: Option<String>,
    paired: bool,
    peer_name: Option<String>,
    peer_connected: bool,
    vault_id: Option<String>,
    last_terminal: Option<crate::bulk_mutation::BulkMutationTerminal>,
}

impl SyncSidecar {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(Runtime {
                desired_running: false,
                generation: 0,
                launches: 0,
                child: None,
                vault_path: None,
                device_id: None,
                last_error: None,
                restart_count: 0,
                scheduler_generation: 0,
                last_terminal: None,
                exiting: Vec::new(),
            }),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    fn snapshot(&self, enabled: bool) -> Result<SyncStatus, String> {
        let runtime = self.runtime.lock().map_err(|error| error.to_string())?;
        Ok(SyncStatus {
            enabled,
            running: runtime.child.is_some(),
            version: SIDECAR_VERSION,
            device_id: runtime.device_id.clone(),
            error: runtime.last_error.clone(),
            paired: false,
            peer_name: None,
            peer_connected: false,
            vault_id: None,
            last_terminal: runtime.last_terminal.clone(),
        })
    }
}

/// Restore only the app-owned process for an explicitly enabled active vault.
pub fn restore_enabled(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let Ok(vault) = active_vault(&app) else {
            return;
        };
        let Ok(control) = read_control(&vault) else {
            return;
        };
        if control.enabled {
            if let Err(error) = start(app.clone(), vault, 0).await {
                if let Ok(mut runtime) = app.state::<AppState>().sync_sidecar.runtime.lock() {
                    runtime.last_error = Some(error);
                }
            } else if let Ok(vault) = active_vault(&app) {
                spawn_scheduler(app.clone(), vault);
            }
        }
    });
}

/// Follow a successful vault transition without making vault availability depend on sync.
pub fn activate_vault(app: AppHandle, vault: PathBuf) {
    tauri::async_runtime::spawn(async move {
        let (previous, already_running) = app
            .state::<AppState>()
            .sync_sidecar
            .runtime
            .lock()
            .ok()
            .map(|runtime| (runtime.vault_path.clone(), runtime.child.is_some()))
            .unwrap_or((None, false));
        if previous.as_ref() == Some(&vault) && already_running {
            return;
        }
        if let Some(previous) = previous.filter(|previous| previous != &vault) {
            if let Err(error) = stop(&app, &previous).await {
                log::warn!("Could not stop sync for the previous vault: {error}");
            }
        }
        let Ok(control) = read_control(&vault) else {
            return;
        };
        if control.enabled {
            match start(app.clone(), vault.clone(), 0).await {
                Ok(()) => spawn_scheduler(app.clone(), vault),
                Err(error) => {
                    if let Ok(mut runtime) = app.state::<AppState>().sync_sidecar.runtime.lock() {
                        runtime.last_error = Some(error);
                    }
                }
            }
        }
    });
}

fn spawn_scheduler(app: AppHandle, vault: PathBuf) {
    let token = {
        let state = app.state::<AppState>();
        let Ok(mut runtime) = state.sync_sidecar.runtime.lock() else {
            return;
        };
        runtime.scheduler_generation = runtime.scheduler_generation.wrapping_add(1);
        runtime.scheduler_generation
    };
    tauri::async_runtime::spawn(async move {
        loop {
            // Align both machines to UTC boundaries instead of measuring from app launch.
            // Independent launch timers may never overlap, leaving both safe paused folders
            // unable to exchange data.
            tokio::time::sleep(until_next_sync_window()).await;
            let current = app
                .state::<AppState>()
                .sync_sidecar
                .runtime
                .lock()
                .map(|runtime| runtime.scheduler_generation == token && runtime.desired_running)
                .unwrap_or(false);
            if !current {
                return;
            }
            let Ok(control) = read_control(&vault) else {
                continue;
            };
            let Some(peer) = control.peer.clone() else {
                continue;
            };
            let running = app
                .state::<AppState>()
                .sync_sidecar
                .snapshot(true)
                .map(|status| status.running)
                .unwrap_or(false);
            if !running && start(app.clone(), vault.clone(), 0).await.is_err() {
                continue;
            }
            let run_app = app.clone();
            let run_vault = vault.clone();
            std::thread::spawn(move || {
                run_sync(run_app, run_vault, control, peer, SyncTrigger::Scheduled)
            });
        }
    });
}

fn until_next_sync_window() -> Duration {
    let interval = SYNC_INTERVAL.as_millis();
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Duration::from_millis((interval - elapsed % interval) as u64)
}

fn active_vault(app: &AppHandle) -> Result<PathBuf, String> {
    app.state::<AppState>()
        .config
        .lock()
        .map_err(|error| error.to_string())?
        .active_vault
        .clone()
        .map(PathBuf::from)
        .ok_or_else(|| "No active vault".to_string())
}

fn control_path(vault: &Path) -> Result<PathBuf, String> {
    Ok(machine_local::vault_dir(vault)?.join("sync-control.json"))
}

fn read_control(vault: &Path) -> Result<ControlState, String> {
    let path = control_path(vault)?;
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            let state: ControlState = serde_json::from_str(&contents)
                .map_err(|error| format!("Sync control state is invalid: {error}"))?;
            if state.version != 1 || state.api_key.is_empty() || state.gui_port == 0 {
                return Err("Sync control state is incompatible".to_string());
            }
            Ok(state)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let vault_id = machine_local::vault_id(vault)?;
            let state = ControlState::new(&vault_id);
            write_control(vault, &state)?;
            Ok(state)
        }
        Err(error) => Err(format!("Could not read sync control state: {error}")),
    }
}

fn write_control(vault: &Path, state: &ControlState) -> Result<(), String> {
    let path = control_path(vault)?;
    let data = serde_json::to_vec_pretty(state).map_err(|error| error.to_string())?;
    crate::durable::replace(&path, &data, crate::durable::Mode::Private)
}

fn endpoint(control: &ControlState, path: &str) -> String {
    format!("http://127.0.0.1:{}{path}", control.gui_port)
}

/// The one client for every async call to the local Syncthing, built on first use.
///
/// The calls share every setting, so one client serves them all instead of one built per
/// request. It talks plain HTTP to loopback and reads no certificates, so it builds on a system
/// without any. Its pool is off: each call still opens a connection of its own, as when each
/// built its own client, so a call never reuses a connection to a Syncthing that has since
/// stopped, and a connection never outlives the runtime that opened it.
fn syncthing_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = crate::tls::local_client_builder()
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|error| {
            format!(
                "Could not start the sync client: {}",
                crate::tls::build_failure(&error)
            )
        })?;
    // Two calls racing here each build one; the loser's is dropped.
    Ok(CLIENT.get_or_init(|| client))
}

/// The blocking client a sync batch makes all of its calls with.
fn batch_client() -> Result<reqwest::blocking::Client, String> {
    crate::tls::local_blocking_client_builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| {
            format!(
                "Could not start the sync client: {}",
                crate::tls::build_failure(&error)
            )
        })
}

async fn system_status(control: &ControlState) -> Result<String, String> {
    let response = syncthing_client()?
        .get(endpoint(control, "/rest/system/status"))
        .header("X-API-Key", &control.api_key)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "Syncthing status failed: HTTP {}",
            response.status()
        ));
    }
    let value: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
    value
        .get("myID")
        .and_then(|id| id.as_str())
        .map(str::to_string)
        .ok_or_else(|| "Syncthing did not report its device ID".to_string())
}

async fn peer_is_connected(control: &ControlState, peer_id: &str) -> bool {
    let Ok(client) = syncthing_client() else {
        return false;
    };
    let Ok(response) = client
        .get(endpoint(control, "/rest/system/connections"))
        .header("X-API-Key", &control.api_key)
        .send()
        .await
    else {
        return false;
    };
    let Ok(value) = response.json::<serde_json::Value>().await else {
        return false;
    };
    value
        .pointer(&format!("/connections/{peer_id}/connected"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn tailscale_ipv4(value: &str) -> Result<std::net::Ipv4Addr, String> {
    let address: std::net::Ipv4Addr = value
        .parse()
        .map_err(|_| "Enter the peer's Tailscale IPv4 address".to_string())?;
    let octets = address.octets();
    if octets[0] != 100 || !(64..=127).contains(&octets[1]) {
        return Err("The peer address must be in Tailscale's 100.64.0.0/10 range".to_string());
    }
    Ok(address)
}

fn valid_device_id(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 8
        && groups.iter().all(|group| {
            group.len() == 7
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'7').contains(&byte))
        })
}

async fn apply_pairing(control: &ControlState, vault: &Path, peer: &Peer) -> Result<bool, String> {
    let local_address = local_tailscale_ipv4()?;
    let client = syncthing_client()?;
    let mut config: serde_json::Value = client
        .get(endpoint(control, "/rest/config"))
        .header("X-API-Key", &control.api_key)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    let root = config
        .as_object_mut()
        .ok_or_else(|| "Syncthing returned an invalid configuration".to_string())?;
    root.insert(
        "devices".into(),
        serde_json::json!([{
            "deviceID": peer.device_id, "name": peer.name,
            "addresses": [format!("tcp://{}:22000", peer.tailscale_ip)],
            "autoAcceptFolders": false
        }]),
    );
    root.insert(
        "folders".into(),
        serde_json::json!([{
            "id": machine_local::vault_id(vault)?, "label": "Second Brain Vault",
            "path": vault.to_string_lossy(), "type": "sendonly", "paused": true,
            "devices": [{"deviceID": peer.device_id}], "fsWatcherEnabled": true
        }]),
    );
    if let Some(options) = root
        .get_mut("options")
        .and_then(|value| value.as_object_mut())
    {
        for key in [
            "globalAnnounceEnabled",
            "localAnnounceEnabled",
            "relaysEnabled",
            "natEnabled",
            "crashReportingEnabled",
        ] {
            options.insert(key.into(), false.into());
        }
        options.insert("urAccepted".into(), (-1).into());
        options.insert(
            "listenAddresses".into(),
            serde_json::json!([format!("tcp://{local_address}:22000")]),
        );
    }
    client
        .put(endpoint(control, "/rest/config"))
        .header("X-API-Key", &control.api_key)
        .json(&config)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| format!("Syncthing rejected the pairing: {error}"))?;
    let restart: serde_json::Value = client
        .get(endpoint(control, "/rest/config/restart-required"))
        .header("X-API-Key", &control.api_key)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    let requires_restart = restart
        .get("requiresRestart")
        .and_then(|value| value.as_bool())
        == Some(true);
    Ok(requires_restart)
}

async fn generate_if_needed(app: &AppHandle, vault: &Path) -> Result<PathBuf, String> {
    let home = machine_local::syncthing_dir(vault)?;
    if home.join("config.xml").exists() {
        return Ok(home);
    }
    let args = vec![
        "generate".to_string(),
        format!("--home={}", home.to_string_lossy()),
        "--no-port-probing".to_string(),
    ];
    let output = app
        .shell()
        .sidecar(SIDECAR_NAME)
        .map_err(|error| error.to_string())?
        .args(args)
        .output()
        .await
        .map_err(|error| format!("Could not initialize bundled Syncthing: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Bundled Syncthing initialization failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(home)
}

fn harden_generated_config_xml(
    contents: &str,
    control: &ControlState,
    local_address: std::net::Ipv4Addr,
) -> Result<Vec<u8>, String> {
    use quick_xml::events::{BytesText, Event};

    // quick-xml 0.42 gives element names as UTF-8 text, so the open-element path is kept as
    // text and matched against string literals.
    fn replacement(
        path: &[String],
        control: &ControlState,
        local_address: std::net::Ipv4Addr,
    ) -> Option<(&'static str, String)> {
        if path.len() != 3 || path[0] != "configuration" {
            return None;
        }
        match (path[1].as_str(), path[2].as_str()) {
            ("gui", "address") => Some(("gui/address", format!("127.0.0.1:{}", control.gui_port))),
            ("gui", "apikey") => Some(("gui/apikey", control.api_key.clone())),
            ("options", "listenAddress") => Some((
                "options/listenAddress",
                format!("tcp://{local_address}:22000"),
            )),
            ("options", "globalAnnounceEnabled") => {
                Some(("options/globalAnnounceEnabled", "false".into()))
            }
            ("options", "localAnnounceEnabled") => {
                Some(("options/localAnnounceEnabled", "false".into()))
            }
            ("options", "relaysEnabled") => Some(("options/relaysEnabled", "false".into())),
            ("options", "startBrowser") => Some(("options/startBrowser", "false".into())),
            ("options", "natEnabled") => Some(("options/natEnabled", "false".into())),
            ("options", "urAccepted") => Some(("options/urAccepted", "-1".into())),
            ("options", "autoUpgradeIntervalH") => {
                Some(("options/autoUpgradeIntervalH", "0".into()))
            }
            ("options", "crashReportingEnabled") => {
                Some(("options/crashReportingEnabled", "false".into()))
            }
            ("options", "announceLANAddresses") => {
                Some(("options/announceLANAddresses", "false".into()))
            }
            _ => None,
        }
    }

    let mut reader = quick_xml::Reader::from_str(contents);
    reader.config_mut().trim_text(false);
    let mut writer = quick_xml::Writer::new(Vec::with_capacity(contents.len()));
    let mut path = Vec::<String>::new();
    let mut replaced = std::collections::BTreeSet::new();
    loop {
        let event = reader
            .read_event()
            .map_err(|error| format!("Generated Syncthing configuration is invalid: {error}"))?;
        match event {
            Event::Start(start) => {
                path.push(start.name().as_ref().to_owned());
                writer
                    .write_event(Event::Start(start))
                    .map_err(|error| error.to_string())?;
            }
            Event::Text(text) => {
                if let Some((field, value)) = replacement(&path, control, local_address) {
                    replaced.insert(field);
                    writer
                        .write_event(Event::Text(BytesText::new(&value)))
                        .map_err(|error| error.to_string())?;
                } else {
                    writer
                        .write_event(Event::Text(text))
                        .map_err(|error| error.to_string())?;
                }
            }
            Event::End(end) => {
                writer
                    .write_event(Event::End(end))
                    .map_err(|error| error.to_string())?;
                path.pop();
            }
            Event::Eof => break,
            other => writer
                .write_event(other)
                .map_err(|error| error.to_string())?,
        }
    }
    const REQUIRED_FIELDS: usize = 12;
    if replaced.len() != REQUIRED_FIELDS {
        return Err(format!(
            "Generated Syncthing configuration is missing required safety fields (found {} of {REQUIRED_FIELDS})",
            replaced.len()
        ));
    }
    Ok(writer.into_inner())
}

fn harden_generated_config(
    home: &Path,
    control: &ControlState,
    local_address: std::net::Ipv4Addr,
) -> Result<(), String> {
    let path = home.join("config.xml");
    let contents = std::fs::read_to_string(&path)
        .map_err(|error| format!("Could not read generated Syncthing configuration: {error}"))?;
    let hardened = harden_generated_config_xml(&contents, control, local_address)?;
    crate::durable::replace(&path, &hardened, crate::durable::Mode::Private)
        .map_err(|error| format!("Could not harden Syncthing configuration: {error}"))
}

fn start(
    app: AppHandle,
    vault: PathBuf,
    restart_count: u8,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
    Box::pin(async move {
        let lifecycle_state = app.state::<AppState>();
        let _lifecycle = lifecycle_state.sync_sidecar.lifecycle.lock().await;
        {
            let runtime = lifecycle_state
                .sync_sidecar
                .runtime
                .lock()
                .map_err(|error| error.to_string())?;
            if runtime.child.is_some() {
                return if runtime.vault_path.as_ref() == Some(&vault) {
                    Ok(())
                } else {
                    Err("Syncthing is still attached to another vault".to_string())
                };
            }
        }
        let control = read_control(&vault)?;
        let home = generate_if_needed(&app, &vault).await?;
        let local_address = local_tailscale_ipv4()?;
        harden_generated_config(&home, &control, local_address)?;
        let args = vec![
            "serve".to_string(),
            format!("--home={}", home.to_string_lossy()),
            "--no-browser".to_string(),
            "--paused".to_string(),
            "--no-restart".to_string(),
            "--no-upgrade".to_string(),
            "--no-port-probing".to_string(),
            format!(
                "--log-file={}",
                home.join("syncthing.log").to_string_lossy()
            ),
            "--log-max-size=5242880".to_string(),
            "--log-max-old-files=2".to_string(),
        ];
        let (mut events, child) = app
            .shell()
            .sidecar(SIDECAR_NAME)
            .map_err(|error| error.to_string())?
            .args(args)
            .env("STGUIADDRESS", format!("127.0.0.1:{}", control.gui_port))
            .env("STGUIAPIKEY", &control.api_key)
            .env("STVERSIONEXTRA", "Second Brain managed sidecar")
            // Run as one process. Otherwise Syncthing's monitor spawns a worker that survives
            // kill() on Windows, keeps the lock and escapes the watchdog (#104). The app
            // supervises restarts itself. ponytail: hidden switch verified on v2.1.5 only;
            // recheck with `tasklist`/`ps` when bumping the pinned Syncthing.
            .env("STMONITORED", "yes")
            .spawn()
            .map_err(|error| format!("Could not start bundled Syncthing: {error}"))?;
        if let Err(error) =
            crate::sync_watchdog::spawn(child.pid(), control.gui_port, &control.api_key)
        {
            let _ = child.kill();
            return Err(error);
        }

        let generation = {
            let state = app.state::<AppState>();
            let mut runtime = state
                .sync_sidecar
                .runtime
                .lock()
                .map_err(|error| error.to_string())?;
            runtime.generation = runtime.generation.wrapping_add(1);
            runtime.desired_running = true;
            runtime.launches += 1;
            runtime.child = Some(child);
            runtime.vault_path = Some(vault.clone());
            runtime.last_error = None;
            runtime.restart_count = restart_count;
            runtime.generation
        };

        let monitor_app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    CommandEvent::Stderr(bytes) => {
                        log::warn!("Syncthing: {}", String::from_utf8_lossy(&bytes).trim())
                    }
                    CommandEvent::Error(error) => log::error!("Syncthing process error: {error}"),
                    CommandEvent::Terminated(status) => {
                        let (should_restart, gave_up_after) = {
                            let state = monitor_app.state::<AppState>();
                            let Ok(mut runtime) = state.sync_sidecar.runtime.lock() else {
                                return;
                            };
                            if runtime.generation != generation {
                                return;
                            }
                            runtime.child = None;
                            if runtime.desired_running {
                                runtime.last_error = Some(format!(
                                    "Syncthing stopped unexpectedly ({:?})",
                                    status.code
                                ));
                            }
                            if runtime.desired_running && runtime.restart_count >= MAX_RESTARTS {
                                runtime.desired_running = false;
                                runtime.last_error = Some(format!(
                                    "Syncthing stopped after {MAX_RESTARTS} restart attempts"
                                ));
                                (false, Some(runtime.restart_count))
                            } else {
                                (runtime.desired_running, None)
                            }
                        };
                        // #224: a give-up or a failed restart used to leave nothing in the log.
                        // Counts and outcomes only (docs/log-privacy.md): the error can name
                        // paths, so it goes to `last_error` alone.
                        if let Some(restarts) = gave_up_after {
                            log::warn!(
                                "Syncthing stopped again after {restarts} restart attempts; the supervisor will not restart it"
                            );
                        }
                        if should_restart {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            let attempt = restart_count + 1;
                            if let Err(error) =
                                start(monitor_app.clone(), vault.clone(), attempt).await
                            {
                                log::warn!("Syncthing restart attempt {attempt} failed");
                                if let Ok(mut runtime) =
                                    monitor_app.state::<AppState>().sync_sidecar.runtime.lock()
                                {
                                    runtime.last_error = Some(error);
                                }
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }
        });

        let mut last = None;
        for _ in 0..STARTUP_ATTEMPTS {
            match system_status(&control).await {
                Ok(device_id) => {
                    {
                        let state = app.state::<AppState>();
                        let mut runtime = state
                            .sync_sidecar
                            .runtime
                            .lock()
                            .map_err(|error| error.to_string())?;
                        if runtime.generation == generation {
                            runtime.device_id = Some(device_id);
                        }
                    }
                    // A process that merely reached its REST API is not yet a stable run.
                    // Reset the bounded crash budget only after it stays alive long enough.
                    let stable_app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(STABLE_RUN).await;
                        if let Ok(mut runtime) =
                            stable_app.state::<AppState>().sync_sidecar.runtime.lock()
                        {
                            if runtime.generation == generation && runtime.child.is_some() {
                                runtime.restart_count = 0;
                            }
                        }
                    });
                    return Ok(());
                }
                Err(error) => last = Some(error),
            }
            tokio::time::sleep(STARTUP_WAIT).await;
        }
        let child = {
            let state = app.state::<AppState>();
            let mut runtime = state
                .sync_sidecar
                .runtime
                .lock()
                .map_err(|error| error.to_string())?;
            if runtime.generation == generation {
                runtime.desired_running = false;
                runtime.generation = runtime.generation.wrapping_add(1);
                runtime.child.take()
            } else {
                None
            }
        };
        if let Some(child) = child {
            let _ = child.kill();
        }
        Err(format!(
            "Bundled Syncthing did not become ready: {}",
            last.unwrap_or_default()
        ))
    })
}

async fn stop(app: &AppHandle, vault: &Path) -> Result<(), String> {
    let lifecycle_state = app.state::<AppState>();
    let _lifecycle = lifecycle_state.sync_sidecar.lifecycle.lock().await;
    let control = read_control(vault)?;
    {
        let state = app.state::<AppState>();
        let mut runtime = state
            .sync_sidecar
            .runtime
            .lock()
            .map_err(|error| error.to_string())?;
        runtime.desired_running = false;
        runtime.generation = runtime.generation.wrapping_add(1);
        runtime.scheduler_generation = runtime.scheduler_generation.wrapping_add(1);
    }
    // Without a client the shutdown request is skipped, and the kill below still stops it.
    if let Ok(client) = syncthing_client() {
        let _ = client
            .post(endpoint(&control, "/rest/system/shutdown"))
            .header("X-API-Key", &control.api_key)
            .send()
            .await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let child = {
        let state = app.state::<AppState>();
        let mut runtime = state
            .sync_sidecar
            .runtime
            .lock()
            .map_err(|error| error.to_string())?;
        take_writers(&mut runtime).0
    };
    if let Some(child) = child {
        let pid = child.pid();
        if let Err(error) = child.kill() {
            log::warn!("Could not stop Syncthing: {error}");
        }
        for _ in 0..100 {
            if !crate::sync_watchdog::process_is_alive(pid) {
                forget_exited(app, pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(())
}

fn forget_exited(app: &AppHandle, pid: u32) {
    if let Ok(mut runtime) = app.state::<AppState>().sync_sidecar.runtime.lock() {
        runtime.exiting.retain(|exiting| *exiting != pid);
    }
}

/// The running Syncthing, now owned by the caller to stop, and every process already told to stop
/// that may still be running. Both stay recorded as exiting until someone sees them gone.
fn take_writers(runtime: &mut Runtime) -> (Option<CommandChild>, Vec<u32>) {
    let child = runtime.child.take();
    if let Some(child) = &child {
        runtime.exiting.push(child.pid());
    }
    (child, runtime.exiting.clone())
}

/// What a batch whose pause Syncthing did not acknowledge stops, and what it waits for (#224).
#[derive(Debug, Default, PartialEq, Eq)]
struct BatchWriters {
    /// The current Syncthing is one the batch resumed, so the batch takes and stops it.
    stop_current: bool,
    /// A current Syncthing the batch did not resume, left running. The supervisor started it after
    /// the batch's own one died, and every start is paused, so it is not writing what the batch
    /// received.
    spared: Option<u32>,
    /// Every process the batch waits for before the lease goes: those a disable already stopped,
    /// which may still be writing, and the current one when the batch stops it.
    wait_for: Vec<u32>,
}

/// The batch path's decision, from the launch the batch recorded as it resumed the folder, the
/// current Syncthing's launch and process id, and the processes already exiting. With nothing
/// recorded, the batch stops nothing. A launch, unlike a process id, is never reused, and unlike
/// `Runtime::generation` it does not move before `stop` takes the child, so a Syncthing a disable
/// has not taken yet is still the batch's to stop.
fn batch_writers(
    resumed: Option<u64>,
    current: Option<(u64, u32)>,
    exiting: &[u32],
) -> BatchWriters {
    let stop_current = current.is_some_and(|(launch, _)| resumed == Some(launch));
    let current = current.map(|(_, pid)| pid);
    let mut wait_for = exiting.to_vec();
    if stop_current {
        wait_for.extend(current);
    }
    BatchWriters {
        stop_current,
        spared: current.filter(|_| !stop_current),
        wait_for,
    }
}

/// `take_writers` for the batch path: the running Syncthing only if it is the launch the batch
/// resumed, and the processes to wait for. A taken child is recorded as exiting, as there.
fn take_batch_writers(
    runtime: &mut Runtime,
    resumed: Option<u64>,
) -> (Option<CommandChild>, BatchWriters) {
    let current = runtime
        .child
        .as_ref()
        .map(|child| (runtime.launches, child.pid()));
    let writers = batch_writers(resumed, current, &runtime.exiting);
    let child = if writers.stop_current {
        take_writers(runtime).0
    } else {
        None
    };
    (child, writers)
}

/// Build the status payload at the command boundary, where machine-local and peer state belong.
async fn enriched_status(
    app: &AppHandle,
    vault: &Path,
    control: &ControlState,
    enabled: bool,
) -> Result<SyncStatus, String> {
    let mut status = app.state::<AppState>().sync_sidecar.snapshot(enabled)?;
    status.vault_id = Some(machine_local::vault_id(vault)?);
    status.paired = control.peer.is_some();
    status.peer_name = control.peer.as_ref().map(|peer| peer.name.clone());
    if status.running {
        if let Some(peer) = &control.peer {
            status.peer_connected = peer_is_connected(control, &peer.device_id).await;
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn sync_status(app: AppHandle) -> Result<SyncStatus, String> {
    let vault = active_vault(&app)?;
    let control = read_control(&vault)?;
    enriched_status(&app, &vault, &control, control.enabled).await
}

#[tauri::command]
pub async fn sync_set_enabled(app: AppHandle, enabled: bool) -> Result<SyncStatus, String> {
    let vault = active_vault(&app)?;
    let mut control = read_control(&vault)?;
    if enabled {
        let already_running = app
            .state::<AppState>()
            .sync_sidecar
            .runtime
            .lock()
            .map_err(|error| error.to_string())?
            .child
            .is_some();
        if !already_running {
            start(app.clone(), vault.clone(), 0).await?;
        }
        spawn_scheduler(app.clone(), vault.clone());
    } else {
        stop(&app, &vault).await?;
    }
    control.enabled = enabled;
    write_control(&vault, &control)?;
    enriched_status(&app, &vault, &control, enabled).await
}

#[tauri::command]
pub async fn sync_pair(
    app: AppHandle,
    device_id: String,
    name: String,
    tailscale_ip: String,
    vault_id: String,
) -> Result<SyncStatus, String> {
    let vault = active_vault(&app)?;
    let local_vault_id = machine_local::vault_id(&vault)?;
    if vault_id.trim() != local_vault_id {
        return Err("The other machine has a different vault identity. Copy the existing vault to this machine before pairing".to_string());
    }
    let device_id = device_id.trim().to_ascii_uppercase();
    if !valid_device_id(&device_id) {
        return Err(
            "The Syncthing device ID must contain eight groups of seven characters".to_string(),
        );
    }
    let tailscale_ip = tailscale_ipv4(tailscale_ip.trim())?.to_string();
    let name = name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err("Give the paired device a name of 1–80 characters".to_string());
    }
    let mut control = read_control(&vault)?;
    if !app
        .state::<AppState>()
        .sync_sidecar
        .snapshot(control.enabled)?
        .running
    {
        start(app.clone(), vault.clone(), 0).await?;
    }
    let peer = Peer {
        device_id,
        name: name.to_string(),
        tailscale_ip,
    };
    let requires_restart = apply_pairing(&control, &vault, &peer).await?;
    if requires_restart {
        stop(&app, &vault).await?;
        start(app.clone(), vault.clone(), 0).await?;
    }
    control.peer = Some(peer);
    control.enabled = true;
    write_control(&vault, &control)?;
    spawn_scheduler(app.clone(), vault);
    sync_status(app).await
}

/// This vault's sidecar REST API, authenticated with its key.
#[derive(Clone, Copy)]
struct SyncthingApi<'a> {
    client: &'a reqwest::blocking::Client,
    control: &'a ControlState,
}

/// Send `request` and require a success status. `failure` prefixes an HTTP error status, as in
/// "Could not pause the sync folder: …"; without it the error is reported as is. A transport
/// failure is always reported as is.
fn checked(
    request: reqwest::blocking::RequestBuilder,
    failure: Option<&str>,
) -> Result<reqwest::blocking::Response, String> {
    request
        .send()
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| match failure {
            Some(failure) => format!("{failure}: {error}"),
            None => error.to_string(),
        })
}

impl SyncthingApi<'_> {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        self.client
            .request(method, endpoint(self.control, path))
            .header("X-API-Key", &self.control.api_key)
    }

    fn patch_folder(
        &self,
        folder_id: &str,
        fields: serde_json::Value,
        action: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        checked(
            self.request(
                reqwest::Method::PATCH,
                &format!("/rest/config/folders/{folder_id}"),
            )
            .timeout(timeout)
            .json(&fields),
            Some(&format!("Could not {action} the sync folder")),
        )?;
        Ok(())
    }

    /// Pausing also returns the folder to `sendonly`, so a folder that fails to stay paused
    /// still cannot write to the vault outside a batch.
    fn pause_folder(&self, folder_id: &str, timeout: Duration) -> Result<(), String> {
        self.patch_folder(
            folder_id,
            serde_json::json!({ "paused": true, "type": "sendonly" }),
            "pause",
            timeout,
        )
    }

    /// Syncthing writes to the vault only in `sendreceive`. A batch resumes the folder
    /// `sendonly`, which still receives the peer's index and reports what it would need but
    /// applies nothing, and switches with `receive_into_folder` only once its safety backup
    /// exists (#14). Type and resume go in one change, so the folder is never running as
    /// `sendreceive` from an earlier batch.
    fn resume_folder_send_only(&self, folder_id: &str) -> Result<(), String> {
        self.patch_folder(
            folder_id,
            serde_json::json!({ "type": "sendonly", "paused": false }),
            "resume",
            STOPPABLE_REQUEST_TIMEOUT,
        )
    }

    fn receive_into_folder(&self, folder_id: &str) -> Result<(), String> {
        self.patch_folder(
            folder_id,
            serde_json::json!({ "type": "sendreceive" }),
            "receive changes into",
            STOPPABLE_REQUEST_TIMEOUT,
        )
    }

    fn set_device_paused(
        &self,
        device_id: &str,
        paused: bool,
        timeout: Duration,
    ) -> Result<(), String> {
        checked(
            self.request(
                reqwest::Method::PATCH,
                &format!("/rest/config/devices/{device_id}"),
            )
            .timeout(timeout)
            .json(&serde_json::json!({ "paused": paused })),
            Some(&format!(
                "Could not {} the paired device",
                if paused { "pause" } else { "resume" }
            )),
        )?;
        Ok(())
    }

    fn ensure_durable_temp_ignored(&self, folder_id: &str) -> Result<(), String> {
        let current: serde_json::Value = checked(
            self.request(reqwest::Method::GET, "/rest/db/ignores")
                .query(&[("folder", folder_id)]),
            Some("Could not read the sync ignore patterns"),
        )?
        .json()
        .map_err(|error| error.to_string())?;
        // A `null` list means no .stignore yet. Any other shape fails closed: writing back a
        // guess would replace the user's patterns.
        let lines = match current.get("ignore") {
            Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(lines)) => lines
                .iter()
                .map(|line| line.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| "Syncthing returned invalid ignore patterns".to_string())?,
            _ => return Err("Syncthing returned invalid ignore patterns".to_string()),
        };
        let Some(lines) = append_durable_temp_ignore_if_missing(lines) else {
            return Ok(());
        };
        checked(
            self.request(reqwest::Method::POST, "/rest/db/ignores")
                .query(&[("folder", folder_id)])
                .json(&serde_json::json!({ "ignore": lines })),
            Some("Could not update the sync ignore patterns"),
        )?;
        Ok(())
    }

    fn peer_connected(&self, peer_id: &str) -> Result<bool, String> {
        let value: serde_json::Value = checked(
            self.request(reqwest::Method::GET, "/rest/system/connections")
                .timeout(STOPPABLE_REQUEST_TIMEOUT),
            None,
        )?
        .json()
        .map_err(|error| error.to_string())?;
        Ok(value
            .pointer(&format!("/connections/{peer_id}/connected"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false))
    }

    fn scan(&self, folder_id: &str) -> Result<(), String> {
        checked(
            self.request(reqwest::Method::POST, "/rest/db/scan")
                .query(&[("folder", folder_id)]),
            Some("Syncthing could not scan the vault"),
        )?;
        Ok(())
    }

    fn folder_status(&self, folder_id: &str) -> Result<serde_json::Value, String> {
        checked(
            self.request(reqwest::Method::GET, "/rest/db/status")
                .timeout(STOPPABLE_REQUEST_TIMEOUT)
                .query(&[("folder", folder_id)]),
            None,
        )?
        .json()
        .map_err(|error| error.to_string())
    }

    fn peer_completion(
        &self,
        folder_id: &str,
        peer_id: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        let response = self
            .request(reqwest::Method::GET, "/rest/db/completion")
            .timeout(STOPPABLE_REQUEST_TIMEOUT)
            .query(&[("folder", folder_id), ("device", peer_id)])
            .send()
            .map_err(|error| error.to_string())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response
            .error_for_status()
            .map_err(|error| error.to_string())?
            .json()
            .map(Some)
            .map_err(|error| error.to_string())
    }
}

/// Crash-orphaned `durable::replace` temporaries must never replicate (#99).
const DURABLE_TEMP_IGNORE: &str = "(?d).*.tmp";

/// The `.stignore` lines to write, or `None` if the pattern is already there.
fn append_durable_temp_ignore_if_missing(mut lines: Vec<String>) -> Option<Vec<String>> {
    if lines.iter().any(|line| line.trim() == DURABLE_TEMP_IGNORE) {
        return None;
    }
    lines.push(DURABLE_TEMP_IGNORE.to_string());
    Some(lines)
}

struct FolderPauseGuard<'a> {
    api: SyncthingApi<'a>,
    folder_id: &'a str,
    device_id: &'a str,
    armed: bool,
}

impl FolderPauseGuard<'_> {
    fn pause(mut self) -> Result<(), String> {
        let folder = self
            .api
            .pause_folder(self.folder_id, STOPPABLE_REQUEST_TIMEOUT);
        let device = self
            .api
            .set_device_paused(self.device_id, true, STOPPABLE_REQUEST_TIMEOUT);
        let result = match (folder, device) {
            (Ok(()), Ok(())) => Ok(()),
            (folder, device) => Err(join_errors([folder.err(), device.err()])),
        };
        if result.is_ok() {
            self.armed = false;
        }
        result
    }

    /// The pause a close waits on (#189): both calls share `budget`, and nothing is retried on
    /// drop. The caller confirms the folder is paused, or stops Syncthing, before the lease goes.
    fn pause_within(mut self, budget: Duration) -> Result<(), String> {
        self.armed = false;
        let deadline = std::time::Instant::now() + budget;
        let remaining = || {
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(STOPPABLE_REQUEST_TIMEOUT)
        };
        let folder = self.api.pause_folder(self.folder_id, remaining());
        let device = self
            .api
            .set_device_paused(self.device_id, true, remaining());
        match (folder, device) {
            (Ok(()), Ok(())) => Ok(()),
            (folder, device) => Err(join_errors([folder.err(), device.err()])),
        }
    }
}

impl Drop for FolderPauseGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(error) = self
            .api
            .pause_folder(self.folder_id, STOPPABLE_REQUEST_TIMEOUT)
        {
            log::error!("Sync safety cleanup failed: {error}");
        }
        if let Err(error) =
            self.api
                .set_device_paused(self.device_id, true, STOPPABLE_REQUEST_TIMEOUT)
        {
            log::error!("Sync device safety cleanup failed: {error}");
        }
    }
}

fn join_errors<const N: usize>(errors: [Option<String>; N]) -> String {
    errors.into_iter().flatten().collect::<Vec<_>>().join("; ")
}

/// Items the local folder still needs from the peer (files, directories, and deletions).
fn needed_items(local_status: &serde_json::Value) -> Option<u64> {
    local_status
        .get("needTotalItems")
        .and_then(|value| value.as_u64())
}

/// How far into the peer's index the local database has received, if it has any of it.
fn peer_sequence(local_status: &serde_json::Value, peer_id: &str) -> Option<u64> {
    local_status
        .get("remoteSequence")
        .and_then(|sequences| sequences.get(peer_id))
        .and_then(|sequence| sequence.as_u64())
}

fn convergence_observation_is_complete(
    local_status: &serde_json::Value,
    remote_completion: Option<&serde_json::Value>,
    peer_id: &str,
) -> bool {
    let idle = local_status.get("state").and_then(|value| value.as_str()) == Some("idle");
    let needed = needed_items(local_status).unwrap_or(1);
    let received_peer_index = peer_sequence(local_status, peer_id).is_some();
    let peer_complete = remote_completion.is_some_and(|completion| {
        completion
            .get("remoteState")
            .and_then(|value| value.as_str())
            == Some("valid")
            && completion.get("needItems").and_then(|value| value.as_u64()) == Some(0)
            && completion
                .get("needDeletes")
                .and_then(|value| value.as_u64())
                == Some(0)
            && completion.get("needBytes").and_then(|value| value.as_u64()) == Some(0)
    });
    idle && needed == 0 && pull_errors(local_status) == 0 && received_peer_index && peer_complete
}

fn pull_errors(local_status: &serde_json::Value) -> u64 {
    local_status
        .get("pullErrors")
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
}

// Syncthing retries failed pulls about once a minute and can briefly report none between
// attempts, so errors seen within this many observations (60 s at 500 ms) still explain a failure.
const PULL_ERROR_EXPLAINS_FAILURE: usize = 120;

/// One guarded run's view of convergence. Pull errors are not terminal (#101): after an
/// interruption Syncthing reports them while the peer reconnects and re-sends its index, then
/// retries them itself. They block completion and only name the failure if the deadline arrives
/// while they are still recent.
#[derive(Default)]
struct SyncProgress {
    completion: CompletionLatch,
    observations: usize,
    last_pull_error: Option<usize>,
    peer_sequence: Option<u64>,
}

impl SyncProgress {
    fn observe(
        &mut self,
        local_status: &serde_json::Value,
        remote_completion: Option<&serde_json::Value>,
        peer_id: &str,
    ) -> bool {
        self.observations += 1;
        if pull_errors(local_status) > 0 {
            self.last_pull_error = Some(self.observations);
        }
        // A peer's index can arrive late or in parts (#14). While it is still moving, what this
        // device needs is not settled, so the stability window starts again.
        let sequence = peer_sequence(local_status, peer_id);
        let index_moved = sequence != self.peer_sequence;
        self.peer_sequence = sequence;
        self.completion.observe(
            !index_moved
                && convergence_observation_is_complete(local_status, remote_completion, peer_id),
        )
    }

    fn failure(&self) -> &'static str {
        match self.last_pull_error {
            Some(at) if self.observations - at < PULL_ERROR_EXPLAINS_FAILURE => {
                "Syncthing reported one or more file errors"
            }
            _ => "Sync did not converge within five minutes",
        }
    }
}

#[derive(Default)]
struct CompletionLatch {
    consecutive_complete: u8,
    confirmed: bool,
}

impl CompletionLatch {
    fn observe(&mut self, complete: bool) -> bool {
        if self.confirmed {
            return true;
        }
        self.consecutive_complete = if complete {
            self.consecutive_complete.saturating_add(1)
        } else {
            0
        };
        self.confirmed = self.consecutive_complete >= SYNC_COMPLETION_STABLE_OBSERVATIONS;
        self.confirmed
    }
}

/// Whether the peer's index holds anything this device would change, add, or delete.
fn has_incoming(local_status: &serde_json::Value) -> bool {
    needed_items(local_status).is_some_and(|needed| needed > 0)
}

/// One guarded batch against a running sidecar. The folder resumes send-only; the first time
/// anything is incoming, `before_receiving` takes the safety backup and only then may Syncthing
/// write to the vault. A batch with nothing incoming takes no backup (#14). Folder and device are
/// paused again on every path; the flag says Syncthing acknowledged that pause, so it can no
/// longer write (#189). `exclusive` runs just before folder and device resume, and what it returns
/// is held until they have: the caller records which Syncthing takes those calls while no other
/// can start, or refuses the resume with an error (#224).
fn sync_batch<G>(
    client: &reqwest::blocking::Client,
    control: &ControlState,
    folder_id: &str,
    peer_id: &str,
    stopped: &dyn Fn() -> bool,
    exclusive: impl FnOnce() -> Result<G, String>,
    before_receiving: impl FnMut() -> Result<(), String>,
) -> (Result<(), String>, bool) {
    let api = SyncthingApi { client, control };
    // Until the guard below exists the folder never leaves send-only, so Syncthing cannot write.
    if let Err(error) = start_batch(api, folder_id, peer_id, stopped, exclusive) {
        return (Err(error), true);
    }
    let pause = FolderPauseGuard {
        api,
        folder_id,
        device_id: peer_id,
        armed: true,
    };
    let result = wait_for_sync(api, folder_id, peer_id, before_receiving, stopped);
    let paused = if stopped() {
        pause.pause_within(STOP_PAUSE_BUDGET)
    } else {
        pause.pause()
    };
    let acknowledged = paused.is_ok();
    let outcome = match (result, paused) {
        (Ok(()), Ok(())) => Ok(()),
        (result, paused) => Err(join_errors([result.err(), paused.err()])),
    };
    (outcome, acknowledged)
}

fn start_batch<G>(
    api: SyncthingApi,
    folder_id: &str,
    peer_id: &str,
    stopped: &dyn Fn() -> bool,
    exclusive: impl FnOnce() -> Result<G, String>,
) -> Result<(), String> {
    stop_check(stopped)?;
    api.ensure_durable_temp_ignored(folder_id)?;
    let _exclusive = exclusive()?;
    // Waiting for `exclusive` can outlast the start of a close.
    stop_check(stopped)?;
    api.resume_folder_send_only(folder_id)?;
    if let Err(error) = api.set_device_paused(peer_id, false, STOPPABLE_REQUEST_TIMEOUT) {
        let _ = api.pause_folder(folder_id, STOPPABLE_REQUEST_TIMEOUT);
        return Err(error);
    }
    Ok(())
}

fn wait_for_sync(
    api: SyncthingApi,
    folder_id: &str,
    peer_id: &str,
    mut before_receiving: impl FnMut() -> Result<(), String>,
    stopped: &dyn Fn() -> bool,
) -> Result<(), String> {
    for _ in 0..60 {
        stop_check(stopped)?;
        if api.peer_connected(peer_id)? {
            break;
        }
        std::thread::sleep(SYNC_POLL_INTERVAL);
    }
    if !api.peer_connected(peer_id)? {
        return Err("The paired device is not reachable over Tailscale".to_string());
    }
    // The scan and the backup are not cut short, so neither starts once a close has begun.
    stop_check(stopped)?;
    api.scan(folder_id)?;
    let mut receiving = false;
    let mut progress = SyncProgress::default();
    for _ in 0..600 {
        stop_check(stopped)?;
        let local = api.folder_status(folder_id)?;
        if !receiving && has_incoming(&local) {
            stop_check(stopped)?;
            before_receiving()?;
            // The backup is never cut short, so a close that began during it stops the run here.
            stop_check(stopped)?;
            api.receive_into_folder(folder_id)?;
            receiving = true;
            progress = SyncProgress::default();
            std::thread::sleep(SYNC_POLL_INTERVAL);
            continue;
        }
        stop_check(stopped)?;
        let completion = api.peer_completion(folder_id, peer_id)?;
        if progress.observe(&local, completion.as_ref(), peer_id) {
            // A send-only device keeps watching through the hold: an index that arrives late
            // still reaches this batch, behind its backup, instead of waiting for the next one.
            let arrived = hold_for_peer_handoff(
                PEER_HANDOFF_GRACE,
                SYNC_POLL_INTERVAL,
                || api.peer_connected(peer_id),
                || {
                    !receiving
                        && api
                            .folder_status(folder_id)
                            .is_ok_and(|local| has_incoming(&local))
                },
                stopped,
            )?;
            if !arrived {
                return Ok(());
            }
            progress = SyncProgress::default();
        }
        std::thread::sleep(SYNC_POLL_INTERVAL);
    }
    Err(progress.failure().to_string())
}

const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(500);

// #189: closing the app gives the page 10 s to save, and a run holds the note lease, so a run
// must notice a close and let go well inside that. Every call made between two stop checks, and
// each pause call that follows one, is bounded by this. The scan, the ignore list, the safety
// backup, and the projection reconcile are not cut short; a close during them can still time out,
// which the page then reports.
const STOPPABLE_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) const SHUTDOWN_STOPPED: &str = "Sync stopped because Second Brain is closing";

// Both pauses after a stop share this, so a stalled Syncthing cannot hold the lease past the
// close: at most one bounded call in flight, these, and the one-second check that follows.
const STOP_PAUSE_BUDGET: Duration = Duration::from_secs(4);

fn stop_check(stopped: &dyn Fn() -> bool) -> Result<(), String> {
    if stopped() {
        return Err(SHUTDOWN_STOPPED.to_string());
    }
    Ok(())
}

// Each peer's latch starts when its own run starts, so the first to confirm must stay connected
// long enough for the other to confirm too (#103). ponytail: 60 s is a manual-testing value; a
// peer confirming later than this still reports failure. Tune it from real runs.
const PEER_HANDOFF_GRACE: Duration = Duration::from_secs(60);

/// Keep the connection open after local confirmation until the peer reports it disconnected or the
/// grace ends. A failed status call is not a disconnect: ending early there would reopen #103.
/// Returns true, and stops holding at once, when `has_incoming` reports a change to receive. A
/// close of the app ends the hold as an error, never as a completed batch (#189).
fn hold_for_peer_handoff(
    grace: Duration,
    poll: Duration,
    mut peer_connected: impl FnMut() -> Result<bool, String>,
    mut has_incoming: impl FnMut() -> bool,
    stopped: &dyn Fn() -> bool,
) -> Result<bool, String> {
    let deadline = std::time::Instant::now() + grace;
    // Checked after each call too: a close that begins while one blocks must still end the hold
    // as a failure, not as a peer that went away.
    while std::time::Instant::now() < deadline {
        stop_check(stopped)?;
        let incoming = has_incoming();
        stop_check(stopped)?;
        if incoming {
            return Ok(true);
        }
        let connected = peer_connected();
        stop_check(stopped)?;
        if connected == Ok(false) {
            return Ok(false);
        }
        std::thread::sleep(poll);
    }
    stop_check(stopped)?;
    Ok(false)
}

/// A stopped run whose pause Syncthing did not acknowledge cannot tell whether a received file is
/// still being written, so Syncthing is stopped before the lease goes, and the run waits for the
/// process to be gone; its supervisor starts it again paused, as every start is. If it will not go,
/// the lease stays, the close times out, and the page says so (#189).
///
/// `resumed` is the launch of the Syncthing the run resumed the folder on, and only that one is
/// stopped (#224). If the run's Syncthing died and the supervisor has already
/// started another, the new one began paused and this run never resumed it, so it is left running:
/// stopping it made the supervisor's next start fail silently and left sync stopped until the next
/// batch.
fn stop_writer(app: &AppHandle, resumed: Option<u64>) {
    let (child, writers) = app
        .state::<AppState>()
        .sync_sidecar
        .runtime
        .lock()
        .map(|mut runtime| take_batch_writers(&mut runtime, resumed))
        .unwrap_or_default();
    if let Some(child) = child {
        log::warn!("Sync folder did not acknowledge its pause for the close; stopping Syncthing");
        if let Err(error) = child.kill() {
            log::warn!("Could not stop Syncthing for the close: {error}");
        }
    } else if let Some(spared) = writers.spared {
        log::warn!(
            "Sync folder did not acknowledge its pause; leaving Syncthing {spared} running, since it started after this run resumed the folder"
        );
    } else {
        log::warn!("Sync folder did not acknowledge its pause; its Syncthing had already stopped");
    }
    // A process a disable already stopped counts too: it may not have exited yet.
    for pid in writers.wait_for {
        wait_for_exit(
            || crate::sync_watchdog::process_is_alive(pid),
            Duration::from_millis(100),
        );
        forget_exited(app, pid);
    }
}

/// Called before reconciliation and before the lease goes, closing or not: a pause Syncthing did not
/// acknowledge, even after the guard's retry, may leave it writing received files, so it is
/// stopped first (#189). `stop_writer` stops only a Syncthing the run resumed (#224).
fn settle_writer(pause_acknowledged: bool, stop_writer: impl FnOnce()) {
    if !pause_acknowledged {
        stop_writer();
    }
}

/// Returns once `alive` reports false, logging while it waits.
fn wait_for_exit(mut alive: impl FnMut() -> bool, poll: Duration) {
    let started = std::time::Instant::now();
    let mut warned = Duration::ZERO;
    while alive() {
        if started.elapsed() >= warned + Duration::from_secs(10) {
            warned = started.elapsed();
            log::error!(
                "Syncthing has not exited after {}s; sync stays blocked",
                warned.as_secs()
            );
        }
        std::thread::sleep(poll);
    }
}

fn publish_sync_terminal(app: &AppHandle, terminal: crate::bulk_mutation::BulkMutationTerminal) {
    use tauri::Emitter;
    if let Ok(mut runtime) = app.state::<AppState>().sync_sidecar.runtime.lock() {
        runtime.last_terminal = Some(terminal.clone());
    }
    let _ = app.emit(crate::events::SYNC_DONE, terminal);
}

/// What started a sync batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SyncTrigger {
    Scheduled,
    SyncNow,
}

/// The terminal to publish when a batch cannot take the bulk-mutation lease, if any. A scheduled
/// batch that finds the lease held skips its window quietly: whatever holds it (a Sync now batch,
/// an import, a restore) is not a sync failure, and a failure terminal would overwrite that
/// batch's own result in Settings (#172). Sync now reports every refusal, and a scheduled batch
/// still reports any refusal that is not the lease being busy.
fn refused_sync_terminal(
    trigger: SyncTrigger,
    refused: crate::bulk_mutation::LeaseRefused,
) -> Option<crate::bulk_mutation::BulkMutationTerminal> {
    if trigger == SyncTrigger::Scheduled && refused.busy {
        log::info!("Scheduled sync skipped this window: {}", refused.message);
        return None;
    }
    Some(crate::bulk_mutation::BulkMutationTerminal::failure(refused))
}

fn run_sync(
    app: AppHandle,
    vault: PathBuf,
    control: ControlState,
    peer: Peer,
    trigger: SyncTrigger,
) {
    let state = app.state::<AppState>();
    // #189: a run never starts while the app is closing, and one already running stops at its
    // next check once a close begins, so the save that close is waiting on can take the lease.
    let shutdown_stop = || {
        state
            .shutdown
            .lock()
            .map(|shutdown| shutdown.sync_stop())
            .unwrap_or((true, u64::MAX))
    };
    let (closing, started_under) = shutdown_stop();
    if closing {
        if trigger == SyncTrigger::SyncNow {
            publish_sync_terminal(
                &app,
                crate::bulk_mutation::BulkMutationTerminal::failure(SHUTDOWN_STOPPED),
            );
        }
        return;
    }
    let stopped = || {
        let (closing, generation) = shutdown_stop();
        closing || generation != started_under
    };
    let terminal = match state
        .bulk_mutation
        .acquire(&state.note_mutation, &state.vault_activity)
    {
        Err(refused) => match refused_sync_terminal(trigger, refused) {
            Some(terminal) => terminal,
            None => return,
        },
        Ok(_lease) => {
            let (backup_dir, max_count) = match state.config.lock() {
                Ok(config) => match crate::backup::get_backup_dir(&config.backup_location) {
                    Ok(dir) => (dir, config.backup_max_count),
                    Err(error) => {
                        publish_sync_terminal(
                            &app,
                            crate::bulk_mutation::BulkMutationTerminal::failure(error),
                        );
                        return;
                    }
                },
                Err(error) => {
                    publish_sync_terminal(
                        &app,
                        crate::bulk_mutation::BulkMutationTerminal::failure(error.to_string()),
                    );
                    return;
                }
            };
            let backup_inside_vault = std::fs::canonicalize(&backup_dir)
                .ok()
                .zip(std::fs::canonicalize(&vault).ok())
                .is_some_and(|(backup, vault)| backup.starts_with(vault));
            if backup_inside_vault {
                publish_sync_terminal(
                    &app,
                    crate::bulk_mutation::BulkMutationTerminal::failure(
                        "Sync aborted: choose a backup folder outside the vault",
                    ),
                );
                return;
            }
            let client = match batch_client() {
                Ok(client) => client,
                Err(error) => {
                    publish_sync_terminal(
                        &app,
                        crate::bulk_mutation::BulkMutationTerminal::failure(error),
                    );
                    return;
                }
            };
            let folder_id = match machine_local::vault_id(&vault) {
                Ok(id) => id,
                Err(error) => {
                    publish_sync_terminal(
                        &app,
                        crate::bulk_mutation::BulkMutationTerminal::failure(error),
                    );
                    return;
                }
            };
            // #224: the Syncthing this batch resumes, the only one it stops if its pause goes
            // unanswered. The lifecycle lock is held from this record until folder and device have
            // resumed, so no other Syncthing can start in between and take those calls.
            let mut batch_syncthing = None;
            let mut backed_up = false;
            let (batch, pause_acknowledged) = sync_batch(
                &client,
                &control,
                &folder_id,
                &peer.device_id,
                &stopped,
                || {
                    // A start or stop holds it for seconds; a close cuts the wait short.
                    let lifecycle = loop {
                        if let Ok(lifecycle) = state.sync_sidecar.lifecycle.try_lock() {
                            break lifecycle;
                        }
                        stop_check(&stopped)?;
                        std::thread::sleep(SYNC_POLL_INTERVAL);
                    };
                    batch_syncthing =
                        state.sync_sidecar.runtime.lock().ok().and_then(|runtime| {
                            runtime.child.is_some().then_some(runtime.launches)
                        });
                    batch_syncthing
                        .map(|_| lifecycle)
                        .ok_or_else(|| "Syncthing is not running".to_string())
                },
                || {
                    crate::backup::create_pre_sync_backup(&vault.to_string_lossy(), &backup_dir)
                        .map_err(|error| {
                            format!("Sync aborted because its safety backup failed: {error}")
                        })?;
                    let _ = crate::backup::cleanup_old_backups(&backup_dir, max_count);
                    backed_up = true;
                    Ok(())
                },
            );
            settle_writer(pause_acknowledged, || stop_writer(&app, batch_syncthing));
            if backed_up {
                let reconciliation =
                    crate::commands::reconcile_bulk_projections(&state, &vault.to_string_lossy());
                match (batch, reconciliation) {
                    (Ok(()), Ok(())) => crate::bulk_mutation::BulkMutationTerminal::success(),
                    (batch, projection) => {
                        crate::bulk_mutation::BulkMutationTerminal::changed_incomplete(join_errors(
                            [batch.err(), projection.err()],
                        ))
                    }
                }
            } else {
                // Without the backup the folder never left send-only, so the vault and its
                // projections are as they were.
                match batch {
                    Ok(()) => crate::bulk_mutation::BulkMutationTerminal::success(),
                    Err(error) => crate::bulk_mutation::BulkMutationTerminal::failure(error),
                }
            }
        }
    };
    publish_sync_terminal(&app, terminal);
}

#[tauri::command]
pub async fn sync_now(app: AppHandle) -> Result<(), String> {
    let vault = active_vault(&app)?;
    let control = read_control(&vault)?;
    let peer = control
        .peer
        .clone()
        .ok_or_else(|| "Pair another device before syncing".to_string())?;
    if !app
        .state::<AppState>()
        .sync_sidecar
        .snapshot(control.enabled)?
        .running
    {
        start(app.clone(), vault.clone(), 0).await?;
    }
    std::thread::spawn(move || run_sync(app, vault, control, peer, SyncTrigger::SyncNow));
    Ok(())
}

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod tests {
    use super::{
        append_durable_temp_ignore_if_missing, batch_client, batch_writers,
        convergence_observation_is_complete, endpoint, harden_generated_config_xml,
        hold_for_peer_handoff, read_control, refused_sync_terminal, settle_writer, stop_check,
        sync_batch, syncthing_client, system_status, tailscale_ipv4, take_batch_writers,
        take_writers, until_next_sync_window, valid_device_id, wait_for_exit, write_control,
        BatchWriters, CompletionLatch, ControlState, FolderPauseGuard, Runtime, SyncProgress,
        SyncTrigger, SyncthingApi, DURABLE_TEMP_IGNORE, PEER_HANDOFF_GRACE,
        PULL_ERROR_EXPLAINS_FAILURE, SHUTDOWN_STOPPED, STOP_PAUSE_BUDGET,
        SYNC_COMPLETION_STABLE_OBSERVATIONS, SYNC_INTERVAL, SYNC_POLL_INTERVAL,
    };
    use crate::bulk_mutation::{BulkMutationCoordinator, BulkMutationOutcome, LeaseRefused};
    use std::cell::Cell;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// The refusal a batch gets while another bulk operation holds the lease.
    fn busy_refusal() -> LeaseRefused {
        let coordinator = BulkMutationCoordinator::new();
        let notes = Mutex::new(());
        let activity = AtomicBool::new(false);
        let _held = coordinator.acquire(&notes, &activity).unwrap();
        coordinator
            .acquire(&notes, &activity)
            .err()
            .expect("a held lease refuses a second one")
    }

    #[test]
    fn a_scheduled_batch_skips_a_window_whose_lease_is_held() {
        assert!(refused_sync_terminal(SyncTrigger::Scheduled, busy_refusal()).is_none());
    }

    #[test]
    fn sync_now_still_reports_a_held_lease() {
        let terminal = refused_sync_terminal(SyncTrigger::SyncNow, busy_refusal()).unwrap();
        assert_eq!(terminal.outcome, BulkMutationOutcome::Failure);
        assert_eq!(
            terminal.error.as_deref(),
            Some("Another bulk vault operation is already running")
        );
    }

    #[test]
    fn a_scheduled_batch_reports_a_refusal_that_is_not_a_held_lease() {
        let refused = LeaseRefused {
            busy: false,
            message: "poisoned lock: another task failed inside".to_string(),
        };
        let terminal = refused_sync_terminal(SyncTrigger::Scheduled, refused).unwrap();
        assert_eq!(terminal.outcome, BulkMutationOutcome::Failure);
    }

    #[test]
    fn handoff_hold_ends_only_when_the_peer_reports_a_disconnect() {
        let grace = Duration::from_millis(200);

        let mut calls = 0;
        let started = Instant::now();
        hold_for_peer_handoff(
            grace,
            Duration::ZERO,
            || {
                calls += 1;
                Ok(calls < 3)
            },
            || false,
            &|| false,
        )
        .unwrap();
        assert_eq!(calls, 3, "a reported disconnect ends the hold at once");
        assert!(started.elapsed() < grace);

        let started = Instant::now();
        hold_for_peer_handoff(
            grace,
            Duration::from_millis(5),
            || Err("status call failed".to_string()),
            || false,
            &|| false,
        )
        .unwrap();
        assert!(
            started.elapsed() >= grace,
            "a failed status call must not end the hold"
        );

        let started = Instant::now();
        hold_for_peer_handoff(
            grace,
            Duration::from_millis(5),
            || Ok(true),
            || false,
            &|| false,
        )
        .unwrap();
        assert!(
            started.elapsed() >= grace,
            "a connected peer is held for the grace"
        );
    }

    #[test]
    fn a_change_arriving_during_the_hold_ends_it_to_be_received() {
        let mut polls = 0;
        let started = Instant::now();
        let arrived = hold_for_peer_handoff(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || Ok(true),
            || {
                polls += 1;
                polls == 3
            },
            &|| false,
        )
        .unwrap();
        assert!(arrived);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!hold_for_peer_handoff(
            Duration::from_millis(50),
            Duration::from_millis(5),
            || Ok(true),
            || false,
            &|| false,
        )
        .unwrap());
    }

    #[test]
    fn a_close_ends_the_handoff_hold_as_a_failure() {
        let polls = std::cell::Cell::new(0);
        let started = Instant::now();
        let held = hold_for_peer_handoff(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || Ok(true),
            || false,
            &|| {
                polls.set(polls.get() + 1);
                polls.get() > 3
            },
        );
        assert_eq!(held, Err(SHUTDOWN_STOPPED.to_string()));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_close_during_a_status_call_is_not_mistaken_for_a_disconnect() {
        let closing = std::cell::Cell::new(false);
        let held = hold_for_peer_handoff(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || {
                closing.set(true);
                Ok(false)
            },
            || false,
            &|| closing.get(),
        );
        assert_eq!(held, Err(SHUTDOWN_STOPPED.to_string()));

        let closing = std::cell::Cell::new(false);
        let held = hold_for_peer_handoff(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || Ok(true),
            || {
                closing.set(true);
                true
            },
            &|| closing.get(),
        );
        assert_eq!(held, Err(SHUTDOWN_STOPPED.to_string()));

        // A close during the last sleep of the grace is still a failure.
        let polls = std::cell::Cell::new(0);
        let held = hold_for_peer_handoff(
            Duration::from_millis(30),
            Duration::from_millis(40),
            || Ok(true),
            || false,
            &|| {
                polls.set(polls.get() + 1);
                polls.get() > 3
            },
        );
        assert_eq!(held, Err(SHUTDOWN_STOPPED.to_string()));
    }

    #[test]
    fn a_close_also_waits_for_a_syncthing_a_disable_already_stopped() {
        let mut runtime = Runtime {
            desired_running: false,
            generation: 0,
            launches: 0,
            child: None,
            vault_path: None,
            device_id: None,
            last_error: None,
            restart_count: 0,
            scheduler_generation: 0,
            last_terminal: None,
            exiting: vec![4242],
        };
        let (child, pids) = take_writers(&mut runtime);
        assert!(child.is_none());
        assert_eq!(pids, vec![4242]);
        assert_eq!(
            runtime.exiting,
            vec![4242],
            "it stays recorded until seen gone"
        );
    }

    // #224: launches and process ids for the tests below. The batch resumed RESUMED; REPLACEMENT
    // is the paused Syncthing the supervisor started after RESUMED died; EXITING is a process a
    // disable already stopped that has not exited yet.
    const RESUMED: (u64, u32) = (1, 100);
    const REPLACEMENT: (u64, u32) = (2, 200);
    const EXITING: u32 = 4242;

    #[test]
    fn a_batch_whose_syncthing_was_replaced_leaves_the_new_one_running() {
        let writers = batch_writers(Some(RESUMED.0), Some(REPLACEMENT), &[EXITING]);
        assert!(
            !writers.stop_current,
            "the replacement is not the batch's to stop"
        );
        assert_eq!(writers.spared, Some(REPLACEMENT.1));
        assert_eq!(
            writers.wait_for,
            vec![EXITING],
            "a Syncthing a disable stopped is still waited for"
        );
    }

    #[test]
    fn a_batch_whose_syncthing_was_not_replaced_stops_it() {
        let writers = batch_writers(Some(RESUMED.0), Some(RESUMED), &[EXITING]);
        assert!(writers.stop_current);
        assert_eq!(writers.spared, None);
        assert_eq!(
            writers.wait_for,
            vec![EXITING, RESUMED.1],
            "the stopped one is waited for too"
        );
    }

    #[test]
    fn a_replacement_that_reuses_the_process_id_is_left_running() {
        let writers = batch_writers(
            Some(RESUMED.0),
            Some((REPLACEMENT.0, RESUMED.1)),
            &[EXITING],
        );
        assert!(!writers.stop_current, "a later launch is not the batch's");
        assert_eq!(writers.spared, Some(RESUMED.1));
        assert_eq!(writers.wait_for, vec![EXITING]);
    }

    #[test]
    fn a_batch_that_recorded_no_syncthing_stops_none() {
        let writers = batch_writers(None, Some(REPLACEMENT), &[EXITING]);
        assert!(!writers.stop_current);
        assert_eq!(writers.spared, Some(REPLACEMENT.1));
        assert_eq!(writers.wait_for, vec![EXITING]);
        assert_eq!(batch_writers(None, None, &[]), BatchWriters::default());
    }

    #[test]
    fn a_batch_whose_syncthing_is_gone_still_waits_for_those_exiting() {
        let mut runtime = Runtime {
            desired_running: true,
            generation: 0,
            launches: 1,
            child: None,
            vault_path: None,
            device_id: None,
            last_error: None,
            restart_count: 0,
            scheduler_generation: 0,
            last_terminal: None,
            exiting: vec![EXITING],
        };
        let (child, writers) = take_batch_writers(&mut runtime, Some(RESUMED.0));
        assert!(child.is_none());
        assert_eq!(
            writers,
            BatchWriters {
                stop_current: false,
                spared: None,
                wait_for: vec![EXITING],
            }
        );
        assert_eq!(
            runtime.exiting,
            vec![EXITING],
            "it stays recorded until seen gone"
        );
    }

    #[test]
    fn an_unacknowledged_pause_stops_syncthing_whether_or_not_the_app_is_closing() {
        let stopped = std::cell::Cell::new(false);
        settle_writer(false, || stopped.set(true));
        assert!(stopped.get());
        let stopped = std::cell::Cell::new(false);
        settle_writer(true, || stopped.set(true));
        assert!(!stopped.get());
    }

    #[test]
    fn a_stopped_writer_is_waited_for_until_it_is_gone() {
        let polls = std::cell::Cell::new(0);
        let started = Instant::now();
        wait_for_exit(
            || {
                polls.set(polls.get() + 1);
                polls.get() <= 5
            },
            Duration::from_millis(10),
        );
        assert_eq!(
            polls.get(),
            6,
            "the wait lasts until the process reports gone"
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn a_pause_that_gets_no_answer_is_not_acknowledged() {
        // Nothing listens on this loopback port, so both pause calls fail at once.
        let control: ControlState = serde_json::from_value(serde_json::json!({
            "version": 1, "enabled": true, "apiKey": "key", "guiPort": 9
        }))
        .unwrap();
        crate::tls::install_crypto_provider();
        let client = batch_client().unwrap();
        let guard = FolderPauseGuard {
            api: SyncthingApi {
                client: &client,
                control: &control,
            },
            folder_id: "folder",
            device_id: "device",
            armed: true,
        };
        let started = Instant::now();
        assert!(guard.pause_within(STOP_PAUSE_BUDGET).is_err());
        // Windows retries a refused loopback connect until the call's timeout, so each call can
        // run its full share; the slack is the cost of making them, not a third call.
        assert!(started.elapsed() < STOP_PAUSE_BUDGET + Duration::from_millis(500));
    }

    /// A stand-in Syncthing REST API on loopback. It answers every call with 200 and an empty
    /// ignore list, and records each call as "METHOD /path" before answering.
    fn recording_syncthing(calls: Arc<Mutex<Vec<String>>>) -> ControlState {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener
            .local_addr()
            .expect("read test server address")
            .port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.expect("accept request"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request line");
                let mut parts = line.split(' ');
                let method = parts.next().unwrap_or_default();
                let path = parts
                    .next()
                    .unwrap_or_default()
                    .split('?')
                    .next()
                    .unwrap_or_default();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).expect("read header");
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().expect("content length");
                        }
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("read body");
                calls.lock().unwrap().push(format!("{method} {path}"));
                let reply = r#"{"ignore":null}"#;
                let _ = reader.into_inner().write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                );
            }
        });
        serde_json::from_value(serde_json::json!({
            "version": 1, "enabled": true, "apiKey": "key", "guiPort": port
        }))
        .unwrap()
    }

    /// Records "released" when dropped: the stand-in for the lifecycle lock a batch holds while it
    /// resumes.
    struct Held<'a>(&'a Mutex<Vec<String>>);

    impl Drop for Held<'_> {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("released".to_string());
        }
    }

    #[test]
    fn a_batch_holds_its_lock_just_while_it_resumes() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let control = recording_syncthing(calls.clone());
        // The close begins once the batch has resumed, so it pauses without waiting for the peer.
        let checks = Cell::new(0);
        let stopped = || {
            checks.set(checks.get() + 1);
            checks.get() > 2
        };
        crate::tls::install_crypto_provider();
        let (result, acknowledged) = sync_batch(
            &batch_client().unwrap(),
            &control,
            "folder",
            "device",
            &stopped,
            || {
                calls.lock().unwrap().push("held".to_string());
                Ok(Held(&calls))
            },
            || Ok(()),
        );
        assert_eq!(result, Err(SHUTDOWN_STOPPED.to_string()));
        assert!(acknowledged);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "GET /rest/db/ignores",
                "POST /rest/db/ignores",
                "held",
                "PATCH /rest/config/folders/folder",
                "PATCH /rest/config/devices/device",
                "released",
                "PATCH /rest/config/folders/folder",
                "PATCH /rest/config/devices/device",
            ]
        );
    }

    #[test]
    fn a_batch_with_no_syncthing_to_record_does_not_resume() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let control = recording_syncthing(calls.clone());
        crate::tls::install_crypto_provider();
        let (result, acknowledged) = sync_batch(
            &batch_client().unwrap(),
            &control,
            "folder",
            "device",
            &|| false,
            || Err::<(), _>("Syncthing is not running".to_string()),
            || Ok(()),
        );
        assert_eq!(result, Err("Syncthing is not running".to_string()));
        assert!(
            acknowledged,
            "nothing was resumed, so nothing needs a pause"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            ["GET /rest/db/ignores", "POST /rest/db/ignores"]
        );
    }

    #[test]
    fn every_async_call_to_syncthing_shares_one_client() {
        crate::tls::install_crypto_provider();
        assert!(std::ptr::eq(
            syncthing_client().unwrap(),
            syncthing_client().unwrap()
        ));
    }

    /// The local Syncthing is plain HTTP on loopback, so neither client may need a certificate.
    /// On Linux this runs where the system has none; on Windows it checks the clients alone.
    #[test]
    fn the_local_syncthing_is_reached_with_no_system_certificates() {
        const TEST: &str =
            "sync_sidecar::tests::the_local_syncthing_is_reached_with_no_system_certificates";
        if !crate::tls::test_support::in_fresh_process(TEST) {
            let empty = std::env::temp_dir().join(format!("no-certs-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&empty).unwrap();
            let missing = empty.join("missing.pem");
            crate::tls::test_support::run_in_fresh_process(
                TEST,
                &[
                    ("SSL_CERT_FILE", missing.as_os_str()),
                    ("SSL_CERT_DIR", empty.as_os_str()),
                ],
            );
            let _ = std::fs::remove_dir_all(&empty);
            return;
        }
        crate::tls::install_crypto_provider();
        #[cfg(target_os = "linux")]
        assert!(
            reqwest::blocking::Client::builder().build().is_err(),
            "this process was meant to have no system certificates"
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buffer = [0_u8; 2048];
                let _ = stream.read(&mut buffer);
                let reply = r#"{"myID":"STAND-IN"}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let control: ControlState = serde_json::from_value(serde_json::json!({
            "version": 1, "enabled": true, "apiKey": "key", "guiPort": port
        }))
        .unwrap();

        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(
            runtime.block_on(system_status(&control)),
            Ok("STAND-IN".to_string())
        );
        let batch = batch_client().expect("the batch client needs no certificates");
        assert!(batch
            .get(endpoint(&control, "/rest/system/status"))
            .send()
            .unwrap()
            .status()
            .is_success());
    }

    #[test]
    fn a_stop_check_reports_the_close() {
        assert_eq!(stop_check(&|| false), Ok(()));
        assert_eq!(stop_check(&|| true), Err(SHUTDOWN_STOPPED.to_string()));
    }

    #[test]
    fn a_moving_peer_index_restarts_the_stability_window() {
        let remote = peer_complete();
        let at = |sequence: u64| {
            serde_json::json!({
                "state": "idle",
                "needTotalItems": 0,
                "pullErrors": 0,
                "remoteSequence": { "PEER": sequence }
            })
        };
        let mut progress = SyncProgress::default();
        assert!(!progress.observe(&at(14), Some(&remote), "PEER"));
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!progress.observe(&at(14), Some(&remote), "PEER"));
        }
        // Stale need = 0 while more of the peer's index is still arriving.
        assert!(!progress.observe(&at(15), Some(&remote), "PEER"));
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!progress.observe(&at(15), Some(&remote), "PEER"));
        }
        assert!(progress.observe(&at(15), Some(&remote), "PEER"));
    }

    #[test]
    fn a_later_started_peer_confirms_inside_the_first_peers_handoff_grace() {
        // Manual Sync now allows both presses up to 30 s apart.
        let observations =
            |span: Duration| (span.as_millis() / SYNC_POLL_INTERVAL.as_millis()) as usize;
        let start_gap = observations(Duration::from_secs(30));
        let grace = observations(PEER_HANDOFF_GRACE);
        let (mut first, mut second) = (CompletionLatch::default(), CompletionLatch::default());
        let mut first_released_at = None;
        for tick in 0..start_gap + 2 * grace {
            if first_released_at.is_none() && first.observe(true) {
                first_released_at = Some(tick + grace);
            }
            if tick >= start_gap && second.observe(true) {
                assert!(
                    tick <= first_released_at.unwrap(),
                    "first peer paused too early"
                );
                return;
            }
        }
        panic!("second peer never confirmed");
    }

    #[test]
    fn durable_temp_ignore_is_appended_once_and_keeps_user_patterns() {
        let user = vec!["// mine".to_string(), "private/".to_string()];
        let updated = append_durable_temp_ignore_if_missing(user.clone()).unwrap();
        assert_eq!(&updated[..2], &user[..]);
        assert_eq!(updated[2], DURABLE_TEMP_IGNORE);
        assert_eq!(append_durable_temp_ignore_if_missing(updated), None);
        assert_eq!(
            append_durable_temp_ignore_if_missing(Vec::new()),
            Some(vec![DURABLE_TEMP_IGNORE.to_string()])
        );
    }

    fn vault() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("sync-sidecar-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn control_state_is_machine_local_and_stable() {
        let vault = vault();
        let first = read_control(&vault).unwrap();
        let second = read_control(&vault).unwrap();
        assert_eq!(first.api_key, second.api_key);
        assert_eq!(first.gui_port, second.gui_port);
        assert!(!vault.join(".helixnotes/sync-control.json").exists());
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn incompatible_control_state_fails_closed() {
        let vault = vault();
        let mut state = read_control(&vault).unwrap();
        state.version = 99;
        write_control(&vault, &state).unwrap();
        assert!(read_control(&vault).unwrap_err().contains("incompatible"));
        std::fs::remove_dir_all(vault).unwrap();
    }

    #[test]
    fn pairing_requires_an_explicit_identity_on_the_tailnet() {
        assert!(valid_device_id(
            "ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG-ABCDEFG"
        ));
        assert!(!valid_device_id("anything-on-the-tailnet"));
        assert!(tailscale_ipv4("100.64.0.1").is_ok());
        assert!(tailscale_ipv4("100.127.255.254").is_ok());
        assert!(tailscale_ipv4("192.168.1.10").is_err());
        assert!(tailscale_ipv4("100.128.0.1").is_err());
    }

    #[test]
    fn scheduled_windows_are_aligned_and_never_more_than_one_interval_away() {
        assert!(until_next_sync_window() <= SYNC_INTERVAL);
    }

    #[test]
    fn generated_config_is_hardened_before_the_first_serve() {
        let generated = r#"<configuration version="52">
    <device id="LOCAL"><address>dynamic</address><paused>false</paused></device>
    <gui enabled="true"><address>127.0.0.1:8384</address><apikey>generated-key</apikey></gui>
    <options>
        <listenAddress>default</listenAddress>
        <globalAnnounceEnabled>true</globalAnnounceEnabled>
        <localAnnounceEnabled>true</localAnnounceEnabled>
        <relaysEnabled>true</relaysEnabled>
        <startBrowser>true</startBrowser>
        <natEnabled>true</natEnabled>
        <urAccepted>0</urAccepted>
        <autoUpgradeIntervalH>12</autoUpgradeIntervalH>
        <crashReportingEnabled>true</crashReportingEnabled>
        <announceLANAddresses>true</announceLANAddresses>
    </options>
</configuration>"#;
        let control = ControlState {
            version: 1,
            enabled: true,
            api_key: "app-owned-key".into(),
            gui_port: 22046,
            peer: None,
        };

        let hardened = String::from_utf8(
            harden_generated_config_xml(generated, &control, "100.124.210.13".parse().unwrap())
                .unwrap(),
        )
        .unwrap();

        assert!(hardened.contains("<address>127.0.0.1:22046</address>"));
        assert!(hardened.contains("<apikey>app-owned-key</apikey>"));
        assert!(hardened.contains("<listenAddress>tcp://100.124.210.13:22000</listenAddress>"));
        for element in [
            "globalAnnounceEnabled",
            "localAnnounceEnabled",
            "relaysEnabled",
            "startBrowser",
            "natEnabled",
            "crashReportingEnabled",
            "announceLANAddresses",
        ] {
            assert!(hardened.contains(&format!("<{element}>false</{element}>")));
        }
        assert!(hardened.contains("<urAccepted>-1</urAccepted>"));
        assert!(hardened.contains("<autoUpgradeIntervalH>0</autoUpgradeIntervalH>"));
        assert!(hardened.contains("<device id=\"LOCAL\"><address>dynamic</address>"));
    }

    #[test]
    fn generated_config_with_missing_safety_fields_fails_closed() {
        let control = ControlState {
            version: 1,
            enabled: true,
            api_key: "app-owned-key".into(),
            gui_port: 22046,
            peer: None,
        };
        let error = harden_generated_config_xml(
            "<configuration><gui><address>127.0.0.1:8384</address></gui></configuration>",
            &control,
            "100.124.210.13".parse().unwrap(),
        )
        .unwrap_err();
        assert!(error.contains("missing required safety fields"));
    }

    // `config.xml` as Syncthing 2.1.5's `generate --no-port-probing` writes it, with a placeholder
    // device id, device name and API key, and the result of hardening it for
    // `hardening_control("app-owned-key")`. The expected file was produced with quick-xml 0.41,
    // before the port to 0.42, so it records the behavior the port must keep (#242).
    const GENERATED_CONFIG: &str =
        include_str!("../test-fixtures/deps-quickxml042/syncthing-2.1.5-config.xml");
    const HARDENED_CONFIG: &str =
        include_str!("../test-fixtures/deps-quickxml042/syncthing-2.1.5-config.hardened.xml");

    /// The twelve safety fields: the path under `<configuration>`, the text in
    /// `GENERATED_CONFIG`, and the text hardening writes for `hardening_control("app-owned-key")`.
    const SAFETY_FIELDS: [(&str, &str, &str); 12] = [
        ("gui/address", "127.0.0.1:8384", "127.0.0.1:22046"),
        (
            "gui/apikey",
            "placeholder-generated-api-key",
            "app-owned-key",
        ),
        (
            "options/listenAddress",
            "default",
            "tcp://100.124.210.13:22000",
        ),
        ("options/globalAnnounceEnabled", "true", "false"),
        ("options/localAnnounceEnabled", "true", "false"),
        ("options/relaysEnabled", "true", "false"),
        ("options/startBrowser", "true", "false"),
        ("options/natEnabled", "true", "false"),
        ("options/urAccepted", "0", "-1"),
        ("options/autoUpgradeIntervalH", "12", "0"),
        ("options/crashReportingEnabled", "true", "false"),
        ("options/announceLANAddresses", "true", "false"),
    ];

    /// A config with everything hardening must pass through untouched: an XML declaration, a
    /// comment, non-ASCII text and attributes, entity and character references, CDATA, empty
    /// elements, a tab and a CRLF. Each `{<path>}` token stands for one safety field's text.
    const PASS_THROUGH_CONFIG: &str = concat!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Généré pour un test : <gui> & <options> here are not markup -->
<configuration version="52">
    <device id="PLACEHOLDER-DEVICE-ID" name="Poste ünïcødé 東京 &amp; co" introducedBy="">
        <address>dynamic</address>
        <label>Café &amp; thé &lt;crème&gt; &#233; &#x263A;</label>
    </device>
    <gui enabled="true" tls="false" sendBasicAuthPrompt="false">
        <address>{gui/address}</address>
        <apikey>{gui/apikey}</apikey>
        <theme><![CDATA[<b>dark</b> & "raw" text]]></theme>
    </gui>
    <ldap></ldap>
    <empty/>
"#,
        "\t<!-- a tab before this comment and a CRLF after it -->\r\n",
        r#"    <options>
        <listenAddress>{options/listenAddress}</listenAddress>
        <globalAnnounceServer>default</globalAnnounceServer>
        <globalAnnounceEnabled>{options/globalAnnounceEnabled}</globalAnnounceEnabled>
        <localAnnounceEnabled>{options/localAnnounceEnabled}</localAnnounceEnabled>
        <localAnnounceMCAddr>[ff12::8384]:21027</localAnnounceMCAddr>
        <relaysEnabled>{options/relaysEnabled}</relaysEnabled>
        <startBrowser>{options/startBrowser}</startBrowser>
        <natEnabled>{options/natEnabled}</natEnabled>
        <urAccepted>{options/urAccepted}</urAccepted>
        <urUniqueID></urUniqueID>
        <urURL>https://data.syncthing.net/newdata?a=1&amp;b=2</urURL>
        <autoUpgradeIntervalH>{options/autoUpgradeIntervalH}</autoUpgradeIntervalH>
        <minHomeDiskFree unit="%">1</minHomeDiskFree>
        <crashReportingEnabled>{options/crashReportingEnabled}</crashReportingEnabled>
        <announceLANAddresses>{options/announceLANAddresses}</announceLANAddresses>
    </options>
    <defaults>
        <device id="" introducedBy="">
            <address>dynamic</address>
        </device>
        <ignores />
    </defaults>
</configuration>
"#,
    );

    fn hardening_control(api_key: &str) -> ControlState {
        ControlState {
            version: 1,
            enabled: true,
            api_key: api_key.into(),
            gui_port: 22046,
            peer: None,
        }
    }

    fn harden(generated: &str, api_key: &str) -> Result<String, String> {
        harden_generated_config_xml(
            generated,
            &hardening_control(api_key),
            "100.124.210.13".parse().unwrap(),
        )
        .map(|hardened| String::from_utf8(hardened).unwrap())
    }

    /// The fixture with LF line endings, since a Windows checkout may convert them.
    fn generated_fixture() -> String {
        GENERATED_CONFIG.replace("\r\n", "\n")
    }

    fn element(path: &str, text: &str) -> String {
        let name = path.rsplit('/').next().unwrap();
        format!("<{name}>{text}</{name}>")
    }

    #[test]
    fn a_real_shaped_generated_config_hardens_to_the_recorded_result() {
        let generated = generated_fixture();
        let expected = HARDENED_CONFIG.replace("\r\n", "\n");

        assert_eq!(harden(&generated, "app-owned-key").unwrap(), expected);

        // The recorded result differs from the generated file in the twelve fields alone.
        for (path, before, after) in SAFETY_FIELDS {
            assert_eq!(
                generated.matches(&element(path, before)).count(),
                1,
                "{path}"
            );
            assert_eq!(expected.matches(&element(path, after)).count(), 1, "{path}");
        }
        assert_eq!(generated.lines().count(), expected.lines().count());
        let changed = generated
            .lines()
            .zip(expected.lines())
            .filter(|(before, after)| before != after)
            .count();
        assert_eq!(changed, SAFETY_FIELDS.len());
    }

    #[test]
    fn hardening_changes_only_the_texts_of_the_twelve_safety_fields() {
        let mut generated = PASS_THROUGH_CONFIG.to_string();
        let mut expected = PASS_THROUGH_CONFIG.to_string();
        for (path, before, after) in SAFETY_FIELDS {
            let token = format!("{{{path}}}");
            assert_eq!(PASS_THROUGH_CONFIG.matches(&token).count(), 1, "{path}");
            generated = generated.replace(&token, before);
            expected = expected.replace(&token, after);
        }

        assert_eq!(harden(&generated, "app-owned-key").unwrap(), expected);
    }

    #[test]
    fn a_replacement_value_is_written_as_escaped_text() {
        let hardened = harden(&generated_fixture(), "a<b&c>d").unwrap();

        assert!(hardened.contains("<apikey>a&lt;b&amp;c&gt;d</apikey>"));
        assert!(!hardened.contains("a<b&c>d"));
    }

    #[test]
    fn a_missing_empty_or_self_closing_safety_field_fails_closed() {
        let generated = generated_fixture();
        for (path, before, _) in SAFETY_FIELDS {
            let name = path.rsplit('/').next().unwrap();
            let field = element(path, before);
            for broken in [
                String::new(),
                format!("<{name}></{name}>"),
                format!("<{name}/>"),
            ] {
                let error =
                    harden(&generated.replacen(&field, &broken, 1), "app-owned-key").unwrap_err();
                assert_eq!(
                    error,
                    "Generated Syncthing configuration is missing required safety fields (found 11 of 12)",
                    "{path} as {broken:?}"
                );
            }
        }
    }

    #[test]
    fn an_invalid_generated_config_fails_without_echoing_its_text() {
        let generated = generated_fixture();
        let field = "<apikey>placeholder-generated-api-key</apikey>";
        assert!(generated.contains(field));
        let mismatched = generated.replace(field, "<apikey>placeholder-generated-api-key</gui>");

        let error = harden(&mismatched, "app-owned-key").unwrap_err();

        assert!(
            error.starts_with("Generated Syncthing configuration is invalid:"),
            "{error}"
        );
        assert!(!error.contains("placeholder-generated-api-key"));
        assert!(!error.contains("app-owned-key"));
    }

    #[test]
    fn an_address_below_a_device_or_nested_deeper_is_not_replaced() {
        let generated = generated_fixture()
            .replacen(
                "<address>dynamic</address>",
                "<address>device-address</address>",
                1,
            )
            .replacen(
                "<address>dynamic</address>",
                "<address>defaults-device-address</address>",
                1,
            )
            .replace(
                "<theme>default</theme>",
                "<theme>default</theme><nested><address>nested-gui-address</address></nested>",
            );
        // The first `<address>` sits in `<configuration><device>`, the second in
        // `<configuration><defaults><device>`, the third in `<configuration><gui><nested>`.
        let at = |text: &str| generated.find(text).unwrap();
        assert!(at("<address>device-address") < at("<gui "));
        assert!(at("<defaults>") < at("<address>defaults-device-address"));
        assert!(at("<gui ") < at("<nested>") && at("<nested>") < at("</gui>"));

        let hardened = harden(&generated, "app-owned-key").unwrap();

        for untouched in [
            "device-address",
            "defaults-device-address",
            "nested-gui-address",
        ] {
            assert_eq!(
                hardened
                    .matches(&format!("<address>{untouched}</address>"))
                    .count(),
                1,
                "{untouched}"
            );
        }
        assert_eq!(
            hardened
                .matches("<address>127.0.0.1:22046</address>")
                .count(),
            1
        );
    }

    #[test]
    fn a_safety_field_is_replaced_only_at_its_exact_path() {
        // The same last two names one level deeper, and a child inside a safety field.
        let deeper = "<gui><address>defaults-gui-address</address></gui>\
                      <options><natEnabled>defaults-nat-enabled</natEnabled></options>";
        let field = "<apikey>placeholder-generated-api-key</apikey>";
        let generated = generated_fixture()
            .replace("<defaults>", &format!("<defaults>{deeper}"))
            .replace(
                field,
                "<apikey>placeholder-generated-api-key<child>apikey-child</child></apikey>",
            );

        let hardened = harden(&generated, "app-owned-key").unwrap();

        assert!(hardened.contains(&format!("<defaults>{deeper}")));
        assert!(hardened.contains("<apikey>app-owned-key<child>apikey-child</child></apikey>"));

        // The same fields under another root element are not a Syncthing configuration.
        let renamed = generated_fixture()
            .replace(
                "<configuration version=\"52\">",
                "<settings version=\"52\">",
            )
            .replace("</configuration>", "</settings>");
        assert_eq!(
            harden(&renamed, "app-owned-key").unwrap_err(),
            "Generated Syncthing configuration is missing required safety fields (found 0 of 12)"
        );
    }

    #[test]
    fn local_idle_is_not_convergence_before_the_remote_index_arrives() {
        let local = serde_json::json!({
            "state": "idle",
            "needTotalItems": 0,
            "pullErrors": 0
        });

        assert!(!convergence_observation_is_complete(&local, None, "PEER"));
    }

    #[test]
    fn convergence_requires_both_local_and_remote_completion() {
        let local = serde_json::json!({
            "state": "idle",
            "needTotalItems": 0,
            "pullErrors": 0,
            "remoteSequence": { "PEER": 14 }
        });
        let remote = serde_json::json!({
            "remoteState": "valid",
            "needItems": 0,
            "needDeletes": 0,
            "needBytes": 0,
            "sequence": 14
        });

        assert!(convergence_observation_is_complete(
            &local,
            Some(&remote),
            "PEER"
        ));

        let still_receiving = serde_json::json!({
            "remoteState": "valid",
            "needItems": 1,
            "needDeletes": 0,
            "needBytes": 128,
            "sequence": 13
        });
        assert!(!convergence_observation_is_complete(
            &local,
            Some(&still_receiving),
            "PEER"
        ));
    }

    #[test]
    fn bilateral_completion_is_latched_for_the_peer_handoff() {
        let mut completion = CompletionLatch::default();
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!completion.observe(true));
        }
        assert!(completion.observe(true));
        assert!(completion.observe(false));
    }

    #[test]
    fn late_peer_index_activity_resets_completion_stability() {
        let mut completion = CompletionLatch::default();
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!completion.observe(true));
        }
        assert!(!completion.observe(false));
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!completion.observe(true));
        }
        assert!(completion.observe(true));
    }

    // Issue #101: after an interrupted transfer, Syncthing reports pull errors while the peer
    // reconnects and re-sends its index. Ending the run on the first one made recovery impossible.
    fn peer_complete() -> serde_json::Value {
        serde_json::json!({
            "remoteState": "valid",
            "needItems": 0,
            "needDeletes": 0,
            "needBytes": 0
        })
    }

    fn local_with_pull_errors(pull_errors: u64) -> serde_json::Value {
        serde_json::json!({
            "state": "idle",
            "needTotalItems": 0,
            "pullErrors": pull_errors,
            "remoteSequence": { "PEER": 14 }
        })
    }

    #[test]
    fn transient_pull_errors_do_not_end_a_run_that_later_converges() {
        let remote = peer_complete();
        let mut progress = SyncProgress::default();

        assert!(!progress.observe(&local_with_pull_errors(4569), Some(&remote), "PEER"));
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!progress.observe(&local_with_pull_errors(0), Some(&remote), "PEER"));
        }
        assert!(progress.observe(&local_with_pull_errors(0), Some(&remote), "PEER"));
    }

    #[test]
    fn a_pull_error_inside_a_clean_streak_restarts_the_stability_window() {
        let remote = peer_complete();
        let mut progress = SyncProgress::default();

        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!progress.observe(&local_with_pull_errors(0), Some(&remote), "PEER"));
        }
        assert!(!progress.observe(&local_with_pull_errors(1), Some(&remote), "PEER"));
        for _ in 0..SYNC_COMPLETION_STABLE_OBSERVATIONS - 1 {
            assert!(!progress.observe(&local_with_pull_errors(0), Some(&remote), "PEER"));
        }
        assert!(progress.observe(&local_with_pull_errors(0), Some(&remote), "PEER"));
    }

    #[test]
    fn recent_pull_errors_name_the_deadline_failure() {
        let still_scanning = serde_json::json!({ "state": "scanning" });
        let mut progress = SyncProgress::default();
        assert_eq!(
            progress.failure(),
            "Sync did not converge within five minutes"
        );

        progress.observe(&local_with_pull_errors(2), None, "PEER");
        assert_eq!(
            progress.failure(),
            "Syncthing reported one or more file errors"
        );

        // Syncthing can report zero errors between its once-a-minute retries.
        for _ in 0..PULL_ERROR_EXPLAINS_FAILURE - 1 {
            progress.observe(&still_scanning, None, "PEER");
        }
        assert_eq!(
            progress.failure(),
            "Syncthing reported one or more file errors"
        );

        progress.observe(&still_scanning, None, "PEER");
        assert_eq!(
            progress.failure(),
            "Sync did not converge within five minutes"
        );
    }
}
