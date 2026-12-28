<script lang="ts">
	import { tick } from 'svelte';
	import {
		notes,
		sortedNotes,
		activeNotePath,
		activeNote,
		viewMode,
		activeNotebook,
		activeTag,
		sortMode,
		groupNotesByDate,
		editorDirty,
		quickAccessPaths,
		appConfig,
		notelistCollapsed,
		noteOrder,
		notebooks,
		tags,
		compactView,
		unfiledNotes,
		holdingPreview,
		catchUp
	} from '$lib/stores/app';
	import {
		getNotes,
		readNote,
		createNote,
		duplicateNote,
		deleteNote,
		renameNote,
		saveNote,
		getTrash,
		restoreNote,
		restoreNotebook,
		permanentDelete,
		getQuickAccess,
		addQuickAccess,
		removeQuickAccess,
		reorderQuickAccess,
		moveNote,
		getAllTags,
		revealFile,
		listUnfiledNotes,
		fileUnfiledNote
	} from '$lib/api';
	import { formatRelativeTime, formatDate, dateBucketLabel } from '$lib/utils/time';
	import { openNoteWindow } from '$lib/utils/window';
	import { encodeNoteDragPaths } from '$lib/utils/note-drag';
	import { noteRowPolicy } from '$lib/utils/note-row-policy';
	import { noteListWindow } from '$lib/utils/note-list-virtualization';
	import { showToast } from '$lib/utils/toast';
	import { catchUpCount } from '$lib/utils/catch-up';
	import type { NoteEntry, TrashNotebookEntry, SortMode, TaskItem, ParaCategory, NoteMeta, RelocationOutcome } from '$lib/types';
	import { PARA_CATEGORIES } from '$lib/types';
	import TasksView from './TasksView.svelte';
	import TagSuggestInput from './TagSuggestInput.svelte';
	import { compactLayout } from '$lib/stores/app';
	import { noteCreatedInApp } from '$lib/stores/similar';
	import { withRenamedFile } from '$lib/utils/paths';
	const isCompact = $derived($compactLayout);

	let { onOpenNote = async (_path: string, _task?: TaskItem, _holding?: boolean) => false, onNoteMoved = () => {}, onNoteActionFailed = () => {}, onBeforeNoteSwitch = async () => true, onBeforeNoteDuplicate = async () => true, onBeforeOpenWindow = async () => true, onRelocateActiveDocument = async (_path: string, _reason: string, _mutation: () => Promise<RelocationOutcome>) => null, onUpdateActiveMetadata = async (_path: string, _patch: Partial<NoteMeta>, _reason: string) => false, onNoteCreated = () => {}, onRequestCreateNote = () => {}, onToggleTask = async (_t: TaskItem) => {}, onSetTaskPriority = async (_t: TaskItem, _p: string | null) => {}, onSetTaskDue = async (_t: TaskItem, _d: string | null) => {} }: {
		onOpenNote?: (path: string, task?: TaskItem, holding?: boolean) => Promise<boolean>;
		onNoteMoved?: () => void;
		/** An action on a listed note failed, perhaps because the note is no longer there. */
		onNoteActionFailed?: () => void;
		onBeforeNoteSwitch?: () => Promise<boolean>;
		onBeforeNoteDuplicate?: () => Promise<boolean>;
		onBeforeOpenWindow?: () => Promise<boolean>;
		onRelocateActiveDocument?: (path: string, reason: string, mutation: () => Promise<RelocationOutcome>) => Promise<string | null>;
		onUpdateActiveMetadata?: (path: string, patch: Partial<NoteMeta>, reason: string) => Promise<boolean>;
		onNoteCreated?: () => void;
		onRequestCreateNote?: () => void;
		onToggleTask?: (t: TaskItem) => Promise<void>;
		onSetTaskPriority?: (t: TaskItem, p: string | null) => Promise<void>;
		onSetTaskDue?: (t: TaskItem, d: string | null) => Promise<void>;
	} = $props();

	let multiSelectMode = $state(false);
	let trashNotebooks = $state<TrashNotebookEntry[]>([]);
	let trashBusy = $state<string | null>(null);


	// The note currently being filed, so its buttons can be disabled while the move runs.
	let filingPath = $state<string | null>(null);
	let rowPolicy = $derived(noteRowPolicy($viewMode));

	/**
	 * Give an unfiled note a category, which moves it out of the holding area.
	 *
	 * The note is written first and moved second, so a failure leaves it in the holding
	 * area rather than somewhere it cannot be found.
	 */
	async function handleFileUnder(note: NoteEntry, category: ParaCategory) {
		filingPath = note.path;
		try {
			await fileUnfiledNote(note.path, category);
			if ($activeNotePath === note.path) {
				$activeNotePath = null;
				$activeNote = null;
				$holdingPreview = false;
			}
			noteCache.clear();
			await refresh();
			showToast(`Filed under ${category}`);
		} catch (e) {
			console.error('Failed to file note:', e);
			showToast(`Could not file the note under ${category}.`);
		} finally {
			filingPath = null;
		}
	}

	async function refreshTags() {
		try { $tags = await getAllTags(); } catch (_) {}
	}

	let compact = $derived($appConfig?.compact_notes ?? false);
	let showDates = $derived($appConfig?.show_note_dates !== false);
	let contextMenu = $state<{ x: number; y: number; note: NoteEntry } | null>(null);
	let sortMenu = $state<{ x: number; y: number } | null>(null);
	let editingNote = $state<string | null>(null);
	let editValue = $state('');
	let renameInput: HTMLInputElement | null = $state(null);
	let movePickerNote = $state<NoteEntry | null>(null);
	let tagEditNote = $state<NoteEntry | null>(null);
	let tagEditTags = $state<string[]>([]);

	// Multi-select
	let selectedPaths = $state<Set<string>>(new Set());
	let lastClickedPath = $state<string | null>(null);
	let batchMovePicker = $state(false);
	let batchTagEdit = $state(false);

	// Compact long-press selection
	let longPressTimer: ReturnType<typeof setTimeout> | null = null;
	let longPressTriggered = false;
	let touchStartPos = { x: 0, y: 0 };
	const LONG_PRESS_MS = 500;
	const LONG_PRESS_MOVE_THRESHOLD = 10;

	function handleTouchStart(e: TouchEvent, note: NoteEntry) {
		longPressTriggered = false;
		const touch = e.touches[0];
		touchStartPos = { x: touch.clientX, y: touch.clientY };
		longPressTimer = setTimeout(() => {
			longPressTriggered = true;
			// Vibrate for haptic feedback if available
			if (navigator.vibrate) navigator.vibrate(30);
			const next = new Set(selectedPaths);
			if (next.size === 0 && $activeNotePath && $activeNotePath !== note.path) {
				next.add($activeNotePath);
			}
			if (next.has(note.path)) {
				next.delete(note.path);
			} else {
				next.add(note.path);
			}
			selectedPaths = next;
		}, LONG_PRESS_MS);
	}

	function handleTouchMove(e: TouchEvent) {
		if (!longPressTimer) return;
		const touch = e.touches[0];
		const dx = touch.clientX - touchStartPos.x;
		const dy = touch.clientY - touchStartPos.y;
		if (Math.abs(dx) > LONG_PRESS_MOVE_THRESHOLD || Math.abs(dy) > LONG_PRESS_MOVE_THRESHOLD) {
			clearTimeout(longPressTimer);
			longPressTimer = null;
		}
	}

	function handleTouchEnd() {
		if (longPressTimer) {
			clearTimeout(longPressTimer);
			longPressTimer = null;
		}
	}

	// Quick Access drag-to-reorder
	let qaDragFrom = $state<number | null>(null);
	let qaDragOver = $state<number | null>(null);
	let qaDragHalf = $state<'top' | 'bottom'>('bottom');
	let noteDragFrom = $state<number | null>(null);
	let noteDragOver = $state<number | null>(null);
	let noteDragHalf = $state<'top' | 'bottom'>('bottom');
	const customOrderViews = new Set(['all', 'notebook', 'tag']);
	let canCustomReorder = $derived($sortMode === 'custom' && customOrderViews.has($viewMode));

	// Relative-date grouping (All Notes + date sorts only). Pinned notes form their own leading group.
	let groupingActive = $derived($groupNotesByDate && $viewMode === 'all' && ($sortMode === 'created' || $sortMode === 'modified'));
	let noteGroups = $derived.by(() => {
		if (!groupingActive) return [] as { label: string; notes: NoteEntry[] }[];
		const pinned: NoteEntry[] = [];
		const rest: NoteEntry[] = [];
		for (const n of $sortedNotes) (n.meta.pinned ? pinned : rest).push(n);
		const groups: { label: string; notes: NoteEntry[] }[] = [];
		if (pinned.length) groups.push({ label: 'Pinned', notes: pinned });
		let cur: { label: string; notes: NoteEntry[] } | null = null;
		for (const n of rest) {
			const label = dateBucketLabel($sortMode === 'created' ? n.meta.created : n.meta.modified);
			if (!cur || cur.label !== label) { cur = { label, notes: [] }; groups.push(cur); }
			cur.notes.push(n);
		}
		return groups;
	});

	// Virtual scroll
	let listContainer = $state<HTMLDivElement>(null!);
	let scrollTop = $state(0);
	let containerHeight = $state(600);
	let itemHeight = $derived(compact ? 33 : 62);
	let virtualWindow = $derived(noteListWindow({
		viewMode: $viewMode,
		itemCount: $sortedNotes.length,
		itemHeight,
		scrollTop,
		containerHeight
	}));
	let startIndex = $derived(virtualWindow.startIndex);
	let endIndex = $derived(virtualWindow.endIndex);
	let visibleNotes = $derived($sortedNotes.slice(startIndex, endIndex));
	let topPad = $derived(virtualWindow.topPad);
	let bottomPad = $derived(virtualWindow.bottomPad);

	function onListScroll(e: Event) {
		const el = e.currentTarget as HTMLDivElement;
		scrollTop = el.scrollTop;
	}

	function clearSelection() {
		selectedPaths = new Set();
		lastClickedPath = null;
		batchMovePicker = false;
		multiSelectMode = false;
	}

	// Clear selection and reset scroll when view/notebook changes
	$effect(() => {
		const _ = [$viewMode, $activeNotebook, $activeTag];
		clearSelection();
		scrollTop = 0;
		if (listContainer) listContainer.scrollTop = 0;
	});

	// Notes can also be removed from this list by a drop handled in the sidebar.
	$effect(() => {
		if (selectedPaths.size === 0) return;
		const availablePaths = new Set($notes.map((note) => note.path));
		const remaining = new Set([...selectedPaths].filter((path) => availablePaths.has(path)));
		if (remaining.size === selectedPaths.size) return;
		if (remaining.size === 0) {
			clearSelection();
		} else {
			selectedPaths = remaining;
		}
	});

	// Invalidate quickaccess cache when starred notes change (e.g. from Editor star toggle)
	$effect(() => {
		$quickAccessPaths;
		noteCache.delete('quickaccess');
		if ($viewMode === 'quickaccess') {
			refresh();
		}
	});

	// Track container height via ResizeObserver
	$effect(() => {
		if (!listContainer) return;
		const ro = new ResizeObserver((entries) => {
			containerHeight = entries[0].contentRect.height;
		});
		ro.observe(listContainer);
		return () => ro.disconnect();
	});

	interface FlatNotebook { name: string; path: string; depth: number; }

	function flattenNotebooks(nbs: import('$lib/types').NotebookEntry[], depth = 0): FlatNotebook[] {
		let result: FlatNotebook[] = [];
		for (const nb of nbs) {
			result.push({ name: nb.name, path: nb.path, depth });
			if (nb.children.length > 0) {
				result = result.concat(flattenNotebooks(nb.children, depth + 1));
			}
		}
		return result;
	}

	let flatNotebookList = $derived.by(() => {
		if (!movePickerNote && !batchMovePicker) return [];
		const all = flattenNotebooks($notebooks);
		if (movePickerNote) {
			const noteDir = movePickerNote.path.substring(0, movePickerNote.path.lastIndexOf('/'));
			return all.filter(nb => nb.path !== noteDir);
		}
		return all;
	});

	let viewTitle = $derived.by(() => {
		if ($viewMode === 'all') return 'All Notes';
		if ($viewMode === 'notebook') return $activeNotebook?.name ?? 'Notebook';
		if ($viewMode === 'tag') return `#${$activeTag}`;
		if ($viewMode === 'quickaccess') return 'Quick Access';
		if ($viewMode === 'unfiled') return 'Unfiled';
		if ($viewMode === 'tasks') return 'Tasks';
		if ($viewMode === 'trash') return 'Trash';
		return 'Notes';
	});

	// Note list cache: avoids re-scanning when switching views
	let noteCache = new Map<string, NoteEntry[]>();

	function cacheKey(): string {
		if ($viewMode === 'trash') return 'trash';
		if ($viewMode === 'unfiled') return 'unfiled';
		if ($viewMode === 'quickaccess') return 'quickaccess';
		if ($viewMode === 'tag' && $activeTag) return `tag:${$activeTag}`;
		if ($viewMode === 'notebook' && $activeNotebook) return `nb:${$activeNotebook.path}`;
		return 'all';
	}

	export async function refresh(invalidate = false) {
		if (invalidate) {
			noteCache = new Map();
		}
		const cache = noteCache;
		if ($viewMode === 'tasks') { $notes = []; return; } // Tasks view fetches its own data

		const key = cacheKey();
		// Never serve the trash view from cache: emptying / restoring / deleting changes it,
		// and a stale cache left it showing cleared items until an app restart. Always re-read.
		const cached = $viewMode === 'trash' ? undefined : cache.get(key);
		if (cached) {
			$notes = cached;
			return;
		}

		try {
			let listed: NoteEntry[];
			if ($viewMode === 'trash') {
				const trash = await getTrash();
				listed = trash.notes;
				trashNotebooks = trash.notebooks;
			} else if ($viewMode === 'unfiled') {
				// Notes with no category, waiting to be filed.
				listed = await listUnfiledNotes();
			} else if ($viewMode === 'quickaccess') {
				listed = await getQuickAccess();
			} else if ($viewMode === 'tag' && $activeTag) {
				// Reuse cached "all" notes if available, otherwise fetch and cache them
				let all = cache.get('all');
				if (!all) {
					all = await getNotes(null);
					cache.set('all', all);
				}
				listed = all.filter((n) => n.meta.tags.includes($activeTag!));
			} else {
				const nbPath = $viewMode === 'notebook' ? $activeNotebook?.path ?? null : null;
				listed = await getNotes(nbPath);
			}
			// An invalidating refresh began since, so these rows may be old.
			if (cache !== noteCache) return;
			$notes = listed;
			if (key === 'unfiled') $unfiledNotes = listed;
			cache.set(key, $notes);
		} catch (e) {
			console.error('Failed to refresh notes:', e);
		}
	}

	async function selectNote(note: NoteEntry): Promise<boolean> {
		if ($activeNotePath === note.path) {
			if (isCompact) $compactView = 'editor';
			return true;
		}
		try {
			const holding = rowPolicy.holdingPreview;
			return await onOpenNote(note.path, undefined, holding);
		} catch (e) {
			console.error('Failed to open note:', e);
			return false;
		}
	}

	async function openTask(task: TaskItem) {
		try {
			await onOpenNote(task.note_path, task);
		} catch (e) {
			console.error('Failed to open task note:', e);
		}
	}

	export function handleCreateNote() {
		if ($viewMode === 'quickaccess' || $viewMode === 'trash') return;
		// Unfiled is a queue to empty, not a place to add to.
		if ($viewMode === 'unfiled') return;
		onRequestCreateNote();
	}

	export async function createNoteAfterConfirmation(nbRelative: string) {
		try {
			if (!(await onBeforeNoteSwitch())) throw new Error('Could not save the current note.');
			const entry = await createNote(nbRelative, 'Untitled');
			noteCreatedInApp(entry.meta.id);
			if ($sortMode === 'custom') appendManualNoteOrder(entry.path);
			noteCache.clear();
			$notes = [entry, ...$notes];
			if (!(await onOpenNote(entry.path))) throw new Error('Could not open the new note.');
			onNoteCreated();
		} catch (e) {
			console.error('Failed to create note:', e);
			showToast('Could not create the note.');
			throw e;
		}
	}

	async function handleDuplicate(note: NoteEntry) {
		contextMenu = null;
		try {
			if ($activeNotePath === note.path && $editorDirty) {
				const saved = await onBeforeNoteDuplicate();
				if (!saved) {
					console.error('Failed to save note before duplicating');
					return;
				}
			}

			const entry = await duplicateNote(note.path);
			if ($sortMode === 'custom') appendManualNoteOrder(entry.path);
			noteCache.clear();
			if ($viewMode !== 'quickaccess') $notes = [entry, ...$notes];
			await selectNote(entry);
		} catch (e) {
			console.error('Failed to duplicate note:', e);
			onNoteActionFailed();
		}
	}

	function handleListDoubleClick(e: MouseEvent) {
		const target = e.target as HTMLElement | null;
		if (target?.closest('button, input, .note-item, .context-menu, .sort-menu, .batch-move-picker, .cal')) return;
		e.stopPropagation();
		if ($viewMode === 'tasks' || $viewMode === 'trash' || $viewMode === 'quickaccess') return;
		handleCreateNote();
	}

	async function handleRename(note: NoteEntry) {
		if (!editValue.trim() || editValue.trim() === note.meta.title) {
			editingNote = null;
			return;
		}
		try {
			const newTitle = editValue.trim();
			const wasActive = $activeNotePath === note.path;
			const newPath = wasActive
				? await onRelocateActiveDocument(note.path, 'Renaming the note', () => renameNote(note.path, newTitle))
				: (await renameNote(note.path, newTitle)).path;
			if (!newPath) return;
			renameManualNoteOrderPath(note.path, newPath);
			noteCache.clear();
			editingNote = null;
			// Update local store immediately (avoid full vault re-scan)
			$notes = $notes.map(n =>
				n.path === note.path
					? { ...n, path: newPath, relative_path: withRenamedFile(n.relative_path, newPath), meta: { ...n.meta, title: newTitle } }
					: n
			);
		} catch (e) {
			console.error('Failed to rename:', e);
			showToast(`Renaming the note failed: ${e}`);
		}
	}

	async function handleDelete(note: NoteEntry) {
		contextMenu = null;
		try {
			await deleteNote(note.path);
			removeManualNoteOrderPath(note.path);
			noteCache.clear();
			// Remove from local store immediately (avoid full vault re-scan)
			$notes = $notes.filter(n => n.path !== note.path);
			if ($activeNotePath === note.path) {
				$activeNote = null;
				$activeNotePath = null;
			}
		} catch (e) {
			console.error('Failed to delete:', e);
			onNoteActionFailed();
		}
	}


	async function handleRestore(note: NoteEntry) {
		contextMenu = null;
		try {
			await restoreNote(note.path);
			noteCache.clear();
			await refresh();
		} catch (e) {
			console.error('Failed to restore:', e);
		}
	}

	async function handlePermanentDelete(note: NoteEntry) {
		contextMenu = null;
		try {
			await permanentDelete(note.path);
			removeManualNoteOrderPath(note.path);
			noteCache.clear();
			$notes = $notes.filter(n => n.path !== note.path);
			if ($activeNotePath === note.path) {
				$activeNote = null;
				$activeNotePath = null;
			}
		} catch (e) {
			console.error('Failed to delete permanently:', e);
		}
	}

	async function handleRestoreNotebook(nb: TrashNotebookEntry) {
		trashBusy = nb.path;
		try {
			await restoreNotebook(nb.path);
			noteCache.clear();
			await refresh();
		} catch (e) {
			console.error('Failed to restore notebook:', e);
			showToast(`Restoring the notebook failed: ${e}`);
		} finally {
			trashBusy = null;
		}
	}

	async function handleDeleteNotebook(nb: TrashNotebookEntry) {
		trashBusy = nb.path;
		try {
			await permanentDelete(nb.path);
			noteCache.clear();
			trashNotebooks = trashNotebooks.filter(n => n.path !== nb.path);
		} catch (e) {
			console.error('Failed to delete notebook permanently:', e);
		} finally {
			trashBusy = null;
		}
	}

	async function handleTogglePin(note: NoteEntry) {
		contextMenu = null;
		try {
			const pinned = !($activeNotePath === note.path && $activeNote
				? $activeNote.meta.pinned
				: note.meta.pinned);
			if ($activeNotePath === note.path) {
				if (!(await onUpdateActiveMetadata(note.path, { pinned }, 'Updating note metadata'))) return;
			} else {
				const content = await readNote(note.path);
				content.meta.pinned = pinned;
				content.revision = (await saveNote(note.path, content.meta, content.content, content.revision)).revision;
			}
			// Update local store immediately
			$notes = $notes.map(n =>
				n.path === note.path ? { ...n, meta: { ...n.meta, pinned } } : n
			);
		} catch (e) {
			console.error('Failed to toggle pin:', e);
			onNoteActionFailed();
		}
	}

	async function openTagEdit(note: NoteEntry) {
		let current = note.meta.tags;
		if (note.unread) {
			// Saving tags replaces the whole list, and the list does not know these yet.
			try {
				current = $activeNotePath === note.path && $activeNote
					? $activeNote.meta.tags
					: (await readNote(note.path)).meta.tags;
			} catch (e) {
				console.error('Failed to read note tags:', e);
				if ($catchUp) onNoteActionFailed();
				else showToast('Could not read the note.');
				return;
			}
			if (contextMenu?.note.path !== note.path) return;
		}
		tagEditNote = note;
		tagEditTags = [...current];
		refreshTags();
	}

	async function addTagToNote(tag: string) {
		if (!tagEditNote || !tag.trim()) return;
		const cleaned = tag.trim().toLowerCase();
		if (tagEditTags.includes(cleaned)) return;
		tagEditTags = [...tagEditTags, cleaned];
		await saveTagsForNote(tagEditNote, tagEditTags);
	}

	async function removeTagFromNote(tag: string) {
		if (!tagEditNote) return;
		tagEditTags = tagEditTags.filter(t => t !== tag);
		await saveTagsForNote(tagEditNote, tagEditTags);
	}

	async function saveTagsForNote(note: NoteEntry, newTags: string[]) {
		try {
			if ($activeNotePath === note.path) {
				if (!(await onUpdateActiveMetadata(note.path, { tags: newTags }, 'Updating note tags'))) return;
			} else {
				const content = await readNote(note.path);
				content.meta.tags = newTags;
				content.revision = (await saveNote(note.path, content.meta, content.content, content.revision)).revision;
			}
			$notes = $notes.map(n =>
				n.path === note.path ? { ...n, meta: { ...n.meta, tags: newTags } } : n
			);
			await refreshTags();
		} catch (e) {
			console.error('Failed to save tags:', e);
			onNoteActionFailed();
		}
	}

	function openBatchTagEdit() {
		batchTagEdit = true;
		refreshTags();
		// Show tags common to ALL selected notes
		const selectedNotes = $notes.filter(n => selectedPaths.has(n.path));
		if (selectedNotes.length === 0) { tagEditTags = []; return; }
		tagEditTags = selectedNotes[0].meta.tags.filter(t =>
			selectedNotes.every(n => n.meta.tags.includes(t))
		);
	}

	async function addTagToBatch(tag: string) {
		if (!tag.trim()) return;
		const cleaned = tag.trim().toLowerCase();
		if (!tagEditTags.includes(cleaned)) tagEditTags = [...tagEditTags, cleaned];
		try {
			for (const path of selectedPaths) {
				if ($activeNotePath === path && $activeNote) {
					if ($activeNote.meta.tags.includes(cleaned)) continue;
					const tags = [...$activeNote.meta.tags, cleaned];
					if (!(await onUpdateActiveMetadata(path, { tags }, 'Updating note tags'))) continue;
					$notes = $notes.map(n =>
						n.path === path ? { ...n, meta: { ...n.meta, tags } } : n
					);
					continue;
				}
				const content = await readNote(path);
				if (!content.meta.tags.includes(cleaned)) {
					content.meta.tags = [...content.meta.tags, cleaned];
					content.revision = (await saveNote(path, content.meta, content.content, content.revision)).revision;
					$notes = $notes.map(n =>
						n.path === path ? { ...n, meta: { ...n.meta, tags: content.meta.tags } } : n
					);
				}
			}
			await refreshTags();
		} catch (e) {
			console.error('Failed to add tag to batch:', e);
			onNoteActionFailed();
		}
	}

	async function removeTagFromBatch(tag: string) {
		tagEditTags = tagEditTags.filter(t => t !== tag);
		try {
			for (const path of selectedPaths) {
				if ($activeNotePath === path && $activeNote) {
					if (!$activeNote.meta.tags.includes(tag)) continue;
					const tags = $activeNote.meta.tags.filter((value) => value !== tag);
					if (!(await onUpdateActiveMetadata(path, { tags }, 'Updating note tags'))) continue;
					$notes = $notes.map(n =>
						n.path === path ? { ...n, meta: { ...n.meta, tags } } : n
					);
					continue;
				}
				const content = await readNote(path);
				if (content.meta.tags.includes(tag)) {
					content.meta.tags = content.meta.tags.filter((value: string) => value !== tag);
					content.revision = (await saveNote(path, content.meta, content.content, content.revision)).revision;
					$notes = $notes.map(n =>
						n.path === path ? { ...n, meta: { ...n.meta, tags: content.meta.tags } } : n
					);
				}
			}
			await refreshTags();
		} catch (e) {
			console.error('Failed to remove tag from batch:', e);
			onNoteActionFailed();
		}
	}

	async function handleAddQuickAccess(note: NoteEntry) {
		contextMenu = null;
		try {
			await addQuickAccess(note.relative_path);
			const qaNotes = await getQuickAccess();
			$quickAccessPaths = qaNotes.map(n => n.relative_path);
		} catch (e) {
			console.error('Failed to add to quick access:', e);
			onNoteActionFailed();
		}
	}

	async function handleRemoveQuickAccess(note: NoteEntry) {
		contextMenu = null;
		try {
			await removeQuickAccess(note.relative_path);
			const qaNotes = await getQuickAccess();
			$quickAccessPaths = qaNotes.map(n => n.relative_path);
			if ($viewMode === 'quickaccess') await refresh(true);
		} catch (e) {
			console.error('Failed to remove from quick access:', e);
		}
	}

	async function handleQaDrop(targetIndex: number) {
		if (qaDragFrom === null) { qaDragFrom = null; qaDragOver = null; return; }
		// Compute the actual insert position based on which half we're hovering
		let insertAt = qaDragHalf === 'bottom' ? targetIndex + 1 : targetIndex;
		if (qaDragFrom === insertAt || qaDragFrom + 1 === insertAt) {
			qaDragFrom = null; qaDragOver = null; return;
		}
		const arr = [...$sortedNotes];
		const [moved] = arr.splice(qaDragFrom, 1);
		if (insertAt > qaDragFrom) insertAt--;
		arr.splice(insertAt, 0, moved);
		$notes = arr;
		qaDragFrom = null;
		qaDragOver = null;
		try {
			await reorderQuickAccess(arr.map(n => n.relative_path));
		} catch (e) {
			console.error('Failed to reorder quick access:', e);
		}
	}

	function persistManualNoteOrder(orderedNotes: NoteEntry[]) {
		// Merge into (not replace) the order map so reordering notes in one view does
		// not wipe the saved custom order of other notebooks / tags / the all-notes view.
		const updates = Object.fromEntries(orderedNotes.map((note, index) => [note.path, index]));
		$noteOrder = { ...$noteOrder, ...updates };
	}

	function appendManualNoteOrder(path: string) {
		const nextIndex = Math.max(-1, ...Object.values($noteOrder)) + 1;
		$noteOrder = { ...$noteOrder, [path]: nextIndex };
	}

	function renameManualNoteOrderPath(oldPath: string, newPath: string) {
		if (!Object.hasOwn($noteOrder, oldPath)) return;
		const { [oldPath]: index, ...rest } = $noteOrder;
		$noteOrder = { ...rest, [newPath]: index };
	}

	function removeManualNoteOrderPath(path: string) {
		if (!Object.hasOwn($noteOrder, path)) return;
		const { [path]: _, ...rest } = $noteOrder;
		$noteOrder = rest;
	}

	function resetNoteDrag() {
		noteDragFrom = null;
		noteDragOver = null;
	}

	function handleCustomNoteDrop(targetIndex: number) {
		if (noteDragFrom === null || !canCustomReorder) {
			resetNoteDrag();
			return;
		}
		let insertAt = noteDragHalf === 'bottom' ? targetIndex + 1 : targetIndex;
		if (noteDragFrom === insertAt || noteDragFrom + 1 === insertAt) {
			resetNoteDrag();
			return;
		}
		const arr = [...$sortedNotes];
		const [moved] = arr.splice(noteDragFrom, 1);
		if (insertAt > noteDragFrom) insertAt--;
		arr.splice(insertAt, 0, moved);
		$notes = arr;
		persistManualNoteOrder(arr);
		resetNoteDrag();
	}

	async function handleMoveNote(note: NoteEntry, destPath: string) {
		contextMenu = null;
		movePickerNote = null;
		try {
			const wasActive = $activeNotePath === note.path;
			const newPath = wasActive
				? await onRelocateActiveDocument(note.path, 'Moving the note', () => moveNote(note.path, destPath))
				: (await moveNote(note.path, destPath)).path;
			if (!newPath) return;
			renameManualNoteOrderPath(note.path, newPath);
			noteCache.clear();
			$notes = $notes.filter(n => n.path !== note.path);
			onNoteMoved();
		} catch (e) {
			console.error('Failed to move note:', e);
			showToast(`Moving the note failed: ${e}`);
		}
	}

	function clampMenu(x: number, y: number, menuWidth = 220, menuHeight = 400): { x: number; y: number } {
		if (x + menuWidth > window.innerWidth) x = window.innerWidth - menuWidth - 8;
		if (y + menuHeight > window.innerHeight) y = window.innerHeight - menuHeight - 8;
		if (x < 4) x = 4;
		if (y < 4) y = 4;
		return { x, y };
	}

	function onContextMenu(e: MouseEvent, note: NoteEntry) {
		e.preventDefault();
		const { x, y } = clampMenu(e.clientX, e.clientY);
		contextMenu = { x, y, note };
	}

	async function startRename(note: NoteEntry) {
		if (!rowPolicy.rename) return;
		contextMenu = null;
		if (note.unread) {
			// Its title is only a guess from the file name, which leaving the box could save.
			showToast('Your new notes are still being read. Try again when that is done.');
			return;
		}
		editingNote = note.path;
		editValue = note.meta.title;
		await tick();
		renameInput?.focus();
		renameInput?.select();
	}

	function getNotebookPath(note: NoteEntry): string {
		if ($viewMode === 'notebook') return '';
		const parts = note.relative_path.replace(/\.md$/, '').split('/');
		return parts.length > 1 ? parts.slice(0, -1).join('/') : '';
	}

	function handleNoteClick(e: MouseEvent, note: NoteEntry) {
		// Compact: if long-press just fired, ignore the click
		if (isCompact && longPressTriggered) {
			longPressTriggered = false;
			e.preventDefault();
			return;
		}
		if (rowPolicy.holdingPreview) {
			clearSelection();
			selectNote(note);
			return;
		}
		// Compact: if in selection mode (or compact multi-select mode), tap toggles selection
		if (isCompact && (selectedPaths.size > 0 || multiSelectMode)) {
			const next = new Set(selectedPaths);
			if (next.has(note.path)) {
				next.delete(note.path);
			} else {
				next.add(note.path);
			}
			selectedPaths = next;
			return;
		}
		if (e.ctrlKey || e.metaKey) {
			// Toggle individual selection
			const next = new Set(selectedPaths);
			// On first Ctrl+click, also include the currently active note
			if (next.size === 0 && $activeNotePath && $activeNotePath !== note.path) {
				next.add($activeNotePath);
			}
			if (next.has(note.path)) {
				next.delete(note.path);
			} else {
				next.add(note.path);
			}
			selectedPaths = next;
			lastClickedPath = note.path;
			return;
		}
		if (e.shiftKey) {
			// Range select - use lastClickedPath or active note as anchor
			const anchor = lastClickedPath || $activeNotePath;
			if (!anchor) { selectNote(note); return; }
			const paths = $sortedNotes.map(n => n.path);
			const startIdx = paths.indexOf(anchor);
			const endIdx = paths.indexOf(note.path);
			if (startIdx >= 0 && endIdx >= 0) {
				const from = Math.min(startIdx, endIdx);
				const to = Math.max(startIdx, endIdx);
				const next = new Set(selectedPaths);
				for (let i = from; i <= to; i++) {
					next.add(paths[i]);
				}
				selectedPaths = next;
			}
			return;
		}
		clearSelection();
		selectNote(note);
	}

	// Batch operations
	async function handleBatchDelete() {
		const toDelete = new Set(selectedPaths);
		noteCache.clear();
		for (const path of toDelete) removeManualNoteOrderPath(path);
		$notes = $notes.filter(n => !toDelete.has(n.path));
		if ($activeNotePath && toDelete.has($activeNotePath)) {
			$activeNote = null;
			$activeNotePath = null;
		}
		clearSelection();
		let failed = false;
		await Promise.all([...toDelete].map(p => deleteNote(p).catch(e => {
			failed = true;
			console.error('Failed to delete:', p, e);
		})));
		if (failed) onNoteActionFailed();
		onNoteMoved();
	}

	async function handleBatchMove(destPath: string) {
		const toMove = new Set(selectedPaths);
		const moved = new Set<string>();
		let failure: unknown = null;
		const activePath = $activeNotePath && toMove.has($activeNotePath) ? $activeNotePath : null;
		if (activePath) {
			const newPath = await onRelocateActiveDocument(
				activePath,
				'Moving the selected notes',
				() => moveNote(activePath, destPath),
			);
			if (!newPath) return;
			moved.add(activePath);
		}
		for (const path of toMove) {
			if (path === activePath) continue;
			try {
				await moveNote(path, destPath);
				moved.add(path);
			} catch (e) {
				console.error('Failed to move:', path, e);
				failure = e;
			}
		}
		if (failure) showToast(`Moving the selected notes failed: ${failure}`);
		noteCache.clear();
		$notes = $notes.filter(n => !moved.has(n.path));
		clearSelection();
		onNoteMoved();
	}

	async function handleBatchRestore() {
		const toRestore = [...selectedPaths];
		noteCache.clear();
		clearSelection();
		await Promise.all(toRestore.map(p => restoreNote(p).catch(e => console.error('Failed to restore:', p, e))));
		await refresh();
		onNoteMoved();
	}

	async function handleBatchPermanentDelete() {
		const toDelete = new Set(selectedPaths);
		noteCache.clear();
		for (const path of toDelete) removeManualNoteOrderPath(path);
		$notes = $notes.filter(n => !toDelete.has(n.path));
		if ($activeNotePath && toDelete.has($activeNotePath)) {
			$activeNote = null;
			$activeNotePath = null;
		}
		clearSelection();
		await Promise.all([...toDelete].map(p => permanentDelete(p).catch(e => console.error('Failed to delete:', p, e))));
	}

	function handleWindowClick(event: MouseEvent) {
		const target = event.target as Element | null;
		if (target?.closest('.context-menu, .sort-menu')) return;
		if (contextMenu) { contextMenu = null; movePickerNote = null; tagEditNote = null; batchTagEdit = false; }
		if (sortMenu) sortMenu = null;
	}

	function closeBatchMoveOverlay(event: MouseEvent) {
		if (event.target === event.currentTarget) batchMovePicker = false;
	}

	function closeBatchTagOverlay(event: MouseEvent) {
		if (event.target === event.currentTarget) batchTagEdit = false;
	}

	function openSortMenu(e: MouseEvent) {
		e.stopPropagation();
		const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
		const menuWidth = isCompact ? 220 : 180;
		let x = rect.left;
		if (x + menuWidth > window.innerWidth) x = window.innerWidth - menuWidth - 8;
		if (x < 4) x = 4;
		sortMenu = { x, y: rect.bottom + 4 };
	}

	function setSortMode(mode: SortMode) {
		if (mode === 'custom' && Object.keys($noteOrder).length === 0) {
			persistManualNoteOrder($sortedNotes);
		}
		$sortMode = mode;
		sortMenu = null;
	}
