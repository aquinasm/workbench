<script lang="ts">
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import {
		Terminal,
		Globe,
		ShieldCheck,
		CheckCircle2,
		Loader2,
		Sparkles
	} from 'lucide-svelte';

	let dialogEl: HTMLDialogElement | undefined = $state();
	let shellBusy = $state(false);
	let caddyInstallBusy = $state(false);
	let errorMsg = $state<string | null>(null);

	const shellReady = $derived(wb.shellStatus?.installed === true);
	const dnsReady = $derived(
		wb.networkStatus != null &&
			wb.networkStatus.missing_domains.length === 0 &&
			wb.networkStatus.portless_enabled
	);
	const caReady = $derived(wb.networkStatus?.ca_trusted === true);
	const caddyAvailable = $derived(wb.networkStatus?.caddy_available === true);
	const allReady = $derived(shellReady && dnsReady && caReady);
	const anyBusy = $derived(
		wb.setupRunning || shellBusy || wb.syncingDns || wb.trustingCa || caddyInstallBusy
	);

	$effect(() => {
		if (!dialogEl) return;
		if (wb.setupPromptOpen && !dialogEl.open) {
			errorMsg = null;
			dialogEl.showModal();
		} else if (!wb.setupPromptOpen && dialogEl.open) {
			dialogEl.close();
		}
	});

	function handleClose() {
		if (wb.setupPromptOpen) {
			void wb.dismissInitialSetup();
		}
	}

	async function runShellStep(): Promise<boolean> {
		if (shellReady) return true;
		shellBusy = true;
		errorMsg = null;
		try {
			wb.shellStatus = await api.installShellIntegration();
			return wb.shellStatus.installed;
		} catch (e) {
			errorMsg = `Shell integration failed: ${e}`;
			return false;
		} finally {
			shellBusy = false;
		}
	}

	async function runDnsStep(): Promise<boolean> {
		if (dnsReady) return true;
		errorMsg = null;
		const ok = await wb.syncHostsDns();
		if (!ok) {
			errorMsg = 'Local DNS setup was cancelled or failed. You can retry anytime in Settings.';
		}
		return ok;
	}

	async function runCaStep(): Promise<boolean> {
		if (caReady) return true;
		errorMsg = null;
		if (!wb.networkStatus?.caddy_available) {
			caddyInstallBusy = true;
			try {
				await api.installService('caddy');
				await Promise.all([wb.refreshServices(), wb.refreshNetworkStatus()]);
			} catch (e) {
				errorMsg = `Could not install Caddy for local HTTPS: ${e}`;
				return false;
			} finally {
				caddyInstallBusy = false;
			}
		}
		const ok = await wb.trustLocalCa();
		if (!ok) {
			errorMsg = 'Local HTTPS CA trust was cancelled or failed. You can retry anytime in Settings.';
		}
		return ok;
	}

	async function runAllSteps() {
		wb.setupRunning = true;
		errorMsg = null;
		try {
			if (!shellReady) {
				await runShellStep();
			}
			if (!dnsReady) {
				const dnsOk = await runDnsStep();
				if (!dnsOk) return;
			}
			if (!caReady) {
				const caOk = await runCaStep();
				if (!caOk) return;
			}
			if (shellReady && dnsReady && caReady) {
				wb.showToast('Workbench initial setup complete!', 'success');
				await wb.dismissInitialSetup();
			}
		} finally {
			wb.setupRunning = false;
		}
	}
</script>

<dialog
	bind:this={dialogEl}
	aria-labelledby="wb-setup-title"
	onclose={handleClose}
	class="w-full max-w-lg"
