import type { NotionStatus, VisiblePage } from '$lib/utils/notion-settings';
import { invoke } from "@tauri-apps/api/core";
import type {
  AiStatus,
  HotkeyStatus,
  AppConfig,
  CustomTheme,
  DraftSaveOutcome,
  NoteContent,
  NoteEntry,
  NoteMeta,
  NotebookEntry,
  NoteTitleEntry,
  ParaCategory,
  SearchResult,
  AskPlan,
  CheckedNote,
  SimilarityCheck,
  TrashContents,
  VaultState,
  VaultStats,
  ImportResult,
  BackupEntry,
  VersionEntry,
  TaskItem,
  StartupView,
  RepairStatus,
  SemanticStatus,
  SaveCommitOutcome,
  RelocationOutcome,
  SyncStatus,
  SyncConflict,
  CatchUpProgress,
} from "./types";

export async function openVault(path: string): Promise<void> {
  return invoke("open_vault", { path });
}

export async function getAppConfig(): Promise<AppConfig> {
  return invoke("get_app_config");
}

export async function exportDiagnostics(path: string): Promise<void> {
  return invoke("export_diagnostics", { path });
}

export async function setTheme(theme: string): Promise<void> {
  return invoke("set_theme", { theme });
}

export async function setSystemThemes(light: string, dark: string): Promise<void> {
  return invoke("set_system_themes", { light, dark });
}

export async function setAccentColor(color: string): Promise<void> {
  return invoke("set_accent_color", { color });
}

export async function saveCustomTheme(theme: CustomTheme): Promise<void> {
  return invoke("save_custom_theme", { theme });
}

export async function deleteCustomTheme(id: string): Promise<void> {
  return invoke("delete_custom_theme", { id });
}

export async function exportCustomTheme(id: string, path: string): Promise<void> {
  return invoke("export_custom_theme", { id, path });
}

export async function importCustomThemes(path: string): Promise<CustomTheme[]> {
  return invoke("import_custom_themes", { path });
}

export async function setFontSize(size: number): Promise<void> {
  return invoke("set_font_size", { size });
}

export async function setFontFamily(family: string): Promise<void> {
  return invoke("set_font_family", { family });
}

export async function setLineHeight(height: number): Promise<void> {
  return invoke("set_line_height", { height });
}

export async function setUiScale(scale: number): Promise<void> {
  return invoke("set_ui_scale", { scale });
}

export async function setContentWidth(width: number | null): Promise<void> {
  return invoke("set_content_width", { width });
}

export async function getNotebooks(): Promise<NotebookEntry[]> {
  return invoke("get_notebooks");
}

export async function countRootNotes(): Promise<number> {
  return invoke("count_root_notes");
}

export async function createNotebook(
  parentRelative: string | null,
  name: string,
): Promise<NotebookEntry> {
  return invoke("create_notebook", { parentRelative, name });
}

export async function renameNotebook(
  path: string,
  newName: string,
  activeNotePath: string | null = null,
): Promise<RelocationOutcome> {
  return invoke("rename_notebook", { path, newName, activeNotePath });
}

export async function deleteNotebook(path: string): Promise<void> {
  return invoke("delete_notebook", { path });
}

export async function moveNotebook(
  notebookPath: string,
  destParent: string,
  activeNotePath: string | null = null,
): Promise<RelocationOutcome> {
  return invoke("move_notebook", { notebookPath, destParent, activeNotePath });
}

export async function getNotes(
  notebookPath: string | null,
): Promise<NoteEntry[]> {
  return invoke("get_notes", { notebookPath });
}

export async function readNote(path: string): Promise<NoteContent> {
  return invoke("read_note", { path });
}

/** Read-only view of a Markdown file the user opened from outside the vault. */
export async function readExternalNote(path: string): Promise<NoteContent> {
  return invoke("read_external_note", { path });
}

/** Read-only preview of a validated note directly inside the Holding Area. */
export async function readUnfiledNote(path: string): Promise<NoteContent> {
  return invoke("read_unfiled_note", { path });
}

export interface SaveBeforeCloseRequest { requestId: string }
export interface WindowReservation { label: string; token: string }

