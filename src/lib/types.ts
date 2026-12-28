/** The four PARA buckets. Fixed by the method, so this is not user-configurable. */
export const PARA_CATEGORIES = [
  "Projects",
  "Areas",
  "Resources",
  "Archives",
] as const;

export type ParaCategory = (typeof PARA_CATEGORIES)[number];

/**
 * Whether something can be used right now, and why not when it can't.
 *
 * `unknown` is not `unavailable`: nothing has been established yet, so features are left
 * alone rather than disabled on a guess. Shared by the AI backend and the quick-capture
 * hotkey, which answer the same question about different things — see `ai_health::Availability`
 * and `hotkey::Availability` in the Rust backend, which are one type for the same reason.
 */
export type Availability = "unknown" | "available" | "unavailable";

export interface AiTargetId {
  endpoint: string;
  model: string;
  generation: number;
}

export interface AiStatus {
  availability: Availability;
  /** Why it is unavailable, phrased as something to do about it. */
  reason: string | null;
  /** The endpoint that was probed, so the user can see which machine was tried. */
  endpoint: string | null;
  /** Secret-free identity of the settings this result belongs to. */
  target: AiTargetId | null;
}

export interface SemanticStatus {
  indexedNotes: number;
  queuedNotes: number;
  model: string;
  /** The last recorded indexing pass since the index opened; `null` until there is one. */
  lastPass: IndexingPass | null;
}

/**
 * One finished semantic indexing pass, kept in memory only. Times are whole milliseconds; the
 * four stage times never add up to more than `totalMs`.
 */
export interface IndexingPass {
  /** Notes the backend returned usable vectors for. */
  notes: number;
  chunks: number;
  totalMs: number;
  readMs: number;
  chunkMs: number;
  /** Time spent in the embedding backend (Ollama). */
  embedMs: number;
  databaseMs: number;
  /** The pass ended because the backend was unavailable or returned unusable vectors. */
  stopped: boolean;
}

/** Whether the global quick-capture hotkey is registered, and why not when it is not. */
export interface HotkeyStatus {
  availability: Availability;
  /** Why it is unavailable, phrased as something to do about it. `null` when registered. */
  reason: string | null;
  /**
   * What the compositor bound, as it described it — e.g. "Press <Control><Alt>n". A sentence,
   * not an accelerator: display it as-is, never parse it. `null` until a binding exists.
   */
  trigger: string | null;
  /**
   * Whether this desktop can open its own shortcut editor on request.
   *
   * False on GlobalShortcuts portals below version 2, which have no `ConfigureShortcuts` —
   * GNOME 50 among them. Offer the button only when this is true; otherwise it can only fail.
   */
  can_configure: boolean;
}

export interface NoteMeta {
  id: string;
  title: string;
  tags: string[];
  pinned: boolean;
  created: string;
  modified: string;
  /** `null` for notes predating PARA filing; never defaulted to a bucket. */
  category: ParaCategory | null;
  /** Canonical page address when this note was created by web clipping. */
  source_url: string | null;
}

export interface NoteEntry {
  path: string;
  relative_path: string;
  meta: NoteMeta;
  preview: string;
  /**
   * The note is new or changed and not read yet, so `meta` is only what its name, folder, and
   * file times say. Read the note before writing any of `meta` back.
   */
  unread?: boolean;
}

/** How far reading a vault's new notes is, after opening it. */
export interface CatchUpProgress {
  done: number;
  total: number;
}

export interface TrashNotebookEntry {
  name: string;
  path: string;
  note_count: number;
  modified: string;
}

export interface TrashContents {
  notes: NoteEntry[];
  notebooks: TrashNotebookEntry[];
}

export interface NotebookEntry {
  name: string;
  path: string;
  relative_path: string;
  children: NotebookEntry[];
  note_count: number;
}

export interface SaveCommitOutcome {
  revision: string;
  warnings: string[];
  /** The saved note's list row; the watcher does not announce the app's own saves. */
  entry?: NoteEntry | null;
}

