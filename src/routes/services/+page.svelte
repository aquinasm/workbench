<script lang="ts">
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import { formatBytes } from '$lib/format';
	import TechIcon from '$lib/components/TechIcon.svelte';
	import LogViewer from '$lib/components/LogViewer.svelte';
	import {
		Play,
		Square,
		Download,
		Trash2,
		ExternalLink,
		Terminal,
		RefreshCw,
		RotateCw,
		FileCode2,
		X,
		ArrowUpCircle,
		Layers,
		EyeOff,
		Eye,
		CheckCircle2
	} from 'lucide-svelte';

	let selectedLogServiceId = $state<string | null>(null);
	let expandedVersionsServiceId = $state<string | null>(null);
	let logSourcePath = $state<string | null>(null);
	let fetchedLogLines = $state<string[]>([]);
	let loadingLogs = $state(false);
	let portDrafts = $state<Record<string, number>>({});
	let bulkBusy = $state(false);

	// Webserver generated config preview (read-only)
	let previewServer = $state<'caddy' | 'apache' | null>(null);
	let previewContent = $state('');

	let logsReqSeq = 0;
	let previewReqSeq = 0;

	async function openServiceLogs(serviceId: string) {
		if (selectedLogServiceId === serviceId) {
			selectedLogServiceId = null;
			return;
		}
		selectedLogServiceId = serviceId;
		await refreshSelectedLogs(serviceId);
	}

	async function refreshSelectedLogs(serviceId: string) {
		const seq = ++logsReqSeq;
		loadingLogs = true;
		try {
			const res = await api.getServiceLogs(serviceId);
			if (seq !== logsReqSeq) return;
			logSourcePath = res.source_path;
			fetchedLogLines = res.lines;
		} catch (e) {
			if (seq !== logsReqSeq) return;
			wb.showToast(`Failed loading logs: ${e}`, 'error');
		} finally {
			if (seq === logsReqSeq) {
				loadingLogs = false;
			}
		}
	}

	const enabledServices = $derived(wb.services.filter((s) => !s.disabled));
	const disabledServices = $derived(wb.services.filter((s) => s.disabled));

	const managedRunningCount = $derived(
		enabledServices.filter((s) => s.status === 'running').length
	);

	const startableCount = $derived(
		enabledServices.filter((s) => s.installed_managed && s.status === 'stopped').length
	);

	const activeLogService = $derived(
		wb.services.find((s) => s.id === selectedLogServiceId) ?? null
	);

	const combinedLogLines = $derived.by(() => {
		if (!activeLogService) return [];
		const live = wb.serviceLogs[activeLogService.id] ?? [];
		if (fetchedLogLines.length === 0) return live.length > 0 ? live : activeLogService.logs;
		if (live.length === 0) return fetchedLogLines;
		return [...fetchedLogLines, ...live].slice(-300);
	});

	function getPort(id: string, fallback: number): number {
		return portDrafts[id] ?? fallback;
	}

	async function openConfigPreview(server: 'caddy' | 'apache') {
		if (previewServer === server) {
			previewServer = null;
			return;
		}
		const seq = ++previewReqSeq;
		previewServer = server;
		try {
			const content = await api.previewWebserverConfig(server);
			if (seq !== previewReqSeq) return;
			previewContent = content;
		} catch (e) {
			if (seq !== previewReqSeq) return;
			previewContent = `Error generating config: ${e}`;
		}
	}
</script>

