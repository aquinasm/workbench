<script lang="ts">
	import { onMount, tick } from 'svelte';
	import QRCode from 'qrcode';
	import { goto } from '$app/navigation';
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import { buildSiteUrl } from '$lib/format';
	import {
		normalizeDomainBase,
		resolveTestDomain,
		validateDomainForm
	} from '$lib/domainHelpers';
	import type { LocalSite, ShareStatus, ViteHotStatus } from '$lib/types';
	import {
		Globe,
		Plus,
		Search,
		ShieldCheck,
		ExternalLink,
		Copy,
		Check,
		Pencil,
		Trash2,
		FolderOpen,
		Wifi,
		RefreshCw,
		X,
		AlertCircle,
		Lock,
		Share2
	} from 'lucide-svelte';

	let searchQuery = $state('');
	let serverFilter = $state<'all' | 'caddy' | 'apache' | 'https'>('all');
	let copiedDomain = $state<string | null>(null);

	// Add / Edit form state
	let formOpen = $state(false);
	let editingOriginalDomain = $state<string | null>(null);
	let domainInput = $state('');
	let projectPathInput = $state('');
	let serverInput = $state<'caddy' | 'apache'>('caddy');
	let modeInput = $state<'php' | 'proxy' | 'static'>('php');
	let docrootInput = $state('public');
	let proxyPortInput = $state(5173);
	let httpsInput = $state(true);
	let exposeLanInput = $state(false);
	let saving = $state(false);
	let formEl: HTMLFormElement | undefined = $state();
	let domainInputEl: HTMLInputElement | undefined = $state();

	// Public sharing (Cloudflare quick tunnels)
	let shares = $state<ShareStatus[]>([]);
	let shareDialogSite = $state<LocalSite | null>(null);
	let shareAllowInput = $state('');
	let shareBusy = $state(false);
	let shareViteStatus = $state<ViteHotStatus | null>(null);
	let viteHotByDomain = $state<Record<string, ViteHotStatus>>({});
	let clearingHotDomain = $state<string | null>(null);
	let shareQr = $state<Record<string, string>>({});
	let now = $state(Date.now());
	let copiedShare = $state<string | null>(null);

	function shareFor(domain: string): ShareStatus | undefined {
		return shares.find((s) => s.site === domain.toLowerCase());
	}
	function viteFor(domain: string): ViteHotStatus | undefined {
		return viteHotByDomain[domain.toLowerCase()];
	}
	const dialogShare = $derived(shareDialogSite ? shareFor(shareDialogSite.domain) : undefined);

	async function refreshViteStatuses() {
		try {
			const list = await api.listViteHotStatuses();
			const map: Record<string, ViteHotStatus> = {};
			for (const item of list) {
				map[item.domain.toLowerCase()] = item;
			}
			viteHotByDomain = map;
			if (shareDialogSite) {
				shareViteStatus = map[shareDialogSite.domain.toLowerCase()] ?? null;
			}
		} catch {
			// ignore
		}
	}

	async function clearStaleHot(domain: string) {
		clearingHotDomain = domain;
		try {
			const updated = await api.clearStaleViteHot(domain);
			viteHotByDomain = { ...viteHotByDomain, [updated.domain.toLowerCase()]: updated };
			if (shareDialogSite?.domain.toLowerCase() === updated.domain.toLowerCase()) {
				shareViteStatus = updated;
			}
			wb.showToast(`Removed stale public/hot for ${domain}`, 'success');
		} catch (e) {
			wb.showToast(`Couldn't clear public/hot: ${e}`, 'error');
		} finally {
			if (clearingHotDomain === domain) clearingHotDomain = null;
		}
	}

	async function refreshShares() {
		try {
			shares = await api.listShares();
			for (const s of shares) {
				if (s.url && !shareQr[s.url]) {
					const url = s.url;
					QRCode.toDataURL(url, { margin: 1, width: 200 })
						.then((d) => (shareQr = { ...shareQr, [url]: d }))
						.catch(() => {});
				}
			}
		} catch {
			// ignore
		}
	}

	function openShareDialog(site: LocalSite) {
		shareDialogSite = site;
		shareAllowInput = '';
		shareViteStatus = viteFor(site.domain) ?? null;
		void api
			.inspectSiteViteHot(site.domain)
			.then((st) => {
				viteHotByDomain = { ...viteHotByDomain, [st.domain.toLowerCase()]: st };
				if (shareDialogSite?.domain.toLowerCase() === site.domain.toLowerCase()) {
					shareViteStatus = st;
				}
			})
			.catch(() => {});
	}

	async function startShare() {
		if (!shareDialogSite) return;
		const allow = shareAllowInput
			.split(/[\s,;]+/)
			.map((a) => a.trim())
			.filter(Boolean);
		shareBusy = true;
		try {
			shares = await api.startShare(shareDialogSite.domain, allow);
		} catch (e) {
			wb.showToast(`Couldn't share ${shareDialogSite.domain}: ${e}`, 'error');
		} finally {
			shareBusy = false;
		}
	}

	async function stopShare(domain: string) {
		try {
			shares = await api.stopShare(domain);
		} catch (e) {
			wb.showToast(`Couldn't stop sharing: ${e}`, 'error');
		}
	}

	async function copyShareUrl(url: string) {
		try {
			await navigator.clipboard.writeText(url);
			copiedShare = url;
			setTimeout(() => {
				if (copiedShare === url) copiedShare = null;
			}, 1500);
		} catch {
			// ignore clipboard failures
		}
	}

	function timeLeft(iso: string | null): string {
		if (!iso) return '';
		const ms = Date.parse(iso) - now;
		if (ms <= 0) return 'expiring';
		const m = Math.floor(ms / 60000);
		return m >= 60 ? `${Math.floor(m / 60)}h ${m % 60}m left` : `${m}m left`;
	}

	const activeShares = $derived(
		shares.filter((s) => s.state === 'running' || s.state === 'starting')
	);

	async function stopAllShares() {
		try {
			shares = await api.stopAllShares();
		} catch (e) {
			wb.showToast(`Couldn't stop shares: ${e}`, 'error');
		}
	}

	onMount(() => {
		void wb.refreshNetworkStatus();
		void refreshShares();
		void refreshViteStatuses();
		const tick = setInterval(() => (now = Date.now()), 30000);
		let disposed = false;
		let unlisten: (() => void) | null = null;
		let unlistenVite: (() => void) | null = null;
		void api.onSharesChanged(() => void refreshShares()).then((fn) => {
			if (disposed) {
				fn();
			} else {
				unlisten = fn;
			}
		});
		void api.onViteHotChanged(() => void refreshViteStatuses()).then((fn) => {
			if (disposed) {
				fn();
			} else {
				unlistenVite = fn;
			}
		});
		return () => {
			disposed = true;
			clearInterval(tick);
			unlisten?.();
			unlistenVite?.();
		};
	});

	const resolvedDomain = $derived(resolveTestDomain(domainInput));

	const sites = $derived<LocalSite[]>(wb.config.sites ?? []);

	const validationError = $derived(
		validateDomainForm({
			domainInput,
			sites,
			editingOriginalDomain,
			mode: modeInput,
			proxyPort: Number(proxyPortInput)
		})
	);

	const dnsAutoReady = $derived(
		wb.networkStatus != null &&
			(wb.networkStatus.wildcard_dns_enabled || wb.networkStatus.auto_sync_enabled) &&
			wb.networkStatus.portless_enabled &&
			wb.networkStatus.missing_domains.length === 0
	);

	const canSubmit = $derived(
		!!resolvedDomain && !!projectPathInput.trim() && !validationError && !saving
	);

	const filteredSites = $derived.by(() => {
		const q = searchQuery.trim().toLowerCase();
		return sites
			.filter((s) => {
				if (serverFilter === 'caddy' && s.server !== 'caddy') return false;
				if (serverFilter === 'apache' && s.server !== 'apache') return false;
				if (serverFilter === 'https' && !s.https) return false;
				if (q) {
					return (
						s.domain.toLowerCase().includes(q) ||
						s.project_path.toLowerCase().includes(q)
					);
				}
				return true;
			})
			.sort((a, b) => a.domain.localeCompare(b.domain));
	});

	const pmaUrl = $derived.by(() => {
		if (wb.networkStatus?.portless_enabled) {
			return 'https://phpmyadmin.test';
		}
		const pmaSvc = wb.services.find((s) => s.id === 'phpmyadmin');
		return pmaSvc?.url ?? 'http://127.0.0.1:8088';
	});

	function closeForm() {
		formOpen = false;
		editingOriginalDomain = null;
	}

	function focusDomainForm() {
		void tick().then(() => {
			formEl?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
			domainInputEl?.focus();
			domainInputEl?.select();
		});
	}

	function openAddForm() {
		editingOriginalDomain = null;
		domainInput = '';
		projectPathInput = wb.projects[0]?.path ?? '';
		serverInput = 'caddy';
		modeInput = 'php';
		docrootInput = 'public';
		proxyPortInput = 5173;
		httpsInput = true;
		exposeLanInput = false;
		formOpen = true;
		focusDomainForm();
	}

	function openEditForm(site: LocalSite) {
		editingOriginalDomain = site.domain;
		domainInput = normalizeDomainBase(site.domain);
		projectPathInput = site.project_path;
		serverInput = site.server === 'apache' ? 'apache' : 'caddy';
		modeInput = site.mode === 'proxy' ? 'proxy' : site.mode === 'static' ? 'static' : 'php';
		docrootInput = site.docroot_subpath ?? '';
		proxyPortInput = site.proxy_port ?? 5173;
		httpsInput = site.https ?? false;
		exposeLanInput = site.expose_lan ?? false;
		formOpen = true;
		focusDomainForm();
	}

	function onProjectSelected(path: string) {
		projectPathInput = path;
		if (!editingOriginalDomain && !domainInput.trim()) {
			const proj = wb.projects.find((p) => p.path === path);
			if (proj) {
				domainInput = normalizeDomainBase(proj.name);
				if (proj.kind === 'laravel') {
					modeInput = 'php';
					docrootInput = 'public';
				} else if (proj.kind === 'php') {
					modeInput = 'php';
					docrootInput = '';
				} else if (proj.kind === 'sveltekit' || proj.kind === 'node') {
					modeInput = 'proxy';
					proxyPortInput = 5173;
				}
			}
		}
	}

	async function browseProjectFolder() {
		const picked = await api.pickFolder();
		if (picked) {
			projectPathInput = picked;
			if (!editingOriginalDomain && !domainInput.trim()) {
				const leaf = picked.split(/[\\/]/).filter(Boolean).pop() ?? '';
				domainInput = normalizeDomainBase(leaf);
			}
		}
	}

	async function handleSaveDomain(e: SubmitEvent) {
		e.preventDefault();
		if (!canSubmit) return;
		saving = true;
		try {
			const previousDomain = editingOriginalDomain ?? undefined;
			const ok = await wb.addLocalSite(
				{
					domain: resolvedDomain,
					project_path: projectPathInput.trim(),
					server: serverInput,
					mode: modeInput,
					proxy_port: modeInput === 'proxy' ? Number(proxyPortInput) : null,
					docroot_subpath:
						modeInput !== 'proxy' && docrootInput.trim() ? docrootInput.trim() : null,
					https: httpsInput,
					expose_lan: exposeLanInput
				},
				previousDomain
			);
			if (ok) {
				closeForm();
				if (previousDomain && previousDomain.toLowerCase() !== resolvedDomain.toLowerCase()) {
					await refreshShares();
				}
			}
		} finally {
			saving = false;
		}
	}

	async function handleRemoveSite(domain: string) {
		const ok = await wb.removeLocalSite(domain);
		if (ok) {
			if (editingOriginalDomain?.toLowerCase() === domain.toLowerCase()) {
				closeForm();
			}
			await refreshShares();
		}
	}

	async function copyUrl(domain: string, url: string) {
		try {
			await navigator.clipboard.writeText(url);
			copiedDomain = domain;
			setTimeout(() => {
				if (copiedDomain === domain) copiedDomain = null;
			}, 1500);
		} catch {
			// ignore clipboard failures
		}
	}