/** The editor's save: saved, or the draft kept in a conflict copy because the note changed or vanished on disk (#192). */
export type DraftSaveOutcome =
  | ({ kind: 'saved' } & SaveCommitOutcome)
  | { kind: 'preserved'; copyPath: string; disk: NoteContent | null };

export interface RelocationOutcome {
  path: string;
  note: NoteContent | null;
  warnings: string[];
}

export interface NoteContent {
  path: string;
  meta: NoteMeta;
  content: string;
  raw: string;
  /** Opaque token for the exact bytes returned by readNote. */
  revision: string;
}

export interface VaultConfig {
  path: string;
  name: string;
  /** Stable identity from `.helixnotes/vault_id`, used only for machine-local state. */
  vault_id: string | null;
  notion: {
    enabled: boolean;
    token: string | null;
    poll_minutes: number | null;
    last_run: string | null;
  };
}

export interface CustomThemeColors {
  bg_primary: string;
  bg_secondary: string;
  bg_tertiary: string;
  bg_hover: string;
  bg_active: string;
  bg_editor: string;
  text_primary: string;
  text_secondary: string;
  border_color: string;
}

export interface CustomTheme {
  id: string;
  name: string;
  is_dark: boolean;
  colors: CustomThemeColors;
}

export type StartupView = "all" | "quickaccess" | "tasks";

export type AiProvider = 'anthropic' | 'openai' | 'ollama' | 'openai_compatible';

export interface AppConfig {
  vault: VaultConfig | null;
  active_vault: string | null;
  theme: string;
  system_light_theme: string;
  system_dark_theme: string;
  accent_color: string | null;
  font_size: number | null;
  font_family: string | null;
  line_height: number | null;
  ui_scale: number | null;
  content_width: number | null;
  compact_notes: boolean;
  show_note_dates: boolean;
  show_note_switcher: boolean;
  time_format: string;
  week_start: string;
  gpu_acceleration: boolean;
  autostart: boolean;
  pdf_preview: boolean;
  pdf_height: number;
  title_mode: string;
  hide_title_in_body: boolean;
  show_line_numbers: boolean;
  show_link_arrows: boolean;
  show_all_notes: boolean;
  show_quick_access: boolean;
  show_tasks: boolean;
  show_trash: boolean;
  backup_enabled: boolean;
  backup_frequency: string;
  backup_max_count: number;
  backup_location: string | null;
  last_backup_time: string | null;
  backup_include_attachments: boolean;
  max_versions_per_note: number;
  /** Stored provider IDs may be newer than this build's selectable providers. */
  ai_provider: string | null;
  ai_api_key: string | null;
  openai_api_key: string | null;
  ollama_base_url: string | null;
  ollama_api_key: string | null;
  openai_compatible_base_url: string | null;
  openai_compatible_api_key: string | null;
  /** Actionable startup failure from the OS credential store, never persisted to disk. */
  secret_store_error?: string | null;
  /** Why config.json could not be used at startup; the damaged file is kept beside it. */
  config_error?: string | null;
  ai_model: string;
  /** Last model per provider ID; switching providers restores it. */
  ai_models: Record<string, string>;
  ai_writing_style: string | null;
  default_view_mode: boolean;
  new_notes_in_source_mode: boolean;
  show_tray_icon: boolean;
  close_to_tray: boolean;
  enable_wiki_links: boolean;
  startup_view: StartupView;
  restore_last_session: boolean;
  custom_themes: CustomTheme[];
}

export interface VaultState {
  last_open_note: string | null;
  sidebar_width: number;
  notelist_width: number;
  outline_width: number;
  sidebar_collapsed: boolean;
  notelist_collapsed: boolean;
  collapsed_notebooks: string[];
  notebook_sort_mode: string;
  notebook_order: Record<string, number>;
  note_order: Record<string, number>;
  sort_mode: string;
  group_notes_by_date: boolean;
  last_view_mode: string;
  last_notebook: string | null;
  last_tag: string | null;
  tasks_layout: string;
  tasks_hide_completed: boolean;
  tasks_only_flagged: boolean;
  tasks_sort: string;
}

