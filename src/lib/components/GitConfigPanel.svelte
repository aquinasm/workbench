<script lang="ts">
	import { onMount } from 'svelte';
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import TechIcon from '$lib/components/TechIcon.svelte';
	import type { GitGlobalConfig } from '$lib/types';
	import {
		AlertTriangle,
		ArrowRight,
		CheckCircle2,
		Download,
		FolderOpen,
		Key,
		Loader2,
		Plus,
		RefreshCw,
		Sparkles,
		Trash2
	} from 'lucide-svelte';

	interface Props {
		compact?: boolean;
	}

	let { compact = false }: Props = $props();

	const emptyConfig = (): GitGlobalConfig => ({
		user_name: '',
		user_email: '',
		default_branch: '',
		pull_rebase: '',
		push_auto_setup_remote: false,
		fetch_prune: false,
		core_autocrlf: '',
		core_editor: '',
		credential_helper: '',
		commit_gpgsign: false,
		gpg_format: '',
		user_signingkey: ''
	});

	let draft = $state<GitGlobalConfig>(emptyConfig());
	let hydratedSig = '';
	let saving = $state(false);
	let showAllEntries = $state(false);
	let entriesFilter = $state('');
	let customKey = $state('');
	let customValue = $state('');
	let customBusy = $state(false);

	onMount(() => {
		if (!wb.gitStatus && !wb.loadingGit) {
			void wb.refreshGitStatus();
		}
	});

	$effect(() => {
		const cfg = wb.gitStatus?.config;
		if (!cfg) return;
		const sig = JSON.stringify(cfg);
		if (sig !== hydratedSig) {
			hydratedSig = sig;
			draft = { ...cfg };
		}
	});

	const isInstalled = $derived(wb.gitStatus?.installed === true);
	const installableGit = $derived(
		wb.runtimes.find((r) => r.tool === 'git' && !r.is_external && r.available_on_platform) ?? null
	);
	const gitInstallProgress = $derived(
		installableGit ? wb.downloadProgress[`git:${installableGit.version}`] ?? null : null
	);

	const isDirty = $derived.by(() => {
		const current = wb.gitStatus?.config;
		if (!current) return false;
		return JSON.stringify(draft) !== JSON.stringify(current);
	});

	const filteredEntries = $derived.by(() => {
		const list = wb.gitStatus?.entries ?? [];
		const q = entriesFilter.trim().toLowerCase();
		if (!q) return list;
		return list.filter(
			(e) => e.key.toLowerCase().includes(q) || e.value.toLowerCase().includes(q)
		);
	});

	const osPlatform = $derived(wb.shellStatus?.os_platform ?? '');
	const editorPresets = ['code --wait', 'cursor --wait', 'zed --wait', 'vim', 'nano'];
	const credentialPresets = $derived(
		osPlatform === 'macos'
			? ['osxkeychain', 'cache', 'store']
			: osPlatform === 'windows'
				? ['manager', 'wincred', 'store']
				: ['cache', 'store', 'libsecret']
	);

	function fillFromGitHub() {
		const gh = wb.githubStatus;
		if (!gh?.connected) return;
		const name = gh.user_name?.trim() || gh.user_login?.trim() || '';
		const email =
			gh.user_email?.trim() ||
			(gh.user_login ? `${gh.user_login}@users.noreply.github.com` : '');
		if (name) draft.user_name = name;
		if (email) draft.user_email = email;
	}

	function resetDraft() {
		if (wb.gitStatus?.config) {
			draft = { ...wb.gitStatus.config };
		}
	}

	async function handleSave() {
		saving = true;
		try {
			const updated = await wb.saveGitConfig({ ...draft });
			hydratedSig = JSON.stringify(updated.config);
			draft = { ...updated.config };
		} catch {
			// Toast handled in store
		} finally {
			saving = false;
		}
	}

	async function handleAddCustomEntry() {
		const k = customKey.trim();
		const v = customValue.trim();
		if (!k || !v) return;
		customBusy = true;
		try {
			const updated = await wb.setGitConfigEntry(k, v);
			hydratedSig = JSON.stringify(updated.config);
			draft = { ...updated.config };
			customKey = '';
			customValue = '';
		} catch {
			// Toast handled in store
		} finally {
			customBusy = false;
		}
	}

	async function handleRemoveEntry(key: string) {
		customBusy = true;
		try {
			const updated = await wb.setGitConfigEntry(key, null);
			hydratedSig = JSON.stringify(updated.config);
			draft = { ...updated.config };
		} catch {
			// Toast handled in store
		} finally {
			customBusy = false;
		}
	}
