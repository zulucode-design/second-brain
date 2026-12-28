use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteMeta {
    pub id: String,
    pub title: String,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created: DateTime<Utc>,
    pub modified: DateTime<Utc>,
    /// The PARA bucket this note is filed under.
    ///
    /// `None` means the note predates PARA filing (a vault imported or created before
    /// this structure existed). It is never a default: guessing a bucket would file a
    /// note the user never categorised.
    #[serde(default)]
    pub category: Option<crate::vault::para::ParaCategory>,
    /// Canonical address of the page a web clipping was created from.
    #[serde(default)]
    pub source_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteEntry {
    pub path: String,
    pub relative_path: String,
    pub meta: NoteMeta,
    pub preview: String,
    /// The note is new or changed and not read yet, so `meta` is only what its name, folder,
    /// and file times say: never write it back to the note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashContents {
    pub notes: Vec<NoteEntry>,
    pub notebooks: Vec<TrashNotebookEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashNotebookEntry {
    pub name: String,
    pub path: String,
    pub note_count: usize,
    pub modified: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotebookEntry {
    pub name: String,
    pub path: String,
    pub relative_path: String,
    pub children: Vec<NotebookEntry>,
    pub note_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteContent {
    pub path: String,
    pub meta: NoteMeta,
    pub content: String,
    pub raw: String,
    /// Opaque hash of the exact bytes read. Saves must compare this before replacing them.
    pub revision: String,
}

/// Authoritative result of a canonical Markdown commit. Projection failures are warnings:
/// search, semantic indexing, and history can be repaired and must never hide this revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveCommitOutcome {
    pub revision: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The saved note's list row, present when the watcher will not announce the save.
    #[serde(default)]
    pub entry: Option<NoteEntry>,
}

/// The editor's save (#192): the note was saved, or the draft went to a conflict copy because
/// the note changed or vanished on disk. `disk` is the note as it is now, `None` when it is gone.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DraftSaveOutcome {
    Saved(SaveCommitOutcome),
    Preserved {
        copy_path: String,
        disk: Option<NoteContent>,
    },
}

/// Authoritative result of a path mutation. `note` is present whenever the operation
/// relocates the active document, allowing the frontend to rebase without another read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelocationOutcome {
    pub path: String,
    pub note: Option<NoteContent>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VaultConfig {
    pub path: String,
    pub name: String,
    /// Stable identity copied from `.helixnotes/vault_id` for machine-local lookups that
    /// must still work before or after the vault folder moves.
    #[serde(default)]
    pub vault_id: Option<String>,
    /// How this vault publishes to Notion.
    ///
    /// A sibling of `sync`, deliberately not a value of `sync.provider`: that field names
    /// the one provider a vault syncs with, so folding Notion into it would mean enabling
    /// the read-only Notion view disables sync between the machines. The two are unrelated
    /// (ADR-0002).
    ///
    /// Machine-local, because `VaultConfig` is. That is load-bearing rather than
    /// incidental: `enabled` differing between machines is how exactly one machine ends up
    /// publishing, which is what stops two machines both creating a page for the same note.
    #[serde(default)]
    pub notion: crate::notion::config::NotionSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomThemeColors {
    pub bg_primary: String,
    pub bg_secondary: String,
    pub bg_tertiary: String,
    pub bg_hover: String,
    pub bg_active: String,
    pub bg_editor: String,
    pub text_primary: String,
    pub text_secondary: String,
    pub border_color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomTheme {
    pub id: String,
    pub name: String,
    pub is_dark: bool,
    pub colors: CustomThemeColors,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartupView {
    QuickAccess,
    Tasks,
    #[default]
    #[serde(alias = "daily")]
    #[serde(other)]
    All,
}

/// The configured AI provider's persisted identity.
///
/// The explicit wire names are the values already present in user configuration files;
/// changing the Rust representation must not ask anyone to configure their provider again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AiProvider {
    Anthropic,
    OpenAi,
    Ollama,
    OpenAiCompatible,
    /// Preserve an unrecognised stored value so one bad setting cannot reset the whole config.
    Unknown(String),
}

impl AiProvider {
    pub fn id(&self) -> &str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
            Self::OpenAiCompatible => "openai_compatible",
            Self::Unknown(id) => id,
        }
    }

    fn from_stored(id: String) -> Self {
        match id.as_str() {
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "ollama" => Self::Ollama,
            "openai_compatible" => Self::OpenAiCompatible,
            _ => Self::Unknown(id),
        }
    }
}

impl Serialize for AiProvider {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for AiProvider {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::from_stored)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub vault: Option<VaultConfig>,
    /// Read only during migration from development builds with a recent-vault list.
    #[serde(default, rename = "vaults", skip_serializing)]
    pub legacy_vaults: Vec<VaultConfig>,
    pub active_vault: Option<String>,
    pub theme: String,
    /// Themes used when `theme` is "system": the frontend picks one by the OS color scheme.
    /// Default to the plain "light"/"dark" schemes so existing configs keep their behavior.
    #[serde(default = "default_system_light_theme")]
    pub system_light_theme: String,
    #[serde(default = "default_system_dark_theme")]
    pub system_dark_theme: String,
    #[serde(default)]
    pub accent_color: Option<String>,
    #[serde(default)]
    pub font_size: Option<u32>,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default)]
    pub line_height: Option<f64>,
    #[serde(default)]
    pub ui_scale: Option<f64>,
    #[serde(default)]
    pub content_width: Option<u32>,
    #[serde(default)]
    pub compact_notes: bool,
    #[serde(default = "default_true")]
    pub show_note_dates: bool,
    #[serde(default)]
    pub show_note_switcher: bool,
    #[serde(default)]
    pub time_format: String,
    #[serde(default = "default_week_start")]
    pub week_start: String,
    #[serde(default)]
    pub gpu_acceleration: bool,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub pdf_preview: bool,
    #[serde(default = "default_pdf_height")]
    pub pdf_height: u32,
    #[serde(default = "default_title_mode")]
    pub title_mode: String,
    #[serde(default)]
    pub hide_title_in_body: bool,
    #[serde(default)]
    pub show_line_numbers: bool,
    #[serde(default = "default_true")]
    pub show_link_arrows: bool,
    #[serde(default = "default_true")]
    pub show_all_notes: bool,
    #[serde(default = "default_true")]
    pub show_quick_access: bool,
    #[serde(default = "default_true")]
    pub show_tasks: bool,
    #[serde(default = "default_true")]
    pub show_trash: bool,
    #[serde(default)]
    pub backup_enabled: bool,
    #[serde(default = "default_backup_frequency")]
    pub backup_frequency: String,
    #[serde(default = "default_backup_max")]
    pub backup_max_count: u32,
    #[serde(default)]
    pub backup_location: Option<String>,
    #[serde(default)]
    pub last_backup_time: Option<String>,
    #[serde(default)]
    pub backup_include_attachments: bool,
    #[serde(default = "default_max_versions")]
    pub max_versions_per_note: u32,
    #[serde(default)]
    pub ai_provider: Option<AiProvider>,
    #[serde(default)]
    pub ai_api_key: Option<String>,
    #[serde(default)]
    pub openai_api_key: Option<String>,
    #[serde(default)]
    pub ollama_base_url: Option<String>,
    #[serde(default)]
    pub ollama_api_key: Option<String>,
    #[serde(default)]
    pub openai_compatible_base_url: Option<String>,
    #[serde(default)]
    pub openai_compatible_api_key: Option<String>,
    /// Runtime-only reason credentials could not be loaded from the OS secret store.
    /// Persisted config is always redacted before serialization, including this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_store_error: Option<String>,
    /// Runtime-only reason `config.json` could not be used at startup (unreadable, malformed,
    /// or incompatible). Never persisted; the damaged file is preserved beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// Runtime-only: the damaged config.json could not be copied aside, so saving would
    /// destroy the only copy. Every settings save is refused while this is set.
    #[serde(skip)]
    pub config_save_blocked: bool,
    /// Runtime-only: state from an earlier build is still partly in the `helixnotes`
    /// directories. Opening a vault would write fresh machine state beside it, so it is refused
    /// until a later launch finishes the move.
    #[serde(skip)]
    pub legacy_move_incomplete: bool,
    /// The active provider's model. Requests read this field.
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    /// The last model chosen for each provider, so switching back to a provider restores its
    /// model. Write this and `ai_model` only through [`AppConfig::select_ai_model`], which keeps
    /// the active provider's entry equal to `ai_model`.
    #[serde(default)]
    pub ai_models: std::collections::HashMap<AiProvider, String>,
    #[serde(default)]
    pub ai_writing_style: Option<String>,
    #[serde(default)]
    pub default_view_mode: bool,
    #[serde(default)]
    pub new_notes_in_source_mode: bool,
    #[serde(default)]
    pub show_tray_icon: bool,
    #[serde(default)]
    pub close_to_tray: bool,
    #[serde(default = "default_true")]
    pub enable_wiki_links: bool,
    #[serde(default)]
    pub startup_view: StartupView,
    #[serde(default)]
    pub restore_last_session: bool,
    #[serde(default)]
    pub custom_themes: Vec<CustomTheme>,
}