</script>

<svelte:window onclick={handleWindowClick} onkeydown={(e) => {
	if (e.key === 'Escape' && selectedPaths.size > 0) {
		clearSelection();
	}
	if ((e.ctrlKey || e.metaKey) && e.key === 'a' && $sortedNotes.length > 0) {
		// Only select all if focus is not in an input/editor
		const tag = (e.target as HTMLElement)?.tagName;
		if (tag !== 'INPUT' && tag !== 'TEXTAREA' && !(e.target as HTMLElement)?.closest('.ProseMirror')) {
			e.preventDefault();
			selectedPaths = new Set($sortedNotes.map(n => n.path));
		}
	}
}} />

<div class="note-list" class:compact={isCompact}>
	<div class="list-header">
		<span class="list-title">{viewTitle}</span>
		<div class="list-actions">
			{#if !isCompact}
				<button class="icon-btn" onclick={() => ($notelistCollapsed = true)} title={`Hide notes list (Ctrl+Shift+\\)`} aria-label="Hide notes list">
					<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<line x1="4" y1="6" x2="16" y2="6" />
						<line x1="4" y1="12" x2="16" y2="12" />
						<line x1="4" y1="18" x2="16" y2="18" />
						<polyline points="19 8 21 12 19 16" />
					</svg>
				</button>
			{/if}
			{#if $viewMode !== 'tasks'}
			{#if isCompact}
				<button class="icon-btn" class:active-toggle={multiSelectMode} onclick={() => { multiSelectMode = !multiSelectMode; if (!multiSelectMode) clearSelection(); }} title="Multi-select">
					<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<rect x="3" y="3" width="7" height="7" rx="1" /><rect x="3" y="14" width="7" height="7" rx="1" />{#if multiSelectMode}<polyline points="6 6.5 7 7.5 9 5.5" stroke-width="2" /><polyline points="6 17.5 7 18.5 9 16.5" stroke-width="2" />{/if}<line x1="14" y1="6.5" x2="21" y2="6.5" /><line x1="14" y1="17.5" x2="21" y2="17.5" />
					</svg>
				</button>
			{/if}
			<button class="icon-btn" onclick={openSortMenu} title="Sort: {$sortMode}">
				<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<line x1="4" y1="6" x2="11" y2="6" /><line x1="4" y1="12" x2="15" y2="12" /><line x1="4" y1="18" x2="20" y2="18" />
				</svg>
			</button>
			{#if $viewMode === 'all' && ($sortMode === 'created' || $sortMode === 'modified')}
				<button class="icon-btn" class:active-toggle={$groupNotesByDate} onclick={() => { $groupNotesByDate = !$groupNotesByDate; }} title="Group by date">
					<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<line x1="8" y1="6" x2="21" y2="6" /><line x1="8" y1="12" x2="21" y2="12" /><line x1="8" y1="18" x2="21" y2="18" /><line x1="3" y1="6" x2="3.01" y2="6" /><line x1="3" y1="12" x2="3.01" y2="12" /><line x1="3" y1="18" x2="3.01" y2="18" />
					</svg>
				</button>
			{/if}
			{#if $viewMode !== 'trash' && $viewMode !== 'quickaccess'}
				<button class={isCompact ? 'compact-create-btn' : 'icon-btn'} onclick={handleCreateNote} title={`New note (Ctrl+N)`}>
					<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width={isCompact ? '3' : '2'} stroke-linecap="round" stroke-linejoin="round">
						<line x1="12" y1="5" x2="12" y2="19" /><line x1="5" y1="12" x2="19" y2="12" />
					</svg>
				</button>
			{/if}
			{/if}
		</div>
	</div>

	{#if selectedPaths.size > 0}
		<div class="selection-bar">
			<span class="selection-count">{selectedPaths.size} selected</span>
			<div class="selection-actions">
				{#if $viewMode === 'trash'}
					<button class="selection-action" onclick={handleBatchRestore} title="Restore selected">
						<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>
						Restore
					</button>
					<button class="selection-action danger" onclick={handleBatchPermanentDelete} title="Delete permanently">
						<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6l-2 14a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2L5 6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg>
						Delete
					</button>
				{:else}
					<button class="selection-action" onclick={() => { batchMovePicker = true; }}>Move</button>
					<button class="selection-action" onclick={() => openBatchTagEdit()}>Tag</button>
					<button class="selection-action danger" onclick={handleBatchDelete}>Delete</button>
				{/if}
				<button class="selection-close" onclick={clearSelection} title="Clear selection">
					<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
				</button>
			</div>
		</div>
	{/if}

	{#if batchMovePicker}
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div class="batch-move-overlay" onclick={closeBatchMoveOverlay} onkeydown={(e) => { if (e.key === 'Escape') batchMovePicker = false; }}>
			<div class="batch-move-picker" role="dialog" aria-modal="true" aria-labelledby="batch-move-title" tabindex="-1">
				<div class="batch-move-header">
					<span id="batch-move-title">Move {selectedPaths.size} notes to...</span>
					<button class="selection-close" onclick={() => batchMovePicker = false} aria-label="Close move picker">
						<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
					</button>
				</div>
				{#if flatNotebookList.length === 0}
					<div class="context-empty">No notebooks available</div>
				{:else}
					<div class="move-picker-list">
						{#each flatNotebookList as nb}
							<button style="padding-left: {12 + nb.depth * 16}px" onclick={() => handleBatchMove(nb.path)}>
								<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
									<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
								</svg>
								{nb.name}
							</button>
						{/each}
					</div>
				{/if}
			</div>
		</div>
	{/if}

	{#if batchTagEdit && !contextMenu}
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div class="batch-move-overlay" onclick={closeBatchTagOverlay} onkeydown={(e) => { if (e.key === 'Escape') batchTagEdit = false; }}>
			<div class="batch-move-picker" role="dialog" aria-modal="true" aria-labelledby="batch-tags-title" tabindex="-1">
				<div class="batch-move-header">
					<span id="batch-tags-title">Tags for {selectedPaths.size} notes</span>
					<button class="selection-close" onclick={() => batchTagEdit = false} aria-label="Close tag editor">
						<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
					</button>
				</div>
				<div class="tag-edit-section">
					<div class="tag-edit-input-row">
						<TagSuggestInput
							existing={tagEditTags}
							placeholder="Add tag to all..."
							onsubmit={(t) => addTagToBatch(t)}
							oncancel={() => batchTagEdit = false}
						/>
					</div>
					{#if tagEditTags.length > 0}
						<div class="tag-edit-list">
							{#each tagEditTags as tag}
								<div class="tag-edit-item">
									<span class="tag-edit-name">#{tag}</span>
									<button class="tag-edit-remove" onclick={() => removeTagFromBatch(tag)} title="Remove from all">
										<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
									</button>
								</div>
							{/each}
						</div>
					{:else}
						<div class="context-empty">No common tags</div>
					{/if}
				</div>
			</div>
		</div>
	{/if}

	{#if $catchUp && $viewMode !== 'trash'}
		<div class="catch-up-notice">
			<span role="status">Reading your new notes. Tags, pins and previews appear when done.</span>
			<span aria-hidden="true">{catchUpCount($catchUp)}</span>
		</div>
	{/if}

	<!-- svelte-ignore a11y_no_static_element_interactions a11y_no_noninteractive_element_interactions -->
	<div class="list-content" class:tasks-mode={$viewMode === 'tasks'} bind:this={listContainer} onscroll={onListScroll} ondblclick={handleListDoubleClick}>
		{#if $viewMode === 'tasks'}
			<TasksView onOpenTask={openTask} onToggleTask={onToggleTask} onSetTaskPriority={onSetTaskPriority} onSetTaskDue={onSetTaskDue} />
		{/if}

		{#if $sortedNotes.length === 0 && $viewMode !== 'tasks' && (!($viewMode === 'trash') || trashNotebooks.length === 0)}
			<div class="empty-state">
				{#if $viewMode === 'trash'}
					<p>Trash is empty</p>
				{:else if $viewMode === 'quickaccess'}
					<p>No starred notes</p>
				{:else if $viewMode === 'unfiled'}
					<p>Nothing waiting to be filed</p>
				{:else}
					<p>No notes yet</p>
					<button class="btn-link" onclick={handleCreateNote}>Create your first note</button>
				{/if}
			</div>
		{/if}

		{#if $viewMode === 'trash' && trashNotebooks.length > 0}
			{#each trashNotebooks as nb (nb.path)}
				<div class="note-item trash-notebook" class:busy={trashBusy === nb.path}>
					<div class="note-title">
						<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="flex-shrink:0;opacity:0.6">
							<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
						</svg>
						{nb.name}
					</div>
					{#if trashBusy === nb.path}
						<div class="note-preview trash-busy">
							<svg class="spinner" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M12 2a10 10 0 0 1 10 10"/></svg>
							Working...
						</div>
					{:else}
						<div class="note-preview">{nb.note_count} {nb.note_count === 1 ? 'note' : 'notes'}</div>
						<div class="trash-notebook-actions">
							<button class="trash-nb-btn restore" onclick={() => handleRestoreNotebook(nb)} title="Restore notebook">
								<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="1 4 1 10 7 10"/><path d="M3.51 15a9 9 0 105.64-11.36L1 10"/></svg>
								Restore
							</button>
							<button class="trash-nb-btn delete" onclick={() => handleDeleteNotebook(nb)} title="Delete permanently">
								<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6l-1 14H6L5 6"/><path d="M10 11v6"/><path d="M14 11v6"/><path d="M9 6V4h6v2"/></svg>
								Delete
							</button>
						</div>
					{/if}
				</div>
			{/each}
		{/if}

		{#snippet noteRow(note: NoteEntry, noteIndex: number)}
			{#if editingNote === note.path}
				<div class="note-item active">
					<input
						type="text"
						class="rename-input"
						bind:this={renameInput}
						bind:value={editValue}
						onkeydown={(e) => {
							if (e.key === 'Enter') handleRename(note);
							if (e.key === 'Escape') editingNote = null;
						}}
						onblur={() => handleRename(note)}
					/>
				</div>
			{:else}
				<button
					class="note-item"
					class:active={$activeNotePath === note.path}
					class:selected={selectedPaths.has(note.path)}
					class:pinned={note.meta.pinned}
					class:compact={compact}
					class:qa-drag-above={$viewMode === 'quickaccess' && qaDragOver === noteIndex && qaDragFrom !== null && qaDragHalf === 'top'}
					class:qa-drag-below={$viewMode === 'quickaccess' && qaDragOver === noteIndex && qaDragFrom !== null && qaDragHalf === 'bottom'}
					class:note-drag-above={canCustomReorder && noteDragOver === noteIndex && noteDragFrom !== null && noteDragHalf === 'top'}
					class:note-drag-below={canCustomReorder && noteDragOver === noteIndex && noteDragFrom !== null && noteDragHalf === 'bottom'}
					onclick={(e) => handleNoteClick(e, note)}
					onkeydown={(e) => {
						if (e.key === 'F2' && rowPolicy.rename) {
							e.preventDefault();
							startRename(note);
						}
					}}
					ontouchstart={(e) => { if (isCompact && rowPolicy.contextMenu) handleTouchStart(e, note); }}
					ontouchmove={(e) => { if (isCompact) handleTouchMove(e); }}
					ontouchend={() => { if (isCompact) handleTouchEnd(); }}
					ontouchcancel={() => { if (isCompact) handleTouchEnd(); }}
					oncontextmenu={(e) => {
						e.preventDefault();
						if (!rowPolicy.contextMenu) return;
						const pos = clampMenu(e.clientX, e.clientY);
						// If multi-selected and right-clicking a selected note, show batch menu
						if (selectedPaths.size > 1 && selectedPaths.has(note.path)) {
							contextMenu = { x: pos.x, y: pos.y, note };
							return;
						}
						// Otherwise clear selection and show single menu
						if (selectedPaths.size > 0 && !selectedPaths.has(note.path)) {
							clearSelection();
						}
						contextMenu = { x: pos.x, y: pos.y, note };
					}}
					draggable={rowPolicy.drag}
					ondragstart={(e) => {
						if ($viewMode === 'quickaccess') {
							qaDragFrom = noteIndex;
							e.dataTransfer!.setData('text/plain', note.path);
							e.dataTransfer!.effectAllowed = 'move';
							return;
						}
						if (canCustomReorder) {
							noteDragFrom = noteIndex;
							e.dataTransfer!.setData('text/plain', note.path);
							e.dataTransfer!.effectAllowed = 'move';
							return;
						}
						const dragPaths = selectedPaths.size > 1 && selectedPaths.has(note.path)
							? selectedPaths
							: [note.path];
						e.dataTransfer!.setData('text/plain', encodeNoteDragPaths(dragPaths));
						e.dataTransfer!.effectAllowed = 'move';
					}}
					ondragover={(e) => {
						if ($viewMode === 'quickaccess' && qaDragFrom !== null) {
							e.preventDefault();
							e.dataTransfer!.dropEffect = 'move';
							const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
							qaDragHalf = e.clientY < rect.top + rect.height / 2 ? 'top' : 'bottom';
							qaDragOver = noteIndex;
						} else if (canCustomReorder && noteDragFrom !== null) {
							e.preventDefault();
							e.dataTransfer!.dropEffect = 'move';
							const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
							noteDragHalf = e.clientY < rect.top + rect.height / 2 ? 'top' : 'bottom';
							noteDragOver = noteIndex;
						}
					}}
					ondragleave={() => {
						if (qaDragOver === noteIndex) qaDragOver = null;
						if (noteDragOver === noteIndex) noteDragOver = null;
					}}
					ondrop={(e) => {
						if ($viewMode === 'quickaccess' && qaDragFrom !== null) {
							e.preventDefault();
							handleQaDrop(noteIndex);
						} else if (canCustomReorder && noteDragFrom !== null) {
							e.preventDefault();
							handleCustomNoteDrop(noteIndex);
						}
					}}
					ondragend={() => { qaDragFrom = null; qaDragOver = null; resetNoteDrag(); }}
				>
					{#if compact}
						<div class="note-compact-row" title={getNotebookPath(note) ? `${getNotebookPath(note)}/${note.meta.title}` : note.meta.title}>
							<span class="note-title">
								{#if note.meta.pinned}
									<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="pin-icon">
										<path d="M12 17v5"/><path d="M9 2h6l-1 7h4l-2 4H8l-2-4h4L9 2z"/>
									</svg>
								{/if}
								{#if $viewMode !== 'quickaccess' && rowPolicy.quickAccess && $quickAccessPaths.includes(note.relative_path)}
									<svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="quickaccess-icon">
										<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>
									</svg>
								{/if}
								{note.meta.title}
							</span>
							{#if getNotebookPath(note)}
								<span class="note-notebook">{getNotebookPath(note)}</span>
							{/if}
							{#if showDates}<span class="note-date-compact" title={`Created ${formatDate(note.meta.created)}\nModified ${formatDate(note.meta.modified)}`}>{formatRelativeTime($sortMode === 'created' ? note.meta.created : note.meta.modified)}</span>{/if}
						</div>
					{:else}
						<div class="note-title" title={getNotebookPath(note) ? `${getNotebookPath(note)}/${note.meta.title}` : note.meta.title}>
							{#if note.meta.pinned}
								<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="pin-icon">
									<path d="M12 17v5"/><path d="M9 2h6l-1 7h4l-2 4H8l-2-4h4L9 2z"/>
								</svg>
							{/if}
							{#if $viewMode !== 'quickaccess' && rowPolicy.quickAccess && $quickAccessPaths.includes(note.relative_path)}
								<svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="quickaccess-icon">
									<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2"/>
								</svg>
							{/if}
							{note.meta.title}
						</div>
						<div class="note-preview">{note.preview}</div>
						<div class="note-meta">
							{#if getNotebookPath(note)}
								<span class="note-notebook">{getNotebookPath(note)}</span>
								{#if showDates}<span class="note-meta-sep">&middot;</span>{/if}
							{/if}
							{#if showDates}<span class="note-date" title={`Created ${formatDate(note.meta.created)}\nModified ${formatDate(note.meta.modified)}`}>{formatRelativeTime($sortMode === 'created' ? note.meta.created : note.meta.modified)}</span>{/if}
							{#if note.meta.tags.length > 0}
								<span class="note-tags">
									{#each note.meta.tags.slice(0, 3) as tag}
										<span class="mini-tag">#{tag}</span>
									{/each}
								</span>
							{/if}
						</div>
				{/if}
				{#if $viewMode === 'trash'}
					<span class="trash-row-actions">
						<span class="trash-row-btn" role="button" tabindex="0" onclick={(e) => { e.stopPropagation(); handleRestore(note); }} title="Restore" onkeydown={(e) => { if (e.key === 'Enter') { e.stopPropagation(); handleRestore(note); } }}>
							<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>
						</span>
						<span class="trash-row-btn danger" role="button" tabindex="0" onclick={(e) => { e.stopPropagation(); handlePermanentDelete(note); }} title="Delete permanently" onkeydown={(e) => { if (e.key === 'Enter') { e.stopPropagation(); handlePermanentDelete(note); } }}>
							<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6l-2 14a2 2 0 0 1-2 2H9a2 2 0 0 1-2-2L5 6"/><path d="M10 11v6"/><path d="M14 11v6"/><path d="M9 6V4h6v2"/></svg>
						</span>
					</span>
				{/if}
			</button>
			{#if rowPolicy.fileUnder}
				<!-- A note here cannot be stored anywhere until it has a category, so the
				     choice is offered inline rather than buried in a menu. -->
				<div class="file-under" role="group" aria-label="File {note.meta.title} under">
					{#each PARA_CATEGORIES as category}
						<button
							class="file-under-btn"
							disabled={filingPath === note.path}
							onclick={() => handleFileUnder(note, category)}
						>
							{category}
						</button>
					{/each}
				</div>
			{/if}
			{/if}
		{/snippet}

		{#if groupingActive}
			{#each noteGroups as group (group.label)}
				<div class="note-list-section">{group.label}</div>
				{#each group.notes as note (note.path)}
					{@render noteRow(note, -1)}
				{/each}
			{/each}
		{:else}
			<div style="height: {topPad}px"></div>
			{#each visibleNotes as note, i (note.path)}
				{@render noteRow(note, startIndex + i)}
			{/each}
			<div style="height: {bottomPad}px"></div>
		{/if}
	</div>
</div>

{#if contextMenu && rowPolicy.contextMenu}
	<!-- No click inside the menu may reach the window-level dismiss handler.
	     Several buttons here — Tags..., Move to..., removing a tag, the back arrows — replace
	     the menu's own contents. The browser runs microtasks between event listeners, so the
	     re-render lands before the click reaches the window: the clicked button is already
	     detached, `closest('.context-menu')` finds nothing, and the handler closes the menu
	     the button just opened. Stopping the click here covers every such button, present
	     and future, instead of patching them one at a time. Buttons that should close the
	     menu already do so themselves. -->
	<!-- svelte-ignore a11y_no_noninteractive_element_interactions, a11y_click_events_have_key_events -->
	<div class="context-menu" class:compact={isCompact} style="left: {contextMenu.x}px; top: {contextMenu.y}px" role="group" aria-label="Note actions" onmousedown={(e) => e.stopPropagation()} onclick={(e) => e.stopPropagation()}>
		{#if selectedPaths.size > 1 && selectedPaths.has(contextMenu.note.path)}
			<!-- Batch context menu -->
			{#if $viewMode === 'trash'}
				<button onclick={() => { contextMenu = null; handleBatchRestore(); }}>
					Restore {selectedPaths.size} notes
				</button>
				<button class="danger" onclick={() => { contextMenu = null; handleBatchPermanentDelete(); }}>
					Delete {selectedPaths.size} permanently
				</button>
			{:else if batchTagEdit}
				<button class="move-back" onclick={() => batchTagEdit = false}>
					<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<polyline points="15 18 9 12 15 6"/>
					</svg>
					Tags for {selectedPaths.size} notes
				</button>
				<div class="context-sep"></div>
				<div class="tag-edit-section">
					<div class="tag-edit-input-row">
						<TagSuggestInput
							existing={tagEditTags}
							placeholder="Add tag to all..."
							onsubmit={(t) => addTagToBatch(t)}
							oncancel={() => batchTagEdit = false}
						/>
					</div>
					{#if tagEditTags.length > 0}
						<div class="tag-edit-list">
							{#each tagEditTags as tag}
								<div class="tag-edit-item">
									<span class="tag-edit-name">#{tag}</span>
									<button class="tag-edit-remove" onclick={() => removeTagFromBatch(tag)} title="Remove from all">
										<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
									</button>
								</div>
							{/each}
						</div>
					{:else}
						<div class="context-empty">No common tags</div>
					{/if}
				</div>
			{:else}
				<button onclick={() => openBatchTagEdit()}>
					<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<path d="M20.59 13.41l-7.17 7.17a2 2 0 01-2.83 0L2 12V2h10l8.59 8.59a2 2 0 010 2.82z"/><line x1="7" y1="7" x2="7.01" y2="7"/>
					</svg>
					Tags...
				</button>
				<button onclick={() => { contextMenu = null; batchMovePicker = true; }}>
					<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
					</svg>
					Move {selectedPaths.size} notes...
				</button>
				<button class="danger" onclick={() => { contextMenu = null; handleBatchDelete(); }}>
					Delete {selectedPaths.size} notes
				</button>
			{/if}
		{:else if $viewMode === 'trash'}
			<button onclick={() => handleRestore(contextMenu!.note)}>Restore</button>
			<button class="danger" onclick={() => handlePermanentDelete(contextMenu!.note)}>Delete Permanently</button>
		{:else if tagEditNote}
			<button class="move-back" onclick={() => tagEditNote = null}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<polyline points="15 18 9 12 15 6"/>
				</svg>
				Tags
			</button>
			<div class="context-sep"></div>
			<div class="tag-edit-section">
				<div class="tag-edit-input-row">
					<TagSuggestInput
						existing={tagEditTags}
						placeholder="Add tag..."
						onsubmit={(t) => addTagToNote(t)}
						oncancel={() => tagEditNote = null}
					/>
				</div>
				{#if tagEditTags.length > 0}
					<div class="tag-edit-list">
						{#each tagEditTags as tag}
							<div class="tag-edit-item">
								<span class="tag-edit-name">#{tag}</span>
								<button class="tag-edit-remove" onclick={() => removeTagFromNote(tag)} title="Remove tag">
									<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
								</button>
							</div>
						{/each}
					</div>
				{:else}
					<div class="context-empty">No tags</div>
				{/if}
			</div>
		{:else if movePickerNote}
			<button class="move-back" onclick={() => movePickerNote = null}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<polyline points="15 18 9 12 15 6"/>
				</svg>
				Move to...
			</button>
			<div class="context-sep"></div>
			{#if flatNotebookList.length === 0}
				<div class="context-empty">No other notebooks</div>
			{:else}
				<div class="move-picker-list">
					{#each flatNotebookList as nb}
						<button style="padding-left: {12 + nb.depth * 16}px" onclick={() => handleMoveNote(movePickerNote!, nb.path)}>
							<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
								<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
							</svg>
							{nb.name}
						</button>
					{/each}
				</div>
			{/if}
		{:else}
			<button onclick={() => handleTogglePin(contextMenu!.note)}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M12 17v5"/><path d="M9 2h6l-1 7h4l-2 4H8l-2-4h4L9 2z"/>
				</svg>
				{contextMenu.note.meta.pinned ? 'Unpin Note' : 'Pin Note'}
			</button>
			<button onclick={() => openTagEdit(contextMenu!.note)}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M20.59 13.41l-7.17 7.17a2 2 0 01-2.83 0L2 12V2h10l8.59 8.59a2 2 0 010 2.82z"/><line x1="7" y1="7" x2="7.01" y2="7"/>
				</svg>
				Tags...
			</button>
			{#if $quickAccessPaths.includes(contextMenu.note.relative_path)}
				<button onclick={() => handleRemoveQuickAccess(contextMenu!.note)}>
					<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
					</svg>
					Remove from Quick Access
				</button>
			{:else}
				<button onclick={() => handleAddQuickAccess(contextMenu!.note)}>
					<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
					</svg>
					Add to Quick Access
				</button>
			{/if}
			<button onclick={async () => { const n = contextMenu!.note; contextMenu = null; if (await onBeforeOpenWindow()) await openNoteWindow(n.path, n.meta.title); }}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M18 13v6a2 2 0 01-2 2H5a2 2 0 01-2-2V8a2 2 0 012-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/>
				</svg>
				Open in New Window
			</button>
			{#if !isCompact}
			<button onclick={async () => { const n = contextMenu!.note; contextMenu = null; try { await revealFile(n.path); } catch (e) { console.error('Failed to reveal in file manager:', e); onNoteActionFailed(); } }}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>
				</svg>
				Show in File Manager
			</button>
			{/if}
			<button onclick={() => startRename(contextMenu!.note)}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M17 3a2.85 2.85 0 114 4L7.5 20.5 2 22l1.5-5.5Z"/><path d="m15 5 4 4"/>
				</svg>
				Rename
			</button>
			<button onclick={() => handleDuplicate(contextMenu!.note)}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<rect x="8" y="8" width="13" height="13" rx="2"/><path d="M16 8V5a2 2 0 00-2-2H5a2 2 0 00-2 2v9a2 2 0 002 2h3"/>
				</svg>
				Duplicate Note
			</button>
			<button onclick={() => { movePickerNote = contextMenu!.note; }}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M22 19a2 2 0 01-2 2H4a2 2 0 01-2-2V5a2 2 0 012-2h5l2 3h9a2 2 0 012 2z"/>
				</svg>
				Move to...
			</button>
			{#if !isCompact}
			<button onclick={async () => { const n = contextMenu!.note; contextMenu = null; if (await selectNote(n)) setTimeout(() => window.print(), 300); }}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="16" y1="13" x2="8" y2="13"/><line x1="16" y1="17" x2="8" y2="17"/><polyline points="10 9 9 9 8 9"/>
				</svg>
				Print / Export to PDF
			</button>
			{/if}
			<button class="danger" onclick={() => handleDelete(contextMenu!.note)}>
				<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/>
				</svg>
				Move to Trash
			</button>
		{/if}
	</div>
{/if}

{#if sortMenu}
	<div class="sort-menu" class:compact={isCompact} style="left: {sortMenu.x}px; top: {sortMenu.y}px">
		<div class="sort-menu-title">Sort by</div>
		<button class:active={$sortMode === 'modified'} onclick={() => setSortMode('modified')}>
			<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
				<circle cx="12" cy="12" r="10" />
				<polyline points="12 6 12 12 16 14" />
			</svg>
			Last Modified
			{#if $sortMode === 'modified'}<span class="sort-check">&#10003;</span>{/if}
		</button>
		<button class:active={$sortMode === 'created'} onclick={() => setSortMode('created')}>
			<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
				<rect x="3" y="4" width="18" height="18" rx="2" ry="2" />
				<line x1="16" y1="2" x2="16" y2="6" />
				<line x1="8" y1="2" x2="8" y2="6" />
				<line x1="3" y1="10" x2="21" y2="10" />
			</svg>
			Date Created
			{#if $sortMode === 'created'}<span class="sort-check">&#10003;</span>{/if}
		</button>
		<button class:active={$sortMode === 'title'} onclick={() => setSortMode('title')}>
			<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
				<line x1="4" y1="6" x2="20" y2="6" />
				<line x1="4" y1="12" x2="14" y2="12" />
				<line x1="4" y1="18" x2="18" y2="18" />
			</svg>
			Title
			{#if $sortMode === 'title'}<span class="sort-check">&#10003;</span>{/if}
		</button>
		<button class:active={$sortMode === 'custom'} onclick={() => setSortMode('custom')}>
			<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
				<line x1="8" y1="6" x2="21" y2="6" />
				<line x1="8" y1="12" x2="21" y2="12" />
				<line x1="8" y1="18" x2="21" y2="18" />
				<circle cx="4" cy="6" r="1" />
				<circle cx="4" cy="12" r="1" />
				<circle cx="4" cy="18" r="1" />
			</svg>
			Custom
			{#if $sortMode === 'custom'}<span class="sort-check">&#10003;</span>{/if}
		</button>
	</div>
{/if}

<style>
	.note-list {
		display: flex;
		flex-direction: column;
		height: 100%;
		background: var(--bg-primary);
		border-right: 1px solid var(--border-color);
		user-select: none;
	}

	.list-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 10px 12px;
		border-bottom: 1px solid var(--border-light);
		flex-shrink: 0;
	}

	.list-title {
		font-weight: 600;
		font-size: 14px;
		color: var(--text-primary);
	}

	.list-actions {
		display: flex;
		align-items: center;
		gap: 2px;
	}

	.icon-btn {
		background: none;
		border: none;
		color: var(--text-tertiary);
		cursor: pointer;
		padding: 4px;
		border-radius: 4px;
		display: flex;
		align-items: center;
	}

	.icon-btn:hover {
		background: var(--bg-hover);
		color: var(--text-primary);
	}

	.icon-btn.active-toggle {
		color: var(--accent);
		background: color-mix(in srgb, var(--accent) 15%, transparent);
	}

	.list-content {
		flex: 1;
		overflow-y: auto;
		padding: 4px;
	}

	.note-list-section {
		padding: 14px 12px 4px;
		font-size: 0.7rem;
		font-weight: 700;
		letter-spacing: 0.06em;
		text-transform: uppercase;
		color: var(--accent);
		border-bottom: 1px solid var(--border-light);
		margin-bottom: 2px;
		user-select: none;
	}
	.note-list-section:first-child {
		padding-top: 6px;
	}

	.note-item {
		display: block;
		width: 100%;
		padding: 10px 12px;
		border: none;
		background: none;
		border-radius: 6px;
		cursor: pointer;
		text-align: left;
		margin-bottom: 1px;
		contain: content;
		position: relative;
	}

	.note-item:hover {
		background: var(--bg-hover);
	}

	.note-item.active {
		background: var(--accent-light);
	}

	.note-item.selected {
		background: color-mix(in srgb, var(--accent) 12%, transparent);
	}

	.note-item.selected:hover {
		background: color-mix(in srgb, var(--accent) 18%, transparent);
	}

	.note-item.selected.active {
		background: var(--accent-light);
	}

	/* Selection bar */
	.selection-bar {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 6px 12px;
		background: color-mix(in srgb, var(--accent) 10%, var(--bg-primary));
		border-bottom: 1px solid var(--border-light);
		flex-shrink: 0;
	}

	.catch-up-notice {
		display: flex;
		justify-content: space-between;
		gap: 12px;
		padding: 6px 12px;
		border-bottom: 1px solid var(--border-light);
		flex-shrink: 0;
		font-size: 12px;
		font-variant-numeric: tabular-nums;
		color: var(--text-secondary);
	}

	.selection-count {
		font-size: 12px;
		font-weight: 600;
		color: var(--text-accent);
	}

	.selection-actions {
		display: flex;
		align-items: center;
		gap: 4px;
	}

	.selection-action {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		background: none;
		border: 1px solid var(--border-color);
		color: var(--text-primary);
		font-size: 11px;
		padding: 3px 10px;
		border-radius: 4px;
		cursor: pointer;
		font-weight: 500;
	}

	.selection-action:hover {
		background: var(--bg-hover);
	}

	.trash-row-actions {
		position: absolute;
		right: 6px;
		top: 50%;
		transform: translateY(-50%);
		display: none;
		gap: 2px;
	}
	.note-item:hover .trash-row-actions {
		display: flex;
	}
	.trash-row-btn {
		cursor: pointer;
		padding: 4px;
		border-radius: 4px;
		color: var(--text-secondary);
		display: flex;
		align-items: center;
	}
	.trash-row-btn:hover {
		background: var(--bg-hover);
		color: var(--text-primary);
	}
	.trash-row-btn.danger:hover {
		color: var(--danger);
		background: color-mix(in srgb, var(--danger) 10%, transparent);
	}
	.note-list.compact .trash-row-actions {
		display: flex;
	}

	.selection-action.danger {
		color: var(--danger);
		border-color: color-mix(in srgb, var(--danger) 30%, var(--border-color));
	}

	.selection-action.danger:hover {
		background: color-mix(in srgb, var(--danger) 10%, transparent);
	}

	.selection-close {
		background: none;
		border: none;
		color: var(--text-tertiary);
		cursor: pointer;
		padding: 4px;
		border-radius: 4px;
		display: flex;
		align-items: center;
	}

	.selection-close:hover {
		background: var(--bg-hover);
		color: var(--text-primary);
	}

	/* Batch move overlay */
	.batch-move-overlay {
		position: fixed;
		inset: 0;
		background: rgba(0, 0, 0, 0.3);
		z-index: 900;
		display: flex;
		align-items: center;
		justify-content: center;
	}

	.batch-move-picker {
		background: var(--bg-primary);
		border: 1px solid var(--border-color);
		border-radius: 10px;
		box-shadow: var(--shadow-lg);
		min-width: 260px;
		max-width: 340px;
		max-height: 400px;
		display: flex;
		flex-direction: column;
		overflow: hidden;
	}

	.batch-move-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 10px 12px;
		border-bottom: 1px solid var(--border-light);
		font-size: 13px;
		font-weight: 600;
		color: var(--text-primary);
	}

	.batch-move-picker .move-picker-list {
		flex: 1;
		overflow-y: auto;
		padding: 4px;
	}

	.batch-move-picker .move-picker-list button {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		padding: 7px 12px;
		border: none;
		background: none;
		color: var(--text-primary);
		font-size: 13px;
		cursor: pointer;
		border-radius: 6px;
		text-align: left;
	}

	.batch-move-picker .move-picker-list button:hover {
		background: var(--bg-hover);
	}

	.note-title {
		font-weight: 500;
		font-size: inherit;
		color: var(--text-primary);
		display: flex;
		align-items: center;
		gap: 4px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.note-item.compact {
		padding: 6px 12px;
	}

	.note-compact-row {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
	}

	.note-compact-row .note-title {
		flex: 1;
		min-width: 0;
	}

	.note-date-compact {
		font-size: 11px;
		color: var(--text-tertiary);
		flex-shrink: 0;
		white-space: nowrap;
	}

	.pin-icon {
		color: var(--text-accent);
		flex-shrink: 0;
	}

	.quickaccess-icon {
		color: var(--text-accent);
		flex-shrink: 0;
	}

	.note-preview {
		font-size: 0.85em;
		color: var(--text-tertiary);
		margin-top: 2px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.note-meta {
		display: flex;
		align-items: center;
		gap: 8px;
		margin-top: 4px;
	}

	.note-notebook {
		font-size: 0.78em;
		color: var(--text-tertiary);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		max-width: 140px;
	}

	.note-meta-sep {
		color: var(--text-tertiary);
		font-size: 0.78em;
	}

	.note-compact-row .note-notebook {
		font-size: 10px;
		max-width: 80px;
		flex-shrink: 0;
	}

	.note-date {
		font-size: 0.78em;
		color: var(--text-tertiary);
	}

	.note-tags {
		display: flex;
		gap: 4px;
	}

	.mini-tag {
		font-size: 10px;
		color: var(--text-accent);
		background: var(--accent-light);
		padding: 1px 5px;
		border-radius: 3px;
	}

	.rename-input {
		width: 100%;
		padding: 4px 8px;
		border: 1px solid var(--accent);
		border-radius: 4px;
		background: var(--bg-primary);
		color: var(--text-primary);
		font-size: inherit;
		outline: none;
	}

	.empty-state {
		display: flex;
		flex-direction: column;
		align-items: center;
		justify-content: center;
		padding: 48px 16px;
		color: var(--text-tertiary);
		font-size: 13px;
	}

	.btn-link {
		background: none;
		border: none;
		color: var(--text-accent);
		cursor: pointer;
		font-size: 13px;
		margin-top: 8px;
	}

	.btn-link:hover {
		text-decoration: underline;
	}

	.context-menu {
		position: fixed;
		background: var(--bg-primary);
		border: 1px solid var(--border-color);
		border-radius: 8px;
		box-shadow: var(--shadow-md);
		padding: 4px;
		z-index: 1000;
		min-width: 160px;
	}

	.context-menu button {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		padding: 6px 12px;
		border: none;
		background: none;
		color: var(--text-primary);
		font-size: 13px;
		cursor: pointer;
		border-radius: 4px;
		text-align: left;
	}

	.context-menu button:hover {
		background: var(--bg-hover);
	}

	.context-menu button.danger {
		color: var(--danger);
	}

	.context-menu button.danger:hover {
		background: color-mix(in srgb, var(--danger) 10%, transparent);
	}

	.context-sep {
		height: 1px;
		background: var(--border-color);
		margin: 4px 8px;
	}

	.context-empty {
		padding: 8px 12px;
		color: var(--text-tertiary);
		font-size: 12px;
		text-align: center;
	}

	.move-back {
		font-weight: 600;
	}

	.move-picker-list {
		max-height: 240px;
		overflow-y: auto;
	}

	.move-picker-list::-webkit-scrollbar {
		width: 4px;
	}

	.move-picker-list::-webkit-scrollbar-thumb {
		background: var(--text-tertiary);
		border-radius: 2px;
	}

	.tag-edit-section {
		padding: 4px 0;
	}

	.tag-edit-input-row {
		padding: 2px 8px 4px;
	}

	.tag-edit-list {
		max-height: 160px;
		overflow-y: auto;
	}

	.tag-edit-item {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 3px 12px;
		font-size: 12px;
	}

	.tag-edit-name {
		color: var(--text-secondary);
	}

	.tag-edit-remove {
		background: none;
		border: none;
		color: var(--text-tertiary);
		cursor: pointer;
		padding: 2px;
		border-radius: 3px;
		display: flex;
		align-items: center;
	}

	.tag-edit-remove:hover {
		color: var(--danger, #e53e3e);
		background: color-mix(in srgb, var(--danger, #e53e3e) 10%, transparent);
	}

	.sort-menu {
		position: fixed;
		background: var(--bg-primary);
		border: 1px solid var(--border-color);
		border-radius: 10px;
		box-shadow: var(--shadow-lg);
		padding: 4px;
		z-index: 1000;
		min-width: 180px;
	}

	.sort-menu-title {
		padding: 6px 12px 4px;
		font-size: 11px;
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--text-tertiary);
	}

	.sort-menu button {
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		padding: 7px 12px;
		border: none;
		background: none;
		color: var(--text-primary);
		font-size: 13px;
		cursor: pointer;
		border-radius: 6px;
		text-align: left;
	}

	.sort-menu button:hover {
		background: var(--bg-hover);
	}

	.sort-menu button.active {
		color: var(--text-accent);
	}

	.sort-check {
		margin-left: auto;
		color: var(--accent);
		font-size: 14px;
	}

	.note-item.qa-drag-above,
	.note-item.note-drag-above {
		border-top: 2px solid var(--accent);
	}

	.note-item.qa-drag-below,
	.note-item.note-drag-below {
		border-bottom: 2px solid var(--accent);
	}

	/* ═══ COMPACT LAYOUT ═══ */
	.note-list.compact {
		border-right: none;
	}

	.note-list.compact .list-header {
		padding: 12px 16px;
	}

	.note-list.compact .list-actions {
		gap: 10px;
	}

	.note-list.compact .list-title {
		font-size: 16px;
	}

	.note-list.compact .icon-btn {
		min-width: 44px;
		min-height: 44px;
		padding: 10px;
	}

	.note-list.compact .list-content {
		padding: 4px 8px 180px;
	}

	.note-list.compact .list-content.tasks-mode {
		padding-bottom: 0;
		overflow: hidden;
	}

	.note-list.compact .note-item {
		padding: 14px 16px;
		min-height: 56px;
		border-radius: 10px;
		margin-bottom: 2px;
	}

	.note-list.compact .note-item.compact {
		padding: 10px 16px;
		min-height: 48px;
	}

	.note-list.compact .note-title {
		font-size: 15px;
	}

	.note-list.compact .note-preview {
		font-size: 13px;
		margin-top: 4px;
	}

	.note-list.compact .note-meta {
		margin-top: 6px;
	}

	.note-list.compact .note-date {
		font-size: 12px;
	}

	.note-list.compact .mini-tag {
		font-size: 11px;
		padding: 2px 6px;
	}

	.note-list.compact .rename-input {
		padding: 10px 12px;
		font-size: 15px;
	}

	.note-list.compact .empty-state {
		padding: 64px 24px;
		font-size: 15px;
	}

	.note-list.compact .btn-link {
		font-size: 15px;
	}

	.note-list.compact .selection-bar {
		padding: 8px 16px;
		border-radius: 12px;
		margin: 4px 8px;
		border-bottom: none;
	}

	.note-list.compact .selection-count {
		font-size: 13px;
	}

	.note-list.compact .selection-action {
		padding: 6px 14px;
		font-size: 13px;
		min-height: 36px;
		border-radius: 10px;
	}

	.context-menu.compact {
		min-width: 220px;
		border-radius: 12px;
		padding: 6px;
		max-height: calc(100dvh - 16px);
		overflow-y: auto;
	}

	.context-menu.compact button {
		padding: 12px 16px;
		font-size: 15px;
		min-height: 44px;
		border-radius: 8px;
	}

	.sort-menu.compact {
		min-width: 220px;
		border-radius: 12px;
		padding: 6px;
	}

	.sort-menu.compact button {
		padding: 12px 16px;
		font-size: 15px;
		min-height: 44px;
		border-radius: 8px;
	}

	.note-list.compact .batch-move-picker {
		min-width: 80vw;
		max-width: 90vw;
		max-height: 60vh;
	}

	.note-list.compact .batch-move-header {
		padding: 14px 16px;
		font-size: 15px;
	}

	.note-list.compact .batch-move-picker .move-picker-list button {
		padding: 12px 16px;
		font-size: 15px;
		min-height: 44px;
	}

	/* Compact create note button (round, accent-colored) */
	.compact-create-btn {
		background: var(--accent);
		color: white;
		border: none;
		width: 32px;
		height: 32px;
		border-radius: 50%;
		display: flex;
		align-items: center;
		justify-content: center;
		cursor: pointer;
		flex-shrink: 0;
	}

	.compact-create-btn:active {
		opacity: 0.8;
	}

	.trash-notebook .note-title {
		display: flex;
		align-items: center;
		gap: 6px;
	}

	.trash-notebook-actions {
		display: flex;
		gap: 6px;
		margin-top: 6px;
	}

	.trash-nb-btn {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		padding: 3px 8px;
		border: none;
		border-radius: 4px;
		font-size: 0.75rem;
		cursor: pointer;
		background: var(--bg-hover);
		color: var(--text-secondary);
	}

	.trash-nb-btn:hover {
		background: var(--bg-active);
	}

	.trash-nb-btn.delete:hover {
		background: color-mix(in srgb, #ef4444 15%, transparent);
		color: #ef4444;
	}

	.trash-notebook.busy {
		opacity: 0.6;
		pointer-events: none;
	}

	.trash-busy {
		display: flex;
		align-items: center;
		gap: 6px;
	}

	.spinner {
		animation: spin 0.8s linear infinite;
	}

	@keyframes spin {
		to { transform: rotate(360deg); }
	}

	/* Inline category picker shown under notes that have no category. */
	.file-under {
		display: flex;
		flex-wrap: wrap;
		gap: 4px;
		padding: 0 12px 10px;
	}

	.file-under-btn {
		padding: 3px 8px;
		border: 1px solid var(--border-color);
		border-radius: 999px;
		background: var(--bg-secondary);
		color: var(--text-secondary);
		font-size: 11px;
		cursor: pointer;
		transition: all 0.1s;
	}

	.file-under-btn:hover:not(:disabled) {
		border-color: var(--accent);
		color: var(--accent);
	}

	.file-under-btn:disabled {
		opacity: 0.5;
		cursor: default;
	}
</style>