export interface SearchResult {
  path: string;
  title: string;
  snippet: string;
  score: number;
}

export interface FileEvent {
  event_type: string;
  path: string;
}

export type RepairStage = "search" | "reconciliation" | "restore";

export interface RepairIssue {
  key: string;
  stage: RepairStage;
  message: string;
  paths: string[];
}

export interface RepairStatus {
  issues: RepairIssue[];
  /** Unowned restore folders already dismissed; kept by the backend, not shown. */
  dismissedRestoreFolders?: string[];
}

export interface SyncStatus {
  enabled: boolean;
  running: boolean;
  version: string;
  deviceId: string | null;
  error: string | null;
  paired: boolean;
  peerName: string | null;
  peerConnected: boolean;
  vaultId: string | null;
  lastTerminal: BulkMutationTerminal | null;
}

export interface SyncConflict {
  conflictPath: string;
  originalPath: string;
  relativePath: string;
  conflictContent: string;
  originalContent: string | null;
}

export interface BulkMutationTerminal {
  success: boolean;
  outcome: "success" | "changed-incomplete" | "failure";
  error?: string;
}

export interface ImportResult {
  files_converted: number;
  links_converted: number;
  frontmatter_normalized: number;
  syntax_converted: number;
  attachments_moved: number;
  /**
   * Files the import could not read, write, or move. Present only when non-empty; the panel
   * shows the terminal `error`, which summarizes these.
   */
  failed?: string[];
}

export interface VaultStats {
  total_notes: number;
  total_attachments: number;
  notes_size: number;
  attachments_size: number;
  total_size: number;
}

export interface BackupEntry {
  filename: string;
  path: string;
  size: number;
  created: string;
  /** `preSync`: taken immediately before a sync batch; `backup`: scheduled or "Backup now". */
  kind: 'backup' | 'preSync';
}

export interface VersionEntry {
  timestamp: string;
  size: number;
}

export interface AiStreamEvent {
  /** The request this event belongs to; several streams can run at once. */
  request_id: string;
  /** "text", "thinking", "done", or "error". */
  event_type: string;
  text: string | null;
  error: string | null;
}

/** A note an Ask answer read, numbered as its `[n]` citations refer to it. */
export interface AskSource {
  number: number;
  path: string;
  /** The note's frontmatter id, so a citation can tell it from a later note at the same path. */
  note_id: string | null;
  title: string;
}

/** What Ask found before its answer streams in (src-tauri/src/ask.rs). */
export interface AskPlan {
  /** Empty when no note was related; then no model was called. */
  sources: AskSource[];
  relatedNotes: number;
  /** Related notes the context budget left out. */
  unread: { path: string; note_id: string | null; title: string }[];
  /** Read notes with some related passages the budget left out. */
  partlyRead: number;
  /** Notes not yet indexed, which the answer could not consider. */
  queuedNotes: number;
}

/** A note the similarity check looked at, with the revision it had then (#9). */
export interface CheckedNote {
  path: string;
  title: string;
  revision: string;
}

export interface SimilarMatch extends CheckedNote {
  /** The passage that matched best: why the note was picked. */
  excerpt: string;
}

/** Existing notes like a just-written one: the best few, of `total` past the bar. */
export interface SimilarityCheck {
  /** The vault the check ran in. */
  vault: string;
  capture: CheckedNote;
  matches: SimilarMatch[];
  total: number;
}

export interface NoteTitleEntry {
  title: string;
  path: string;
}

export type SortMode = "modified" | "title" | "created" | "custom";
export type ViewMode =
  | "all"
  | "notebook"
  | "tag"
  | "trash"
  | "search"
  | "quickaccess"
  | "tasks"
  /** Notes with no category, which must be filed before they can live anywhere. */
  | "unfiled";

export interface TaskItem {
  note_path: string;
  note_title: string;
  line: number;
  raw_line: string;
  text: string;
  completed: boolean;
  due: string | null;
  priority: string | null;
}