export async function reserveNoteWindow(): Promise<WindowReservation> {
  return invoke("reserve_note_window");
}

export async function cancelNoteWindowReservation(label: string, token: string): Promise<void> {
  return invoke("cancel_note_window_reservation", { label, token });
}

export async function beginVaultSwitch(): Promise<void> { return invoke("begin_vault_switch"); }
export async function endVaultSwitch(): Promise<void> { return invoke("end_vault_switch"); }

export async function registerSaveParticipant(
  reservationToken: string | null = null,
): Promise<SaveBeforeCloseRequest | null> {
  return invoke("register_save_participant", { reservationToken });
}

export async function acknowledgeSaveBeforeClose(
  requestId: string,
  saved: boolean,
): Promise<void> {
  return invoke("acknowledge_save_before_close", { requestId, saved });
}

export async function saveNote(
  path: string,
  meta: NoteMeta,
  body: string,
  expectedRevision: string,
): Promise<SaveCommitOutcome> {
  return invoke("save_note", { path, meta, body, expectedRevision });
}

export async function saveNoteOrPreserve(
  path: string,
  meta: NoteMeta,
  body: string,
  expectedRevision: string,
  copyPath: string | null,
): Promise<DraftSaveOutcome> {
  return invoke("save_note_or_preserve", { path, meta, body, expectedRevision, copyPath });
}

/// File a quick capture. Both `title` and `body` are required (#213).
export async function quickCaptureNote(
  category: string,
  title: string,
  body: string,
): Promise<NoteEntry> {
  return invoke("quick_capture_note", { category, title, body });
}

export async function createNote(
  notebookRelative: string | null,
  title: string,
): Promise<NoteEntry> {
  return invoke("create_note", { notebookRelative, title });
}

export async function clipWebPage(
  notebookRelative: string,
  sourceUrl: string,
): Promise<NoteEntry> {
  return invoke("clip_web_page", { notebookRelative, sourceUrl });
}

export async function duplicateNote(path: string): Promise<NoteEntry> {
  return invoke("duplicate_note", { path });
}

/** The AI backend's last known reachability. Answered from stored state, so it is instant. */
export async function getAiStatus(): Promise<AiStatus> {
  return invoke("get_ai_status");
}

/** Probe the AI backend now rather than waiting for the next scheduled check. */
export async function refreshAiStatus(): Promise<AiStatus> {
  return invoke("refresh_ai_status");
}

/** Whether the global quick-capture hotkey is registered. Answered from stored state. */
export async function getHotkeyStatus(): Promise<HotkeyStatus> {
  return invoke("get_hotkey_status");
}

/**
 * Open the desktop's own shortcut-configuration UI for the quick-capture hotkey.
 *
 * The app cannot change the binding itself, so this is the entirety of "change the
 * hotkey" on Linux (ADR-0001): hand the user to the compositor that owns it.
 */
export async function openHotkeySettings(): Promise<void> {
  return invoke("open_hotkey_settings");
}

/**
 * Notes that carry no category and so cannot be filed. A non-empty result means the
 * user has something to resolve.
 */
export async function listUnfiledNotes(): Promise<NoteEntry[]> {
  return invoke("list_unfiled_notes");
}

/** Give an unfiled note a category, moving it into that category's folder. */
export async function fileUnfiledNote(
  notePath: string,
  category: ParaCategory,
): Promise<string> {
  return invoke("file_unfiled_note", { notePath, category });
}

export async function renameNote(
  path: string,
  newTitle: string,
): Promise<RelocationOutcome> {
  return invoke("rename_note", { path, newTitle });
}

export async function deleteNote(path: string): Promise<void> {
  return invoke("delete_note", { path });
}

export async function moveNote(
  notePath: string,
  destNotebook: string,
): Promise<RelocationOutcome> {
  return invoke("move_note", { notePath, destNotebook });
}

export async function getAllTags(): Promise<[string, number][]> {
  return invoke("get_all_tags");
}

export async function getAllNoteTitles(): Promise<NoteTitleEntry[]> {
  return invoke("get_all_note_titles");
}

