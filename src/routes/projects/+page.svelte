<script lang="ts">
	import { goto } from '$app/navigation';
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import { formatBytes, formatIdleDays, formatRelativeTime, kindLabel } from '$lib/format';
	import TechIcon from '$lib/components/TechIcon.svelte';
	import type { GitHubRepo, ProjectInfo, ProjectKind } from '$lib/types';
	import {
		Search,
		FolderPlus,
		Terminal,
		ArrowUpRight,
		X,
		Folder,
		FolderOpen,
		Globe,
		GitBranch,
		GitFork,
		Star,
		Lock,
		Unlock,
		Download,
		ExternalLink,
		RefreshCw,
		CheckCircle2,
		Key,
		LogOut,
		Loader2,
		Sparkles,
		AlertTriangle
	} from 'lucide-svelte';

	let activeTab = $state<'local' | 'github'>('local');

	// --- Local Projects State ---
	let query = $state('');
	let kindFilter = $state<'all' | ProjectKind>('all');
	let workspaceFilter = $state<string>('all');

	const kindOrder: ProjectKind[] = ['laravel', 'sveltekit', 'flutter', 'rust', 'node', 'php'];

	function folderLabel(path: string): string {
		const parts = path.replace(/[/\\]+$/, '').split(/[/\\]/);
		return parts[parts.length - 1] || path;
	}

	function isInsideRoot(projectPath: string, root: string): boolean {
		const normRoot = root.replace(/[/\\]+$/, '');
		return (
			projectPath === normRoot ||
			projectPath.startsWith(`${normRoot}/`) ||
			projectPath.startsWith(`${normRoot}\\`)
		);
	}

	const sitesByPath = $derived(new Map((wb.config.sites ?? []).map((s) => [s.project_path, s])));

	const countsByRoot = $derived.by(() => {
		const map = new Map<string, number>();
		for (const root of wb.config.scan_roots) {
			let c = 0;
			for (const p of wb.projects) {
				if (isInsideRoot(p.path, root)) c++;
			}
			map.set(root, c);
		}
		return map;
	});

	const filtered = $derived.by(() => {
		const q = query.trim().toLowerCase();
		return wb.projects
			.filter((p) => {
				if (workspaceFilter !== 'all' && !isInsideRoot(p.path, workspaceFilter)) {
					return false;
				}
				if (q && !p.name.toLowerCase().includes(q) && !p.path.toLowerCase().includes(q)) {
					return false;
				}
				if (
					kindFilter !== 'all' &&
					p.kind !== kindFilter &&
					!p.secondary_kinds.includes(kindFilter)
				) {
					return false;
				}
				return true;
			})
			.sort((a, b) => a.name.localeCompare(b.name));
	});

	const grouped = $derived.by(() => {
		const map = new Map<ProjectKind, ProjectInfo[]>();
		for (const p of filtered) {
			const list = map.get(p.kind) ?? [];
			list.push(p);
			map.set(p.kind, list);
		}
		return kindOrder
			.filter((k) => map.has(k))
			.map((k) => ({ kind: k, projects: map.get(k)! }));
	});

	function openProjectDetail(path: string) {
		goto(`/projects/detail?path=${encodeURIComponent(path)}`);
	}

	// --- GitHub Repositories State ---
	let githubSearch = $state('');
	let githubOwnerFilter = $state<'all' | 'personal' | 'orgs'>('all');
	let githubStatusFilter = $state<'all' | 'not-cloned' | 'cloned'>('all');
	let githubLangFilter = $state<string>('all');

	let showTokenModal = $state(false);
	let tokenInput = $state('');
	let savingToken = $state(false);

	let cloneModalOpen = $state(false);
	let selectedRepoForClone = $state<GitHubRepo | null>(null);
	let cloneTargetParent = $state('');
	let cloneFolderName = $state('');
	let cloneUseSsh = $state(false);
	let cloningInProgress = $state(false);

	const gitInstalled = $derived(wb.gitStatus?.installed === true);
	const installableGit = $derived(
		wb.runtimes.find((r) => r.tool === 'git' && !r.is_external && r.available_on_platform) ?? null
	);
	const gitInstallProgress = $derived(
		installableGit ? wb.downloadProgress[`git:${installableGit.version}`] ?? null : null
	);

	const availableGitHubLanguages = $derived.by(() => {
		const set = new Set<string>();
		for (const r of wb.githubRepos) {
			if (r.language) set.add(r.language);
		}
		return Array.from(set).sort();
	});

	const filteredGitHubRepos = $derived.by(() => {
		const q = githubSearch.trim().toLowerCase();
		const userLogin = wb.githubStatus?.user_login?.toLowerCase() ?? '';

		return wb.githubRepos.filter((r) => {
			if (githubOwnerFilter === 'personal' && r.owner.toLowerCase() !== userLogin) {
				return false;
			}
			if (githubOwnerFilter === 'orgs' && r.owner.toLowerCase() === userLogin) {
				return false;
			}
			if (githubStatusFilter === 'cloned' && !r.is_cloned) {
				return false;
			}
			if (githubStatusFilter === 'not-cloned' && r.is_cloned) {
				return false;
			}
			if (githubLangFilter !== 'all' && r.language !== githubLangFilter) {
				return false;
			}
			if (q) {
				const nameMatch = r.name.toLowerCase().includes(q);
				const fullMatch = r.full_name.toLowerCase().includes(q);
				const descMatch = r.description?.toLowerCase().includes(q) ?? false;
				const langMatch = r.language?.toLowerCase().includes(q) ?? false;
				if (!nameMatch && !fullMatch && !descMatch && !langMatch) {
					return false;
				}
			}
			return true;
		});
	});

	function handleOpenCloneModal(repo: GitHubRepo) {
		selectedRepoForClone = repo;
		cloneTargetParent = wb.config.scan_roots[0] ?? '';
		cloneFolderName = repo.name;
		cloneUseSsh = false;
		cloneModalOpen = true;
		if (!wb.gitStatus || !wb.gitStatus.installed) {
			void wb.refreshGitStatus();
		}
	}

	async function handlePickCloneTargetParent() {
		const folder = await api.pickFolder();
		if (folder) {
			cloneTargetParent = folder;
		}
	}

	async function handleConfirmClone() {
		if (!selectedRepoForClone) return;
		cloningInProgress = true;
		try {
			const res = await wb.cloneGitHubRepo({
				repo_full_name: selectedRepoForClone.full_name,
				clone_url: selectedRepoForClone.clone_url,
				ssh_url: selectedRepoForClone.ssh_url,
				target_parent_dir: cloneTargetParent,
				custom_folder_name: cloneFolderName,
				use_ssh: cloneUseSsh
			});
			cloneModalOpen = false;
			openProjectDetail(res.project_path);
		} catch {
			// Toast handled in store
		} finally {
			cloningInProgress = false;
		}
	}

	async function handleSaveToken() {
		if (!tokenInput.trim()) return;
		savingToken = true;
		try {
			await wb.saveGitHubToken(tokenInput);
			showTokenModal = false;
			tokenInput = '';
		} catch {
			// Handled in store
		} finally {
			savingToken = false;
		}
	}

	function getLanguageColor(lang: string | null): string {
		switch (lang?.toLowerCase()) {
			case 'rust':
				return '#dea584';
			case 'php':
				return '#4F5D95';
			case 'typescript':
				return '#3178c6';
			case 'javascript':
				return '#f1e05a';
			case 'svelte':
				return '#ff3e00';
			case 'dart':
				return '#00B4AB';
			case 'python':
				return '#3572A5';
			case 'go':
				return '#00ADD8';
			case 'c++':
			case 'cpp':
				return '#f34b7d';
			case 'c':
				return '#555555';
			case 'html':
				return '#e34c26';
			case 'css':
				return '#563d7c';
			default:
				return 'var(--text-muted)';
		}
	}