</script>

<section
	class="rounded-2xl p-5 space-y-4 {compact ? 'flex flex-col justify-between' : 'border'}"
	style="background-color: var(--bg-surface); {!compact ? 'border-color: var(--border-subtle);' : ''}"
>
	<div class="space-y-4">
		<!-- Header -->
		<div class="flex flex-wrap items-start justify-between gap-3">
			<div class="flex items-start gap-3">
				<div
					class="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl"
					style="background-color: color-mix(in srgb, #F05032 14%, transparent);"
				>
					<TechIcon name="git" class="h-4.5 w-4.5" />
				</div>
				<div>
					<div class="flex flex-wrap items-center gap-2">
						<h2 class="text-sm font-semibold" style="color: var(--text-primary);">
							Git Global Configuration
						</h2>
						{#if isInstalled}
							<span
								class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 font-mono text-[10.5px] font-medium"
								style="background-color: color-mix(in srgb, var(--success) 16%, transparent); color: var(--success);"
							>
								<CheckCircle2 class="h-3 w-3" />
								{wb.gitStatus?.version ? `v${wb.gitStatus.version}` : 'Installed'}
								{#if wb.gitStatus?.source}
									· {wb.gitStatus.source}
								{/if}
							</span>
						{:else if wb.gitStatus}
							<span
								class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 font-mono text-[10.5px] font-medium"
								style="background-color: color-mix(in srgb, var(--warning) 16%, transparent); color: var(--warning);"
							>
								<AlertTriangle class="h-3 w-3" />
								Not Installed
							</span>
						{/if}
					</div>
					<p class="mt-0.5 text-xs" style="color: var(--text-muted);">
						Manage global commit identity (<code class="font-mono">user.name</code>,
						<code class="font-mono">user.email</code>) and defaults in
						<code class="font-mono">{wb.gitStatus?.config_path ?? '~/.gitconfig'}</code>.
					</p>
				</div>
			</div>

			<div class="flex flex-wrap items-center gap-1.5">
				{#if wb.gitStatus?.config_path}
					<button
						type="button"
						onclick={() => api.revealInFileManager(wb.gitStatus!.config_path)}
						class="wb-btn text-xs"
						title="Reveal global .gitconfig"
					>
						<FolderOpen class="h-3.5 w-3.5" />
						{#if !compact}Reveal .gitconfig{/if}
					</button>
				{/if}
				{#if !compact}
					<button
						type="button"
						disabled={wb.loadingGit}
						onclick={() => wb.refreshGitStatus()}
						class="wb-btn text-xs"
						title="Reload Git configuration"
					>
						<RefreshCw class="h-3.5 w-3.5 {wb.loadingGit ? 'animate-spin' : ''}" />
						Reload
					</button>
				{/if}
			</div>
		</div>

		<!-- Missing Git Banner -->
		{#if wb.gitStatus && !isInstalled}
			<div
				class="flex flex-wrap items-center justify-between gap-3 rounded-xl border px-3.5 py-3 text-xs"
				style="background-color: color-mix(in srgb, var(--warning) 10%, var(--bg-app)); border-color: color-mix(in srgb, var(--warning) 35%, var(--border-subtle)); color: var(--text-primary);"
			>
				<div class="flex items-start gap-2.5 min-w-0 flex-1">
					<AlertTriangle class="mt-0.5 h-4 w-4 shrink-0" style="color: var(--warning);" />
					<div>
						<div class="font-semibold">Git is not installed yet</div>
						<p class="mt-0.5 text-[11px]" style="color: var(--text-secondary);">
							Install Git to enable cloning repositories and managing global <code class="font-mono">.gitconfig</code> settings.
						</p>
					</div>
				</div>
				{#if installableGit}
					<button
						type="button"
						disabled={Boolean(gitInstallProgress)}
						onclick={() => wb.installRuntime('git', installableGit.version)}
						class="wb-btn-primary shrink-0 text-xs"
					>
						{#if gitInstallProgress}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
							{gitInstallProgress.stage === 'extracting'
								? 'Extracting...'
								: `Installing ${gitInstallProgress.percent}%`}
						{:else}
							<Download class="h-3.5 w-3.5" />
							Install Git v{installableGit.version}
						{/if}
					</button>
				{:else if compact}
					<a href="/runtimes?tab=git" class="wb-btn-primary shrink-0 text-xs">
						Open Git Runtimes
						<ArrowRight class="h-3.5 w-3.5" />
					</a>
				{/if}
			</div>
		{/if}

		<!-- Identity Section -->
		<div class="space-y-2.5">
			<div class="flex flex-wrap items-center justify-between gap-2">
				<span class="wb-kicker">Commit Identity</span>
				{#if wb.githubStatus?.connected && isInstalled}
					<button
						type="button"
						onclick={fillFromGitHub}
						class="inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium transition hover:opacity-85"
						style="background-color: var(--accent-soft); color: var(--accent);"
					>
						<Sparkles class="h-3 w-3" />
						Fill from GitHub (@{wb.githubStatus.user_login})
					</button>
				{/if}
			</div>

			<div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
				<label class="space-y-1">
					<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
						Name (<code class="font-mono">user.name</code>)
					</span>
					<input
						type="text"
						disabled={!isInstalled || saving}
						bind:value={draft.user_name}
						placeholder="Your Name"
						class="w-full rounded-xl border px-3 py-2 text-xs outline-none disabled:opacity-50"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
					/>
				</label>

				<label class="space-y-1">
					<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
						Email (<code class="font-mono">user.email</code>)
					</span>
					<input
						type="email"
						disabled={!isInstalled || saving}
						bind:value={draft.user_email}
						placeholder="you@example.com"
						class="w-full rounded-xl border px-3 py-2 text-xs outline-none disabled:opacity-50"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
					/>
				</label>
			</div>
		</div>

		<!-- Branch & Line Endings (shown in both compact & full modes) -->
		<div class="grid grid-cols-1 gap-3 sm:grid-cols-2 {compact ? '' : 'lg:grid-cols-3'}">
			<label class="space-y-1">
				<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
					Default Branch (<code class="font-mono">init.defaultBranch</code>)
				</span>
				<input
					type="text"
					disabled={!isInstalled || saving}
					bind:value={draft.default_branch}
					placeholder="main"
					class="w-full rounded-xl border px-3 py-2 font-mono text-xs outline-none disabled:opacity-50"
					style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
				/>
				{#if !compact}
					<div class="flex flex-wrap gap-1 pt-0.5">
						{#each ['main', 'master', 'develop'] as branch}
							<button
								type="button"
								disabled={!isInstalled || saving}
								onclick={() => (draft.default_branch = branch)}
								class="rounded-md px-1.5 py-0.5 font-mono text-[10px] transition hover:opacity-85 disabled:opacity-40"
								style="background-color: {draft.default_branch === branch ? 'var(--accent-soft)' : 'var(--bg-app)'}; color: {draft.default_branch === branch ? 'var(--accent)' : 'var(--text-muted)'};"
							>
								{branch}
							</button>
						{/each}
					</div>
				{/if}
			</label>

			<label class="space-y-1">
				<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
					Line Endings (<code class="font-mono">core.autocrlf</code>)
				</span>
				<select
					disabled={!isInstalled || saving}
					bind:value={draft.core_autocrlf}
					class="w-full rounded-xl border px-3 py-2 text-xs outline-none disabled:opacity-50"
					style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
				>
					<option value="">Git Default (Unset)</option>
					<option value="input">input (macOS / Linux recommended)</option>
					<option value="true">true (Windows recommended)</option>
					<option value="false">false (No conversion)</option>
				</select>
			</label>

			{#if !compact}
				<label class="space-y-1">
					<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
						Pull Strategy (<code class="font-mono">pull.rebase</code>)
					</span>
					<select
						disabled={!isInstalled || saving}
						bind:value={draft.pull_rebase}
						class="w-full rounded-xl border px-3 py-2 text-xs outline-none disabled:opacity-50"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
					>
						<option value="">Git Default (Unset)</option>
						<option value="false">Merge (false)</option>
						<option value="true">Rebase (true)</option>
						<option value="merges">Rebase Merges (merges)</option>
					</select>
				</label>
			{/if}
		</div>

		{#if !compact}
			<!-- Workflow Toggles -->
			<div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
				<label
					class="flex cursor-pointer items-center justify-between gap-3 rounded-xl px-3.5 py-2.5 transition hover:opacity-90"
					style="background-color: var(--bg-app);"
				>
					<div>
						<div class="text-xs font-medium" style="color: var(--text-primary);">
							Auto-setup upstream on push
						</div>
						<div class="font-mono text-[10.5px]" style="color: var(--text-muted);">
							push.autoSetupRemote = true
						</div>
					</div>
					<input
						type="checkbox"
						disabled={!isInstalled || saving}
						bind:checked={draft.push_auto_setup_remote}
						class="h-4 w-4 shrink-0 cursor-pointer accent-[var(--accent)]"
					/>
				</label>

				<label
					class="flex cursor-pointer items-center justify-between gap-3 rounded-xl px-3.5 py-2.5 transition hover:opacity-90"
					style="background-color: var(--bg-app);"
				>
					<div>
						<div class="text-xs font-medium" style="color: var(--text-primary);">
							Prune deleted remote branches on fetch
						</div>
						<div class="font-mono text-[10.5px]" style="color: var(--text-muted);">
							fetch.prune = true
						</div>
					</div>
					<input
						type="checkbox"
						disabled={!isInstalled || saving}
						bind:checked={draft.fetch_prune}
						class="h-4 w-4 shrink-0 cursor-pointer accent-[var(--accent)]"
					/>
				</label>
			</div>

			<!-- Editor & Credential Helper -->
			<div class="border-t pt-4 space-y-3" style="border-color: var(--border-subtle);">
				<span class="block wb-kicker">Editor & Credentials</span>
				<div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
					<label class="space-y-1">
						<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
							Default Editor (<code class="font-mono">core.editor</code>)
						</span>
						<input
							type="text"
							disabled={!isInstalled || saving}
							bind:value={draft.core_editor}
							placeholder="code --wait"
							class="w-full rounded-xl border px-3 py-2 font-mono text-xs outline-none disabled:opacity-50"
							style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
						/>
						<div class="flex flex-wrap gap-1 pt-0.5">
							{#each editorPresets as preset}
								<button
									type="button"
									disabled={!isInstalled || saving}
									onclick={() => (draft.core_editor = preset)}
									class="rounded-md px-1.5 py-0.5 font-mono text-[10px] transition hover:opacity-85 disabled:opacity-40"
									style="background-color: {draft.core_editor === preset ? 'var(--accent-soft)' : 'var(--bg-app)'}; color: {draft.core_editor === preset ? 'var(--accent)' : 'var(--text-muted)'};"
								>
									{preset}
								</button>
							{/each}
						</div>
					</label>

					<label class="space-y-1">
						<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
							Credential Helper (<code class="font-mono">credential.helper</code>)
						</span>
						<input
							type="text"
							disabled={!isInstalled || saving}
							bind:value={draft.credential_helper}
							placeholder={credentialPresets[0]}
							class="w-full rounded-xl border px-3 py-2 font-mono text-xs outline-none disabled:opacity-50"
							style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
						/>
						<div class="flex flex-wrap gap-1 pt-0.5">
							{#each credentialPresets as helper}
								<button
									type="button"
									disabled={!isInstalled || saving}
									onclick={() => (draft.credential_helper = helper)}
									class="rounded-md px-1.5 py-0.5 font-mono text-[10px] transition hover:opacity-85 disabled:opacity-40"
									style="background-color: {draft.credential_helper === helper ? 'var(--accent-soft)' : 'var(--bg-app)'}; color: {draft.credential_helper === helper ? 'var(--accent)' : 'var(--text-muted)'};"
								>
									{helper}
								</button>
							{/each}
						</div>
					</label>
				</div>
			</div>

			<!-- Commit Signing -->
			<div class="border-t pt-4 space-y-3" style="border-color: var(--border-subtle);">
				<div class="flex items-center gap-1.5">
					<Key class="h-3.5 w-3.5" style="color: var(--text-muted);" />
					<span class="wb-kicker">Commit Signing (GPG / SSH)</span>
				</div>

				<div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
					<label
						class="flex cursor-pointer items-center justify-between gap-3 rounded-xl px-3.5 py-2.5"
						style="background-color: var(--bg-app);"
					>
						<div>
							<div class="text-xs font-medium" style="color: var(--text-primary);">
								Auto-sign commits
							</div>
							<div class="font-mono text-[10.5px]" style="color: var(--text-muted);">
								commit.gpgsign
							</div>
						</div>
						<input
							type="checkbox"
							disabled={!isInstalled || saving}
							bind:checked={draft.commit_gpgsign}
							class="h-4 w-4 shrink-0 cursor-pointer accent-[var(--accent)]"
						/>
					</label>

					<label class="space-y-1">
						<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
							Format (<code class="font-mono">gpg.format</code>)
						</span>
						<select
							disabled={!isInstalled || saving}
							bind:value={draft.gpg_format}
							class="w-full rounded-xl border px-3 py-2 text-xs outline-none disabled:opacity-50"
							style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
						>
							<option value="">Default (OpenPGP)</option>
							<option value="openpgp">openpgp (GPG)</option>
							<option value="ssh">ssh (SSH Key)</option>
							<option value="x509">x509 (S/MIME)</option>
						</select>
					</label>

					<label class="space-y-1">
						<span class="block text-[11px] font-medium" style="color: var(--text-secondary);">
							Signing Key (<code class="font-mono">user.signingkey</code>)
						</span>
						<input
							type="text"
							disabled={!isInstalled || saving}
							bind:value={draft.user_signingkey}
							placeholder={draft.gpg_format === 'ssh' ? '~/.ssh/id_ed25519.pub' : 'Key ID / fingerprint'}
							class="w-full rounded-xl border px-3 py-2 font-mono text-xs outline-none disabled:opacity-50"
							style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
						/>
					</label>
				</div>
			</div>
		{/if}
	</div>

	<!-- Footer Save Actions -->
	<div
		class="flex flex-wrap items-center justify-between gap-2 border-t pt-3.5"
		style="border-color: var(--border-subtle);"
	>
		<div class="flex flex-wrap items-center gap-2">
			<button
				type="button"
				disabled={!isInstalled || saving || !isDirty}
				onclick={handleSave}
				class="wb-btn-primary text-xs"
			>
				{#if saving}
					<Loader2 class="h-3.5 w-3.5 animate-spin" />
					Saving...
				{:else}
					Save Git Config
				{/if}
			</button>
			{#if isDirty}
				<button
					type="button"
					disabled={saving}
					onclick={resetDraft}
					class="wb-btn text-xs"
				>
					Reset
				</button>
			{/if}
		</div>

		{#if compact}
			<a
				href="/runtimes?tab=git"
				class="inline-flex items-center gap-1 text-xs font-medium transition hover:underline"
				style="color: var(--accent);"
			>
				All Git Options
				<ArrowRight class="h-3.5 w-3.5" />
			</a>
		{:else if isInstalled}
			<button
				type="button"
				onclick={() => (showAllEntries = !showAllEntries)}
				class="wb-btn text-xs"
			>
				{showAllEntries ? 'Hide' : 'Inspect'} All Entries ({wb.gitStatus?.entries.length ?? 0})
			</button>
		{/if}
	</div>

	<!-- Collapsible Raw / Custom Global Config Entries (Full mode only) -->
	{#if !compact && showAllEntries && isInstalled}
		<div
			class="rounded-xl border p-4 space-y-3"
			style="background-color: var(--bg-app); border-color: var(--border-subtle);"
		>
			<div class="flex flex-wrap items-center justify-between gap-2">
				<span class="wb-kicker">All Global Config Entries</span>
				<input
					type="search"
					bind:value={entriesFilter}
					placeholder="Filter keys or values..."
					class="w-52 rounded-lg border px-2.5 py-1 text-xs outline-none"
					style="background-color: var(--bg-surface); border-color: var(--border-subtle); color: var(--text-primary);"
				/>
			</div>

			<!-- Add Custom Entry -->
			<div class="flex flex-wrap items-center gap-2">
				<input
					type="text"
					disabled={customBusy}
					bind:value={customKey}
					placeholder="Key (e.g. alias.co or diff.colorMoved)"
					class="min-w-44 flex-1 rounded-lg border px-2.5 py-1.5 font-mono text-xs outline-none"
					style="background-color: var(--bg-surface); border-color: var(--border-subtle); color: var(--text-primary);"
				/>
				<input
					type="text"
					disabled={customBusy}
					bind:value={customValue}
					placeholder="Value"
					class="min-w-44 flex-1 rounded-lg border px-2.5 py-1.5 font-mono text-xs outline-none"
					style="background-color: var(--bg-surface); border-color: var(--border-subtle); color: var(--text-primary);"
				/>
				<button
					type="button"
					disabled={customBusy || !customKey.trim() || !customValue.trim()}
					onclick={handleAddCustomEntry}
					class="wb-btn-primary text-xs"
				>
					<Plus class="h-3.5 w-3.5" />
					Set Key
				</button>
			</div>

			{#if filteredEntries.length === 0}
				<div class="py-3 text-center font-mono text-xs" style="color: var(--text-muted);">
					No global Git config entries found.
				</div>
			{:else}
				<div
					class="max-h-56 divide-y overflow-y-auto rounded-lg border"
					style="border-color: var(--border-subtle); background-color: var(--bg-surface);"
				>
					{#each filteredEntries as entry, idx (`${entry.key}:${idx}`)}
						<div class="flex items-center justify-between gap-3 px-3 py-2 text-xs">
							<div class="min-w-0 flex-1 font-mono">
								<span class="font-semibold" style="color: var(--accent);">{entry.key}</span>
								<span class="mx-1.5" style="color: var(--text-muted);">=</span>
								<span class="selectable break-all" style="color: var(--text-primary);">{entry.value}</span>
							</div>
							<button
								type="button"
								disabled={customBusy}
								onclick={() => handleRemoveEntry(entry.key)}
								title="Unset {entry.key}"
								class="shrink-0 rounded-md p-1 transition hover:bg-[var(--danger-soft)] disabled:opacity-40"
								style="color: var(--danger);"
							>
								<Trash2 class="h-3.5 w-3.5" />
							</button>
						</div>
					{/each}
				</div>
			{/if}
		</div>
	{/if}
</section>
