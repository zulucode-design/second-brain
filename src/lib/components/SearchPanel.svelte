<script lang="ts">
	import { untrack } from 'svelte';
	import { catchUp, showSearch, appConfig, compactView, notebooks, activeNotebook, activeTag, viewMode } from '$lib/stores/app';
	import { searchNotes, semanticSearch } from '$lib/api';
	import { debounce } from '$lib/utils/debounce';
	import { startTimer } from '$lib/perf-probe';
	import { PARA_CATEGORIES, type SearchResult, type NotebookEntry, type ParaCategory } from '$lib/types';
	import type { NoteNavigationResult } from '$lib/utils/navigation';
	import { catchUpCount } from '$lib/utils/catch-up';
	import { ask } from '$lib/stores/ask';
	import { askInputKey, askUnavailableReason } from '$lib/utils/ask';
	import AskView from './AskView.svelte';
	import { compactLayout } from '$lib/stores/app';
	const isCompact = $derived($compactLayout);

	let { onOpenResult = async (_path: string, _noteId?: string | null): Promise<NoteNavigationResult> => 'blocked' }: {
		/** `noteId`, when given, must match the note found at `path`. */
		onOpenResult?: (path: string, noteId?: string | null) => Promise<NoteNavigationResult>;
	} = $props();

	let query = $state('');
	let results = $state<SearchResult[]>([]);
	let selectedIndex = $state(0);
	let mode = $state<'keyword' | 'semantic' | 'ask'>('keyword');
	let askView = $state<AskView>();
	let category = $state<ParaCategory | ''>('');
	let searchError = $state('');
	let searching = $state(false);
	let requestGeneration = 0;
	let inputEl = $state<HTMLInputElement>(null!);
	let resultsEl = $state<HTMLDivElement>(null!);

	const executeSearch = debounce(async (
		q: string,
		searchMode: 'keyword' | 'semantic',
		searchCategory: ParaCategory | '',
		generation: number,
	) => {
		if (generation !== requestGeneration) return;
		const finishSearchTimer = startTimer(`${searchMode}-search`);
		try {
			const found = searchMode === 'semantic'
				? await semanticSearch(q, searchCategory || undefined, 20)
				: await searchNotes(q, 20);
			if (generation !== requestGeneration) return;
			results = found;
			selectedIndex = 0;
			finishSearchTimer({ results: found.length });
		} catch (e) {
			if (generation !== requestGeneration) return;
			console.error('Search failed:', e);
			results = [];
			searchError = searchMode === 'semantic'
				? `Semantic search is unavailable: ${String(e)}`
				: `Search failed: ${String(e)}`;
		} finally {
			if (generation === requestGeneration) searching = false;
		}
	}, 150);

	function requestSearch() {
		const generation = ++requestGeneration;
		results = [];
		searchError = '';
		// Ask calls a paid model, so it runs on Enter only, never while typing.
		if (mode === 'ask' || !query.trim()) {
			searching = false;
			return;
		}
		searching = true;
		executeSearch(query, mode, category, generation);
	}

	$effect(() => {
		if ($showSearch && inputEl) {
			query = '';
			results = [];
			selectedIndex = 0;
			searchError = '';
			searching = false;
			requestGeneration += 1;
			setTimeout(() => inputEl?.focus(), 50);
		}
	});

	// Results found while new notes were still being read can miss some, so search again after.
	let searchedEarly = false;
	$effect(() => {
		if ($catchUp) {
			searchedEarly = true;
		} else if (searchedEarly) {
			searchedEarly = false;
			untrack(() => {
				if ($showSearch && mode === 'keyword') requestSearch();
			});
		}
	});

	function handleInput() {
		requestSearch();
	}

	function changeMode(next: 'keyword' | 'semantic' | 'ask') {
		mode = next;
		results = [];
		searchError = '';
		requestSearch();
	}

	function changeCategory(event: Event) {
		category = (event.currentTarget as HTMLSelectElement).value as ParaCategory | '';
		results = [];
		searchError = '';
		requestSearch();
	}

	function scrollToSelected() {
		if (!resultsEl) return;
		const item = resultsEl.children[selectedIndex] as HTMLElement;
		if (item) item.scrollIntoView({ block: 'nearest' });
	}

	function submitAsk() {
		const vault = $appConfig?.active_vault;
		if (!query.trim() || !vault || !$appConfig?.ai_provider) return;
		void ask(query.trim(), category || undefined, vault);
		query = '';
	}

	function handleKeydown(e: KeyboardEvent) {
		if (e.key === 'Escape') {
			$showSearch = false;
		} else if (mode === 'ask') {
			const action = askInputKey(e.key, e.shiftKey);
			if (action === 'submit') {
				e.preventDefault();
				submitAsk();
			} else if (action === 'focus-sources' && askView?.focusSources()) {
				e.preventDefault();
			}
		} else if (e.key === 'ArrowDown') {
			e.preventDefault();
			selectedIndex = Math.min(selectedIndex + 1, results.length - 1);
			scrollToSelected();
		} else if (e.key === 'ArrowUp') {
			e.preventDefault();
			selectedIndex = Math.max(selectedIndex - 1, 0);
			scrollToSelected();
		} else if (e.key === 'Enter' && results.length > 0) {
			openResult(results[selectedIndex]);
		}
	}

	function getNotebook(path: string): string {
		const vault = $appConfig?.active_vault;
		if (!vault) return '';
		let rel = path;
		if (rel.startsWith(vault + '/')) rel = rel.substring(vault.length + 1);
		const lastSlash = rel.lastIndexOf('/');
		if (lastSlash <= 0) return '';
		return rel.substring(0, lastSlash);
	}

	function highlightSnippet(snippet: string, q: string): string {
		if (!q.trim() || !snippet) return escapeHtml(snippet);
		const words = q.trim().split(/\s+/).filter(w => w.length > 1);
		if (words.length === 0) return escapeHtml(snippet);
		const escaped = escapeHtml(snippet);
		const pattern = words.map(w => w.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|');
		const re = new RegExp(`(${pattern})`, 'gi');
		return escaped.replace(re, '<mark>$1</mark>');
	}

	function escapeHtml(str: string): string {
		return str.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
	}

	function findNotebookByPath(nbs: NotebookEntry[], target: string): NotebookEntry | null {
		for (const nb of nbs) {
			if (nb.path === target) return nb;
			if (nb.children.length) {
				const found = findNotebookByPath(nb.children, target);
				if (found) return found;
			}
		}
		return null;
	}

	async function openResult(result: Pick<SearchResult, 'path'>, noteId?: string | null): Promise<NoteNavigationResult> {
		try {
			const outcome = await onOpenResult(result.path, noteId);
			if (outcome !== 'navigated') return outcome;
			$showSearch = false;
			// Reveal the note in the notes list: switch to its notebook (or All Notes).
			const sep = result.path.includes('\\') ? '\\' : '/';
			const parentDir = result.path.slice(0, result.path.lastIndexOf(sep));
			const nb = parentDir ? findNotebookByPath($notebooks, parentDir) : null;
			if (nb) {
				$activeNotebook = nb;
				$activeTag = null;
				$viewMode = 'notebook';
			} else {
				$activeNotebook = null;
				$activeTag = null;
				$viewMode = 'all';
			}
			if (isCompact) $compactView = 'editor';
			return outcome;
		} catch (e) {
			console.error('Failed to open search result:', e);
			return 'blocked';
		}
	}

	function close() {
		$showSearch = false;
	}

	// Escape closes from anywhere in the panel, whichever control has focus; every other key
	// stays inside it.
	function handlePanelKeydown(e: KeyboardEvent) {
		if (e.key === 'Escape') close();
		e.stopPropagation();
	}
</script>

{#if $showSearch}
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div class="search-overlay" onclick={close} onkeydown={handleKeydown}>
		<!-- svelte-ignore a11y_no_static_element_interactions -->
		<div class="search-panel" class:asking={mode === 'ask'} onclick={(e) => e.stopPropagation()} onkeydown={handlePanelKeydown}>
			<div class="search-input-wrapper">
				<svg class="search-icon" width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
					<circle cx="11" cy="11" r="8" />
					<line x1="21" y1="21" x2="16.65" y2="16.65" />
				</svg>
				<input
					bind:this={inputEl}
					type="text"
					placeholder={mode === 'ask' ? 'Ask about your notes…' : 'Search notes...'}
					bind:value={query}
					oninput={handleInput}
					onkeydown={handleKeydown}
				/>
				{#if !isCompact}<kbd class="search-esc">Esc</kbd>{/if}
			</div>
			<div class="search-options">
				<div class="search-modes" aria-label="Search mode">
					<button class:active={mode === 'keyword'} onclick={() => changeMode('keyword')}>Keyword</button>
					<button class:active={mode === 'semantic'} onclick={() => changeMode('semantic')}>Semantic</button>
					<button
						class:active={mode === 'ask'}
						disabled={askUnavailableReason($appConfig?.ai_provider) !== null}
						title="Ask a question answered from your notes"
						onclick={() => changeMode('ask')}
					>Ask</button>
					{#if askUnavailableReason($appConfig?.ai_provider)}
						<span class="ask-unavailable">{askUnavailableReason($appConfig?.ai_provider)}</span>
					{/if}
				</div>
				{#if mode !== 'keyword'}
					<label>
						<span>Category</span>
						<select value={category} onchange={changeCategory}>
							<option value="">All categories</option>
							{#each PARA_CATEGORIES as option}
								<option value={option}>{option}</option>
							{/each}
						</select>
					</label>
				{/if}
			</div>

			{#if mode === 'keyword' && $catchUp}
				<div class="search-notice">
					<span role="status">Your new notes are still being read, so results may be incomplete.</span>
					<span aria-hidden="true">{catchUpCount($catchUp)}</span>
				</div>
			{/if}

			{#if mode === 'ask'}
				<AskView bind:this={askView} onOpen={(path, noteId) => openResult({ path }, noteId)} />
			{:else if searchError}
				<div class="search-error">{searchError}</div>
			{:else if searching}
				<div class="search-empty"><span>Searching…</span></div>
			{:else if results.length > 0}
				<div class="search-results" bind:this={resultsEl}>
					{#each results as result, i}
						<button
							class="result-item"
							class:selected={i === selectedIndex}
							onclick={() => openResult(result)}
							onmouseenter={() => (selectedIndex = i)}
						>
							<div class="result-header">
								<svg class="result-icon" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
									<path d="M14 2H6a2 2 0 00-2 2v16a2 2 0 002 2h12a2 2 0 002-2V8z" />
									<polyline points="14 2 14 8 20 8" />
									<line x1="16" y1="13" x2="8" y2="13" />
									<line x1="16" y1="17" x2="8" y2="17" />
								</svg>
								<span class="result-title">{result.title}</span>
								{#if getNotebook(result.path)}
									<span class="result-notebook">{getNotebook(result.path)}</span>
								{/if}
							</div>
							{#if result.snippet}
								<span class="result-snippet">{@html highlightSnippet(result.snippet, mode === 'keyword' ? query : '')}</span>
							{/if}
						</button>
					{/each}
				</div>
				<div class="search-footer">
					<span class="search-count">{results.length} result{results.length !== 1 ? 's' : ''}</span>
					<span class="search-hints">
						<kbd>&uarr;</kbd><kbd>&darr;</kbd> navigate
						<kbd>&crarr;</kbd> open
					</span>
				</div>
			{:else if query.trim()}
				<div class="no-results">
					<svg width="40" height="40" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" opacity="0.3">
						<circle cx="11" cy="11" r="8" />
						<line x1="21" y1="21" x2="16.65" y2="16.65" />
						<line x1="8" y1="8" x2="14" y2="14" />
						<line x1="14" y1="8" x2="8" y2="14" />
					</svg>
					<span>No results for "{query}"</span>
				</div>
			{:else}
				<div class="search-empty">
					<span>Type to search across all notes</span>
				</div>
			{/if}
		</div>
	</div>
{/if}

<style>
	.search-overlay {
		position: fixed;
		inset: 0;
		background: rgba(0, 0, 0, 0.4);
		/* No -webkit- line: the build adds it, and one written after this line makes the minifier
		   drop this one, which WebView2 needs (tests/css-minify-prefixes.test.mjs). */
		backdrop-filter: blur(4px);
		display: flex;
		align-items: flex-start;
		justify-content: center;
		padding-top: 15vh;
		z-index: 2000;
		animation: overlay-in 0.15s ease-out;
	}

	@keyframes overlay-in {
		from { opacity: 0; }
		to { opacity: 1; }
	}

	@keyframes panel-in {
		from { opacity: 0; transform: translateY(-8px) scale(0.98); }
		to { opacity: 1; transform: translateY(0) scale(1); }
	}

	.search-panel {
		background: var(--bg-primary);
		border: 1px solid var(--border-color);
		border-radius: 14px;
		box-shadow: 0 16px 48px rgba(0, 0, 0, 0.2), 0 0 0 1px rgba(255, 255, 255, 0.05) inset;
		width: 620px;
		max-height: 460px;
		overflow: hidden;
		display: flex;
		flex-direction: column;
		animation: panel-in 0.15s ease-out;
	}

	.search-panel.asking {
		max-height: 75vh;
	}

	:global(:root.dark) .search-panel {
		box-shadow: 0 16px 48px rgba(0, 0, 0, 0.5), 0 0 0 1px rgba(255, 255, 255, 0.06) inset;
	}

	.search-input-wrapper {
		display: flex;
		align-items: center;
		gap: 12px;
		padding: 16px 18px;
		border-bottom: 1px solid var(--border-light);
	}

	.search-icon {
		color: var(--text-tertiary);
		flex-shrink: 0;
	}

	.search-input-wrapper input {
		flex: 1;
		border: none;
		background: none;
		color: var(--text-primary);
		font-size: 17px;
		outline: none;
		font-weight: 400;
	}

	.search-input-wrapper input::placeholder {
		color: var(--text-tertiary);
	}

	.search-options {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
		padding: 8px 18px;
		border-bottom: 1px solid var(--border-light);
	}

	.search-modes {
		display: flex;
		gap: 4px;
	}

	.search-modes button {
		border: 1px solid var(--border-color);
		background: var(--bg-primary);
		color: var(--text-secondary);
		border-radius: 6px;
		padding: 5px 10px;
		font: inherit;
		font-size: 12px;
		cursor: pointer;
	}

	.search-modes button:disabled {
		opacity: 0.55;
		cursor: default;
	}

	.ask-unavailable {
		align-self: center;
		font-size: 11px;
		color: var(--text-tertiary);
	}

	.search-modes button.active {
		border-color: var(--accent);
		background: color-mix(in srgb, var(--accent) 12%, transparent);
		color: var(--text-accent);
	}

	.search-options label {
		display: flex;
		align-items: center;
		gap: 7px;
		font-size: 12px;
		color: var(--text-tertiary);
	}

	.search-options select {
		border: 1px solid var(--border-color);
		background: var(--bg-primary);
		color: var(--text-primary);
		border-radius: 6px;
		padding: 4px 7px;
	}

	.search-error {
		padding: 22px 20px;
		color: var(--error, #c94b5d);
		font-size: 13px;
		line-height: 1.5;
	}

	.search-notice {
		display: flex;
		justify-content: space-between;
		gap: 12px;
		padding: 8px 18px;
		border-bottom: 1px solid var(--border-light);
		color: var(--text-secondary);
		font-size: 12px;
		font-variant-numeric: tabular-nums;
	}

	.search-esc {
		font-size: 11px;
		color: var(--text-tertiary);
		background: var(--bg-tertiary);
		border: 1px solid var(--border-color);
		border-radius: 4px;
		padding: 2px 6px;
		flex-shrink: 0;
		font-family: inherit;
		line-height: 1.2;
	}

	.search-results {
		overflow-y: auto;
		padding: 6px;
		flex: 1;
	}

	.result-item {
		display: block;
		width: 100%;
		padding: 10px 12px;
		border: none;
		background: none;
		border-radius: 8px;
		cursor: pointer;
		text-align: left;
		transition: background 0.1s;
	}

	.result-item.selected {
		background: var(--bg-hover);
	}

	.result-header {
		display: flex;
		align-items: center;
		gap: 8px;
	}

	.result-icon {
		color: var(--text-tertiary);
		flex-shrink: 0;
		opacity: 0.6;
	}

	.result-title {
		font-weight: 500;
		font-size: 14px;
		color: var(--text-primary);
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.result-notebook {
		margin-left: auto;
		font-size: 11px;
		color: var(--text-tertiary);
		background: var(--bg-tertiary);
		padding: 1px 7px;
		border-radius: 4px;
		flex-shrink: 0;
		max-width: 160px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	.result-snippet {
		display: block;
		font-size: 12px;
		color: var(--text-tertiary);
		margin-top: 4px;
		margin-left: 24px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		line-height: 1.4;
	}

	.result-snippet :global(mark) {
		background: color-mix(in srgb, var(--accent) 25%, transparent);
		color: var(--text-accent);
		border-radius: 2px;
		padding: 0 1px;
	}

	.search-footer {
		display: flex;
		align-items: center;
		justify-content: space-between;
		padding: 8px 18px;
		border-top: 1px solid var(--border-light);
	}

	.search-count {
		font-size: 12px;
		color: var(--text-tertiary);
	}

	.search-hints {
		font-size: 11px;
		color: var(--text-tertiary);
		display: flex;
		align-items: center;
		gap: 6px;
	}

	.search-hints kbd {
		font-size: 11px;
		color: var(--text-tertiary);
		background: var(--bg-tertiary);
		border: 1px solid var(--border-color);
		border-radius: 4px;
		padding: 0px 5px;
		font-family: inherit;
		line-height: 1.4;
	}

	.no-results {
		padding: 32px 20px;
		text-align: center;
		color: var(--text-tertiary);
		font-size: 14px;
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 10px;
	}

	.search-empty {
		padding: 24px 20px;
		text-align: center;
		color: var(--text-tertiary);
		font-size: 13px;
	}
</style>
