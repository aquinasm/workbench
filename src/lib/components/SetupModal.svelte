<script lang="ts">
	import { goto } from '$app/navigation';
	import { wb } from '$lib/stores/workbench.svelte';
	import { api } from '$lib/api';
	import {
		Terminal,
		Globe,
		ShieldCheck,
		CheckCircle2,
		Loader2,
		Sparkles,
		FolderPlus,
		ArrowRight,
		ArrowLeft,
		Copy,
		Check,
		Info,
		Keyboard,
		X,
		Lock,
		Layers
	} from 'lucide-svelte';

	type OsKind = 'macos' | 'windows' | 'linux';

	const STEPS = [
		{ id: 'welcome', label: 'Welcome' },
		{ id: 'shims', label: 'PATH Shims' },
		{ id: 'dns', label: '.test DNS' },
		{ id: 'ca', label: 'HTTPS CA' },
		{ id: 'ready', label: 'Ready' }
	] as const;

	let dialogEl: HTMLDialogElement | undefined = $state();
	let stepIndex = $state(0);
	let shellBusy = $state(false);
	let caddyInstallBusy = $state(false);
	let errorMsg = $state<string | null>(null);
	let copiedKey = $state<string | null>(null);

	const detectedOs = $derived.by<OsKind>(() => {
		const raw = wb.shellStatus?.os_platform?.toLowerCase();
		if (raw === 'macos' || raw === 'windows' || raw === 'linux') return raw;
		if (typeof navigator !== 'undefined') {
			const ua = navigator.userAgent.toLowerCase();
			if (ua.includes('mac')) return 'macos';
			if (ua.includes('win')) return 'windows';
		}
		return 'linux';
	});

	const osMeta = $derived.by(() => {
		if (detectedOs === 'macos') {
			return {
				name: 'macOS',
				modKey: '⌘',
				shellLabel: wb.shellStatus?.shell_name || 'zsh',
				profilePath: wb.shellStatus?.profile_path || '~/.zshrc',
				shimsPath: wb.shellStatus?.shims_path || '~/.workbench/shims',
				reloadCmd:
					wb.shellStatus?.shell_name === 'fish'
						? 'source ~/.config/fish/config.fish'
						: wb.shellStatus?.shell_name === 'bash'
							? 'source ~/.bash_profile'
							: 'source ~/.zshrc',
				verifyCmd: 'which php && which node',
				dnsSummary:
					'Installs a native /etc/resolver/test wildcard resolver (127.0.0.1:15353) and a persistent pf LaunchDaemon so http://*.test (:80) and https://*.test (:443) work across reboots.',
				dnsSteps: [
					'Workbench runs a lightweight built-in UDP DNS responder on 127.0.0.1:15353 for all *.test domains.',
					'Creates /etc/resolver/test and /etc/pf.anchors/dev.aquinas.workbench plus a boot LaunchDaemon so portless :80/:443 routing persists after restarts.',
					'macOS will show one native Administrator password prompt — future domains work automatically with zero /etc/hosts edits.'
				],
				caSummary:
					'Adds Caddy’s local root certificate to your macOS Login Keychain with SSL trust policies so Safari, Chrome, Arc, Edge, and curl trust https://*.test.',
				caNotes: [
					'macOS Keychain will ask for Touch ID or your login password to trust the local root CA.',
					'Firefox uses its own certificate store: open about:config and set security.enterprise_roots.enabled = true.'
				],
				caCopyCmd: 'security.enterprise_roots.enabled'
			};
		}
		if (detectedOs === 'windows') {
			return {
				name: 'Windows',
				modKey: 'Ctrl+',
				shellLabel: 'Windows User PATH',
				profilePath:
					wb.shellStatus?.profile_path ||
					'HKCU\\Environment\\Path (User PATH)',
				shimsPath: wb.shellStatus?.shims_path || '%LOCALAPPDATA%\\Workbench\\shims',
				reloadCmd: 'Open a new terminal (or restart apps like Claude / VS Code)',
				verifyCmd: 'where.exe git; where.exe node; where.exe php',
				dnsSummary:
					'One-time Windows setup that enables automatic zero-prompt .test domain syncing and configures netsh portproxy rules forwarding :80 and :443 to Caddy.',
				dnsSteps: [
					'Grants your Windows account write access to C:\\Windows\\System32\\drivers\\etc\\hosts so future domain adds, renames, and removals sync automatically with zero UAC prompts.',
					'Configures netsh interface portproxy rules for 127.0.0.1 and ::1 (:80 / :443) and flushes the Windows DNS cache.',
					'Windows will show a single UAC Administrator prompt during this initial setup.'
				],
				caSummary:
					'Installs Caddy’s local root CA into Windows Trusted Root Certification Authorities (Local Machine) for automatic HTTPS in Chrome, Edge, and Brave.',
				caNotes: [
					'Approve the Windows UAC Administrator prompt once so Chrome, Edge, and Brave trust https://*.test certificates without warnings.',
					'Firefox uses its own trust setting: open about:config and set security.enterprise_roots.enabled = true.'
				],
				caCopyCmd: 'Set-ExecutionPolicy -Scope CurrentUser RemoteSigned'
			};
		}
		return {
			name: 'Linux',
			modKey: 'Ctrl+',
			shellLabel: wb.shellStatus?.shell_name || 'bash',
			profilePath: wb.shellStatus?.profile_path || '~/.bashrc',
			shimsPath: wb.shellStatus?.shims_path || '~/.workbench/shims',
			reloadCmd:
				wb.shellStatus?.shell_name === 'zsh'
					? 'source ~/.zshrc'
					: wb.shellStatus?.shell_name === 'fish'
						? 'source ~/.config/fish/config.fish'
						: 'source ~/.bashrc',
			verifyCmd: 'which php && which node',
			dnsSummary:
				'Syncs linked .test domains into /etc/hosts and configures loopback iptables NAT redirects for :80 and :443 via pkexec.',
			dnsSteps: [
				'Writes linked .test domains into /etc/hosts inside a cleanly removable Workbench marker block.',
				'Adds loopback iptables / ip6tables NAT REDIRECT rules so you can visit http:// and https:// without port numbers.',
				'Your desktop polkit prompt (pkexec) will request your password once when syncing domains.'
			],
			caSummary:
				'Installs Caddy’s local root CA into your distro’s system trust store and browser NSS database (Chrome / Firefox).',
			caNotes: [
				'Supports Debian/Ubuntu (update-ca-certificates), Fedora/RHEL/Arch (update-ca-trust), and openSUSE.',
				'If Chrome or Firefox still shows a certificate warning, ensure libnss3-tools (or nss-tools) is installed and re-run Trust Local CA.'
			],
			caCopyCmd: 'sudo apt install -y libnss3-tools'
		};
	});

	const shellReady = $derived(wb.shellStatus?.installed === true);
	const dnsReady = $derived(
		wb.networkStatus != null &&
			wb.networkStatus.missing_domains.length === 0 &&
			wb.networkStatus.portless_enabled &&
			(wb.networkStatus.wildcard_dns_enabled || wb.networkStatus.auto_sync_enabled)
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
			stepIndex = 0;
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

	async function copySnippet(key: string, text: string) {
		try {
			await navigator.clipboard.writeText(text);
			copiedKey = key;
			setTimeout(() => {
				if (copiedKey === key) copiedKey = null;
			}, 1600);
		} catch {
			// ignore clipboard errors
		}
	}

	async function runShellStep(): Promise<boolean> {
		shellBusy = true;
		errorMsg = null;
		try {
			wb.shellStatus = await api.installShellIntegration();
			if (wb.shellStatus.installed) {
				wb.showToast('PATH shims installed cleanly', 'success');
				return true;
			}
			errorMsg =
				'Shell integration completed, but shims were not detected on PATH. Please retry or check Settings.';
			return false;
		} catch (e) {
			errorMsg = `Shell integration failed: ${e}`;
			return false;
		} finally {
			shellBusy = false;
		}
	}

	async function runDnsStep(): Promise<boolean> {
		errorMsg = null;
		const ok = await wb.syncHostsDns();
		if (!ok) {
			errorMsg = 'Local DNS setup was cancelled or failed. You can retry anytime in Settings.';
		}
		return ok;
	}

	async function runCaStep(): Promise<boolean> {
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

	async function runRemainingSteps() {
		wb.setupRunning = true;
		errorMsg = null;
		try {
			if (!shellReady) {
				const ok = await runShellStep();
				if (!ok) return;
			}
			if (!dnsReady) {
				const ok = await runDnsStep();
				if (!ok) return;
			}
			if (!caReady) {
				const ok = await runCaStep();
				if (!ok) return;
			}
			if (shellReady && dnsReady && caReady) {
				wb.showToast('Workbench setup complete!', 'success');
				stepIndex = STEPS.length - 1;
			}
		} finally {
			wb.setupRunning = false;
		}
	}

	async function finishAndGo(route?: string) {
		await wb.dismissInitialSetup();
		if (route) {
			void goto(route);
		}
	}
</script>

<dialog
	bind:this={dialogEl}
	aria-labelledby="wb-onboarding-title"
	oncancel={(e) => {
		if (anyBusy) e.preventDefault();
	}}
	onclose={handleClose}
	class="w-full max-w-2xl"
>
	<!-- Header & Stepper -->
	<div
		class="border-b px-6 pt-5 pb-4 space-y-4"
		style="border-color: var(--border-subtle); background-color: var(--bg-sidebar);"
	>
		<div class="flex items-start justify-between gap-3">
			<div class="flex items-center gap-3">
				<div
					class="flex h-10 w-10 shrink-0 items-center justify-center rounded-xl"
					style="background-color: var(--accent-soft); color: var(--accent);"
				>
					<Sparkles class="h-5 w-5" />
				</div>
				<div>
					<div class="flex items-center gap-2">
						<h2
							id="wb-onboarding-title"
							class="text-base font-semibold tracking-tight"
							style="color: var(--text-primary);"
						>
							Workbench Onboarding
						</h2>
						<span
							class="rounded-full px-2 py-0.5 font-mono text-[10px] font-medium"
							style="background-color: var(--accent-soft); color: var(--accent);"
						>
							{osMeta.name}
						</span>
					</div>
					<p class="mt-0.5 text-xs" style="color: var(--text-muted);">
						Step {stepIndex + 1} of {STEPS.length} — guided setup tailored for {osMeta.name}.
					</p>
				</div>
			</div>

			<button
				type="button"
				disabled={anyBusy}
				onclick={() => void wb.dismissInitialSetup()}
				class="rounded-lg p-1.5 transition hover:bg-[var(--bg-surface)]"
				style="color: var(--text-muted);"
				aria-label="Close onboarding"
			>
				<X class="h-4 w-4" />
			</button>
		</div>

		<!-- Stepper pills -->
		<nav aria-label="Onboarding steps" class="grid grid-cols-5 gap-1.5">
			{#each STEPS as step, idx (step.id)}
				{@const active = stepIndex === idx}
				{@const stepDone =
					(step.id === 'shims' && shellReady) ||
					(step.id === 'dns' && dnsReady) ||
					(step.id === 'ca' && caReady) ||
					(step.id === 'ready' && allReady)}
				<button
					type="button"
					disabled={anyBusy}
					onclick={() => {
						errorMsg = null;
						stepIndex = idx;
					}}
					class="flex items-center justify-center gap-1.5 rounded-lg px-2 py-1.5 text-[11px] font-medium transition"
					style="
						background-color: {active ? 'var(--bg-surface)' : 'transparent'};
						color: {active ? 'var(--text-primary)' : stepDone ? 'var(--success)' : 'var(--text-muted)'};
						border: 1px solid {active ? 'var(--border-subtle)' : 'transparent'};
					"
				>
					{#if stepDone}
						<CheckCircle2 class="h-3 w-3 shrink-0" style="color: var(--success);" />
					{:else}
						<span class="font-mono text-[10px] opacity-70">{idx + 1}.</span>
					{/if}
					<span class="truncate">{step.label}</span>
				</button>
			{/each}
		</nav>
	</div>

	<!-- Body -->
	<div class="p-6 space-y-4 min-h-[300px]">
		{#if stepIndex === 0}
			<!-- Step 1: Welcome + Workspace Folder -->
			<div class="space-y-4">
				<div>
					<h3 class="text-sm font-semibold" style="color: var(--text-primary);">
						Welcome to Workbench for {osMeta.name}
					</h3>
					<p class="mt-1 text-xs leading-relaxed" style="color: var(--text-secondary);">
						Workbench manages your local runtimes, background services, <code class="font-mono">.test</code> domains, HTTPS certificates, and idle project storage from one fast native app.
					</p>
				</div>

				<div class="grid grid-cols-1 gap-2.5 sm:grid-cols-3">
					<div class="rounded-xl p-3 space-y-1" style="background-color: var(--bg-app);">
						<div class="flex items-center gap-1.5 text-xs font-semibold" style="color: var(--text-primary);">
							<Terminal class="h-3.5 w-3.5" style="color: var(--accent);" />
							PATH Shims
						</div>
						<p class="text-[11px] leading-snug" style="color: var(--text-muted);">
							Auto-switch PHP, Node, pnpm, Composer & Flutter versions per project folder.
						</p>
					</div>
					<div class="rounded-xl p-3 space-y-1" style="background-color: var(--bg-app);">
						<div class="flex items-center gap-1.5 text-xs font-semibold" style="color: var(--text-primary);">
							<Globe class="h-3.5 w-3.5" style="color: var(--accent);" />
							Portless .test DNS
						</div>
						<p class="text-[11px] leading-snug" style="color: var(--text-muted);">
							Open projects at clean <code class="font-mono">https://myapp.test</code> URLs.
						</p>
					</div>
					<div class="rounded-xl p-3 space-y-1" style="background-color: var(--bg-app);">
						<div class="flex items-center gap-1.5 text-xs font-semibold" style="color: var(--text-primary);">
							<Lock class="h-3.5 w-3.5" style="color: var(--success);" />
							Trusted Local SSL
						</div>
						<p class="text-[11px] leading-snug" style="color: var(--text-muted);">
							Automatic local HTTPS certificates backed by Caddy’s local root CA.
						</p>
					</div>
				</div>

				<!-- Quick Workspace Folder Picker -->
				<div
					class="rounded-xl border p-3.5 space-y-2.5"
					style="background-color: var(--bg-app); border-color: var(--border-subtle);"
				>
					<div class="flex items-center justify-between gap-3">
						<div>
							<div class="text-xs font-semibold" style="color: var(--text-primary);">
								Your Workspace Folders
							</div>
							<div class="text-[11px]" style="color: var(--text-muted);">
								Pick where your code lives so Workbench can discover Laravel, Node, Flutter, and Rust projects.
							</div>
						</div>
						<button
							type="button"
							onclick={() => wb.addWorkspaceFolder()}
							class="wb-btn shrink-0 text-xs"
						>
							<FolderPlus class="h-3.5 w-3.5" />
							Add Folder
						</button>
					</div>
					{#if wb.config.scan_roots.length > 0}
						<div class="flex flex-wrap gap-1.5">
							{#each wb.config.scan_roots as root (root)}
								<span
									class="inline-flex max-w-full items-center gap-1.5 rounded-lg px-2.5 py-1 font-mono text-[11px]"
									style="background-color: var(--bg-surface); color: var(--text-secondary);"
								>
									<span class="truncate">{root}</span>
								</span>
							{/each}
						</div>
					{:else}
						<div class="font-mono text-[11px]" style="color: var(--text-muted);">
							No workspace folders added yet — you can add one now or later in Settings.
						</div>
					{/if}
				</div>
			</div>
		{:else if stepIndex === 1}
			<!-- Step 2: PATH Shims (OS-specific) -->
			<div class="space-y-4">
				<div class="flex items-start justify-between gap-3">
					<div>
						<h3 class="text-sm font-semibold" style="color: var(--text-primary);">
							Shell Integration & PATH Shims ({osMeta.name})
						</h3>
						<p class="mt-1 text-xs leading-relaxed" style="color: var(--text-secondary);">
							Workbench prepends its shims folder to your <code class="font-mono">{osMeta.shellLabel}</code> PATH so running <code class="font-mono">php</code>, <code class="font-mono">node</code>, <code class="font-mono">pnpm</code>, <code class="font-mono">composer</code>, <code class="font-mono">flutter</code>, or <code class="font-mono">git</code> automatically resolves your configured version.
						</p>
					</div>
					<span
						class="inline-flex shrink-0 items-center gap-1 rounded-full px-2.5 py-1 text-[11px] font-medium"
						style="background-color: {shellReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'color-mix(in srgb, var(--warning) 16%, transparent)'}; color: {shellReady
							? 'var(--success)'
							: 'var(--warning)'};"
					>
						{#if shellReady}
							<CheckCircle2 class="h-3 w-3" />
							Installed
						{:else}
							Not installed
						{/if}
					</span>
				</div>

				<div
					class="rounded-xl p-3.5 font-mono text-[11px] space-y-1.5"
					style="background-color: var(--bg-app); color: var(--text-secondary);"
				>
					<div class="flex justify-between gap-2">
						<span style="color: var(--text-muted);">Profile</span>
						<span class="truncate" style="color: var(--text-primary);">{osMeta.profilePath}</span>
					</div>
					<div class="flex justify-between gap-2">
						<span style="color: var(--text-muted);">Shims dir</span>
						<span class="truncate" style="color: var(--text-primary);">{osMeta.shimsPath}</span>
					</div>
				</div>

				<div class="space-y-2">
					<div class="text-xs font-medium" style="color: var(--text-primary);">
						Reload your terminal after setup
					</div>
					<div
						class="flex items-center justify-between gap-2 rounded-xl border px-3 py-2 font-mono text-xs"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-primary);"
					>
						<code class="truncate">{osMeta.reloadCmd}</code>
						<button
							type="button"
							onclick={() => copySnippet('reload', osMeta.reloadCmd)}
							class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition hover:bg-[var(--bg-surface)]"
							style="color: var(--text-muted);"
							title="Copy command"
						>
							{#if copiedKey === 'reload'}
								<Check class="h-3.5 w-3.5" style="color: var(--success);" />
							{:else}
								<Copy class="h-3.5 w-3.5" />
							{/if}
						</button>
					</div>
					<div
						class="flex items-center justify-between gap-2 rounded-xl border px-3 py-2 font-mono text-[11px]"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-secondary);"
					>
						<span class="truncate">Verify: <code style="color: var(--text-primary);">{osMeta.verifyCmd}</code></span>
						<button
							type="button"
							onclick={() => copySnippet('verify', osMeta.verifyCmd)}
							class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition hover:bg-[var(--bg-surface)]"
							style="color: var(--text-muted);"
							title="Copy verify command"
						>
							{#if copiedKey === 'verify'}
								<Check class="h-3.5 w-3.5" style="color: var(--success);" />
							{:else}
								<Copy class="h-3.5 w-3.5" />
							{/if}
						</button>
					</div>
					{#if detectedOs === 'windows'}
						<div
							class="flex items-start gap-2 rounded-xl px-3 py-2 text-[11px]"
							style="background-color: var(--accent-soft); color: var(--text-secondary);"
						>
							<Info class="mt-0.5 h-3.5 w-3.5 shrink-0" style="color: var(--accent);" />
							<span>
								Adds native <code class="font-mono">.exe</code> shims to your Windows User <code class="font-mono">PATH</code> so Command Prompt, PowerShell, Git Bash, VS Code, and Claude all detect Workbench runtimes. Restart already-open apps to pick up the new <code class="font-mono">PATH</code>.
							</span>
						</div>
					{/if}
				</div>

				<div class="pt-1">
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runShellStep()}
						class="wb-btn-primary"
					>
						{#if shellBusy}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
							Installing Shims...
						{:else}
							<Terminal class="h-3.5 w-3.5" />
							{shellReady ? 'Reinstall & Sync Shims' : 'Install PATH Shims'}
						{/if}
					</button>
				</div>
			</div>
		{:else if stepIndex === 2}
			<!-- Step 3: Local .test DNS & Portless Routing (OS-specific) -->
			<div class="space-y-4">
				<div class="flex items-start justify-between gap-3">
					<div>
						<h3 class="text-sm font-semibold" style="color: var(--text-primary);">
							Local <code class="font-mono">*.test</code> DNS & Portless Routing ({osMeta.name})
						</h3>
						<p class="mt-1 text-xs leading-relaxed" style="color: var(--text-secondary);">
							{osMeta.dnsSummary}
						</p>
					</div>
					<span
						class="inline-flex shrink-0 items-center gap-1 rounded-full px-2.5 py-1 text-[11px] font-medium"
						style="background-color: {dnsReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'color-mix(in srgb, var(--warning) 16%, transparent)'}; color: {dnsReady
							? 'var(--success)'
							: 'var(--warning)'};"
					>
						{#if dnsReady}
							<CheckCircle2 class="h-3 w-3" />
							Active
						{:else}
							Setup needed
						{/if}
					</span>
				</div>

				<div class="rounded-xl p-3.5 space-y-2" style="background-color: var(--bg-app);">
					<div class="wb-kicker">How it works on {osMeta.name}</div>
					<ol class="list-decimal space-y-1.5 pl-4 text-xs leading-relaxed" style="color: var(--text-secondary);">
						{#each osMeta.dnsSteps as item}
							<li>{item}</li>
						{/each}
					</ol>
				</div>

				<div class="flex flex-wrap items-center gap-2 pt-1">
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runDnsStep()}
						class="wb-btn-primary"
					>
						{#if wb.syncingDns}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
							Configuring DNS...
						{:else}
							<Globe class="h-3.5 w-3.5" />
							{dnsReady ? 'Re-sync .test DNS' : 'Configure .test DNS'}
						{/if}
					</button>
					{#if dnsReady}
						<span class="text-xs" style="color: var(--success);">
							HTTP :80 / HTTPS :443 routing is active.
						</span>
					{/if}
				</div>
			</div>
		{:else if stepIndex === 3}
			<!-- Step 4: Local HTTPS Root CA (OS-specific) -->
			<div class="space-y-4">
				<div class="flex items-start justify-between gap-3">
					<div>
						<h3 class="text-sm font-semibold" style="color: var(--text-primary);">
							Local HTTPS Root Certificate ({osMeta.name})
						</h3>
						<p class="mt-1 text-xs leading-relaxed" style="color: var(--text-secondary);">
							{osMeta.caSummary}
						</p>
					</div>
					<span
						class="inline-flex shrink-0 items-center gap-1 rounded-full px-2.5 py-1 text-[11px] font-medium"
						style="background-color: {caReady
							? 'color-mix(in srgb, var(--success) 16%, transparent)'
							: 'color-mix(in srgb, var(--warning) 16%, transparent)'}; color: {caReady
							? 'var(--success)'
							: 'var(--warning)'};"
					>
						{#if caReady}
							<CheckCircle2 class="h-3 w-3" />
							Trusted
						{:else}
							Not trusted
						{/if}
					</span>
				</div>

				<div class="rounded-xl p-3.5 space-y-2" style="background-color: var(--bg-app);">
					<div class="wb-kicker">{osMeta.name} Browser & Keychain Notes</div>
					<ul class="list-disc space-y-1.5 pl-4 text-xs leading-relaxed" style="color: var(--text-secondary);">
						{#each osMeta.caNotes as note}
							<li>{note}</li>
						{/each}
					</ul>
				</div>

				{#if detectedOs === 'macos' || detectedOs === 'linux'}
					<div
						class="flex items-center justify-between gap-2 rounded-xl border px-3 py-2 font-mono text-[11px]"
						style="background-color: var(--bg-app); border-color: var(--border-subtle); color: var(--text-secondary);"
					>
						<span class="truncate">
							{detectedOs === 'macos' ? 'Firefox pref:' : 'NSS tools:'}
							<code style="color: var(--text-primary);">{osMeta.caCopyCmd}</code>
						</span>
						<button
							type="button"
							onclick={() => copySnippet('ca-tip', osMeta.caCopyCmd)}
							class="flex h-7 w-7 shrink-0 items-center justify-center rounded-md transition hover:bg-[var(--bg-surface)]"
							style="color: var(--text-muted);"
							title="Copy"
						>
							{#if copiedKey === 'ca-tip'}
								<Check class="h-3.5 w-3.5" style="color: var(--success);" />
							{:else}
								<Copy class="h-3.5 w-3.5" />
							{/if}
						</button>
					</div>
				{/if}

				<div class="flex flex-wrap items-center gap-2 pt-1">
					<button
						type="button"
						disabled={anyBusy}
						onclick={() => void runCaStep()}
						class="wb-btn-primary"
					>
						{#if caddyInstallBusy}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
							Installing Caddy...
						{:else if wb.trustingCa}
							<Loader2 class="h-3.5 w-3.5 animate-spin" />
							Trusting CA...
						{:else}
							<ShieldCheck class="h-3.5 w-3.5" />
							{#if caReady}
								Re-trust Local SSL CA
							{:else if !caddyAvailable}
								Install Caddy & Trust CA
							{:else}
								Trust Local SSL CA
							{/if}
						{/if}
					</button>
					{#if caReady}
						<span class="text-xs" style="color: var(--success);">
							Local root CA is trusted on {osMeta.name}.
						</span>
					{/if}
				</div>
			</div>
		{:else}
			<!-- Step 5: Summary & Quick-Start Shortcuts -->
			<div class="space-y-4">
				<div class="flex items-start justify-between gap-3">
					<div>
						<h3 class="text-sm font-semibold" style="color: var(--text-primary);">
							{allReady ? "You're all set!" : 'Setup Summary'}
						</h3>
						<p class="mt-0.5 text-xs" style="color: var(--text-secondary);">
							{allReady
								? `Workbench is fully configured on ${osMeta.name}.`
								: 'You can finish any remaining step below or revisit this guide anytime from Settings.'}
						</p>
					</div>
					{#if !allReady}
						<button
							type="button"
							disabled={anyBusy}
							onclick={() => void runRemainingSteps()}
							class="wb-btn-primary shrink-0 text-xs"
						>
							{#if wb.setupRunning}
								<Loader2 class="h-3.5 w-3.5 animate-spin" />
								Setting up...
							{:else}
								Set Up Remaining
							{/if}
						</button>
					{/if}
				</div>

				<!-- Checklist summary -->
				<div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
					{#each [
						{ label: 'PATH Shims', ready: shellReady, step: 1 },
						{ label: '*.test DNS', ready: dnsReady, step: 2 },
						{ label: 'HTTPS Root CA', ready: caReady, step: 3 }
					] as item}
						<button
							type="button"
							onclick={() => (stepIndex = item.step)}
							class="flex items-center justify-between rounded-xl p-3 text-left transition hover:opacity-90"
							style="background-color: var(--bg-app);"
						>
							<span class="text-xs font-medium" style="color: var(--text-primary);">{item.label}</span>
							<span
								class="inline-flex items-center gap-1 text-[11px] font-medium"
								style="color: {item.ready ? 'var(--success)' : 'var(--warning)'};"
							>
								{#if item.ready}
									<CheckCircle2 class="h-3.5 w-3.5" />
									Ready
								{:else}
									Pending
								{/if}
							</span>
						</button>
					{/each}
				</div>

				<!-- OS-specific shortcuts & next actions -->
				<div class="rounded-xl p-3.5 space-y-2.5" style="background-color: var(--bg-app);">
					<div class="flex items-center gap-1.5 wb-kicker">
						<Keyboard class="h-3 w-3" />
						Quick Shortcuts ({osMeta.name})
					</div>
					<div class="grid grid-cols-1 gap-2 sm:grid-cols-3 text-[11px]" style="color: var(--text-secondary);">
						<div class="flex items-center justify-between gap-2">
							<span>Command Palette</span>
							<kbd class="rounded px-1.5 py-0.5 font-mono text-[10px]" style="background-color: var(--bg-surface); color: var(--text-primary);">{osMeta.modKey}K</kbd>
						</div>
						<div class="flex items-center justify-between gap-2">
							<span>Rescan Projects</span>
							<kbd class="rounded px-1.5 py-0.5 font-mono text-[10px]" style="background-color: var(--bg-surface); color: var(--text-primary);">{osMeta.modKey}R</kbd>
						</div>
						<div class="flex items-center justify-between gap-2">
							<span>Switch Views</span>
							<kbd class="rounded px-1.5 py-0.5 font-mono text-[10px]" style="background-color: var(--bg-surface); color: var(--text-primary);">{osMeta.modKey}1–9</kbd>
						</div>
					</div>
				</div>

				<div class="flex flex-wrap items-center gap-2">
					<button type="button" onclick={() => void finishAndGo('/services')} class="wb-btn text-xs">
						<Layers class="h-3.5 w-3.5" />
						Open Services
					</button>
					<button type="button" onclick={() => void finishAndGo('/domains')} class="wb-btn text-xs">
						<Globe class="h-3.5 w-3.5" />
						Manage Domains
					</button>
				</div>
			</div>
		{/if}

		{#if errorMsg}
			<div
				class="rounded-xl px-3.5 py-2.5 text-xs"
				style="background-color: var(--danger-soft); color: var(--danger);"
			>
				{errorMsg}
			</div>
		{/if}
	</div>

	<!-- Footer Navigation -->
	<div
		class="flex items-center justify-between gap-2 border-t px-6 py-3.5"
		style="border-color: var(--border-subtle); background-color: var(--bg-sidebar);"
	>
		<button
			type="button"
			disabled={anyBusy}
			onclick={() => void wb.dismissInitialSetup()}
			class="wb-btn text-xs"
		>
			{stepIndex === STEPS.length - 1 ? 'Close' : 'Skip for now'}
		</button>

		<div class="flex items-center gap-2">
			{#if stepIndex > 0}
				<button
					type="button"
					disabled={anyBusy}
					onclick={() => {
						errorMsg = null;
						stepIndex -= 1;
					}}
					class="wb-btn text-xs"
				>
					<ArrowLeft class="h-3.5 w-3.5" />
					Back
				</button>
			{/if}

			{#if stepIndex < STEPS.length - 1}
				<button
					type="button"
					disabled={anyBusy}
					onclick={() => {
						errorMsg = null;
						stepIndex += 1;
					}}
					class="wb-btn-primary text-xs"
				>
					Next
					<ArrowRight class="h-3.5 w-3.5" />
				</button>
			{:else}
				<button
					type="button"
					disabled={anyBusy}
					onclick={() => void finishAndGo()}
					class="wb-btn-primary text-xs"
				>
					Finish & Start Building
				</button>
			{/if}
		</div>
	</div>
</dialog>