</script>

<svelte:window
	onkeydown={(e) => {
		if (e.key === 'Escape' && shareDialogSite) {
			shareDialogSite = null;
		}
	}}
/>

<div class="mx-auto w-full max-w-6xl space-y-5">
	<!-- Page Header -->
	<header
		class="flex flex-wrap items-end justify-between gap-4 border-b pb-4"
		style="border-color: var(--border-subtle);"
	>
		<div>
			<h1 class="text-xl font-bold tracking-[-0.025em]" style="color: var(--text-primary);">
				Domains
			</h1>
			<p class="mt-0.5 text-xs" style="color: var(--text-muted);">
				Manage local <span class="font-mono">.test</span> domains across Caddy and Apache simultaneously.
			</p>
		</div>

		<div class="flex flex-wrap items-center gap-2">
			{#if activeShares.length > 0}
				<button
					type="button"
					onclick={stopAllShares}
					class="wb-btn-danger"
					title="Stop all active public shares"
				>
					Stop Shares ({activeShares.length})
				</button>
			{/if}
			<button
				type="button"
				disabled={wb.syncingDns}
				onclick={() => wb.syncHostsDns()}
				class="wb-btn"
				title="Configure .test DNS and local HTTP/HTTPS routing"
			>
				<RefreshCw class="h-3.5 w-3.5 {wb.syncingDns ? 'animate-spin' : ''}" />
				{dnsAutoReady ? 'Sync DNS' : 'Setup .test DNS'}
			</button>
			<button
				type="button"
				disabled={wb.trustingCa}
				onclick={() => wb.trustLocalCa()}
				class="wb-btn"
				title="Trust Caddy's local root CA for HTTPS"
			>
				<ShieldCheck class="h-3.5 w-3.5" />
				{wb.trustingCa ? 'Trusting CA...' : wb.networkStatus?.ca_trusted ? 'CA Trusted' : 'Trust Local CA'}
			</button>
			<button type="button" onclick={openAddForm} class="wb-btn-primary">
				<Plus class="h-3.5 w-3.5" />
				Add Domain
			</button>
		</div>
	</header>

	<!-- Live DNS, Routing & CA Status Strip -->
	{#if wb.networkStatus}
		<section
			class="flex flex-wrap items-center justify-between gap-3 rounded-xl border px-3.5 py-2.5 text-xs"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			<div class="flex flex-wrap items-center gap-x-4 gap-y-1.5">
				<div class="flex items-center gap-2">
					<span
						class="h-1.5 w-1.5 rounded-full"
						style="background-color: {wb.networkStatus.wildcard_dns_enabled ||
						wb.networkStatus.missing_domains.length === 0
							? 'var(--success)'
							: 'var(--warning)'};"
					></span>
					<span style="color: var(--text-muted);">DNS</span>
					<strong class="font-mono font-medium" style="color: var(--text-primary);">
						{#if wb.networkStatus.wildcard_dns_enabled}
							*.test
						{:else if wb.networkStatus.auto_sync_enabled && wb.networkStatus.missing_domains.length === 0}
							Auto-sync
						{:else if wb.networkStatus.missing_domains.length === 0}
							Synced ({wb.networkStatus.synced_domains.length})
						{:else}
							{wb.networkStatus.missing_domains.length} pending
						{/if}
					</strong>
				</div>

				<span class="hidden h-3.5 w-px sm:inline-block" style="background-color: var(--border-subtle);"></span>

				<div class="flex items-center gap-2">
					<span
						class="h-1.5 w-1.5 rounded-full"
						style="background-color: {wb.networkStatus.portless_enabled
							? 'var(--success)'
							: 'var(--warning)'};"
					></span>
					<span style="color: var(--text-muted);">Routing</span>
					<strong class="font-mono font-medium" style="color: var(--text-primary);">
						{wb.networkStatus.portless_enabled
							? ':80 / :443'
							: `:${wb.networkStatus.caddy_port} / :${wb.networkStatus.caddy_https_port}`}
					</strong>
				</div>

				<span class="hidden h-3.5 w-px sm:inline-block" style="background-color: var(--border-subtle);"></span>

				<div class="flex items-center gap-2">
					<span
						class="h-1.5 w-1.5 rounded-full"
						style="background-color: {wb.networkStatus.ca_trusted
							? 'var(--success)'
							: 'var(--warning)'};"
					></span>
					<span style="color: var(--text-muted);">SSL CA</span>
					<strong class="font-mono font-medium" style="color: var(--text-primary);">
						{wb.networkStatus.ca_trusted ? 'Trusted' : 'Untrusted'}
					</strong>
				</div>
			</div>

			<div class="flex items-center gap-3">
				{#if !dnsAutoReady}
					<span class="text-[11px]" style="color: var(--warning);">
						Setup needed
					</span>
				{/if}
				{#if wb.networkStatus.lan_ip}
					<div class="flex items-center gap-1.5 font-mono text-[11px]" style="color: var(--text-muted);">
						<Wifi class="h-3.5 w-3.5" style="color: var(--accent);" />
						{wb.networkStatus.lan_ip}
					</div>
				{/if}
			</div>
		</section>
	{/if}

	<!-- Add / Edit Domain Form -->
	{#if formOpen}
		<form
			bind:this={formEl}
			onsubmit={handleSaveDomain}
			class="rounded-[18px] p-5 space-y-4"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
		>
			<div class="flex items-center justify-between gap-2">
				<div>
					<h2 class="text-sm font-semibold" style="color: var(--text-primary);">
						{editingOriginalDomain ? `Edit ${editingOriginalDomain}` : 'Link New Local Domain'}
					</h2>
					<p class="text-xs" style="color: var(--text-secondary);">
						Assign a local <span class="font-mono">.test</span> domain backed by Caddy or Apache.
					</p>
				</div>
				<button
					type="button"
					onclick={closeForm}
					class="rounded-full p-1.5 transition hover:bg-[var(--bg-surface-hover)]"
					style="color: var(--text-muted);"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			<div class="grid grid-cols-1 gap-3.5 md:grid-cols-2">
				<!-- Domain Input -->
				<label class="space-y-1.5">
					<span class="wb-kicker block">Domain</span>
					<div
						class="flex items-center overflow-hidden rounded-[10px]"
						style="background-color: var(--bg-elevated);"
					>
						<input
							bind:this={domainInputEl}
							type="text"
							bind:value={domainInput}
							placeholder="myapp"
							required
							class="wb-bare-input min-w-0 flex-1 px-3 py-2 font-mono text-xs"
							style="color: var(--text-primary);"
						/>
						<span
							class="shrink-0 px-3 py-2 font-mono text-xs font-semibold select-none"
							style="background-color: var(--accent-soft); color: var(--accent);"
						>
							.test
						</span>
					</div>
				</label>

				<!-- Project Folder Selector -->
				<div class="space-y-1.5">
					<span class="wb-kicker block">Project Directory</span>
					<div class="flex items-center gap-2">
						<select
							value={wb.projects.some((p) => p.path === projectPathInput) ? projectPathInput : ''}
							onchange={(e) => {
								const v = (e.currentTarget as HTMLSelectElement).value;
								if (v) onProjectSelected(v);
							}}
							class="min-w-0 flex-1 rounded-[10px] px-3 py-2 text-xs"
							style="background-color: var(--bg-elevated); color: var(--text-primary);"
						>
							<option value="">Select discovered project...</option>
							{#each wb.projects as p (p.path)}
								<option value={p.path}>{p.name} ({p.kind})</option>
							{/each}
						</select>
						<button type="button" onclick={browseProjectFolder} class="wb-btn shrink-0">
							<FolderOpen class="h-3.5 w-3.5" />
							Browse
						</button>
					</div>
					{#if projectPathInput}
						<div class="truncate font-mono text-[10.5px]" style="color: var(--text-muted);">
							{projectPathInput}
						</div>
					{/if}
				</div>

				<!-- Server Selector -->
				<label class="space-y-1.5">
					<span class="wb-kicker block">Web Server</span>
					<select
						bind:value={serverInput}
						class="w-full rounded-[10px] px-3 py-2 text-xs"
						style="background-color: var(--bg-elevated); color: var(--text-primary);"
					>
						<option value="caddy">Caddy (Fast reverse proxy & native HTTPS)</option>
						<option value="apache">Apache HTTP (.htaccess support, proxied via Caddy)</option>
					</select>
				</label>

				<!-- Serving Mode -->
				<label class="space-y-1.5">
					<span class="wb-kicker block">Serving Mode</span>
					<select
						bind:value={modeInput}
						class="w-full rounded-[10px] px-3 py-2 text-xs"
						style="background-color: var(--bg-elevated); color: var(--text-primary);"
					>
						<option value="php">PHP / Laravel (Per-project PHP worker)</option>
						<option value="proxy">Reverse Proxy (Vite / Node / Next.js port)</option>
						<option value="static">Static Files</option>
					</select>
				</label>

				{#if modeInput === 'proxy'}
					<label class="space-y-1.5">
						<span class="wb-kicker block">Upstream Port</span>
						<input
							type="number"
							min="1024"
							max="65535"
							bind:value={proxyPortInput}
							class="w-full rounded-[10px] px-3 py-2 font-mono text-xs"
							style="background-color: var(--bg-elevated); color: var(--text-primary);"
						/>
					</label>
				{:else}
					<label class="space-y-1.5">
						<span class="wb-kicker block">Docroot Subfolder</span>
						<input
							type="text"
							bind:value={docrootInput}
							placeholder="public (leave empty for project root)"
							class="w-full rounded-[10px] px-3 py-2 font-mono text-xs"
							style="background-color: var(--bg-elevated); color: var(--text-primary);"
						/>
					</label>
				{/if}

				<!-- HTTPS & LAN Toggles -->
				<div class="grid grid-cols-2 gap-2.5 self-end">
					<label
						class="flex cursor-pointer items-center justify-between gap-2 rounded-[10px] px-3 py-2"
						style="background-color: var(--bg-elevated);"
					>
						<span class="text-xs font-medium" style="color: var(--text-primary);">HTTPS (SSL)</span>
						<input type="checkbox" bind:checked={httpsInput} class="h-4 w-4 cursor-pointer" />
					</label>
					<label
						class="flex cursor-pointer items-center justify-between gap-2 rounded-[10px] px-3 py-2"
						style="background-color: var(--bg-elevated);"
					>
						<span class="text-xs font-medium" style="color: var(--text-primary);">LAN Expose</span>
						<input type="checkbox" bind:checked={exposeLanInput} class="h-4 w-4 cursor-pointer" />
					</label>
				</div>
			</div>

			{#if validationError}
				<div
					class="flex items-center gap-2 rounded-[10px] px-3 py-2 text-xs"
					style="background-color: color-mix(in srgb, var(--danger) 12%, transparent); color: var(--danger);"
				>
					<AlertCircle class="h-3.5 w-3.5 shrink-0" />
					<span>{validationError}</span>
				</div>
			{/if}

			<div class="flex items-center justify-between gap-3 pt-1">
				<span class="font-mono text-xs" style="color: var(--accent);">
					{#if resolvedDomain}
						{httpsInput ? 'https' : 'http'}://{resolvedDomain}
					{/if}
				</span>
				<div class="flex items-center gap-2">
					<button type="button" onclick={closeForm} class="wb-btn">Cancel</button>
					<button type="submit" disabled={!canSubmit} class="wb-btn-primary">
						{saving ? 'Saving...' : editingOriginalDomain ? 'Update Domain' : 'Create Domain'}
					</button>
				</div>
			</div>
		</form>
	{/if}

	<!-- Search & Filter Toolbar -->
	<div class="flex flex-wrap items-center justify-between gap-3">
		<div
			class="flex h-9 min-w-[220px] flex-1 max-w-md items-center gap-2 rounded-xl border px-3"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			<Search class="h-3.5 w-3.5 shrink-0" style="color: var(--text-muted);" />
			<input
				type="text"
				bind:value={searchQuery}
				placeholder="Filter domains or project paths..."
				class="wb-bare-input min-w-0 flex-1 text-xs"
				style="color: var(--text-primary);"
			/>
			{#if searchQuery}
				<button
					type="button"
					onclick={() => (searchQuery = '')}
					class="rounded p-0.5 transition hover:bg-[var(--bg-elevated)]"
					style="color: var(--text-muted);"
					aria-label="Clear filter"
				>
					<X class="h-3 w-3" />
				</button>
			{/if}
		</div>

		<div
			class="inline-flex items-center gap-0.5 rounded-xl border p-1"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			{#each [
				{ id: 'all', label: `All (${sites.length})` },
				{ id: 'caddy', label: 'Caddy' },
				{ id: 'apache', label: 'Apache' },
				{ id: 'https', label: 'HTTPS' }
			] as tab (tab.id)}
				<button
					type="button"
					onclick={() => (serverFilter = tab.id as 'all' | 'caddy' | 'apache' | 'https')}
					class="rounded-lg px-2.5 py-1 text-xs font-medium transition"
					style={serverFilter === tab.id
						? 'background-color: var(--accent-soft); color: var(--accent);'
						: 'color: var(--text-secondary);'}
				>
					{tab.label}
				</button>
			{/each}
		</div>
	</div>

	<!-- Built-in System Domain (phpMyAdmin) -->
	<section class="space-y-2">
		<div class="wb-kicker">System Domain</div>
		<div
			class="flex items-center justify-between gap-3 rounded-2xl border px-4 py-3 transition hover:bg-[var(--bg-surface-hover)]"
			style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
		>
			<div class="flex min-w-0 items-center gap-3">
				<div
					class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
					style="background-color: {wb.networkStatus?.portless_enabled
						? 'color-mix(in srgb, var(--success) 14%, transparent)'
						: 'var(--accent-soft)'}; color: {wb.networkStatus?.portless_enabled
						? 'var(--success)'
						: 'var(--accent)'};"
					title={wb.networkStatus?.portless_enabled ? 'HTTPS enabled' : 'Local HTTP'}
				>
					{#if wb.networkStatus?.portless_enabled}
						<Lock class="h-3.5 w-3.5" />
					{:else}
						<Globe class="h-3.5 w-3.5" />
					{/if}
				</div>
				<div class="min-w-0">
					<div class="flex flex-wrap items-center gap-2">
						<button
							type="button"
							onclick={() => api.openExternalUrl(pmaUrl)}
							class="font-mono text-[13px] font-semibold transition hover:underline"
							style="color: var(--text-primary);"
						>
							phpmyadmin.test
						</button>
						<span class="wb-pill text-[10px] font-mono">SYSTEM</span>
						<span class="wb-pill text-[10px] font-mono">Caddy → :8088</span>
					</div>
					<div class="mt-0.5 truncate text-[11.5px]" style="color: var(--text-muted);">
						Reserved built-in domain for phpMyAdmin web interface
					</div>
				</div>
			</div>

			<div class="flex shrink-0 items-center gap-1">
				<button
					type="button"
					onclick={() => copyUrl('phpmyadmin.test', pmaUrl)}
					class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
					style="color: var(--text-secondary);"
					title="Copy URL"
				>
					{#if copiedDomain === 'phpmyadmin.test'}
						<Check class="h-3.5 w-3.5" style="color: var(--success);" />
					{:else}
						<Copy class="h-3.5 w-3.5" />
					{/if}
				</button>
				<button
					type="button"
					onclick={() => api.openExternalUrl(pmaUrl)}
					class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
					style="color: var(--text-secondary);"
					title="Open in Browser"
				>
					<ExternalLink class="h-3.5 w-3.5" />
				</button>
			</div>
		</div>
	</section>

	<!-- Linked Project Domains -->
	<section class="space-y-2">
		<div class="wb-kicker">Project Domains ({filteredSites.length})</div>

		{#if filteredSites.length === 0}
			<div
				class="flex flex-col items-center justify-center rounded-2xl border px-6 py-12 text-center"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle);"
			>
				<Globe class="h-7 w-7" style="color: var(--text-muted);" />
				<p class="mt-3 text-sm font-medium" style="color: var(--text-primary);">
					{sites.length === 0 ? 'No custom domains linked yet' : 'No domains match your filter'}
				</p>
				<p class="mt-1 text-xs" style="color: var(--text-muted);">
					Link any project to a clean <span class="font-mono">.test</span> domain backed by Caddy or Apache.
				</p>
				{#if sites.length === 0}
					<button type="button" onclick={openAddForm} class="wb-btn-primary mt-4">
						<Plus class="h-3.5 w-3.5" />
						Add Your First Domain
					</button>
				{/if}
			</div>
		{:else}
			<div
				class="overflow-hidden rounded-2xl border divide-y"
				style="background-color: var(--bg-surface); border-color: var(--border-subtle); --tw-divide-color: var(--border-subtle);"
			>
				{#each filteredSites as site (site.domain)}
					{@const siteUrl = buildSiteUrl(site, wb.networkStatus)}
					<div
						class="group flex items-center justify-between gap-3 px-4 py-3 transition hover:bg-[var(--bg-surface-hover)]"
						style="border-color: var(--border-subtle);"
					>
						<div class="flex min-w-0 flex-1 items-center gap-3">
							<div
								class="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
								style="background-color: {site.https
									? 'color-mix(in srgb, var(--success) 14%, transparent)'
									: 'var(--bg-elevated)'}; color: {site.https
									? 'var(--success)'
									: 'var(--text-muted)'};"
								title={site.https ? 'HTTPS enabled' : 'HTTP only'}
							>
								{#if site.https}
									<Lock class="h-3.5 w-3.5" />
								{:else}
									<Globe class="h-3.5 w-3.5" />
								{/if}
							</div>

							<div class="min-w-0 flex-1">
								<div class="flex flex-wrap items-center gap-2">
									<button
										type="button"
										onclick={() => api.openExternalUrl(siteUrl)}
										class="truncate font-mono text-[13px] font-semibold transition hover:underline"
										style="color: var(--text-primary);"
										title="Open {siteUrl}"
									>
										{site.domain}
									</button>
									<span
										class="wb-pill font-mono text-[10px] uppercase"
										style={site.server === 'caddy'
											? 'background-color: var(--accent-soft); color: var(--accent);'
											: ''}
									>
										{site.server}
									</span>
									<span class="wb-pill font-mono text-[10px] uppercase">
										{site.mode === 'proxy'
											? `Proxy :${site.proxy_port ?? 5173}`
											: site.mode}
									</span>
									{#if site.expose_lan}
										<span class="wb-pill font-mono text-[10px]">LAN</span>
									{/if}
									{#if shareFor(site.domain)?.state === 'running'}
										<span
											class="wb-pill font-mono text-[10px]"
											style="background-color: color-mix(in srgb, var(--success) 14%, transparent); color: var(--success);"
										>
											Shared
										</span>
									{/if}
									{#if viteFor(site.domain)?.state === 'running'}
										{@const vh = viteFor(site.domain)!}
										<span
											class="wb-pill font-mono text-[10px]"
											style="background-color: color-mix(in srgb, var(--success) 14%, transparent); color: var(--success);"
											title="Vite dev server is live ({vh.upstream_addr ?? `:${vh.port}`}) and auto-proxied on local .test and Cloudflare tunnels"
										>
											Vite :{vh.port ?? 5173}
										</span>
									{:else if viteFor(site.domain)?.state === 'stale'}
										<button
											type="button"
											disabled={clearingHotDomain === site.domain}
											onclick={() => void clearStaleHot(site.domain)}
											class="wb-pill font-mono text-[10px] transition hover:opacity-85 disabled:opacity-50"
											style="background-color: color-mix(in srgb, var(--warning) 16%, transparent); color: var(--warning);"
											title="public/hot points to a stopped Vite server. Click to remove the stale file so built assets load."
										>
											{clearingHotDomain === site.domain
												? 'Clearing hot…'
												: 'Stale public/hot · Clear'}
										</button>
									{/if}
								</div>
								<div class="mt-0.5 truncate font-mono text-[11px]" style="color: var(--text-muted);">
									{site.project_path}{site.docroot_subpath ? `/${site.docroot_subpath}` : ''}
								</div>
							</div>
						</div>

						<div class="flex shrink-0 items-center gap-0.5">
							<button
								type="button"
								onclick={() => copyUrl(site.domain, siteUrl)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
								style="color: var(--text-secondary);"
								title="Copy {siteUrl}"
							>
								{#if copiedDomain === site.domain}
									<Check class="h-3.5 w-3.5" style="color: var(--success);" />
								{:else}
									<Copy class="h-3.5 w-3.5" />
								{/if}
							</button>
							<button
								type="button"
								onclick={() => api.openExternalUrl(siteUrl)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
								style="color: var(--text-secondary);"
								title="Open in Browser"
							>
								<ExternalLink class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => openShareDialog(site)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
								style="color: {shareFor(site.domain)?.state === 'running'
									? 'var(--success)'
									: 'var(--text-secondary)'};"
								title="Share publicly"
							>
								<Share2 class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => openEditForm(site)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
								style="color: var(--text-secondary);"
								title="Edit Domain"
							>
								<Pencil class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => goto(`/projects/detail?path=${encodeURIComponent(site.project_path)}`)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--bg-elevated)]"
								style="color: var(--text-secondary);"
								title="Open Project"
							>
								<FolderOpen class="h-3.5 w-3.5" />
							</button>
							<button
								type="button"
								onclick={() => void handleRemoveSite(site.domain)}
								class="flex h-8 w-8 items-center justify-center rounded-lg transition hover:bg-[var(--danger-soft)] hover:text-[var(--danger)]"
								style="color: var(--text-muted);"
								title="Unlink Domain"
							>
								<Trash2 class="h-3.5 w-3.5" />
							</button>
						</div>
					</div>
				{/each}
			</div>
		{/if}
	</section>
</div>

{#if shareDialogSite}
	{@const sh = dialogShare}
	<div
		class="fixed inset-0 z-50 flex items-center justify-center p-4"
		style="background-color: rgba(0,0,0,0.45);"
		role="presentation"
		onclick={(e) => {
			if (e.target === e.currentTarget) shareDialogSite = null;
		}}
	>
		<div
			class="w-full max-w-md space-y-4 rounded-[18px] p-5"
			style="background-color: var(--bg-surface); box-shadow: var(--shadow-card);"
			role="dialog"
			aria-label="Share {shareDialogSite.domain}"
		>
			<div class="flex items-start justify-between gap-2">
				<div>
					<h2 class="text-sm font-semibold" style="color: var(--text-primary);">
						Share {shareDialogSite.domain}
					</h2>
					<p class="text-xs" style="color: var(--text-secondary);">
						Temporary public link through a Cloudflare quick tunnel. For previews only; it ends
						when you stop it, after 8 hours, or when Workbench quits.
					</p>
				</div>
				<button
					type="button"
					onclick={() => (shareDialogSite = null)}
					class="rounded-full p-1.5 transition hover:bg-[var(--bg-surface-hover)]"
					style="color: var(--text-muted);"
				>
					<X class="h-4 w-4" />
				</button>
			</div>

			{#if !sh}
				<label class="block space-y-1.5">
					<span class="wb-kicker block">Only these people (optional)</span>
					<textarea
						bind:value={shareAllowInput}
						rows="2"
						placeholder="colleague@acme.com, *@client.com"
						class="wb-bare-input w-full rounded-[10px] px-3 py-2 font-mono text-xs"
						style="background-color: var(--bg-elevated); color: var(--text-primary);"
					></textarea>
					<span class="block text-[11px]" style="color: var(--text-muted);">
						Leave empty to let anyone with the link in. Listed people get a one-time code by email
						from Cloudflare.
					</span>
				</label>
				<ul class="list-disc space-y-1 pl-4 text-[11px]" style="color: var(--text-muted);">
					<li>Everything the site serves is public, as if it were deployed.</li>
					<li>
						Dotfiles (<span class="font-mono">.env</span>, <span class="font-mono">.git</span>) and
						dev tools (Telescope, Horizon, Debugbar, …) are blocked for visitors.
					</li>
					<li style="color: var(--warning);">
						Debug mode isn't switched off for visitors: if <span class="font-mono">APP_DEBUG</span>
						is on, they see error details. Turn it off while sharing.
					</li>
					<li>
						Links the app builds from its host or <span class="font-mono">APP_URL</span> may still
						point at <span class="font-mono">{shareDialogSite.domain}</span>.
					</li>
					{#if shareDialogSite.mode === 'proxy'}
						<li style="color: var(--warning);">
							This site proxies a dev server: visitors see its error overlay and source code.
						</li>
					{/if}
					{#if shareViteStatus?.state === 'running'}
						{#if shareDialogSite.server === 'caddy'}
							<li style="color: var(--success);">
								Vite dev server on <span class="font-mono">:{shareViteStatus.port ?? 5173}</span> is
								live — Workbench will automatically proxy its CSS, JS, and HMR through this tunnel.
							</li>
						{:else}
							<li style="color: var(--warning);">
								Vite dev server is active on an Apache site (<span class="font-mono">public/hot</span>):
								switch this site to Caddy for automatic Vite proxying, or run
								<span class="font-mono">npm run build</span> and stop Vite before sharing.
							</li>
						{/if}
					{:else if shareViteStatus?.state === 'stale'}
						<li style="color: var(--warning);">
							Stale <span class="font-mono">public/hot</span> detected (nothing is listening on
							<span class="font-mono">:{shareViteStatus.port ?? 5173}</span>): CSS/JS assets will fail
							to load. Start <span class="font-mono">npm run dev</span> or
							<button
								type="button"
								disabled={clearingHotDomain === shareDialogSite.domain}
								onclick={() => void clearStaleHot(shareDialogSite!.domain)}
								class="underline font-medium hover:opacity-80 disabled:opacity-50"
							>
								{clearingHotDomain === shareDialogSite.domain
									? 'removing stale public/hot…'
									: 'remove stale public/hot'}
							</button>.
						</li>
					{/if}
					{#if !shareDialogSite.docroot_subpath}
						<li>
							Docroot is the project root: sensitive files like <span class="font-mono">.env</span>, <span class="font-mono">.git</span>, <span class="font-mono">/storage/logs/*</span>, and <span class="font-mono">*.sql</span> are blocked, but other files in the root are reachable.
						</li>
					{/if}
					<li>Visitors arrive via <span class="font-mono">127.0.0.1</span>, so any app logic trusting localhost IP will treat external visitors as local.</li>
					<li>Caddy must be running. Limits: 200 concurrent requests, no server-sent events.</li>
				</ul>
				<div class="flex justify-end">
					<button
						type="button"
						onclick={startShare}
						disabled={shareBusy}
						class="wb-btn-primary disabled:opacity-50"
					>
						{shareBusy ? 'Starting…' : 'Share'}
					</button>
				</div>
			{:else if sh.state === 'running' && sh.url}
				<div class="flex items-center gap-2 rounded-[10px] px-3 py-2" style="background-color: var(--bg-elevated);">
					<span class="min-w-0 flex-1 truncate font-mono text-xs" style="color: var(--text-primary);">
						{sh.url}
					</span>
					<button
						type="button"
						onclick={() => copyShareUrl(sh.url!)}
						class="rounded-lg p-1.5 hover:bg-[var(--bg-surface-hover)]"
						style="color: var(--text-secondary);"
						title="Copy link"
					>
						{#if copiedShare === sh.url}
							<Check class="h-3.5 w-3.5" style="color: var(--success);" />
						{:else}
							<Copy class="h-3.5 w-3.5" />
						{/if}
					</button>
					<button
						type="button"
						onclick={() => api.openExternalUrl(sh.url!)}
						class="rounded-lg p-1.5 hover:bg-[var(--bg-surface-hover)]"
						style="color: var(--text-secondary);"
						title="Open"
					>
						<ExternalLink class="h-3.5 w-3.5" />
					</button>
				</div>
				{#if shareQr[sh.url]}
					<img src={shareQr[sh.url]} alt="QR code for {sh.url}" class="mx-auto h-40 w-40 rounded-lg bg-white" />
				{/if}
				{#if shareViteStatus?.state === 'running' && shareDialogSite.server === 'caddy'}
					<p
						class="rounded-[10px] px-3 py-2 text-[11px]"
						style="background-color: color-mix(in srgb, var(--success) 12%, transparent); color: var(--success);"
					>
						Vite dev server (<span class="font-mono">:{shareViteStatus.port ?? 5173}</span>) is
						auto-proxied through this tunnel.
					</p>
				{:else if shareViteStatus?.state === 'running'}
					<p
						class="rounded-[10px] px-3 py-2 text-[11px]"
						style="background-color: color-mix(in srgb, var(--warning) 12%, transparent); color: var(--warning);"
					>
						<span class="font-mono">public/hot</span> exists on an Apache site — switch to Caddy for
						automatic Vite proxying or run <span class="font-mono">npm run build</span> and stop Vite
						if styles are missing.
					</p>
				{:else if shareViteStatus?.state === 'stale'}
					<div
						class="flex flex-wrap items-center justify-between gap-2 rounded-[10px] px-3 py-2 text-[11px]"
						style="background-color: color-mix(in srgb, var(--warning) 12%, transparent); color: var(--warning);"
					>
						<span>
							Stale <span class="font-mono">public/hot</span> (Vite not listening on
							<span class="font-mono">:{shareViteStatus.port ?? 5173}</span>) — styles won't load.
						</span>
						<button
							type="button"
							disabled={clearingHotDomain === shareDialogSite.domain}
							onclick={() => void clearStaleHot(shareDialogSite!.domain)}
							class="wb-btn !px-2 !py-0.5 !text-[10.5px]"
						>
							{clearingHotDomain === shareDialogSite.domain ? 'Removing…' : 'Remove stale hot'}
						</button>
					</div>
				{/if}
				<p class="text-center text-[11px]" style="color: var(--text-muted);">
					{timeLeft(sh.expires_at)}
					{#if sh.allow.length}· only {sh.allow.join(', ')}{:else}· anyone with the link{/if}
				</p>
				<div class="flex justify-end">
					<button
						type="button"
						onclick={() => stopShare(sh.site)}
						class="wb-btn-danger"
					>
						Stop sharing
					</button>
				</div>
			{:else if sh.state === 'failed'}
				<div class="flex items-start gap-2 text-xs" style="color: var(--danger);">
					<AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0" />
					<span>{sh.error ?? 'Sharing failed.'}</span>
				</div>
				{#if sh.log.length}
					<pre
						class="max-h-32 overflow-auto rounded-[10px] p-2 font-mono text-[10px]"
						style="background-color: var(--bg-elevated); color: var(--text-muted);">{sh.log.slice(-12).join('\n')}</pre>
				{/if}
				<div class="flex justify-end gap-2">
					<button
						type="button"
						onclick={() => stopShare(sh.site)}
						class="wb-btn"
					>
						Dismiss
					</button>
					<button
						type="button"
						onclick={async () => {
							shareAllowInput = sh.allow.join(', ');
							await stopShare(sh.site);
							await startShare();
						}}
						class="wb-btn-primary"
					>
						Try again
					</button>
				</div>
			{:else}
				<div class="flex items-center gap-2 text-xs" style="color: var(--text-secondary);">
					<RefreshCw class="h-3.5 w-3.5 animate-spin" />
					Opening the tunnel… the first share downloads cloudflared.
				</div>
				<div class="flex justify-end">
					<button
						type="button"
						onclick={() => stopShare(sh.site)}
						class="wb-btn"
					>
						Cancel
					</button>
				</div>
			{/if}
		</div>
	</div>
{/if}