fn default_true() -> bool {
    true
}

fn default_outline_width() -> f64 {
    220.0
}

fn default_pdf_height() -> u32 {
    600
}

fn default_backup_frequency() -> String {
    "24h".to_string()
}

fn default_backup_max() -> u32 {
    10
}

fn default_title_mode() -> String {
    "input".to_string()
}

fn default_week_start() -> String {
    "monday".to_string()
}

fn default_max_versions() -> u32 {
    20
}

fn default_ai_model() -> String {
    "claude-sonnet-4-6".to_string()
}

fn default_system_light_theme() -> String {
    "light".to_string()
}

fn default_system_dark_theme() -> String {
    "dark".to_string()
}

impl AppConfig {
    /// Make `model` the active model and remember it for `provider`.
    ///
    /// The outgoing provider's model is recorded too. Configs saved before per-provider models
    /// hold only `ai_model`, so the first switch away is what preserves that model.
    pub fn select_ai_model(&mut self, provider: Option<AiProvider>, model: String) {
        if let Some(previous) = &self.ai_provider {
            self.ai_models
                .insert(previous.clone(), self.ai_model.clone());
        }
        if let Some(next) = &provider {
            self.ai_models.insert(next.clone(), model.clone());
        }
        self.ai_provider = provider;
        self.ai_model = model;
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            vault: None,
            legacy_vaults: Vec::new(),
            active_vault: None,
            theme: "system".to_string(),
            system_light_theme: default_system_light_theme(),
            system_dark_theme: default_system_dark_theme(),
            accent_color: None,
            font_size: None,
            font_family: None,
            line_height: None,
            ui_scale: None,
            content_width: None,
            compact_notes: false,
            show_note_dates: true,
            show_note_switcher: false,
            time_format: "relative".to_string(),
            week_start: "monday".to_string(),
            gpu_acceleration: true,
            autostart: false,
            pdf_preview: false,
            pdf_height: 600,
            title_mode: "input".to_string(),
            hide_title_in_body: false,
            show_line_numbers: false,
            show_link_arrows: true,
            show_all_notes: true,
            show_quick_access: true,
            show_tasks: true,
            show_trash: true,
            backup_enabled: false,
            backup_frequency: "24h".to_string(),
            backup_max_count: 10,
            backup_location: None,
            last_backup_time: None,
            backup_include_attachments: false,
            max_versions_per_note: 20,
            ai_provider: None,
            ai_api_key: None,
            openai_api_key: None,
            ollama_base_url: None,
            ollama_api_key: None,
            openai_compatible_base_url: None,
            openai_compatible_api_key: None,
            secret_store_error: None,
            config_error: None,
            config_save_blocked: false,
            legacy_move_incomplete: false,
            ai_model: "claude-sonnet-4-6".to_string(),
            ai_models: std::collections::HashMap::new(),
            ai_writing_style: None,
            default_view_mode: false,
            new_notes_in_source_mode: false,
            show_tray_icon: false,
            close_to_tray: false,
            enable_wiki_links: true,
            startup_view: StartupView::All,
            restore_last_session: false,
            custom_themes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultState {
    pub last_open_note: Option<String>,
    pub sidebar_width: f64,
    pub notelist_width: f64,
    #[serde(default = "default_outline_width")]
    pub outline_width: f64,
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub notelist_collapsed: bool,
    #[serde(default)]
    pub collapsed_notebooks: Vec<String>,
    #[serde(default)]
    pub notebook_sort_mode: String,
    #[serde(default)]
    pub notebook_order: std::collections::HashMap<String, i32>,
    #[serde(default)]
    pub note_order: std::collections::HashMap<String, i32>,
    #[serde(default)]
    pub sort_mode: String,
    #[serde(default)]
    pub group_notes_by_date: bool,
    #[serde(default)]
    pub last_view_mode: String,
    #[serde(default)]
    pub last_notebook: Option<String>,
    #[serde(default)]
    pub last_tag: Option<String>,
    #[serde(default)]
    pub tasks_layout: String,
    #[serde(default = "default_true")]
    pub tasks_hide_completed: bool,
    #[serde(default)]
    pub tasks_only_flagged: bool,
    #[serde(default)]
    pub tasks_sort: String,
}

impl Default for VaultState {
    fn default() -> Self {
        Self {
            last_open_note: None,
            sidebar_width: 220.0,
            notelist_width: 280.0,
            outline_width: default_outline_width(),
            sidebar_collapsed: false,
            notelist_collapsed: false,
            collapsed_notebooks: Vec::new(),
            notebook_sort_mode: String::new(),
            notebook_order: std::collections::HashMap::new(),
            note_order: std::collections::HashMap::new(),
            sort_mode: String::new(),
            group_notes_by_date: false,
            last_view_mode: String::new(),
            last_notebook: None,
            last_tag: None,
            tasks_layout: String::new(),
            tasks_hide_completed: true,
            tasks_only_flagged: false,
            tasks_sort: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub path: String,
    pub title: String,
    pub snippet: String,
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEvent {
    pub event_type: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportResult {
    pub files_converted: u64,
    pub links_converted: u64,
    pub frontmatter_normalized: u64,
    pub syntax_converted: u64,
    pub attachments_moved: u64,
    /// Files the import could not read, write, or move. Every counter above reflects a
    /// completed change on disk, so a non-empty list means the vault changed incompletely.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

impl ImportResult {
    /// Whether anything at all reached the disk. Distinguishes a run that failed before it
    /// changed the vault from one that stopped partway through changing it.
    pub fn mutated(&self) -> bool {
        self.files_converted > 0 || self.attachments_moved > 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultStats {
    pub total_notes: u64,
    pub total_attachments: u64,
    pub notes_size: u64,
    pub attachments_size: u64,
    pub total_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupEntry {
    pub filename: String,
    pub path: String,
    pub size: u64,
    pub created: String,
    pub kind: BackupKind,
}

/// What a backup was taken for; the Backup settings list shows it next to each archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupKind {
    /// Scheduled, or made with "Backup now".
    Backup,
    /// Taken immediately before a sync batch (#14).
    PreSync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionEntry {
    pub timestamp: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiStreamEvent {
    pub request_id: String,
    pub event_type: String, // "text", "thinking", "done", "error"
    pub text: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteTitleEntry {
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphData {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNode {
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdge {
    pub source: usize,
    pub target: usize,
    pub bidirectional: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskItem {
    pub note_path: String,
    pub note_title: String,
    pub line: usize,
    pub raw_line: String,
    pub text: String,
    pub completed: bool,
    pub due: Option<String>,
    pub priority: Option<String>,
}

#[cfg(test)]
mod startup_view_tests {
    use super::{AppConfig, StartupView};

    #[test]
    fn serializes_supported_startup_views() {
        for (view, expected) in [
            (StartupView::All, "\"all\""),
            (StartupView::QuickAccess, "\"quickaccess\""),
            (StartupView::Tasks, "\"tasks\""),
        ] {
            assert_eq!(serde_json::to_string(&view).unwrap(), expected);
        }
    }

    #[test]
    fn unknown_startup_view_falls_back_to_all_notes() {
        assert_eq!(
            serde_json::from_str::<StartupView>("\"future-view\"").unwrap(),
            StartupView::All
        );
    }

    #[test]
    fn legacy_daily_config_loads_without_re_emitting_or_reactivating_daily_notes() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.insert("startup_view".to_string(), serde_json::json!("daily"));
        object.insert(
            "daily_title_format".to_string(),
            serde_json::json!("localized"),
        );
        object.insert("show_daily_notes".to_string(), serde_json::json!(true));

        let config: AppConfig = serde_json::from_value(value).unwrap();
        assert_eq!(config.startup_view, StartupView::All);

        let saved = serde_json::to_value(config).unwrap();
        let saved = saved.as_object().unwrap();
        assert_eq!(saved.get("startup_view"), Some(&serde_json::json!("all")));
        assert!(!saved.contains_key("daily_title_format"));
        assert!(!saved.contains_key("show_daily_notes"));
    }

    #[test]
    fn existing_configs_default_system_theme_pair() {
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("system_light_theme");
        object.remove("system_dark_theme");

        let config: AppConfig = serde_json::from_value(value).unwrap();

        assert_eq!(config.system_light_theme, "light");
        assert_eq!(config.system_dark_theme, "dark");
    }

    #[test]
    fn note_switcher_is_opt_in_for_new_and_existing_configs() {
        let config = AppConfig::default();
        assert!(!config.show_note_switcher);

        let mut value = serde_json::to_value(config).unwrap();
        value.as_object_mut().unwrap().remove("show_note_switcher");
        let config: AppConfig = serde_json::from_value(value).unwrap();

        assert!(!config.show_note_switcher);
    }
}

#[cfg(test)]
mod ai_provider_tests {
    use super::{AiProvider, AppConfig};

    fn restart(config: &AppConfig) -> AppConfig {
        serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap()
    }

    #[test]
    fn each_provider_keeps_an_independent_model() {
        let mut config = AppConfig::default();
        config.select_ai_model(Some(AiProvider::Ollama), "gemma3".to_string());
        config.select_ai_model(Some(AiProvider::OpenAi), "gpt-5-mini".to_string());
        config.select_ai_model(Some(AiProvider::Anthropic), "claude-opus-4-8".to_string());
        config.select_ai_model(
            Some(AiProvider::OpenAiCompatible),
            "local-llama".to_string(),
        );
        let config = restart(&config);

        for (provider, model) in [
            (AiProvider::Ollama, "gemma3"),
            (AiProvider::OpenAi, "gpt-5-mini"),
            (AiProvider::Anthropic, "claude-opus-4-8"),
            (AiProvider::OpenAiCompatible, "local-llama"),
        ] {
            assert_eq!(
                config.ai_models.get(&provider).map(String::as_str),
                Some(model)
            );
        }
        assert_eq!(config.ai_provider, Some(AiProvider::OpenAiCompatible));
        assert_eq!(config.ai_model, "local-llama");
    }

    #[test]
    fn a_shared_model_from_an_older_config_survives_the_first_switch_away() {
        let mut saved = serde_json::to_value(AppConfig::default()).unwrap();
        let object = saved.as_object_mut().unwrap();
        object.remove("ai_models");
        object.insert("ai_provider".to_string(), serde_json::json!("ollama"));
        object.insert("ai_model".to_string(), serde_json::json!("gemma3"));
        let mut config: AppConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(config.ai_model, "gemma3");
        assert!(config.ai_models.is_empty());

        config.select_ai_model(Some(AiProvider::Anthropic), "claude-sonnet-4-6".to_string());
        let config = restart(&config);

        assert_eq!(
            config
                .ai_models
                .get(&AiProvider::Ollama)
                .map(String::as_str),
            Some("gemma3")
        );
    }

    #[test]
    fn disabling_ai_keeps_the_model_and_an_unknown_provider_keeps_its_own_entry() {
        let mut config = AppConfig {
            ai_provider: Some(AiProvider::Unknown("future_local".to_string())),
            ai_model: "future-model".to_string(),
            ..Default::default()
        };
        config.select_ai_model(None, "future-model".to_string());

        assert_eq!(config.ai_provider, None);
        assert_eq!(config.ai_model, "future-model");
        assert_eq!(
            config
                .ai_models
                .get(&AiProvider::Unknown("future_local".to_string()))
                .map(String::as_str),
            Some("future-model")
        );
        assert_eq!(config.ai_models.len(), 1);
    }

    #[test]
    fn existing_provider_ids_round_trip_unchanged() {
        for (saved, provider) in [
            ("\"anthropic\"", AiProvider::Anthropic),
            ("\"openai\"", AiProvider::OpenAi),
            ("\"ollama\"", AiProvider::Ollama),
            ("\"openai_compatible\"", AiProvider::OpenAiCompatible),
        ] {
            let loaded: AiProvider = serde_json::from_str(saved).unwrap();
            assert_eq!(loaded, provider);
            assert_eq!(serde_json::to_string(&loaded).unwrap(), saved);
        }
    }

    #[test]
    fn an_unknown_legacy_provider_is_preserved_instead_of_rejecting_the_config() {
        let loaded: AiProvider = serde_json::from_str("\"future_local\"").unwrap();

        assert_eq!(loaded, AiProvider::Unknown("future_local".to_string()));
        assert_eq!(serde_json::to_string(&loaded).unwrap(), "\"future_local\"");
    }

    #[test]
    fn an_existing_app_config_loads_the_typed_provider_without_rewriting_its_id() {
        let mut saved = serde_json::to_value(AppConfig::default()).unwrap();
        saved.as_object_mut().unwrap().insert(
            "ai_provider".to_string(),
            serde_json::json!("openai_compatible"),
        );

        let loaded: AppConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.ai_provider, Some(AiProvider::OpenAiCompatible));
        assert_eq!(
            serde_json::to_value(loaded).unwrap()["ai_provider"],
            serde_json::json!("openai_compatible")
        );
    }
}