>
	<div class="p-5 space-y-4">
		<div class="flex items-start gap-3">
			<div
				class="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl"
				style="background-color: var(--accent-soft); color: var(--accent);"
			>
				<Sparkles class="h-5 w-5" />
			</div>
			<div>
				<h2 id="wb-setup-title" class="text-base font-semibold" style="color: var(--text-primary);">
					Complete Workbench Setup
				</h2>
				<p class="mt-0.5 text-xs leading-relaxed" style="color: var(--text-muted);">
					Configure PATH shims, wildcard <code class="font-mono">*.test</code> DNS routing, and local HTTPS certificates so sites work out of the box.
				</p>
			</div>
		</div>

		<div class="space-y-2.5">
			<!-- Step 1: Shell Integration (PATH Shims) -->
			<div
				class="flex items-center justify-between gap-3 rounded-xl p-3.5"
				style="background-color: var(--bg-app);"
			>
				<div class="flex items-start gap-3 min-w-0">
					<div
						class="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
						style="background-color: {shellReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'var(--accent-soft)'}; color: {shellReady ? 'var(--success)' : 'var(--accent)'};"
					>
						{#if shellBusy}
							<Loader2 class="h-4 w-4 animate-spin" />
						{:else if shellReady}
							<CheckCircle2 class="h-4 w-4" />
						{:else}
							<Terminal class="h-4 w-4" />
						{/if}
					</div>
					<div class="min-w-0">
						<div class="text-xs font-semibold" style="color: var(--text-primary);">
							Shell Integration (PATH Shims)
						</div>
						<div class="mt-0.5 text-[11px] leading-snug" style="color: var(--text-muted);">
							{#if shellReady}
								Installed automatically in <code class="font-mono">{wb.shellStatus?.profile_path}</code>.
							{:else}
								Adds Workbench shims to your shell PATH for per-project runtime versions.
							{/if}
						</div>
					</div>
				</div>
				{#if shellReady}
					<span
						class="shrink-0 rounded-full px-2.5 py-0.5 text-[11px] font-medium"
						style="background-color: color-mix(in srgb, var(--success) 16%, transparent); color: var(--success);"
					>
						Ready
					</span>
				{:else}
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runShellStep()}
						class="wb-btn shrink-0 text-xs"
					>
						{shellBusy ? 'Installing...' : 'Install'}
					</button>
				{/if}
			</div>

			<!-- Step 2: Local .test DNS & Portless Routing -->
			<div
				class="flex items-center justify-between gap-3 rounded-xl p-3.5"
				style="background-color: var(--bg-app);"
			>
				<div class="flex items-start gap-3 min-w-0">
					<div
						class="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
						style="background-color: {dnsReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'color-mix(in srgb, var(--warning) 16%, transparent)'}; color: {dnsReady
							? 'var(--success)'
							: 'var(--warning)'};"
					>
						{#if wb.syncingDns}
							<Loader2 class="h-4 w-4 animate-spin" />
						{:else if dnsReady}
							<CheckCircle2 class="h-4 w-4" />
						{:else}
							<Globe class="h-4 w-4" />
						{/if}
					</div>
					<div class="min-w-0">
						<div class="text-xs font-semibold" style="color: var(--text-primary);">
							Local <code class="font-mono">*.test</code> DNS & Portless Routing
						</div>
						<div class="mt-0.5 text-[11px] leading-snug" style="color: var(--text-muted);">
							{#if dnsReady}
								Active on HTTP :80 / HTTPS :443 with persistent reboot support.
							{:else}
								Sets up wildcard <code class="font-mono">.test</code> DNS and <code class="font-mono">:80/:443</code> routing (one-time admin prompt).
							{/if}
						</div>
					</div>
				</div>
				{#if dnsReady}
					<span
						class="shrink-0 rounded-full px-2.5 py-0.5 text-[11px] font-medium"
						style="background-color: color-mix(in srgb, var(--success) 16%, transparent); color: var(--success);"
					>
						Active
					</span>
				{:else}
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runDnsStep()}
						class="wb-btn shrink-0 text-xs"
					>
						{wb.syncingDns ? 'Configuring...' : 'Configure'}
					</button>
				{/if}
			</div>

			<!-- Step 3: Local HTTPS Root CA -->
			<div
				class="flex items-center justify-between gap-3 rounded-xl p-3.5"
				style="background-color: var(--bg-app);"
			>
				<div class="flex items-start gap-3 min-w-0">
					<div
						class="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-lg"
						style="background-color: {caReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'var(--accent-soft)'}; color: {caReady ? 'var(--success)' : 'var(--accent)'};"
					>
						{#if wb.trustingCa || caddyInstallBusy}
							<Loader2 class="h-4 w-4 animate-spin" />
						{:else if caReady}
							<CheckCircle2 class="h-4 w-4" />
						{:else}
							<ShieldCheck class="h-4 w-4" />
						{/if}
					</div>
					<div class="min-w-0">
						<div class="text-xs font-semibold" style="color: var(--text-primary);">
							Local HTTPS Root CA
						</div>
						<div class="mt-0.5 text-[11px] leading-snug" style="color: var(--text-muted);">
							{#if caReady}
								Caddy's local root certificate is trusted by your system.
							{:else if !caddyAvailable}
								Installs Caddy and trusts its local root CA for warning-free <code class="font-mono">https://</code>.
							{:else}
								Trusts Caddy's local root CA in your system keychain for <code class="font-mono">https://*.test</code>.
							{/if}
						</div>
					</div>
				</div>
				{#if caReady}
					<span
						class="shrink-0 rounded-full px-2.5 py-0.5 text-[11px] font-medium"
						style="background-color: color-mix(in srgb, var(--success) 16%, transparent); color: var(--success);"
					>
						Trusted
					</span>
				{:else}
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runCaStep()}
						class="wb-btn shrink-0 text-xs"
					>
						{#if caddyInstallBusy}
							Installing Caddy...
						{:else if wb.trustingCa}
							Trusting...
						{:else}
							Trust CA
						{/if}
					</button>
				{/if}
			</div>
		</div>

		{#if errorMsg}
			<div
				class="rounded-xl px-3.5 py-2.5 text-xs"
				style="background-color: var(--danger-soft); color: var(--danger);"
			>
				{errorMsg}
			</div>
		{/if}
	</div>

	<div
		class="flex items-center justify-between gap-2 border-t px-5 py-3"
		style="border-color: var(--border-subtle); background-color: var(--bg-sidebar);"
	>
		<button
			type="button"
			disabled={anyBusy}
			onclick={() => void wb.dismissInitialSetup()}
			class="wb-btn"
		>
			{allReady ? 'Close' : 'Skip for now'}
		</button>
		{#if allReady}
			<button
				type="button"
				onclick={() => void wb.dismissInitialSetup()}
				class="wb-btn-primary"
			>
				Done
			</button>
		{:else}
			<button
				type="button"
				disabled={anyBusy}
				onclick={() => void runAllSteps()}
				class="wb-btn-primary"
			>
				{#if wb.setupRunning}
					<Loader2 class="h-3.5 w-3.5 animate-spin" />
					Setting up...
				{:else}
					Set Up All
				{/if}
			</button>
		{/if}
	</div>
</dialog>