</script>

<div class="mx-auto max-w-6xl space-y-6">
	<header
		class="flex flex-wrap items-center justify-between gap-4 border-b pb-4"
		style="border-color: var(--border-subtle);"
	>
		<div class="flex items-center gap-3">
			<h1 class="text-xl font-bold tracking-[-0.025em]" style="color: var(--text-primary);">
				Projects
			</h1>

			<!-- Local vs GitHub Tabs Switcher -->
			<div
				class="flex items-center rounded-xl p-1"
				style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle);"
			>
				<button
					type="button"
					onclick={() => (activeTab = 'local')}
					class="inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium transition"
					style="
						background-color: {activeTab === 'local' ? 'var(--bg-elevated)' : 'transparent'};
						color: {activeTab === 'local' ? 'var(--text-primary)' : 'var(--text-muted)'};
						box-shadow: {activeTab === 'local' ? '0 1px 2px rgba(0,0,0,0.1)' : 'none'};
					"
				>
					<Folder class="h-3.5 w-3.5" />
					<span>Local</span>
					<span class="rounded-full px-1.5 py-0.2 font-mono text-[10px]" style="background-color: var(--bg-surface); color: var(--text-muted);">
						{wb.projects.length}
					</span>
				</button>
				<button
					type="button"
					onclick={() => {
						activeTab = 'github';
						if (wb.githubRepos.length === 0 && wb.githubStatus?.connected) {
							wb.loadGitHubRepos();
						}
					}}
					class="inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs font-medium transition"
					style="
						background-color: {activeTab === 'github' ? 'var(--bg-elevated)' : 'transparent'};
						color: {activeTab === 'github' ? 'var(--text-primary)' : 'var(--text-muted)'};
						box-shadow: {activeTab === 'github' ? '0 1px 2px rgba(0,0,0,0.1)' : 'none'};
					"
				>
					<!-- GitHub Icon -->
					<svg class="h-3.5 w-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<path d="M15 22v-4a4.8 4.8 0 0 0-1-3.5c3 0 6-2 6-5.5.08-1.25-.27-2.48-1-3.5.28-1.15.28-2.35 0-3.5 0 0-1 0-3 1.5-2.64-.5-5.36-.5-8 0C6 2 5 2 5 2c-.3 1.15-.3 2.35 0 3.5A5.403 5.403 0 0 0 4 9c0 3.5 3 5.5 6 5.5-.39.49-.68 1.05-.85 1.65-.17.6-.22 1.23-.15 1.85v4" />
						<path d="M9 18c-4.51 2-5-2-7-2" />
					</svg>
					<span>GitHub</span>
					{#if wb.githubStatus?.connected}
						<span class="rounded-full px-1.5 py-0.2 font-mono text-[10px]" style="background-color: var(--bg-surface); color: var(--text-muted);">
							{wb.githubRepos.length > 0 ? wb.githubRepos.length : (wb.githubStatus.total_repos_count ?? '')}
						</span>
					{/if}
				</button>
			</div>
		</div>

		{#if activeTab === 'local'}
			<button type="button" onclick={() => wb.addWorkspaceFolder()} class="wb-btn-primary">
				<FolderPlus class="h-3.5 w-3.5" />
				Add Workspace Folder
			</button>
		{:else if wb.githubStatus?.connected}
			<div class="flex items-center gap-2">
				<button
					type="button"
					disabled={wb.loadingGitHub}
					onclick={() => wb.loadGitHubRepos()}
					class="wb-btn inline-flex items-center gap-1.5 text-xs"
					title="Refresh repositories list"
				>
					<RefreshCw class="h-3.5 w-3.5 {wb.loadingGitHub ? 'animate-spin' : ''}" />
					<span>Refresh</span>
				</button>
			</div>
		{/if}
	</header>

	<!-- ================= LOCAL TAB ================= -->
	{#if activeTab === 'local'}
		<!-- Multiple Workspace Folders Switcher -->
		{#if wb.config.scan_roots.length > 0}
			<div class="flex flex-wrap items-center gap-2">
				<button
					type="button"
					onclick={() => (workspaceFilter = 'all')}
					class="inline-flex items-center gap-1.5 rounded-full px-3.5 py-1.5 text-xs font-medium transition hover:bg-[var(--bg-surface-hover)]"
					style="
						background-color: {workspaceFilter === 'all' ? 'var(--accent-soft)' : 'var(--bg-elevated)'};
						color: {workspaceFilter === 'all' ? 'var(--accent)' : 'var(--text-secondary)'};
					"
				>
					<span>All Workspaces</span>
					<span class="font-mono text-[11px] opacity-75">
						{wb.projects.length}
					</span>
				</button>

				{#each wb.config.scan_roots as root (root)}
					{@const active = workspaceFilter === root}
					{@const count = countsByRoot.get(root) ?? 0}
					<div
						class="inline-flex items-center rounded-full transition"
						style="
							background-color: {active ? 'var(--accent-soft)' : 'var(--bg-elevated)'};
						"
					>
						<button
							type="button"
							title={root}
							onclick={() => (workspaceFilter = root)}
							class="inline-flex items-center gap-1.5 rounded-l-full py-1.5 pl-3.5 pr-2 text-xs font-medium"
							style="color: {active ? 'var(--accent)' : 'var(--text-secondary)'};"
						>
							<Folder class="h-3.5 w-3.5" style="color: {active ? 'var(--accent)' : 'var(--text-muted)'};" />
							<span>{folderLabel(root)}</span>
							<span class="font-mono text-[11px] opacity-75">
								{count}
							</span>
						</button>
						<button
							type="button"
							title="Remove workspace folder"
							onclick={() => {
								if (workspaceFilter === root) workspaceFilter = 'all';
								wb.removeWorkspaceFolder(root);
							}}
							class="mr-1 rounded-full p-1 transition hover:bg-[var(--bg-surface-hover)] hover:text-[var(--danger)]"
							style="color: var(--text-muted);"
						>
							<X class="h-3 w-3" />
						</button>
					</div>
				{/each}
			</div>
		{/if}

		{#if wb.config.scan_roots.length === 0}
			<div
				class="border p-12 text-center space-y-3 rounded-2xl"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
			>
				<div class="text-sm font-semibold" style="color: var(--text-primary);">
					No workspace folders added yet
				</div>
				<p class="mx-auto max-w-md text-xs" style="color: var(--text-secondary);">
					Add one or more workspace folders (e.g. <code class="font-mono">~/Projects/Work</code>,
					<code class="font-mono">~/Projects/Personal</code>) to group and configure your projects.
				</p>
				<button type="button" onclick={() => wb.addWorkspaceFolder()} class="wb-btn-primary">
					<FolderPlus class="h-3.5 w-3.5" />
					Add Workspace Folder
				</button>
			</div>
		{:else if wb.scanningProjects && wb.projects.length === 0}
			<div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
				{#each Array(6) as _}
					<div
						class="h-28 animate-pulse border p-4 rounded-xl"
						style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
					></div>
				{/each}
			</div>
		{:else}
			<!-- Search & Stack Filter Bar -->
			<div class="flex flex-wrap items-center gap-2.5">
				<div class="relative min-w-56 flex-1">
					<Search
						class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2"
						style="color: var(--text-muted);"
					/>
					<input
						type="search"
						bind:value={query}
						placeholder="Search {filtered.length} projects by name or path..."
						class="w-full py-2 pl-9 pr-3 text-xs outline-none rounded-xl"
						style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
					/>
				</div>
				<select
					bind:value={kindFilter}
					aria-label="Filter by app type"
					class="px-3 py-2 text-xs rounded-xl"
					style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
				>
					<option value="all">All App Types</option>
					<option value="laravel">Laravel</option>
					<option value="sveltekit">SvelteKit</option>
					<option value="flutter">Flutter</option>
					<option value="rust">Rust</option>
					<option value="node">Node</option>
					<option value="php">PHP</option>
				</select>
			</div>

			<!-- Grouped Project Grids -->
			{#if grouped.length === 0}
				<div
					class="border p-10 text-center font-mono text-xs rounded-2xl"
					style="background-color: var(--bg-surface); border-color: var(--border-subtle); color: var(--text-muted);"
				>
					NO PROJECTS MATCH THE CURRENT FILTER
				</div>
			{:else}
				<div class="space-y-7">
					{#each grouped as group (group.kind)}
						<section class="space-y-3">
							<div class="flex items-center justify-between border-b pb-2" style="border-color: var(--border-subtle);">
								<div class="flex items-center gap-2">
									<TechIcon
										name={group.kind}
										class="h-4 w-4"
									/>
									<h2 class="font-mono text-xs font-semibold uppercase tracking-[0.1em]" style="color: var(--text-primary);">
										{kindLabel(group.kind)}
									</h2>
									<span class="font-mono text-[11px]" style="color: var(--text-muted);">
										({group.projects.length})
									</span>
								</div>
							</div>

							<div class="wb-grid-cards">
								{#each group.projects as project (project.path)}
									{@const site = sitesByPath.get(project.path)}
									<div
										class="group relative flex flex-col justify-between border p-4 transition duration-150 rounded-2xl cursor-pointer"
										style="
											background-color: var(--bg-surface);
											border-color: var(--border-subtle);
										"
										role="button"
										tabindex="0"
										onclick={() => openProjectDetail(project.path)}
										onkeydown={(e) => {
											if (e.key === 'Enter') openProjectDetail(project.path);
										}}
									>
										<div class="space-y-2.5">
											<div class="flex items-start justify-between gap-2">
												<div class="min-w-0 flex-1">
													<div class="flex items-center gap-2">
														<h3
															class="truncate text-sm font-semibold tracking-tight transition group-hover:text-[var(--accent)]"
															style="color: var(--text-primary);"
														>
															{project.name}
														</h3>
														{#if project.hibernated}
															<span
																class="shrink-0 rounded px-1.5 py-0.5 font-mono text-[10px] font-medium"
																style="background-color: var(--warning-soft); color: var(--warning);"
															>
																Sleeping
															</span>
														{/if}
													</div>
													<p
														class="mt-0.5 truncate font-mono text-[11px]"
														style="color: var(--text-muted);"
														title={project.path}
													>
														{project.path}
													</p>
												</div>

												<div
													class="flex h-7 w-7 shrink-0 items-center justify-center rounded-lg border opacity-0 transition group-hover:opacity-100"
													style="background-color: var(--bg-elevated); border-color: var(--border-subtle); color: var(--text-secondary);"
												>
													<ArrowUpRight class="h-3.5 w-3.5" />
												</div>
											</div>

											<!-- Linked Domain Badge -->
											{#if site}
												<div class="flex min-w-0 items-center gap-1.5 pt-0.5">
													<span
														class="inline-flex min-w-0 max-w-full items-center gap-1 rounded-full px-2 py-0.5 font-mono text-[11px] font-medium transition"
														style="background-color: var(--accent-soft); color: var(--accent);"
													>
														<Globe class="h-3 w-3 shrink-0" />
														<span class="truncate">{site.domain}</span>
													</span>
													{#if site.https}
														<span
															class="inline-flex shrink-0 items-center text-[var(--success)]"
															title="HTTPS enabled"
															aria-label="HTTPS enabled"
														>
															<Lock class="h-3 w-3" />
														</span>
													{/if}
												</div>
											{/if}
										</div>

										<div
											class="mt-4 flex items-center justify-between border-t pt-2.5 font-mono text-[11px]"
											style="border-color: var(--border-subtle); color: var(--text-muted);"
										>
											<div class="flex items-center gap-1.5">
												<span>
													{#if project.hibernated}
														Saved {formatBytes(project.total_reclaimable_bytes)}
													{:else if project.total_reclaimable_bytes > 0}
														{formatBytes(project.total_reclaimable_bytes)}
													{:else}
														Clean
													{/if}
												</span>
												<span class="opacity-50">·</span>
												<span class="shrink-0">{formatIdleDays(project.idle_days)}</span>
											</div>

											<div class="flex items-center gap-1">
												<button
													type="button"
													title="Reveal in Folder"
													onclick={(e) => {
														e.stopPropagation();
														api.revealInFileManager(project.path);
													}}
													class="flex h-6 w-6 items-center justify-center rounded border border-transparent transition hover:border-[var(--border-subtle)] hover:bg-[var(--bg-elevated)] hover:text-[var(--text-primary)]"
													style="color: var(--text-muted);"
												>
													<FolderOpen class="h-3.5 w-3.5" />
												</button>
												<button
													type="button"
													title="Open in Terminal"
													onclick={(e) => {
														e.stopPropagation();
														api.openInTerminal(project.path);
													}}
													class="flex h-6 w-6 items-center justify-center rounded border border-transparent transition hover:border-[var(--border-subtle)] hover:bg-[var(--bg-elevated)] hover:text-[var(--text-primary)]"
													style="color: var(--text-muted);"
												>
													<Terminal class="h-3.5 w-3.5" />
												</button>
											</div>
										</div>
									</div>
								{/each}
							</div>
						</section>
					{/each}
				</div>
			{/if}
		{/if}

	<!-- ================= GITHUB TAB ================= -->
	{:else}
		{#if !wb.githubStatus?.connected}
			<!-- Connect GitHub Card -->
			<div
				class="rounded-3xl border p-8 sm:p-12 text-center max-w-xl mx-auto space-y-6 shadow-sm"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
			>
				<div class="mx-auto flex h-14 w-14 items-center justify-center rounded-2xl" style="background-color: var(--accent-soft); color: var(--accent);">
					<svg class="h-7 w-7" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
						<path d="M15 22v-4a4.8 4.8 0 0 0-1-3.5c3 0 6-2 6-5.5.08-1.25-.27-2.48-1-3.5.28-1.15.28-2.35 0-3.5 0 0-1 0-3 1.5-2.64-.5-5.36-.5-8 0C6 2 5 2 5 2c-.3 1.15-.3 2.35 0 3.5A5.403 5.403 0 0 0 4 9c0 3.5 3 5.5 6 5.5-.39.49-.68 1.05-.85 1.65-.17.6-.22 1.23-.15 1.85v4" />
						<path d="M9 18c-4.51 2-5-2-7-2" />
					</svg>
				</div>

				<div class="space-y-2">
					<h2 class="text-lg font-bold" style="color: var(--text-primary);">
						Connect your GitHub Account
					</h2>
					<p class="text-xs leading-relaxed max-w-md mx-auto" style="color: var(--text-secondary);">
						Seamlessly browse your personal and organization repositories, view which projects are cloned locally, and clone new ones into your workspace with 1 click.
					</p>
				</div>

				<div class="space-y-3 pt-2">
					<button
						type="button"
						onclick={() => (showTokenModal = true)}
						class="wb-btn-primary w-full justify-center py-2.5 text-xs font-semibold"
					>
						<Key class="h-3.5 w-3.5" />
						Connect with Personal Access Token
					</button>
				</div>

				<p class="text-[11px]" style="color: var(--text-muted);">
					Workbench only requires repository read permissions and never stores your credentials on external servers.
				</p>
			</div>
		{:else}
			<!-- Connected GitHub Header Profile Bar -->
			<div
				class="flex flex-wrap items-center justify-between gap-4 p-4 rounded-2xl border"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
			>
				<div class="flex items-center gap-3">
					{#if wb.githubStatus.user_avatar}
						<img
							src={wb.githubStatus.user_avatar}
							alt={wb.githubStatus.user_login ?? 'GitHub User'}
							class="h-10 w-10 rounded-full border"
							style="border-color: var(--border-subtle);"
						/>
					{:else}
						<div class="flex h-10 w-10 items-center justify-center rounded-full bg-[var(--bg-elevated)] text-[var(--accent)]">
							<svg class="h-5 w-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
								<path d="M15 22v-4a4.8 4.8 0 0 0-1-3.5c3 0 6-2 6-5.5.08-1.25-.27-2.48-1-3.5.28-1.15.28-2.35 0-3.5 0 0-1 0-3 1.5-2.64-.5-5.36-.5-8 0C6 2 5 2 5 2c-.3 1.15-.3 2.35 0 3.5A5.403 5.403 0 0 0 4 9c0 3.5 3 5.5 6 5.5-.39.49-.68 1.05-.85 1.65-.17.6-.22 1.23-.15 1.85v4" />
								<path d="M9 18c-4.51 2-5-2-7-2" />
							</svg>
						</div>
					{/if}

					<div>
						<div class="flex items-center gap-2">
							<span class="text-sm font-bold" style="color: var(--text-primary);">
								{wb.githubStatus.user_name ?? wb.githubStatus.user_login}
							</span>
							<span class="font-mono text-xs" style="color: var(--text-muted);">
								@{wb.githubStatus.user_login}
							</span>
						</div>
						<div class="flex items-center gap-2 mt-0.5">
							<span
								class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
								style="background-color: var(--accent-soft); color: var(--accent);"
							>
								Personal Access Token
							</span>
							{#if wb.githubStatus.total_repos_count}
								<span class="text-[11px] font-mono" style="color: var(--text-muted);">
									{wb.githubStatus.total_repos_count} repositories
								</span>
							{/if}
						</div>
					</div>
				</div>

				<div class="flex items-center gap-2">
					<button
						type="button"
						onclick={() => (showTokenModal = true)}
						class="wb-btn text-xs"
						title="Update or change token"
					>
						<Key class="h-3 w-3" />
						Change Token
					</button>
					<button
						type="button"
						onclick={() => wb.disconnectGitHub()}
						class="wb-btn text-xs hover:text-[var(--danger)]"
						title="Disconnect GitHub"
					>
						<LogOut class="h-3 w-3" />
						Disconnect
					</button>
				</div>
			</div>

			<!-- GitHub Filters & Search Bar -->
			<div class="flex flex-wrap items-center gap-2.5">
				<div class="relative min-w-56 flex-1">
					<Search
						class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2"
						style="color: var(--text-muted);"
					/>
					<input
						type="search"
						bind:value={githubSearch}
						placeholder="Search {wb.githubRepos.length} repositories by name, owner, description, or language..."
						class="w-full py-2 pl-9 pr-3 text-xs outline-none rounded-xl"
						style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
					/>
				</div>

				<select
					bind:value={githubOwnerFilter}
					aria-label="Filter by owner"
					class="px-3 py-2 text-xs rounded-xl"
					style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
				>
					<option value="all">All Ownership</option>
					<option value="personal">Personal Repos</option>
					<option value="orgs">Organizations</option>
				</select>

				<select
					bind:value={githubStatusFilter}
					aria-label="Filter by clone status"
					class="px-3 py-2 text-xs rounded-xl"
					style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
				>
					<option value="all">All Status</option>
					<option value="not-cloned">Not Cloned</option>
					<option value="cloned">Cloned Locally</option>
				</select>

				{#if availableGitHubLanguages.length > 0}
					<select
						bind:value={githubLangFilter}
						aria-label="Filter by language"
						class="px-3 py-2 text-xs rounded-xl"
						style="background-color: var(--bg-surface); border: 1px solid var(--border-subtle); color: var(--text-primary);"
					>
						<option value="all">All Languages</option>
						{#each availableGitHubLanguages as lang (lang)}
							<option value={lang}>{lang}</option>
						{/each}
					</select>
				{/if}
			</div>

			<!-- Repositories Grid -->
			{#if wb.loadingGitHub && wb.githubRepos.length === 0}
				<div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
					{#each Array(6) as _}
						<div
							class="h-36 animate-pulse border p-4 rounded-2xl"
							style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
						></div>
					{/each}
				</div>
			{:else if filteredGitHubRepos.length === 0}
				<div
					class="border p-12 text-center font-mono text-xs rounded-2xl"
					style="background-color: var(--bg-surface); border-color: var(--border-subtle); color: var(--text-muted);"
				>
					NO REPOSITORIES MATCH THE CURRENT FILTER
				</div>
			{:else}
				<div class="wb-grid-cards">
					{#each filteredGitHubRepos as repo (repo.id)}
						<div
							class="flex flex-col justify-between border p-4.5 rounded-2xl transition duration-150 space-y-3.5"
							style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
						>
							<div class="space-y-2">
								<div class="flex items-start justify-between gap-2">
									<div class="min-w-0 flex-1">
										<div class="flex items-center gap-1.5 flex-wrap">
											<span class="truncate text-sm font-bold tracking-tight" style="color: var(--text-primary);" title={repo.full_name}>
												{repo.name}
											</span>
											{#if repo.owner.toLowerCase() !== wb.githubStatus?.user_login?.toLowerCase()}
												<span class="font-mono text-[10px] rounded px-1.5 py-0.2" style="background-color: var(--bg-elevated); color: var(--text-muted);">
													{repo.owner}
												</span>
											{/if}
										</div>

										<div class="flex items-center gap-1.5 mt-1 flex-wrap">
											{#if repo.is_private}
												<span
													class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: color-mix(in srgb, var(--warning) 14%, transparent); color: var(--warning);"
												>
													<Lock class="h-2.5 w-2.5" />
													Private
												</span>
											{:else}
												<span
													class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: color-mix(in srgb, var(--text-muted) 16%, transparent); color: var(--text-secondary);"
												>
													<Unlock class="h-2.5 w-2.5" />
													Public
												</span>
											{/if}

											{#if repo.is_fork}
												<span
													class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: var(--bg-elevated); color: var(--text-muted);"
												>
													<GitFork class="h-2.5 w-2.5" />
													Fork
												</span>
											{/if}

											{#if repo.is_cloned}
												<span
													class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: color-mix(in srgb, var(--success) 16%, transparent); color: var(--success);"
												>
													<CheckCircle2 class="h-2.5 w-2.5" />
													Cloned
												</span>
											{/if}
										</div>
									</div>

									<div class="flex items-center gap-1 shrink-0">
										{#if repo.stars_count > 0}
											<span class="inline-flex items-center gap-1 font-mono text-[11px]" style="color: var(--text-muted);">
												<Star class="h-3 w-3 fill-amber-400 text-amber-400" />
												{repo.stars_count}
											</span>
										{/if}
										<button
											type="button"
											title="View on GitHub"
											onclick={() => api.openExternalUrl(repo.html_url)}
											class="p-1.5 rounded-lg text-[var(--text-muted)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-elevated)] transition"
										>
											<ExternalLink class="h-3.5 w-3.5" />
										</button>
									</div>
								</div>

								<!-- Description -->
								<p class="text-xs leading-relaxed line-clamp-2" style="color: var(--text-secondary);">
									{repo.description || 'No description provided.'}
								</p>
							</div>

							<!-- Meta & Actions -->
							<div class="space-y-3 pt-1 border-t" style="border-color: var(--border-subtle);">
								<div class="flex items-center justify-between text-[11px] font-mono" style="color: var(--text-muted);">
									<div class="flex items-center gap-2">
										{#if repo.language}
											<span class="inline-flex items-center gap-1.5">
												<span class="h-2 w-2 rounded-full" style="background-color: {getLanguageColor(repo.language)};"></span>
												<span>{repo.language}</span>
											</span>
											<span>·</span>
										{/if}
										<span class="inline-flex items-center gap-1">
											<GitBranch class="h-3 w-3" />
											{repo.default_branch}
										</span>
									</div>
									<span>{formatRelativeTime(repo.updated_at)}</span>
								</div>

								<div class="flex items-center justify-between gap-2 pt-1">
									{#if repo.is_cloned && repo.local_path}
										<div class="flex items-center gap-1.5">
											<button
												type="button"
												onclick={() => openProjectDetail(repo.local_path!)}
												class="wb-btn-primary py-1.5 px-3 text-xs"
											>
												<ArrowUpRight class="h-3.5 w-3.5" />
												Open Project
											</button>
											<button
												type="button"
												title="Reveal in Finder / Explorer"
												onclick={() => api.revealInFileManager(repo.local_path!)}
												class="wb-btn p-1.5"
											>
												<FolderOpen class="h-3.5 w-3.5" />
											</button>
											<button
												type="button"
												title="Open in Terminal"
												onclick={() => api.openInTerminal(repo.local_path!)}
												class="wb-btn p-1.5"
											>
												<Terminal class="h-3.5 w-3.5" />
											</button>
										</div>
									{:else}
										<button
											type="button"
											onclick={() => handleOpenCloneModal(repo)}
											disabled={wb.cloningRepoFullName === repo.full_name}
											class="wb-btn-primary w-full justify-center py-1.5 text-xs font-semibold"
										>
											{#if wb.cloningRepoFullName === repo.full_name}
												<Loader2 class="h-3.5 w-3.5 animate-spin" />
												<span>Cloning...</span>
											{:else}
												<Download class="h-3.5 w-3.5" />
												<span>Clone Project</span>
											{/if}
										</button>
									{/if}
								</div>
							</div>
						</div>
					{/each}
				</div>
			{/if}
		{/if}
	{/if}
</div>

<!-- ================= CLONE MODAL ================= -->
{#if cloneModalOpen && selectedRepoForClone}
	<div class="fixed inset-0 z-50 flex items-center justify-center p-4 bg-black/60 backdrop-blur-sm">
		<div
			class="w-full max-w-lg rounded-3xl border p-6 space-y-5 shadow-2xl"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			<div class="flex items-start justify-between gap-3 border-b pb-4" style="border-color: var(--border-subtle);">
				<div>
					<h3 class="text-base font-bold" style="color: var(--text-primary);">
						Clone {selectedRepoForClone.full_name}
					</h3>
					<p class="text-xs mt-0.5" style="color: var(--text-secondary);">
						Clone this repository into your local Workbench workspace.
					</p>
				</div>
				<button
					type="button"
					onclick={() => (cloneModalOpen = false)}
					class="p-1 rounded-full text-[var(--text-muted)] hover:text-[var(--text-primary)]"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="space-y-4">
				<!-- Destination Workspace Folder -->
				<div class="space-y-1.5">
					<label for="clone-target" class="block text-xs font-semibold" style="color: var(--text-primary);">
						Destination Workspace Folder
					</label>
					<div class="flex items-center gap-2">
						{#if wb.config.scan_roots.length > 0}
							<select
								id="clone-target"
								bind:value={cloneTargetParent}
								class="flex-1 py-2 px-3 text-xs rounded-xl"
								style="background-color: var(--bg-app); border: 1px solid var(--border-subtle); color: var(--text-primary);"
							>
								{#each wb.config.scan_roots as root (root)}
									<option value={root}>{root}</option>
								{/each}
								{#if cloneTargetParent && !wb.config.scan_roots.includes(cloneTargetParent)}
									<option value={cloneTargetParent}>{cloneTargetParent}</option>
								{/if}
							</select>
						{:else}
							<input
								id="clone-target"
								type="text"
								bind:value={cloneTargetParent}
								placeholder="/path/to/workspace"
								class="flex-1 py-2 px-3 text-xs rounded-xl font-mono"
								style="background-color: var(--bg-app); border: 1px solid var(--border-subtle); color: var(--text-primary);"
							/>
						{/if}
						<button
							type="button"
							onclick={handlePickCloneTargetParent}
							class="wb-btn text-xs py-2 px-3"
							title="Pick directory"
						>
							<FolderOpen class="h-3.5 w-3.5" />
							<span>Browse...</span>
						</button>
					</div>
				</div>

				<!-- Folder Name -->
				<div class="space-y-1.5">
					<label for="clone-folder" class="block text-xs font-semibold" style="color: var(--text-primary);">
						Local Folder Name
					</label>
					<input
						id="clone-folder"
						type="text"
						bind:value={cloneFolderName}
						class="w-full py-2 px-3 text-xs rounded-xl font-mono"
						style="background-color: var(--bg-app); border: 1px solid var(--border-subtle); color: var(--text-primary);"
					/>
				</div>

				<!-- Path Preview -->
				<div
					class="p-3 rounded-xl font-mono text-[11px] break-all"
					style="background-color: var(--bg-app); color: var(--text-muted);"
				>
					<span class="text-[var(--text-secondary)]">Destination path:</span><br />
					<span class="text-[var(--accent)]">{cloneTargetParent.replace(/[/\\]+$/, '')}/{cloneFolderName}</span>
				</div>

				<!-- Protocol Options -->
				<div class="flex items-center gap-4 text-xs">
					<span class="font-semibold" style="color: var(--text-primary);">Protocol:</span>
					<label class="inline-flex items-center gap-1.5 cursor-pointer" style="color: var(--text-secondary);">
						<input type="radio" bind:group={cloneUseSsh} value={false} class="accent-[var(--accent)]" />
						<span>HTTPS</span>
					</label>
					<label class="inline-flex items-center gap-1.5 cursor-pointer" style="color: var(--text-secondary);">
						<input type="radio" bind:group={cloneUseSsh} value={true} class="accent-[var(--accent)]" />
						<span>SSH</span>
					</label>
				</div>

				<!-- Git Availability / Identity Status -->
				{#if wb.gitStatus && !gitInstalled}
					<div
						class="flex flex-wrap items-center justify-between gap-2.5 rounded-xl border p-3 text-xs"
						style="background-color: color-mix(in srgb, var(--warning) 10%, var(--bg-app)); border-color: color-mix(in srgb, var(--warning) 35%, var(--border-subtle)); color: var(--text-primary);"
					>
						<div class="flex items-start gap-2 min-w-0 flex-1">
							<AlertTriangle class="mt-0.5 h-4 w-4 shrink-0" style="color: var(--warning);" />
							<div>
								<div class="font-semibold">Git is not installed</div>
								<p class="text-[11px]" style="color: var(--text-secondary);">
									Install Git to clone repositories from GitHub.
								</p>
							</div>
						</div>
						{#if installableGit}
							<button
								type="button"
								disabled={Boolean(gitInstallProgress)}
								onclick={() => wb.installRuntime('git', installableGit.version)}
								class="wb-btn-primary shrink-0 py-1.5 px-3 text-xs"
							>
								{#if gitInstallProgress}
									<Loader2 class="h-3.5 w-3.5 animate-spin" />
									<span>{gitInstallProgress.percent}%</span>
								{:else}
									<Download class="h-3.5 w-3.5" />
									<span>Install Git</span>
								{/if}
							</button>
						{:else}
							<button
								type="button"
								onclick={() => {
									cloneModalOpen = false;
									void goto('/runtimes?tab=git');
								}}
								class="wb-btn-primary shrink-0 py-1.5 px-3 text-xs"
							>
								Install in Runtimes
							</button>
						{/if}
					</div>
				{:else if wb.gitStatus && gitInstalled && (!wb.gitStatus.config.user_name || !wb.gitStatus.config.user_email)}
					<div
						class="flex items-center justify-between gap-2 rounded-xl px-3 py-2 text-[11px]"
						style="background-color: var(--bg-app); color: var(--text-secondary);"
					>
						<span>Git identity (<code class="font-mono">user.name</code> / <code class="font-mono">user.email</code>) is not configured yet.</span>
						<button
							type="button"
							onclick={() => {
								cloneModalOpen = false;
								void goto('/runtimes?tab=git');
							}}
							class="shrink-0 font-semibold hover:underline"
							style="color: var(--accent);"
						>
							Configure Git
						</button>
					</div>
				{/if}
			</div>

			<div class="flex items-center justify-end gap-2 border-t pt-4" style="border-color: var(--border-subtle);">
				<button
					type="button"
					disabled={cloningInProgress}
					onclick={() => (cloneModalOpen = false)}
					class="wb-btn text-xs"
				>
					Cancel
				</button>
				<button
					type="button"
					disabled={cloningInProgress || !cloneTargetParent.trim() || !cloneFolderName.trim() || (wb.gitStatus != null && !gitInstalled)}
					onclick={handleConfirmClone}
					class="wb-btn-primary text-xs font-semibold"
				>
					{#if cloningInProgress}
						<Loader2 class="h-3.5 w-3.5 animate-spin" />
						<span>Cloning Repository...</span>
					{:else}
						<Download class="h-3.5 w-3.5" />
						<span>Clone & Open Project</span>
					{/if}
				</button>
			</div>
		</div>
	</div>
{/if}

<!-- ================= TOKEN CONFIG MODAL ================= -->
{#if showTokenModal}
	<div class="fixed inset-0 z-50 flex items-center justify-center p-4 bg-black/60 backdrop-blur-sm">
		<div
			class="w-full max-w-md rounded-3xl border p-6 space-y-5 shadow-2xl"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			<div class="flex items-start justify-between gap-3 border-b pb-4" style="border-color: var(--border-subtle);">
				<div>
					<h3 class="text-base font-bold" style="color: var(--text-primary);">
						GitHub Personal Access Token
					</h3>
					<p class="text-xs mt-0.5" style="color: var(--text-secondary);">
						Authenticate with a GitHub PAT to access your private and organization repositories.
					</p>
				</div>
				<button
					type="button"
					onclick={() => (showTokenModal = false)}
					class="p-1 rounded-full text-[var(--text-muted)] hover:text-[var(--text-primary)]"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="space-y-3">
				<div class="space-y-1.5">
					<label for="token-input" class="block text-xs font-semibold" style="color: var(--text-primary);">
						Personal Access Token
					</label>
					<input
						id="token-input"
						type="password"
						bind:value={tokenInput}
						placeholder="ghp_... or github_pat_..."
						class="w-full py-2.5 px-3 text-xs rounded-xl font-mono"
						style="background-color: var(--bg-app); border: 1px solid var(--border-subtle); color: var(--text-primary);"
					/>
				</div>

				<div class="text-[11px] space-y-1" style="color: var(--text-muted);">
					<p>Requires read access to <code class="font-mono">repo</code> scope.</p>
					<button
						type="button"
						onclick={() => api.openExternalUrl('https://github.com/settings/tokens/new?scopes=repo&description=Workbench+Desktop')}
						class="inline-flex items-center gap-1 text-[var(--accent)] hover:underline"
					>
						<span>Generate Token on GitHub</span>
						<ExternalLink class="h-3 w-3" />
					</button>
				</div>
			</div>

			<div class="flex items-center justify-end gap-2 border-t pt-4" style="border-color: var(--border-subtle);">
				<button
					type="button"
					disabled={savingToken}
					onclick={() => (showTokenModal = false)}
					class="wb-btn text-xs"
				>
					Cancel
				</button>
				<button
					type="button"
					disabled={savingToken || !tokenInput.trim()}
					onclick={handleSaveToken}
					class="wb-btn-primary text-xs font-semibold"
				>
					{#if savingToken}
						<Loader2 class="h-3.5 w-3.5 animate-spin" />
						<span>Verifying...</span>
					{:else}
						<CheckCircle2 class="h-3.5 w-3.5" />
						<span>Verify & Save</span>
					{/if}
				</button>
			</div>
		</div>
	</div>
{/if}
