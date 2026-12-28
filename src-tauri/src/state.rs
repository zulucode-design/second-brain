use crate::ai_health::AiStatus;
use crate::search::SearchIndex;
use crate::semantic_search::SemanticIndex;
use crate::types::AppConfig;
use crate::vault::repair::RepairStatus;
use crate::vault::watcher::VaultWatcher;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::sync::Mutex;

pub struct AiHealthState {
    pub generation: u64,
    pub status: AiStatus,
}

pub struct AppState {
    pub config: Mutex<AppConfig>,
    pub search_index: Mutex<Option<Arc<SearchIndex>>>,
    /// The background pass reading the open vault's new notes, once it has started one.
    pub catch_up: Mutex<Option<crate::search::catch_up::CatchUp>>,
    pub semantic_index: Mutex<Option<Arc<SemanticIndex>>>,
    pub watcher: Mutex<Option<VaultWatcher>>,
    pub vault_transition: tokio::sync::Mutex<()>,
    pub importing: AtomicBool,
    pub vault_activity: AtomicBool,
    /// Whether a Notion push is in flight. A manual push, the poll timer, and a push at
    /// startup can all collide, and two overlapping runs would race on the same map files.
    pub notion_publishing: AtomicBool,
    /// Latest progress for the active Notion push. Stored as well as emitted so opening
    /// Settings midway through an automatic run still shows truthful progress.
    pub notion_progress: Mutex<Option<crate::notion::publish::Progress>>,
    /// Serializes local delete/restore transactions with the publisher's short tombstone
    /// consumption phase. It is deliberately separate from the full publish run so editing
    /// remains available during a large first upload.
    pub notion_deletions: tokio::sync::Mutex<()>,
    pub pending_open_file: Mutex<Option<String>>,
    /// Serializes note lifecycle mutations so an older search/index side effect cannot
    /// land after a newer move, delete, restore, or save.
    pub note_mutation: Mutex<()>,
    /// Saves this process made, so the vault watcher can drop their echoes.
    pub own_writes: crate::vault::watcher::OwnWrites,
    pub bulk_mutation: crate::bulk_mutation::BulkMutationCoordinator,
    pub sync_sidecar: crate::sync_sidecar::SyncSidecar,
    pub repair_status: Mutex<RepairStatus>,
    pub app_handle: Mutex<Option<tauri::AppHandle>>,
    /// Coordinates awaited save acknowledgements for hide, close, and app-exit requests.
    pub shutdown: Mutex<crate::shutdown::ShutdownState>,
    /// Last known reachability of the AI backend, kept current by a background poller so
    /// features can be shown as unavailable without each one having to find out itself.
    /// Reachability and its settings generation change under one lock, so invalidation
    /// cannot interleave with an obsolete probe commit.
    pub ai_health: Mutex<AiHealthState>,
    /// Whether the global capture hotkey is registered, and why not when it is not.
    ///
    /// Stored rather than asked for on demand: the answer is decided once at startup by a
    /// portal handshake that can prompt, so the settings UI reads the outcome instead of
    /// re-running it every time the panel opens.
    pub hotkey_status: Mutex<crate::hotkey::HotkeyStatus>,
    /// Similarity checks of the open vault kept while they run, and kept on if they fail while
    /// the embedding backend is away, waiting to run (#216). Mirrored to a machine-local file,
    /// so a restart keeps them.
    pub deferred_checks: Mutex<crate::similar_notes::DeferredChecks>,
}

impl AppState {
    pub fn new(config: AppConfig) -> Self {
        Self {
            config: Mutex::new(config),
            hotkey_status: Mutex::new(crate::hotkey::HotkeyStatus::unknown()),
            search_index: Mutex::new(None),
            catch_up: Mutex::new(None),
            semantic_index: Mutex::new(None),
            watcher: Mutex::new(None),
            own_writes: Default::default(),
            vault_transition: tokio::sync::Mutex::new(()),
            importing: AtomicBool::new(false),
            vault_activity: AtomicBool::new(false),
            notion_publishing: AtomicBool::new(false),
            notion_progress: Mutex::new(None),
            notion_deletions: tokio::sync::Mutex::new(()),
            pending_open_file: Mutex::new(None),
            note_mutation: Mutex::new(()),
            bulk_mutation: crate::bulk_mutation::BulkMutationCoordinator::new(),
            sync_sidecar: crate::sync_sidecar::SyncSidecar::new(),
            repair_status: Mutex::new(RepairStatus::default()),
            app_handle: Mutex::new(None),
            shutdown: Mutex::new(crate::shutdown::ShutdownState::default()),
            ai_health: Mutex::new(AiHealthState {
                generation: 0,
                status: AiStatus::unknown(),
            }),
            deferred_checks: Mutex::new(Default::default()),
        }
    }
}