export async function getNoteSwitcherTitles(
  recentPaths: string[],
): Promise<NoteTitleEntry[]> {
  return invoke("get_note_switcher_titles", { recentPaths });
}

export async function getGraphData(): Promise<{ nodes: { title: string; path: string }[]; edges: { source: number; target: number; bidirectional: boolean }[] }> {
  return invoke("get_graph_data");
}

export async function searchNotes(
  query: string,
  limit?: number,
): Promise<SearchResult[]> {
  return invoke("search_notes", { query, limit });
}

export async function semanticSearch(
  query: string,
  category?: ParaCategory,
  limit?: number,
): Promise<SearchResult[]> {
  return invoke("semantic_search", { query, category: category ?? null, limit });
}

export async function getSemanticStatus(): Promise<SemanticStatus> {
  return invoke("get_semantic_status");
}

export async function rebuildSemanticIndex(): Promise<void> {
  return invoke("rebuild_semantic_index");
}

/** `null` once search and the note list cover every note in the vault. */
export async function getCatchUpProgress(): Promise<CatchUpProgress | null> {
  return invoke("get_catch_up_progress");
}

export async function reindex(): Promise<void> {
  return invoke("reindex");
}

export async function getTrash(): Promise<TrashContents> {
  return invoke("get_trash");
}

export async function restoreNote(trashPath: string): Promise<string> {
  return invoke("restore_note", { trashPath });
}

export async function restoreNotebook(trashPath: string): Promise<string> {
  return invoke("restore_notebook", { trashPath });
}

export async function permanentDelete(path: string): Promise<void> {
  return invoke("permanent_delete", { path });
}

export async function emptyTrash(): Promise<void> {
  return invoke("empty_trash");
}

export async function loadVaultState(): Promise<VaultState> {
  return invoke("load_vault_state");
}

export async function saveVaultState(vaultState: VaultState): Promise<void> {
  return invoke("save_vault_state", { vaultState });
}

export async function copyTextToClipboard(text: string): Promise<void> {
  return invoke("copy_text_to_clipboard", { text });
}

export async function readClipboardImage(): Promise<number[]> {
  return invoke("read_clipboard_image");
}

export async function copyImageToClipboard(path: string): Promise<void> {
  return invoke("copy_image_to_clipboard", { path });
}

export async function saveImage(name: string, data: number[]): Promise<string> {
  return invoke("save_image", { name, data });
}

export async function saveAttachment(
  name: string,
  data: number[],
): Promise<string> {
  return invoke("save_attachment", { name, data });
}

export async function getNotebookIcons(): Promise<Record<string, string>> {
  return invoke("get_notebook_icons");
}

export async function setNotebookIcon(
  notebookRelative: string,
  iconRelative: string | null,
): Promise<void> {
  return invoke("set_notebook_icon", { notebookRelative, iconRelative });
}

export async function setGeneralSettings(
  compactNotes: boolean,
  timeFormat: string,
  weekStart: string,
  gpuAcceleration: boolean,
  autostart: boolean,
  pdfPreview: boolean,
  pdfHeight: number,
  titleMode: string,
  hideTitleInBody: boolean,
  showLineNumbers: boolean,
  showLinkArrows: boolean,
  defaultViewMode: boolean,
  newNotesInSourceMode: boolean,
  showTrayIcon: boolean,
  closeToTray: boolean,
  enableWikiLinks: boolean,
  showNoteDates: boolean,
  showNoteSwitcher: boolean,
  startupView: StartupView,
  restoreLastSession: boolean,
  showAllNotes: boolean,
  showQuickAccess: boolean,
  showTasks: boolean,
  showTrash: boolean,
): Promise<void> {
  return invoke("set_general_settings", {
    compactNotes,
    timeFormat,
    weekStart,
    gpuAcceleration,
    autostart,
    pdfPreview,
    pdfHeight,
    titleMode,
    hideTitleInBody,
    showLineNumbers,
    showLinkArrows,
    defaultViewMode,
    newNotesInSourceMode,
    showTrayIcon,
    closeToTray,
    enableWikiLinks,
    showNoteDates,
    showNoteSwitcher,
    startupView,
    restoreLastSession,
    showAllNotes,
    showQuickAccess,
    showTasks,
    showTrash,
  });
}

