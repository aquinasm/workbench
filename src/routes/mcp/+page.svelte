<script lang="ts">
	import { onMount } from 'svelte';
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import ConfirmDialog from '$lib/components/ConfirmDialog.svelte';
	import type { McpOverview, McpServerEntry } from '$lib/types';
	import {
		Bot,
		RefreshCw,
		Download,
		Plug,
		Unplug,
		Plus,
		Trash2,
		Pencil,
		Copy,
		Check,
		FolderOpen,
		Play,
		Square,
		Eye,
		EyeOff,
		RotateCw,
		X,
		Terminal,
		Globe,
		Sparkles,
		Code2
	} from 'lucide-svelte';

	let overview = $state<McpOverview | null>(null);
	let loading = $state(false);
	let busyKey = $state<string | null>(null);

	// Snippet viewer toggle per client
	let expandedSnippetId = $state<string | null>(null);
	let copiedKey = $state<string | null>(null);

	// Streamable HTTP controls (ChatGPT / OpenAI / remote)
	let httpPort = $state(48123);
	let showHttpToken = $state(false);

	// Custom MCP Server drawer state
	let formMode = $state<'closed' | 'add' | 'edit'>('closed');
	let srvId = $state('');
	let srvName = $state('');
	let srvTransport = $state<'stdio' | 'http'>('stdio');
	let srvCommand = $state('npx');
	let srvArgsText = $state('');
	let srvEnvText = $state('');
	let srvUrl = $state('');
	let srvHeadersText = $state('');
	let srvEnabled = $state(true);
	let srvClients = $state<string[]>([]);

	// Delete confirm dialog
	let confirmOpen = $state(false);
	let deleteTarget = $state<McpServerEntry | null>(null);

	interface McpTemplate {
		id: string;
		name: string;
		description: string;
		transport: 'stdio' | 'http';
		command?: string;
		args?: string[];
		env?: Record<string, string>;
		url?: string;
	}

	const templates: McpTemplate[] = [
		{
			id: 'filesystem',
			name: 'Filesystem',
			description: 'Read/write files inside allowed workspace folders',
			transport: 'stdio',
			command: 'npx',
			args: ['-y', '@modelcontextprotocol/server-filesystem', wb.config.scan_roots?.[0] ?? '/path/to/workspace']
		},
		{
			id: 'postgres',
			name: 'PostgreSQL',
			description: 'Query local PostgreSQL schemas & data',
			transport: 'stdio',
			command: 'npx',
			args: ['-y', '@modelcontextprotocol/server-postgres', 'postgresql://postgres@127.0.0.1:5432/postgres']
		},
		{
			id: 'git',
			name: 'Git',
			description: 'Inspect git history, diffs, branches & commits',
			transport: 'stdio',
			command: 'uvx',
			args: ['mcp-server-git']
		},
		{
			id: 'fetch',
			name: 'Fetch',
			description: 'Fetch web pages and convert content to Markdown',
			transport: 'stdio',
			command: 'uvx',
			args: ['mcp-server-fetch']
		},
		{
			id: 'memory',
			name: 'Memory',
			description: 'Persistent knowledge graph memory across sessions',
			transport: 'stdio',
			command: 'npx',
			args: ['-y', '@modelcontextprotocol/server-memory']
		},
		{
			id: 'context7',
			name: 'Context7',
			description: 'Up-to-date framework & library documentation',
			transport: 'stdio',
			command: 'npx',
			args: ['-y', '@upstash/context7-mcp']
		}
	];

	const connectedClientsCount = $derived(
		(overview?.clients ?? []).filter((c) => c.workbench_connected).length
	);

	function parseKvLines(raw: string): Record<string, string> {
		const out: Record<string, string> = {};
		for (const line of raw.split('\n')) {
			const trimmed = line.trim();
			if (!trimmed || trimmed.startsWith('#')) continue;
			const idx = trimmed.indexOf('=');
			if (idx <= 0) continue;
			const key = trimmed.slice(0, idx).trim();
			const val = trimmed.slice(idx + 1).trim();
			if (key) out[key] = val;
		}
		return out;
	}

	function formatKvLines(map?: Record<string, string>): string {
		if (!map) return '';
		return Object.entries(map)
			.map(([k, v]) => `${k}=${v}`)
			.join('\n');
	}

	async function loadOverview() {
		loading = true;
		try {
			const res = await api.getMcpOverview();
			overview = res;
			httpPort = res.http.port;
		} catch (e) {
			wb.showToast(`Failed loading MCP overview: ${e}`, 'error');
		} finally {
			loading = false;
		}
	}

	onMount(() => {
		void loadOverview();
	});

	async function copyText(key: string, text: string, label = 'Copied') {
		try {
			await navigator.clipboard.writeText(text);
			copiedKey = key;
			wb.showToast(label, 'success');
			setTimeout(() => {
				if (copiedKey === key) copiedKey = null;
			}, 1800);
		} catch (e) {
			wb.showToast(`Copy failed: ${e}`, 'error');
		}
	}

	async function handleInstallBinary() {
		busyKey = 'install-bin';
		try {
			const path = await api.installMcpBinary();
			wb.showToast(`Installed workbench-mcp at ${path}`, 'success');
			await loadOverview();
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	async function handleToggleWorkbenchClient(clientId: string, currentlyConnected: boolean) {
		busyKey = `client:${clientId}`;
		try {
			if (currentlyConnected) {
				await api.disconnectWorkbenchMcpClient(clientId);
				wb.showToast(`Disconnected Workbench MCP from ${clientId}`, 'info');
			} else {
				await api.connectWorkbenchMcpClient(clientId);
				wb.showToast(`Connected Workbench MCP to ${clientId}`, 'success');
			}
			await loadOverview();
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	async function handleStartHttp(regenerateToken = false) {
		busyKey = 'http';
		try {
			const http = await api.startMcpHttp(Number(httpPort) || 48123, regenerateToken);
			if (overview) overview = { ...overview, http };
			wb.showToast(`MCP HTTP server listening on ${http.endpoint_url}`, 'success');
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	async function handleStopHttp() {
		busyKey = 'http';
		try {
			const http = await api.stopMcpHttp();
			if (overview) overview = { ...overview, http };
			wb.showToast('Stopped MCP HTTP server', 'info');
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	function openAddForm(tpl?: McpTemplate) {
		formMode = 'add';
		if (tpl) {
			srvId = tpl.id;
			srvName = tpl.name;
			srvTransport = tpl.transport;
			srvCommand = tpl.command ?? 'npx';
			srvArgsText = (tpl.args ?? []).join('\n');
			srvEnvText = formatKvLines(tpl.env);
			srvUrl = tpl.url ?? '';
			srvHeadersText = '';
			srvEnabled = true;
			srvClients = (overview?.clients ?? [])
				.filter((c) => c.config_exists || c.cli_installed)
				.map((c) => c.id);
		} else {
			srvId = '';
			srvName = '';
			srvTransport = 'stdio';
			srvCommand = 'npx';
			srvArgsText = '';
			srvEnvText = '';
			srvUrl = '';
			srvHeadersText = '';
			srvEnabled = true;
			srvClients = (overview?.clients ?? [])
				.filter((c) => c.workbench_connected)
				.map((c) => c.id);
		}
	}

	function openEditForm(entry: McpServerEntry) {
		formMode = 'edit';
		srvId = entry.id;
		srvName = entry.name;
		srvTransport = entry.transport === 'http' ? 'http' : 'stdio';
		srvCommand = entry.command ?? 'npx';
		srvArgsText = (entry.args ?? []).join('\n');
		srvEnvText = formatKvLines(entry.env);
		srvUrl = entry.url ?? '';
		srvHeadersText = formatKvLines(entry.headers);
		srvEnabled = entry.enabled;
		srvClients = [...(entry.clients ?? [])];
	}

	function toggleFormClient(clientId: string) {
		if (srvClients.includes(clientId)) {
			srvClients = srvClients.filter((c) => c !== clientId);
		} else {
			srvClients = [...srvClients, clientId];
		}
	}

	async function handleSaveServer() {
		const id = (srvId.trim() || srvName.trim().toLowerCase().replace(/[^a-z0-9_-]+/g, '-'));
		if (!id || !srvName.trim()) {
			wb.showToast('Please enter a server name and ID.', 'error');
			return;
		}
		const entry: McpServerEntry = {
			id,
			name: srvName.trim(),
			transport: srvTransport,
			command: srvTransport === 'stdio' ? srvCommand.trim() : null,
			args:
				srvTransport === 'stdio'
					? srvArgsText
							.split('\n')
							.map((l) => l.trim())
							.filter(Boolean)
					: [],
			env: srvTransport === 'stdio' ? parseKvLines(srvEnvText) : {},
			url: srvTransport === 'http' ? srvUrl.trim() : null,
			headers: srvTransport === 'http' ? parseKvLines(srvHeadersText) : {},
			enabled: srvEnabled,
			clients: srvClients
		};
		busyKey = 'save-server';
		try {
			await api.saveCustomMcpServer(entry);
			formMode = 'closed';
			wb.showToast(`Saved MCP server '${entry.name}'`, 'success');
			await loadOverview();
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	async function handleToggleCustomClient(server: McpServerEntry, clientId: string) {
		const connected = server.clients.includes(clientId);
		busyKey = `srv:${server.id}:${clientId}`;
		try {
			await api.toggleCustomMcpClient(server.id, clientId, !connected);
			wb.showToast(
				`${!connected ? 'Connected' : 'Disconnected'} '${server.name}' ${!connected ? 'to' : 'from'} ${clientId}`,
				!connected ? 'success' : 'info'
			);
			await loadOverview();
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	function askDeleteServer(server: McpServerEntry) {
		deleteTarget = server;
		confirmOpen = true;
	}

	async function confirmDeleteServer() {
		if (!deleteTarget) return;
		const target = deleteTarget;
		deleteTarget = null;
		busyKey = `del:${target.id}`;
		try {
			await api.removeCustomMcpServer(target.id);
			wb.showToast(`Removed MCP server '${target.name}'`, 'info');
			await loadOverview();
		} catch (e) {
			wb.showToast(`${e}`, 'error');
		} finally {
			busyKey = null;
		}
	}

	async function revealConfig(path: string) {
		try {
			await api.revealInFileManager(path);
		} catch {
			wb.showToast(`Config file does not exist yet: ${path}`, 'info');
		}
	}
</script>

<div class="mx-auto max-w-6xl space-y-6">
	<header
		class="flex flex-wrap items-end justify-between gap-3 border-b pb-4"
		style="border-color: var(--border-subtle);"
	>
		<div>
			<h1 class="text-xl font-bold tracking-[-0.025em]" style="color: var(--text-primary);">
				MCPs & AI Agents
			</h1>
			<p class="mt-0.5 text-xs" style="color: var(--text-muted);">
				Install, connect, and sync Model Context Protocol servers across Claude, Gemini, Antigravity, Codex, Cursor, and ChatGPT.
			</p>
		</div>
		<div class="flex flex-wrap items-center gap-2">
			<button type="button" disabled={loading} onclick={loadOverview} class="wb-btn">
				<RefreshCw class="h-3.5 w-3.5 {loading ? 'animate-spin' : ''}" />
				Refresh
			</button>
			<button type="button" onclick={() => openAddForm()} class="wb-btn-primary">
				<Plus class="h-3.5 w-3.5" />
				Add MCP Server
			</button>
		</div>
	</header>

	{#if !overview && loading}
		<div class="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-3">
			{#each Array(6) as _}
				<div
					class="h-28 animate-pulse rounded-2xl"
					style="background-color: var(--bg-surface);"
				></div>
			{/each}
		</div>
	{:else if overview}
		<!-- Built-in Workbench MCP Hero Card -->
		<section
			class="rounded-2xl p-5 space-y-4"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
		>
			<div class="flex flex-wrap items-start justify-between gap-4">
				<div class="flex items-start gap-3">
					<div
						class="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl"
						style="background-color: var(--accent-soft); color: var(--accent);"
					>
						<Bot class="h-5 w-5" />
					</div>
					<div>
						<div class="flex flex-wrap items-center gap-2">
							<h2 class="text-sm font-semibold" style="color: var(--text-primary);">
								Workbench MCP Server
							</h2>
							<span
								class="inline-flex items-center gap-1.5 rounded-full px-2 py-0.5 font-mono text-[10.5px]"
								style="background-color: var(--bg-app); color: {overview.bridge_running ? 'var(--success)' : 'var(--text-muted)'};"
							>
								<span
									class="h-1.5 w-1.5 rounded-full"
									style="background-color: {overview.bridge_running ? 'var(--success)' : 'var(--text-muted)'};"
								></span>
								{overview.bridge_running ? `Bridge :${overview.bridge_port}` : 'Bridge inactive'}
							</span>
							<span
								class="rounded-full px-2 py-0.5 font-mono text-[10.5px]"
								style="background-color: var(--bg-app); color: {overview.binary_installed ? 'var(--accent)' : 'var(--warning)'};"
							>
								{overview.binary_installed ? 'Installed' : 'Not installed'}
							</span>
						</div>
						<p class="mt-0.5 text-xs" style="color: var(--text-secondary);">
							Exposes 27 tools & 5 resources for services, <code class="font-mono">.test</code> domains, Cloudflare shares, runtimes, workspaces, and MariaDB/MySQL/PostgreSQL.
						</p>
						<div class="mt-1.5 flex flex-wrap items-center gap-2 font-mono text-[11px]" style="color: var(--text-muted);">
							<span class="selectable truncate max-w-xl">{overview.binary_path}</span>
							<button
								type="button"
								onclick={() => copyText('bin-path', overview!.binary_path, 'Binary path copied')}
								class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 transition hover:bg-[var(--bg-elevated)]"
								style="color: var(--text-secondary);"
							>
								{#if copiedKey === 'bin-path'}
									<Check class="h-3 w-3" style="color: var(--success);" />
								{:else}
									<Copy class="h-3 w-3" />
								{/if}
								Copy
							</button>
						</div>
					</div>
				</div>

				<div class="flex shrink-0 flex-wrap items-center gap-2">
					<span class="font-mono text-[11px]" style="color: var(--text-muted);">
						{connectedClientsCount} / {overview.clients.length} agents connected
					</span>
					<button
						type="button"
						disabled={busyKey === 'install-bin'}
						onclick={handleInstallBinary}
						class={overview.binary_installed ? 'wb-btn' : 'wb-btn-primary'}
					>
						<Download class="h-3.5 w-3.5" />
						{overview.binary_installed ? 'Reinstall Binary' : 'Install workbench-mcp'}
					</button>
				</div>
			</div>
		</section>

		<!-- Connect Workbench to AI Agents Grid -->
		<section class="space-y-2.5">
			<div class="flex items-center justify-between">
				<span class="wb-kicker">Connect AI Agents ({connectedClientsCount} connected)</span>
			</div>

			<div class="grid grid-cols-1 gap-3 md:grid-cols-2 lg:grid-cols-3">
				{#each overview.clients as client (client.id)}
					{@const isBusy = busyKey === `client:${client.id}`}
					{@const showSnippet = expandedSnippetId === client.id}
					<div
						class="flex flex-col justify-between rounded-2xl p-4 space-y-3"
						style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
					>
						<div class="space-y-2.5">
							<div class="flex items-start justify-between gap-2">
								<div class="min-w-0">
									<div class="flex items-center gap-2">
										<span class="text-sm font-semibold" style="color: var(--text-primary);">
											{client.name}
										</span>
										<span
											class="rounded-full px-1.5 py-0.5 font-mono text-[10px] uppercase"
											style="background-color: var(--bg-app); color: var(--text-muted);"
										>
											{client.format}
										</span>
									</div>
									<div class="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11px]" style="color: var(--text-muted);">
										<span
											class="h-1.5 w-1.5 rounded-full"
											style="background-color: {client.workbench_connected ? 'var(--success)' : 'var(--text-muted)'};"
										></span>
										<span>{client.workbench_connected ? 'Connected' : 'Not connected'}</span>
										{#if client.cli_installed}
											<span>· CLI found</span>
										{:else if client.config_exists}
											<span>· Config found</span>
										{/if}
									</div>
								</div>

								{#if client.connected_server_ids.length > 0}
									<span
										class="shrink-0 rounded-full px-2 py-0.5 font-mono text-[10px]"
										style="background-color: var(--bg-app); color: var(--text-secondary);"
										title={client.connected_server_ids.join(', ')}
									>
										{client.connected_server_ids.length} MCP{client.connected_server_ids.length === 1 ? '' : 's'}
									</span>
								{/if}
							</div>

							<div class="selectable truncate font-mono text-[10.5px]" style="color: var(--text-muted);" title={client.config_path}>
								{client.config_path}
							</div>

							{#if showSnippet}
								<div class="space-y-1">
									<pre
										class="selectable overflow-x-auto rounded-xl p-2.5 font-mono text-[10.5px] leading-relaxed"
										style="background-color: var(--bg-app); color: var(--text-primary);"
									>{client.snippet}</pre>
								</div>
							{/if}
						</div>

						<div class="flex flex-wrap items-center justify-between gap-2 pt-1">
							<div class="flex items-center gap-1">
								<button
									type="button"
									title="Toggle setup snippet"
									onclick={() => (expandedSnippetId = showSnippet ? null : client.id)}
									class="rounded-full p-1.5 transition hover:bg-[var(--bg-elevated)]"
									style="color: var(--text-muted);"
								>
									<Code2 class="h-3.5 w-3.5" />
								</button>
								<button
									type="button"
									title="Copy snippet"
									onclick={() => copyText(`snip:${client.id}`, client.snippet, `Copied ${client.name} snippet`)}
									class="rounded-full p-1.5 transition hover:bg-[var(--bg-elevated)]"
									style="color: var(--text-muted);"
								>
									{#if copiedKey === `snip:${client.id}`}
										<Check class="h-3.5 w-3.5" style="color: var(--success);" />
									{:else}
										<Copy class="h-3.5 w-3.5" />
									{/if}
								</button>
								<button
									type="button"
									title="Reveal config file"
									onclick={() => revealConfig(client.config_path)}
									class="rounded-full p-1.5 transition hover:bg-[var(--bg-elevated)]"
									style="color: var(--text-muted);"
								>
									<FolderOpen class="h-3.5 w-3.5" />
								</button>
							</div>

							<button
								type="button"
								disabled={isBusy}
								onclick={() => handleToggleWorkbenchClient(client.id, client.workbench_connected)}
								class={client.workbench_connected ? 'wb-btn !py-1 !px-3 !text-xs' : 'wb-btn-primary !py-1 !px-3 !text-xs'}
							>
								{#if client.workbench_connected}
									<Unplug class="h-3 w-3" />
									Disconnect
								{:else}
									<Plug class="h-3 w-3" />
									Connect
								{/if}
							</button>
						</div>
					</div>
				{/each}
			</div>
		</section>

		<!-- Streamable HTTP Server (ChatGPT / OpenAI / Remote Agents) -->
		<section
			class="rounded-2xl p-5 space-y-4"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
		>
			<div class="flex flex-wrap items-start justify-between gap-3">
				<div class="flex items-start gap-3">
					<div
						class="flex h-9 w-9 shrink-0 items-center justify-center rounded-xl"
						style="background-color: var(--bg-app); color: {overview.http.running ? 'var(--success)' : 'var(--text-muted)'};"
					>
						<Globe class="h-4 w-4" />
					</div>
					<div>
						<div class="flex items-center gap-2">
							<h2 class="text-sm font-semibold" style="color: var(--text-primary);">
								Streamable HTTP Server (ChatGPT / Remote MCP)
							</h2>
							<span
								class="rounded-full px-2 py-0.5 font-mono text-[10.5px]"
								style="background-color: var(--bg-app); color: {overview.http.running ? 'var(--success)' : 'var(--text-muted)'};"
							>
								{overview.http.running ? `Running · PID ${overview.http.pid}` : 'Stopped'}
							</span>
						</div>
						<p class="mt-0.5 text-xs" style="color: var(--text-secondary);">
							Starts <code class="font-mono">workbench-mcp --http</code> on loopback (<code class="font-mono">127.0.0.1</code>) with Bearer token auth. Use an HTTPS tunnel (e.g. Cloudflare) to connect remote ChatGPT / OpenAI clients.
						</p>
					</div>
				</div>

				<div class="flex items-center gap-2">
					<label class="flex items-center gap-1.5 text-xs" style="color: var(--text-muted);">
						<span>Port</span>
						<input
							type="number"
							bind:value={httpPort}
							disabled={overview.http.running}
							class="w-24 px-2.5 py-1.5 font-mono text-xs"
							style="color: var(--text-primary);"
						/>
					</label>
					{#if overview.http.running}
						<button
							type="button"
							disabled={busyKey === 'http'}
							onclick={() => handleStartHttp(true)}
							class="wb-btn"
							title="Restart with a new Bearer token"
						>
							<RotateCw class="h-3.5 w-3.5" />
							Rotate Token
						</button>
						<button
							type="button"
							disabled={busyKey === 'http'}
							onclick={handleStopHttp}
							class="wb-btn-danger"
						>
							<Square class="h-3.5 w-3.5" />
							Stop
						</button>
					{:else}
						<button
							type="button"
							disabled={busyKey === 'http'}
							onclick={() => handleStartHttp(false)}
							class="wb-btn-primary"
						>
							<Play class="h-3.5 w-3.5" />
							Start HTTP Server
						</button>
					{/if}
				</div>
			</div>

			{#if overview.http.running && overview.http.token}
				<div class="grid grid-cols-1 gap-3 md:grid-cols-2">
					<div class="rounded-xl p-3 space-y-1" style="background-color: var(--bg-app);">
						<div class="flex items-center justify-between">
							<span class="font-mono text-[10.5px] uppercase" style="color: var(--text-muted);">Endpoint URL</span>
							<button
								type="button"
								onclick={() => copyText('http-url', overview!.http.endpoint_url, 'Endpoint URL copied')}
								class="inline-flex items-center gap-1 text-[11px]"
								style="color: var(--accent);"
							>
								{#if copiedKey === 'http-url'}
									<Check class="h-3 w-3" />
								{:else}
									<Copy class="h-3 w-3" />
								{/if}
								Copy
							</button>
						</div>
						<div class="selectable font-mono text-xs" style="color: var(--text-primary);">
							{overview.http.endpoint_url}
						</div>
					</div>

					<div class="rounded-xl p-3 space-y-1" style="background-color: var(--bg-app);">
						<div class="flex items-center justify-between">
							<span class="font-mono text-[10.5px] uppercase" style="color: var(--text-muted);">Bearer Token</span>
							<div class="flex items-center gap-2">
								<button
									type="button"
									onclick={() => (showHttpToken = !showHttpToken)}
									class="inline-flex items-center gap-1 text-[11px]"
									style="color: var(--text-secondary);"
								>
									{#if showHttpToken}
										<EyeOff class="h-3 w-3" />
									{:else}
										<Eye class="h-3 w-3" />
									{/if}
									{showHttpToken ? 'Hide' : 'Show'}
								</button>
								<button
									type="button"
									onclick={() => copyText('http-tok', overview!.http.token ?? '', 'Bearer token copied')}
									class="inline-flex items-center gap-1 text-[11px]"
									style="color: var(--accent);"
								>
									{#if copiedKey === 'http-tok'}
										<Check class="h-3 w-3" />
									{:else}
										<Copy class="h-3 w-3" />
									{/if}
									Copy
								</button>
							</div>
						</div>
						<div class="selectable truncate font-mono text-xs" style="color: var(--text-primary);">
							{showHttpToken ? overview.http.token : '••••••••••••••••••••••••••••••••'}
						</div>
					</div>
				</div>
			{/if}
		</section>

		<!-- Quick-Install Templates -->
		<section class="space-y-2.5">
			<div class="flex items-center justify-between">
				<span class="wb-kicker flex items-center gap-1.5">
					<Sparkles class="h-3 w-3" style="color: var(--accent);" />
					Quick-Add Popular MCPs
				</span>
			</div>
			<div class="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3">
				{#each templates as tpl (tpl.id)}
					{@const alreadyAdded = overview.servers.some((s) => s.id === tpl.id)}
					<button
						type="button"
						onclick={() => openAddForm(tpl)}
						class="flex items-center justify-between gap-3 rounded-2xl p-3.5 text-left transition hover:bg-[var(--bg-surface-hover)]"
						style="background-color: var(--bg-surface);"
					>
						<div class="min-w-0">
							<div class="flex items-center gap-2">
								<span class="text-xs font-semibold" style="color: var(--text-primary);">{tpl.name}</span>
								<span class="font-mono text-[10px]" style="color: var(--text-muted);">{tpl.command}</span>
							</div>
							<div class="mt-0.5 truncate text-[11px]" style="color: var(--text-muted);">
								{tpl.description}
							</div>
						</div>
						<span
							class="shrink-0 rounded-full px-2.5 py-1 text-[11px] font-medium"
							style="background-color: var(--bg-app); color: {alreadyAdded ? 'var(--success)' : 'var(--accent)'};"
						>
							{alreadyAdded ? 'Added' : 'Add'}
						</span>
					</button>
				{/each}
			</div>
		</section>

		<!-- Add / Edit Custom MCP Server Drawer -->
		{#if formMode !== 'closed'}
			<section
				class="rounded-2xl p-5 space-y-4 border"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
			>
				<div class="flex items-center justify-between">
					<span class="wb-kicker">
						{formMode === 'edit' ? `Edit MCP Server: ${srvName}` : 'Add MCP Server'}
					</span>
					<button
						type="button"
						onclick={() => (formMode = 'closed')}
						class="rounded-full p-1 transition hover:bg-[var(--bg-elevated)]"
						style="color: var(--text-muted);"
					>
						<X class="h-4 w-4" />
					</button>
				</div>

				<div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
					<label class="space-y-1">
						<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Name</span>
						<input type="text" bind:value={srvName} placeholder="My MCP Server" class="w-full px-3 py-2 text-xs" style="color: var(--text-primary);" />
					</label>
					<label class="space-y-1">
						<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">ID (slug)</span>
						<input
							type="text"
							bind:value={srvId}
							disabled={formMode === 'edit'}
							placeholder="my-mcp"
							class="w-full px-3 py-2 font-mono text-xs disabled:opacity-60"
							style="color: var(--text-primary);"
						/>
					</label>
					<label class="space-y-1">
						<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Transport</span>
						<select bind:value={srvTransport} class="w-full px-3 py-2 font-mono text-xs" style="color: var(--text-primary);">
							<option value="stdio">stdio (local command)</option>
							<option value="http">http (remote URL)</option>
						</select>
					</label>
				</div>

				{#if srvTransport === 'stdio'}
					<div class="grid grid-cols-1 gap-3 md:grid-cols-3">
						<label class="space-y-1">
							<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Command</span>
							<input type="text" bind:value={srvCommand} placeholder="npx" class="w-full px-3 py-2 font-mono text-xs" style="color: var(--text-primary);" />
						</label>
						<label class="space-y-1">
							<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Args (one per line)</span>
							<textarea
								bind:value={srvArgsText}
								rows="3"
								placeholder="-y&#10;@modelcontextprotocol/server-memory"
								class="w-full rounded-xl px-3 py-2 font-mono text-xs"
								style="background-color: var(--bg-app); color: var(--text-primary);"
							></textarea>
						</label>
						<label class="space-y-1">
							<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Env (KEY=VALUE per line)</span>
							<textarea
								bind:value={srvEnvText}
								rows="3"
								placeholder="API_KEY=..."
								class="w-full rounded-xl px-3 py-2 font-mono text-xs"
								style="background-color: var(--bg-app); color: var(--text-primary);"
							></textarea>
						</label>
					</div>
				{:else}
					<div class="grid grid-cols-1 gap-3 md:grid-cols-2">
						<label class="space-y-1">
							<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Server URL</span>
							<input type="url" bind:value={srvUrl} placeholder="https://mcp.example.com/mcp" class="w-full px-3 py-2 font-mono text-xs" style="color: var(--text-primary);" />
						</label>
						<label class="space-y-1">
							<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">Headers (KEY=VALUE per line)</span>
							<textarea
								bind:value={srvHeadersText}
								rows="2"
								placeholder="Authorization=Bearer ..."
								class="w-full rounded-xl px-3 py-2 font-mono text-xs"
								style="background-color: var(--bg-app); color: var(--text-primary);"
							></textarea>
						</label>
					</div>
				{/if}

				<div class="space-y-2">
					<span class="block font-mono text-[10.5px] uppercase" style="color: var(--text-secondary);">
						Sync to AI Agents
					</span>
					<div class="flex flex-wrap gap-2">
						{#each overview.clients as c (c.id)}
							{@const disabledForHttp = srvTransport === 'http' && !c.supports_http}
							{@const selected = srvClients.includes(c.id)}
							<button
								type="button"
								disabled={disabledForHttp}
								onclick={() => toggleFormClient(c.id)}
								class="inline-flex items-center gap-1.5 rounded-full px-3 py-1.5 text-xs font-medium transition disabled:opacity-40"
								style="
									background-color: {selected ? 'var(--accent-soft)' : 'var(--bg-app)'};
									color: {selected ? 'var(--accent)' : 'var(--text-secondary)'};
								"
							>
								{#if selected}
									<Check class="h-3 w-3" />
								{/if}
								{c.name}
								{#if disabledForHttp}
									<span class="font-mono text-[9.5px]">(stdio only)</span>
								{/if}
							</button>
						{/each}
					</div>
				</div>

				<div class="flex items-center justify-between pt-1">
					<label class="inline-flex items-center gap-2 text-xs cursor-pointer" style="color: var(--text-secondary);">
						<input type="checkbox" bind:checked={srvEnabled} class="h-4 w-4 accent-[var(--accent)]" />
						Enabled (sync active entries to selected agents)
					</label>
					<div class="flex items-center gap-2">
						<button type="button" onclick={() => (formMode = 'closed')} class="wb-btn">Cancel</button>
						<button
							type="button"
							disabled={busyKey === 'save-server'}
							onclick={handleSaveServer}
							class="wb-btn-primary"
						>
							{formMode === 'edit' ? 'Save & Sync' : 'Add & Connect'}
						</button>
					</div>
				</div>
			</section>
		{/if}

		<!-- Custom / Managed MCP Servers List -->
		<section class="space-y-2.5">
			<div class="flex items-center justify-between">
				<span class="wb-kicker">Custom MCP Servers ({overview.servers.length})</span>
			</div>

			{#if overview.servers.length === 0}
				<div
					class="rounded-2xl p-8 text-center text-xs"
					style="background-color: var(--bg-surface); color: var(--text-muted);"
				>
					No custom MCP servers added yet. Use a quick-add template above or click <strong>Add MCP Server</strong>.
				</div>
			{:else}
				<div class="grid grid-cols-1 gap-3 md:grid-cols-2">
					{#each overview.servers as srv (srv.id)}
						<div
							class="rounded-2xl p-4 space-y-3"
							style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
						>
							<div class="flex items-start justify-between gap-2">
								<div class="flex items-start gap-2.5 min-w-0">
									<div
										class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
										style="background-color: var(--bg-app); color: var(--accent);"
									>
										{#if srv.transport === 'http'}
											<Globe class="h-4 w-4" />
										{:else}
											<Terminal class="h-4 w-4" />
										{/if}
									</div>
									<div class="min-w-0">
										<div class="flex items-center gap-2">
											<span class="truncate text-sm font-semibold" style="color: var(--text-primary);">
												{srv.name}
											</span>
											<span
												class="rounded-full px-1.5 py-0.5 font-mono text-[10px] uppercase"
												style="background-color: var(--bg-app); color: var(--text-muted);"
											>
												{srv.transport}
											</span>
										</div>
										<div class="selectable truncate font-mono text-[11px]" style="color: var(--text-muted);">
											{#if srv.transport === 'http'}
												{srv.url}
											{:else}
												{srv.command} {srv.args.join(' ')}
											{/if}
										</div>
									</div>
								</div>

								<div class="flex shrink-0 items-center gap-1">
									<button
										type="button"
										title="Edit MCP server"
										onclick={() => openEditForm(srv)}
										class="rounded-full p-1.5 transition hover:bg-[var(--bg-elevated)]"
										style="color: var(--text-muted);"
									>
										<Pencil class="h-3.5 w-3.5" />
									</button>
									<button
										type="button"
										title="Remove MCP server"
										onclick={() => askDeleteServer(srv)}
										class="rounded-full p-1.5 transition hover:bg-[var(--danger-soft)]"
										style="color: var(--danger);"
									>
										<Trash2 class="h-3.5 w-3.5" />
									</button>
								</div>
							</div>

							<div class="flex flex-wrap gap-1.5">
								{#each overview.clients as c (c.id)}
									{@const connected = srv.clients.includes(c.id)}
									{@const unsupported = srv.transport === 'http' && !c.supports_http}
									<button
										type="button"
										disabled={unsupported || busyKey === `srv:${srv.id}:${c.id}`}
										onclick={() => handleToggleCustomClient(srv, c.id)}
										class="inline-flex items-center gap-1 rounded-full px-2.5 py-1 text-[11px] font-medium transition disabled:opacity-35"
										style="
											background-color: {connected ? 'var(--accent-soft)' : 'var(--bg-app)'};
											color: {connected ? 'var(--accent)' : 'var(--text-secondary)'};
										"
									>
										<span
											class="h-1.5 w-1.5 rounded-full"
											style="background-color: {connected ? 'var(--success)' : 'var(--text-muted)'};"
										></span>
										{c.name}
									</button>
								{/each}
							</div>
						</div>
					{/each}
				</div>
			{/if}
		</section>
	{/if}
</div>

<ConfirmDialog
	bind:open={confirmOpen}
	title="Remove MCP server '{deleteTarget?.name ?? ''}'?"
	confirmLabel="Remove"
	destructive={true}
	onConfirm={confirmDeleteServer}
	onCancel={() => {
		deleteTarget = null;
	}}
>
	<p>
		This removes <strong>{deleteTarget?.name}</strong> from Workbench and disconnects it from all synced AI agent config files.
	</p>
</ConfirmDialog>