<div class="mx-auto max-w-6xl space-y-6">
	<header class="flex flex-wrap items-end justify-between gap-3 border-b pb-4" style="border-color: var(--border-subtle);">
		<div>
			<h1 class="text-xl font-bold tracking-[-0.025em]" style="color: var(--text-primary);">
				Services
			</h1>
		</div>
		<div class="flex flex-wrap items-center gap-2">
			<button
				type="button"
				disabled={bulkBusy || startableCount === 0}
				title={startableCount === 0 ? 'No stopped installed services to start' : `Start ${startableCount} installed service(s)`}
				onclick={async () => {
					bulkBusy = true;
					await wb.startAllServices();
					bulkBusy = false;
				}}
				class="wb-btn-primary"
			>
				<Play class="h-3.5 w-3.5" />
				Start All{startableCount > 0 ? ` (${startableCount})` : ''}
			</button>
			<button
				type="button"
				disabled={bulkBusy || managedRunningCount === 0}
				title={managedRunningCount === 0 ? 'No running managed services to stop' : `Stop ${managedRunningCount} running service(s)`}
				onclick={async () => {
					bulkBusy = true;
					await wb.stopAllServices();
					bulkBusy = false;
				}}
				class="wb-btn-danger"
			>
				<Square class="h-3.5 w-3.5" />
				Stop All ({managedRunningCount})
			</button>
			<button
				type="button"
				disabled={wb.loadingServices || wb.syncingCatalog}
				onclick={() => wb.refreshCatalog(true)}
				class="wb-btn"
			>
				<RefreshCw class="h-3.5 w-3.5 {wb.loadingServices || wb.syncingCatalog ? 'animate-spin' : ''}" />
				Refresh
			</button>
		</div>
	</header>

	<!-- Services Cards -->
	<section class="wb-grid-services">
		{#each enabledServices as svc (svc.id)}
			{@const isRunning = svc.status === 'running' || svc.status === 'external_running'}
			{@const isExtRunning = svc.status === 'external_running'}
			{@const prog = wb.serviceProgress[svc.id]}
			{@const canRun = svc.installed_managed || (svc.id !== 'phpmyadmin' && !!svc.host_binary)}
			{@const versionsOpen = expandedVersionsServiceId === svc.id}
			<div
				class="flex flex-col justify-between rounded-[14px] p-4 space-y-4"
				style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
			>
				<div class="flex items-start justify-between gap-3">
					<div class="flex items-start gap-3 min-w-0">
						<div
							class="mt-0.5 flex h-10 w-10 shrink-0 items-center justify-center rounded-[10px]"
							style="background-color: var(--bg-elevated);"
						>
							<TechIcon name={svc.id} class="h-5 w-5" />
						</div>
						<div class="min-w-0">
							<div class="flex flex-wrap items-center gap-1.5">
								<span class="text-sm font-semibold" style="color: var(--text-primary);">
									{svc.name}
								</span>
								{#if svc.installed_versions.length > 1}
									<select
										aria-label="Switch {svc.name} version"
										value={svc.active_version ?? svc.version}
										disabled={!!prog}
										onchange={(e) =>
											wb.switchServiceVersion(svc.id, (e.currentTarget as HTMLSelectElement).value)}
										class="rounded-full px-2 py-0.5 font-mono text-[10.5px] cursor-pointer"
										style="background-color: var(--bg-elevated); color: var(--text-primary); border: 1px solid var(--border-subtle);"
									>
										{#each svc.installed_versions as ver (ver)}
											<option value={ver}>v{ver}</option>
										{/each}
									</select>
								{:else}
									<span
										class="rounded-full px-2 py-0.5 font-mono text-[10.5px]"
										style="background-color: var(--bg-elevated); color: var(--text-secondary);"
									>
										v{svc.version}
									</span>
								{/if}
								{#if !svc.installed_managed && svc.host_binary && svc.id !== 'phpmyadmin'}
									<span
										class="rounded-full px-2 py-0.5 font-mono text-[10px] font-medium uppercase"
										style="background-color: var(--bg-elevated); color: var(--text-muted);"
									>
										{svc.host_source ?? 'External'}
									</span>
								{:else if svc.installed_managed}
									<span
										class="rounded-full px-2 py-0.5 font-mono text-[10px] font-medium uppercase"
										style="background-color: var(--accent-soft); color: var(--accent);"
									>
										Managed
									</span>
								{/if}
							</div>
							<p class="mt-1 text-xs" style="color: var(--text-secondary);">
								{svc.description}
							</p>
							<div class="mt-1 flex items-center gap-1.5 text-[11px] min-w-0" style="color: var(--text-muted);">
								{#if svc.installed_managed}
									<span class="truncate">Managed ({formatBytes(svc.disk_bytes)})</span>
								{:else if svc.host_binary}
									<span class="truncate font-mono" title={svc.host_binary}>{svc.host_binary}</span>
								{:else}
									<span>Not installed</span>
								{/if}
								{#if isRunning && svc.pid}
									<span class="shrink-0 font-mono">· PID {svc.pid}</span>
								{/if}
							</div>
						</div>
					</div>

					<span
						class="inline-flex shrink-0 items-center gap-1.5 rounded-full px-2.5 py-1 font-mono text-[11px] font-medium"
						style="
							background-color: {isRunning ? 'color-mix(in srgb, var(--success) 14%, transparent)' : 'var(--bg-elevated)'};
							color: {isRunning ? 'var(--success)' : 'var(--text-muted)'};
						"
					>
						<span
							class="h-1.5 w-1.5 rounded-full {isRunning ? 'animate-pulse' : ''}"
							style="background-color: {isRunning ? 'var(--success)' : 'var(--text-muted)'};"
						></span>
						{isExtRunning ? 'Running (Ext)' : isRunning ? 'Running' : 'Stopped'}
					</span>
				</div>

				{#if prog}
					<div class="space-y-1">
						<div class="flex justify-between text-[11px]" style="color: var(--accent);">
							<span>{prog.stage === 'extracting' ? 'Extracting...' : 'Downloading...'}</span>
							<span class="tabular-nums">{prog.percent}%</span>
						</div>
						<div class="h-1.5 w-full overflow-hidden rounded-full" style="background-color: var(--bg-app);">
							<div
								class="h-full rounded-full transition-all"
								style="width: {prog.percent}%; background-color: var(--accent);"
							></div>
						</div>
					</div>
				{/if}

				<div class="flex flex-wrap items-center justify-between gap-2 pt-0.5">
					<label class="inline-flex items-center gap-2 text-xs" style="color: var(--text-muted);">
						<span>Port</span>
						<input
							type="number"
							min="1024"
							max="65535"
							disabled={isRunning}
							value={getPort(svc.id, svc.port)}
							onchange={(e) => {
								portDrafts = {
									...portDrafts,
									[svc.id]: Number((e.currentTarget as HTMLInputElement).value) || svc.port
								};
							}}
							class="w-20 px-2.5 py-1 font-mono text-xs disabled:opacity-50"
							style="min-height: 30px; color: var(--text-primary);"
						/>
					</label>

					<div class="flex flex-wrap items-center gap-1.5">
						{#if svc.id === 'caddy' || svc.id === 'apache'}
							<button
								type="button"
								title="Preview generated {svc.id === 'caddy' ? 'Caddyfile' : 'Apache vhosts'}"
								onclick={() => openConfigPreview(svc.id as 'caddy' | 'apache')}
								class="wb-btn px-2.5"
								style="
									background-color: {previewServer === svc.id ? 'var(--accent-soft)' : ''};
									color: {previewServer === svc.id ? 'var(--accent)' : ''};
								"
							>
								<FileCode2 class="h-3.5 w-3.5" />
							</button>
						{/if}

						{#if isRunning && svc.url}
							<button
								type="button"
								title="Open {svc.url}"
								onclick={() => api.openExternalUrl(svc.url!)}
								class="inline-flex items-center gap-1.5 rounded-full px-3 py-1.5 text-xs font-medium transition hover:opacity-85"
								style="background-color: var(--accent-soft); color: var(--accent);"
							>
								<ExternalLink class="h-3.5 w-3.5" />
								Open
							</button>
						{/if}

						<button
							type="button"
							title="Manage {svc.name} versions"
							onclick={() =>
								(expandedVersionsServiceId = versionsOpen ? null : svc.id)}
							class="wb-btn px-2.5"
							style="background-color: {versionsOpen ? 'var(--accent-soft)' : ''}; color: {versionsOpen ? 'var(--accent)' : ''};"
						>
							<Layers class="h-3.5 w-3.5" />
						</button>

						<button
							type="button"
							title="View service logs"
							onclick={() => openServiceLogs(svc.id)}
							class="wb-btn px-2.5"
							style="background-color: {selectedLogServiceId === svc.id ? 'var(--accent-soft)' : ''}; color: {selectedLogServiceId === svc.id ? 'var(--accent)' : ''};"
						>
							<Terminal class="h-3.5 w-3.5" />
						</button>

						<button
							type="button"
							title="Disable {svc.name}"
							disabled={!!prog}
							onclick={() => wb.toggleServiceDisabled(svc.id, true)}
							class="wb-btn px-2.5"
						>
							<EyeOff class="h-3.5 w-3.5" />
						</button>

						{#if svc.installed_managed && svc.update_available && svc.available_version && !prog}
							<button
								type="button"
								title="Upgrade {svc.name} to v{svc.available_version}"
								onclick={() => wb.upgradeService(svc.id)}
								class="inline-flex items-center gap-1.5 rounded-full px-3 py-1.5 text-xs font-medium transition hover:opacity-85"
								style="background-color: var(--accent-soft); color: var(--accent);"
							>
								<ArrowUpCircle class="h-3.5 w-3.5" />
								Update v{svc.available_version}
							</button>
						{/if}

						{#if !svc.installed_managed && svc.downloadable && !prog}
							<button
								type="button"
								onclick={() => wb.installService(svc.id)}
								class="wb-btn"
							>
								<Download class="h-3.5 w-3.5" />
								Install (~{svc.size_hint_mb} MB)
							</button>
						{/if}

						{#if svc.installed_managed && !isRunning && !prog}
							<button
								type="button"
								title="Uninstall managed {svc.name} binaries (preserves data)"
								onclick={() => wb.uninstallService(svc.id)}
								class="wb-btn px-2.5 hover:text-[var(--danger)]"
							>
								<Trash2 class="h-3.5 w-3.5" />
							</button>
						{/if}

						{#if isRunning}
							<button
								type="button"
								title="Gracefully restart {svc.name}"
								onclick={() => wb.restartService(svc.id, getPort(svc.id, svc.port))}
								class="wb-btn px-2.5"
							>
								<RotateCw class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => wb.stopService(svc.id)}
								class="wb-btn-danger"
							>
								<Square class="h-3 w-3" />
								Stop
							</button>
						{:else}
							<button
								type="button"
								disabled={!canRun || !!prog}
								onclick={() => wb.startService(svc.id, getPort(svc.id, svc.port))}
								class="wb-btn-primary"
							>
								<Play class="h-3 w-3" />
								Start
							</button>
						{/if}
					</div>
				</div>

				{#if versionsOpen}
					<div
						class="rounded-[10px] border p-3 space-y-2"
						style="background-color: var(--bg-app); border-color: var(--border-subtle);"
					>
						<div class="flex items-center justify-between gap-2">
							<span class="wb-kicker">
								Managed Versions ({svc.installed_versions.length} installed)
							</span>
							<button
								type="button"
								onclick={() => (expandedVersionsServiceId = null)}
								class="rounded-full p-1 transition hover:bg-[var(--bg-surface-hover)]"
								style="color: var(--text-muted);"
							>
								<X class="h-3.5 w-3.5" />
							</button>
						</div>

						{#if svc.available_versions.length === 0}
							<p class="text-[11px]" style="color: var(--text-muted);">
								No downloadable versions in the catalog for this platform yet. Click Refresh to sync the catalog.
							</p>
						{:else}
							<div class="divide-y" style="border-color: var(--border-subtle);">
								{#each svc.available_versions as ver (ver.version)}
									{@const isRunningThisVer = svc.status === 'running' && ver.active}
									<div class="flex flex-wrap items-center justify-between gap-2 py-2 first:pt-0.5 last:pb-0.5">
										<div class="flex items-center gap-2 min-w-0">
											<span class="font-mono text-xs font-semibold" style="color: var(--text-primary);">
												v{ver.version}
											</span>
											<span
												class="rounded-full px-1.5 py-0.5 font-mono text-[10px]"
												style="background-color: var(--bg-elevated); color: var(--text-muted);"
											>
												{ver.series}
											</span>
											{#if ver.active}
												<span
													class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: var(--accent-soft); color: var(--accent);"
												>
													<CheckCircle2 class="h-2.5 w-2.5" />
													Active
												</span>
											{:else if ver.installed}
												<span
													class="rounded-full px-2 py-0.5 text-[10px] font-medium"
													style="background-color: var(--bg-elevated); color: var(--text-secondary);"
												>
													Installed
												</span>
											{:else if ver.size_hint_mb > 0}
												<span class="font-mono text-[10.5px]" style="color: var(--text-muted);">
													~{ver.size_hint_mb} MB
												</span>
											{/if}
										</div>

										<div class="flex items-center gap-1.5">
											{#if ver.installed}
												{#if !ver.active}
													<button
														type="button"
														disabled={!!prog}
														onclick={() => wb.switchServiceVersion(svc.id, ver.version)}
														class="wb-btn py-1 text-[11px]"
													>
														Use
													</button>
												{/if}
												<button
													type="button"
													disabled={isRunningThisVer || !!prog}
													title={isRunningThisVer
														? 'Stop the service before uninstalling the active version'
														: `Uninstall ${svc.name} v${ver.version}`}
													onclick={() => wb.uninstallService(svc.id, ver.version)}
													class="wb-btn px-2 py-1 hover:text-[var(--danger)] disabled:opacity-40"
												>
													<Trash2 class="h-3 w-3" />
												</button>
											{:else if ver.downloadable}
												<button
													type="button"
													disabled={!!prog}
													onclick={() => wb.installService(svc.id, ver.version)}
													class="wb-btn py-1 text-[11px]"
												>
													<Download class="h-3 w-3" />
													Install
												</button>
											{/if}
										</div>
									</div>
								{/each}
							</div>
						{/if}

						{#if svc.host_binary && svc.id !== 'phpmyadmin'}
							<div
								class="flex items-center justify-between gap-2 border-t pt-2 text-[11px]"
								style="border-color: var(--border-subtle); color: var(--text-muted);"
							>
								<span class="truncate font-mono" title={svc.host_binary}>
									Host ({svc.host_source ?? 'System'}): {svc.host_binary}
								</span>
								<span class="shrink-0">Fallback</span>
							</div>
						{/if}
					</div>
				{/if}
			</div>
		{/each}
	</section>

	{#if disabledServices.length > 0}
		<section
			class="rounded-[14px] p-4 space-y-3"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
		>
			<div class="flex items-center justify-between gap-2">
				<span class="wb-kicker">
					Disabled Services ({disabledServices.length})
				</span>
				<span class="text-[11px]" style="color: var(--text-muted);">
					Skipped by Start All, Dashboard, and Tray
				</span>
			</div>
			<div class="flex flex-wrap gap-2">
				{#each disabledServices as svc (svc.id)}
					<div
						class="inline-flex items-center gap-2.5 rounded-xl px-3 py-2"
						style="background-color: var(--bg-app);"
					>
						<TechIcon name={svc.id} class="h-4 w-4 opacity-60" />
						<span class="text-xs font-medium" style="color: var(--text-secondary);">
							{svc.name}
						</span>
						<button
							type="button"
							onclick={() => wb.toggleServiceDisabled(svc.id, false)}
							class="inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium transition hover:opacity-85"
							style="background-color: var(--accent-soft); color: var(--accent);"
						>
							<Eye class="h-3 w-3" />
							Enable
						</button>
					</div>
				{/each}
			</div>
		</section>
	{/if}

	<!-- Read-only Generated Web Server Config Preview -->
	{#if previewServer}
		<section
			class="rounded-[14px] p-4 space-y-3"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
		>
			<div class="flex items-center justify-between gap-2">
				<span class="wb-kicker">
					Generated {previewServer === 'caddy' ? 'Caddyfile' : 'Apache Virtual Hosts'} (Managed via Projects)
				</span>
				<button
					type="button"
					onclick={() => (previewServer = null)}
					class="rounded-full p-1 transition hover:bg-[var(--bg-surface-hover)]"
					style="color: var(--text-muted);"
				>
					<X class="h-4 w-4" />
				</button>
			</div>
			<div
				class="selectable overflow-x-auto rounded-[10px] p-3.5 font-mono text-[11.5px] whitespace-pre"
				style="background-color: var(--bg-app); color: var(--text-primary);"
			>
				{previewContent}
			</div>
		</section>
	{/if}

	<!-- Colored Live & File-Tailed Service Logs -->
	{#if activeLogService}
		<LogViewer
			title="{activeLogService.name} Logs"
			lines={combinedLogLines}
			sourcePath={logSourcePath}
			loading={loadingLogs}
			onRefresh={() => refreshSelectedLogs(activeLogService.id)}
			onClose={() => (selectedLogServiceId = null)}
		/>
	{/if}
</div>