export async function getQuickAccess(): Promise<NoteEntry[]> {
  return invoke("get_quick_access");
}

export async function addQuickAccess(noteRelative: string): Promise<void> {
  return invoke("add_quick_access", { noteRelative });
}

export async function removeQuickAccess(noteRelative: string): Promise<void> {
  return invoke("remove_quick_access", { noteRelative });
}

export async function reorderQuickAccess(paths: string[]): Promise<void> {
  return invoke("reorder_quick_access", { paths });
}

export async function getVaultStats(): Promise<VaultStats> {
  return invoke("get_vault_stats");
}

export interface OrphanAttachment {
  name: string;
  size: number;
}

export async function findOrphanedAttachments(): Promise<OrphanAttachment[]> {
  return invoke("find_orphaned_attachments");
}

export async function trashOrphanedAttachments(names: string[]): Promise<number> {
  return invoke("trash_orphaned_attachments", { names });
}

export async function importObsidian(): Promise<void> {
  return invoke("import_obsidian");
}

export async function openFile(path: string): Promise<void> {
  return invoke("open_file", { path });
}

export async function revealFile(path: string): Promise<void> {
  return invoke("reveal_file", { path });
}

export async function openUrl(url: string): Promise<void> {
  return invoke("open_url", { url });
}

export async function copyFileTo(
  source: string,
  destination: string,
): Promise<void> {
  return invoke("copy_file_to", { source, destination });
}

export async function writeBytesTo(
  destination: string,
  data: Uint8Array,
): Promise<void> {
  return invoke("write_bytes_to", { destination, data: Array.from(data) });
}

export async function copyPngToClipboard(data: Uint8Array): Promise<void> {
  return invoke("copy_png_to_clipboard", { data: Array.from(data) });
}

// ── Backup ──

export async function createBackup(): Promise<void> {
  return invoke("create_backup");
}

export async function listBackups(): Promise<BackupEntry[]> {
  return invoke("list_backups");
}

export async function restoreBackup(backupPath: string): Promise<void> {
  return invoke("restore_backup", { backupPath });
}

export async function deleteBackup(backupPath: string): Promise<void> {
  return invoke("delete_backup", { backupPath });
}

export async function setBackupSettings(
  enabled: boolean,
  frequency: string,
  maxCount: number,
  location: string | null,
  includeAttachments: boolean,
): Promise<void> {
  return invoke("set_backup_settings", {
    enabled,
    frequency,
    maxCount,
    location,
    includeAttachments,
  });
}

// ── Tasks ──

export async function getTasks(): Promise<TaskItem[]> {
  return invoke("get_tasks");
}

export async function setTaskDone(
  notePath: string,
  line: number,
  rawLine: string,
  done: boolean,
): Promise<NoteContent> {
  return invoke("set_task_done", { notePath, line, rawLine, done });
}

export async function setTaskPriority(
  notePath: string,
  line: number,
  rawLine: string,
  priority: string | null,
): Promise<NoteContent> {
  return invoke("set_task_priority", { notePath, line, rawLine, priority });
}

export async function setTaskDue(
  notePath: string,
  line: number,
  rawLine: string,
  due: string | null,
): Promise<NoteContent> {
  return invoke("set_task_due", { notePath, line, rawLine, due });
}

// Notion is a read-only published view, not a sync provider (ADR-0002), so it has its own
// commands rather than a value in any machine-to-machine sync settings.

export async function notionStatus(): Promise<NotionStatus> {
  return invoke("notion_status");
}

/** Checks the token against Notion before storing it; resolves to the connection's name. */
export async function notionConnect(token: string): Promise<string> {
  return invoke("notion_connect", { token });
}

export async function notionDisconnect(): Promise<void> {
  return invoke("notion_disconnect");
}

export async function notionSetEnabled(enabled: boolean): Promise<void> {
  return invoke("notion_set_enabled", { enabled });
}

export async function notionVisiblePages(): Promise<VisiblePage[]> {
  return invoke("notion_visible_pages");
}

export async function notionSetup(parentPageId: string): Promise<void> {
  return invoke("notion_setup", { parentPageId });
}

/** Returns at once; progress and the outcome arrive as `notion-publish-*` events. */
export async function notionPublishNow(): Promise<void> {
  return invoke("notion_publish_now");
}

// ── Version History ──

export async function getNoteVersions(noteId: string): Promise<VersionEntry[]> {
  return invoke("get_note_versions", { noteId });
}

export async function getNoteVersionContent(
  noteId: string,
  timestamp: string,
): Promise<string> {
  return invoke("get_note_version_content", { noteId, timestamp });
}

export async function createVersion(
  path: string,
  noteId: string,
): Promise<void> {
  return invoke("create_version", { path, noteId });
}

// ── AI ──

export async function setAiSettings(
  provider: string | null,
  apiKey: string | null,
  model: string,
  writingStyle: string | null,
  baseUrl: string | null = null,
  ollamaApiKey: string | null = null,
  openaiCompatibleBaseUrl: string | null = null,
  openaiCompatibleApiKey: string | null = null,
): Promise<AppConfig> {
  return invoke("set_ai_settings", {
    provider, apiKey, model, writingStyle, baseUrl,
    ollamaApiKey, openaiCompatibleBaseUrl, openaiCompatibleApiKey,
  });
}

export async function testAiConnection(): Promise<void> {
  return invoke("test_ai_connection");
}

/** Ask (#8): finds the notes related to `question` and starts streaming an answer from them. */
export async function askNotes(
  question: string,
  category: ParaCategory | undefined,
  requestId: string,
): Promise<AskPlan> {
  return invoke("ask_notes", { question, category: category ?? null, requestId });
}

export async function cancelAi(requestId: string): Promise<void> {
  return invoke("ai_cancel", { requestId });
}

/** Existing notes like the note at `path` in `vault`, the vault it was opened in, or null when
 * none are or the check could not run. `id`, its frontmatter id, finds it if it has moved since. */
export async function checkSimilarNotes(vault: string, path: string, id: string): Promise<SimilarityCheck | null> {
  return invoke("check_similar_notes", { vault, path, id });
}

/**
 * Append the capture to a similar note and move the capture to trash (#9). Resolves to why the
 * capture could not be moved to trash after the append, or null when it was.
 */
export async function appendToSimilarNote(capture: CheckedNote, target: CheckedNote): Promise<string | null> {
  return invoke("append_to_similar_note", { capture, target });
}

export async function aiAsk(
  action: string,
  text: string,
  customPrompt: string | null,
  requestId: string,
): Promise<void> {
  return invoke("ai_ask", { action, text, customPrompt, requestId });
}


export async function getPendingOpenFile(): Promise<string | null> {
  return invoke("get_pending_open_file");
}

export async function getRepairStatus(): Promise<RepairStatus> {
  return invoke("get_repair_status");
}

export async function getSyncStatus(): Promise<SyncStatus> {
  return invoke("sync_status");
}

export async function setSyncEnabled(enabled: boolean): Promise<SyncStatus> {
  return invoke("sync_set_enabled", { enabled });
}

export async function pairSyncDevice(deviceId: string, name: string, tailscaleIp: string, vaultId: string): Promise<SyncStatus> {
  return invoke("sync_pair", { deviceId, name, tailscaleIp, vaultId });
}

/** Starts a guarded background run; completion arrives through `sync-done`. */
export async function syncNow(): Promise<void> {
  return invoke("sync_now");
}

export async function listSyncConflicts(): Promise<SyncConflict[]> {
  return invoke("list_sync_conflicts");
}

export async function resolveSyncConflict(conflictPath: string, choice: "original" | "conflict"): Promise<void> {
  return invoke("resolve_sync_conflict", { conflictPath, choice });
}

export async function retryRepairs(): Promise<RepairStatus> {
  return invoke("retry_repairs");
}

export async function dismissRestoreNotice(key: string): Promise<RepairStatus> {
  return invoke("dismiss_restore_notice", { key });
}
