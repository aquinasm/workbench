import { api } from '$lib/api';
import { applyProjectPinUpdate } from '$lib/projectHelpers';
import type { UnlistenFn } from '@tauri-apps/api/event';
import type {
	AppUpdateProgressEvent,
	CatalogSyncStatus,
	CleanupStats,
	CloneRepoPayload,
	CloneResult,
	DbTransferProgressEvent,
	DeleteMode,
	GitGlobalConfig,
	GitHubRepo,
	GitHubStatus,
	GitStatus,
	GlobalCacheInfo,
	LocalSite,
	NetworkStatus,
	ProjectInfo,
	RuntimeProgressEvent,
	RuntimeVersionEntry,
	RustupStatus,
	ServiceProgressEvent,
	ServiceStatusInfo,
	ShellIntegrationStatus,
	UpdateCheckResult,
	VcRedistStatus,
	WakeLogEvent,
	WorkbenchConfig,
	WorkbenchConfigPatch
} from '$lib/types';

class WorkbenchStore {
	config = $state<WorkbenchConfig>({
		scan_roots: [],
		delete_mode: 'permanent',
		stale_days: 14,
		theme: 'system'
	});

	projects = $state<ProjectInfo[]>([]);
	totalReclaimable = $state(0);
	lastScanMs = $state<number | null>(null);
	scanningProjects = $state(false);

	caches = $state<GlobalCacheInfo[]>([]);
	scanningCaches = $state(false);

	stats = $state<CleanupStats>({
		total_bytes_reclaimed: 0,
		total_cleanups: 0,
		recent: []
	});

	shellStatus = $state<ShellIntegrationStatus | null>(null);

	// Remote signed catalog sync status
	catalogStatus = $state<CatalogSyncStatus | null>(null);
	syncingCatalog = $state(false);

	// Phase 2: Multi-version runtimes & rustup
	runtimes = $state<RuntimeVersionEntry[]>([]);
	loadingRuntimes = $state(false);
	downloadProgress = $state<Record<string, RuntimeProgressEvent>>({});
	rustup = $state<RustupStatus>({ available: false, toolchains: [] });
	loadingRustup = $state(false);

	// Phase 3: Local services supervisor
	services = $state<ServiceStatusInfo[]>([]);
	loadingServices = $state(false);
	serviceProgress = $state<Record<string, ServiceProgressEvent>>({});
	serviceLogs = $state<Record<string, string[]>>({});

	// Wake terminal drawer state
	terminalOpen = $state(false);
	terminalRunning = $state(false);
	terminalProject = $state<string | null>(null);
	terminalLogs = $state<WakeLogEvent[]>([]);

	private unlisteners: UnlistenFn[] = [];
	private scanInFlight = 0;
	private saveConfigChain: Promise<void> = Promise.resolve();

	// Toast feedback
	toastMessage = $state<string | null>(null);
	toastKind = $state<'info' | 'success' | 'error'>('info');
	private toastTimer: ReturnType<typeof setTimeout> | null = null;
	private updatePollTimer: ReturnType<typeof setInterval> | null = null;
	private updateVisibilityHandler: (() => void) | null = null;
	private lastUpdateCheckAt = 0;
	private lastNotifiedUpdateVersion: string | null = null;
	private static readonly AUTO_UPDATE_INTERVAL_MS = 4 * 60 * 60 * 1000; // 4 hours

	// GitHub Releases update status
	updateInfo = $state<UpdateCheckResult>({
		current_version: '0.1.0-beta.19',
		latest_version: null,
		update_available: false,
		release_url: null,
		checked: false,
		error: null
	});
	checkingUpdates = $state(false);
	updatingApp = $state(false);
	appUpdateProgress = $state<AppUpdateProgressEvent | null>(null);

	// Local DNS, SSL & LAN network status
	networkStatus = $state<NetworkStatus | null>(null);
	syncingDns = $state(false);
	trustingCa = $state(false);

	// First-run / initial setup prompt (Shims, Local DNS, HTTPS CA)
	setupPromptOpen = $state(false);
	setupRunning = $state(false);

	// GitHub Integration
	githubStatus = $state<GitHubStatus | null>(null);
	githubRepos = $state<GitHubRepo[]>([]);
	loadingGitHub = $state(false);
	cloningRepoFullName = $state<string | null>(null);

	// Git binary & global config
	gitStatus = $state<GitStatus | null>(null);
	loadingGit = $state(false);

	// Windows Visual C++ Redistributable (VCRUNTIME140.dll 14.44+ for VS17 PHP)
	vcRedistStatus = $state<VcRedistStatus | null>(null);
	installingVcRedist = $state(false);

	// Database export / import live progress & result banner
	dbTransfer = $state<DbTransferProgressEvent | null>(null);

	initialized = $state(false);

	clearDbTransfer() {
		this.dbTransfer = null;
	}

	showToast(message: string, kind: 'info' | 'success' | 'error' = 'info') {
		this.toastMessage = message;
		this.toastKind = kind;
		if (this.toastTimer) clearTimeout(this.toastTimer);
		this.toastTimer = setTimeout(() => {
			this.toastMessage = null;
		}, 4200);
	}

	applyTheme(theme: string) {
		if (typeof document === 'undefined') return;
		const root = document.documentElement;
		if (theme === 'light' || theme === 'dark') {
			root.setAttribute('data-theme', theme);
		} else {
			root.removeAttribute('data-theme');
		}
	}

	destroy() {
		for (const unlisten of this.unlisteners) {
			try {
				unlisten();
			} catch {
				// Ignore
			}
		}
		this.unlisteners = [];
		if (this.toastTimer) {
			clearTimeout(this.toastTimer);
			this.toastTimer = null;
		}
		if (this.updatePollTimer) {
			clearInterval(this.updatePollTimer);
			this.updatePollTimer = null;
		}
		if (this.updateVisibilityHandler && typeof document !== 'undefined') {
			document.removeEventListener('visibilitychange', this.updateVisibilityHandler);
			window.removeEventListener('focus', this.updateVisibilityHandler);
			this.updateVisibilityHandler = null;
		}
		this.initialized = false;
	}

	async init() {
		if (this.initialized) return;
		this.initialized = true;

		// Attach live event listeners immediately and retain UnlistenFn handles for cleanup
		void Promise.all([
			api.onAppUpdateProgress((ev) => {
				this.appUpdateProgress = ev;
			}),
			api.onDbTransferProgress((ev) => {
				this.dbTransfer = ev;
			}),
			api.onServiceProgress((ev) => {
				if (ev.stage === 'done') {
					const next = { ...this.serviceProgress };
					delete next[ev.service_id];
					this.serviceProgress = next;
				} else {
					this.serviceProgress = { ...this.serviceProgress, [ev.service_id]: ev };
				}
			}),
			api.onServiceLog((ev) => {
				let list = this.serviceLogs[ev.service_id];
				if (!list) {
					list = [];
					this.serviceLogs[ev.service_id] = list;
				}
				if (list.length >= 250) {
					list.splice(0, list.length - 249);
				}
				list.push(ev.line);
			}),
			api.onServicesChanged(() => {
				void this.refreshServices();
				void api
					.getConfig()
					.then((cfg) => {
						this.config = cfg;
					})
					.catch(() => {});
			}),
			api.onRuntimeProgress((ev) => {
				const key = `${ev.tool}:${ev.version}`;
				if (ev.stage === 'done') {
					const next = { ...this.downloadProgress };
					delete next[key];
					this.downloadProgress = next;
				} else {
					this.downloadProgress = { ...this.downloadProgress, [key]: ev };
				}
			}),
			api.onWakeLog((ev) => {
				if (this.terminalLogs.length >= 1000) {
					this.terminalLogs.splice(0, this.terminalLogs.length - 999);
				}
				this.terminalLogs.push(ev);
			}),
			api.onWakeDone(async (ev) => {
				this.terminalRunning = false;
				if (this.terminalLogs.length >= 1000) {
					this.terminalLogs.splice(0, this.terminalLogs.length - 999);
				}
				this.terminalLogs.push({
					project_path: ev.project_path,
					line: ev.message,
					stream: ev.success ? 'info' : 'stderr'
				});
				this.showToast(ev.message, ev.success ? 'success' : 'error');
				await this.scanProjects();
			})
		])
			.then((fns) => {
				if (!this.initialized) {
					for (const fn of fns) {
						try {
							fn();
						} catch {
							// Ignore
						}
					}
					return;
				}
				this.unlisteners = fns;
			})
			.catch(() => {
				// Ignore listener attach failures in non-Tauri environments
			});

		// Load config in parallel with independent lightweight metadata
		const configPromise = api
			.getConfig()
			.then((cfg) => {
				this.config = cfg;
				this.applyTheme(cfg.theme);
			})
			.catch((e) => {
				this.showToast(`Failed to load config: ${e}`, 'error');
			});

		await Promise.all([
			configPromise.then(() =>
				this.config.scan_roots.length > 0 ? this.discoverProjectsFast() : Promise.resolve()
			),
			this.refreshStats(),
			this.refreshShellStatus(),
			this.refreshServices(),
			this.refreshNetworkStatus()
		]);

		void this.runInitialSetupCheck();

		// Stage 2: Heavy disk-size, catalog sync & toolchain scans run in background without blocking initial render
		void Promise.all([
			this.config.scan_roots.length > 0 ? this.scanProjects() : Promise.resolve(),
			this.refreshCatalog(false),
			this.refreshRustup(),
			this.refreshGitStatus(),
			this.refreshVcRedistStatus(),
			this.refreshCaches(),
			this.config.auto_check_updates !== false ? this.checkForUpdates(false) : Promise.resolve(),
			this.loadGitHubStatus()
		]);

		this.startAutoUpdateScheduler();
	}

	private startAutoUpdateScheduler() {
		if (typeof window === 'undefined' || this.updatePollTimer) return;
		const maybeCheck = () => {
			if (this.config.auto_check_updates === false || this.updatingApp || this.checkingUpdates) {
				return;
			}
			const elapsed = Date.now() - this.lastUpdateCheckAt;
			if (elapsed >= WorkbenchStore.AUTO_UPDATE_INTERVAL_MS) {
				void this.checkForUpdates(false);
			}
		};
		this.updatePollTimer = setInterval(() => {
			if (typeof document === 'undefined' || !document.hidden) {
				maybeCheck();
			}
		}, 15 * 60 * 1000); // wake every 15m to check if 4h elapsed

		this.updateVisibilityHandler = () => {
			if (typeof document !== 'undefined' && !document.hidden) {
				maybeCheck();
			}
		};
		document.addEventListener('visibilitychange', this.updateVisibilityHandler);
		window.addEventListener('focus', this.updateVisibilityHandler);
	}

	async refreshCatalog(notify = false) {
		this.syncingCatalog = true;
		try {
			const status = await api.refreshCatalog();
			this.catalogStatus = status;
			if (notify) {
				if (status.synced) {
					this.showToast(
						`Catalog synced (${status.runtimes_count} runtimes, ${status.services_count} services)`,
						'success'
					);
				} else if (status.error) {
					this.showToast(`Catalog sync offline/failed: ${status.error}`, 'info');
				}
			}
		} catch (e) {
			if (notify) {
				this.showToast(`Catalog sync failed: ${e}`, 'error');
			}
		} finally {
			this.syncingCatalog = false;
			await Promise.all([this.refreshRuntimes(), this.refreshServices()]);
		}
	}

	async refreshNetworkStatus() {
		try {
			this.networkStatus = await api.getNetworkStatus();
		} catch {
			// non-blocking
		}
	}

	async runInitialSetupCheck() {
		if (this.config.initial_setup_completed) return;

		// 1. Auto-install PATH shims silently (no admin privileges required)
		if (this.shellStatus && !this.shellStatus.installed) {
			try {
				this.shellStatus = await api.installShellIntegration();
			} catch {
				// Leave for manual retry inside the setup modal
			}
		}

		const shellReady = this.shellStatus?.installed === true;
		const dnsReady =
			this.networkStatus != null &&
			this.networkStatus.missing_domains.length === 0 &&
			this.networkStatus.portless_enabled;
		const caReady = this.networkStatus?.ca_trusted === true;

		if (shellReady && dnsReady && caReady) {
			await this.saveConfig({ initial_setup_completed: true });
			return;
		}

		this.setupPromptOpen = true;
	}

	openOnboarding() {
		void Promise.all([this.refreshShellStatus(), this.refreshNetworkStatus()]);
		this.setupPromptOpen = true;
	}

	async dismissInitialSetup() {
		this.setupPromptOpen = false;
		if (!this.config.initial_setup_completed) {
			await this.saveConfig({ initial_setup_completed: true });
		}
	}

	async syncHostsDns() {
		this.syncingDns = true;
		try {
			this.networkStatus = await api.syncHostsFile();
			if (this.networkStatus.wildcard_dns_enabled && this.networkStatus.portless_enabled) {
				this.showToast('Wildcard *.test DNS & portless :80/:443 routing active', 'success');
			} else {
				this.showToast('Local .test DNS configuration synced', 'success');
			}
			return true;
		} catch (e) {
			this.showToast(`DNS sync failed: ${e}`, 'error');
			return false;
		} finally {
			this.syncingDns = false;
		}
	}

	async trustLocalCa() {
		this.trustingCa = true;
		try {
			const msg = await api.trustLocalCa();
			await this.refreshNetworkStatus();
			this.showToast(msg, 'success');
			return true;
		} catch (e) {
			this.showToast(`Trust CA failed: ${e}`, 'error');
			return false;
		} finally {
			this.trustingCa = false;
		}
	}

	async loadGitHubStatus() {
		try {
			const res = await api.getGitHubStatus();
			this.githubStatus = res;
			return res;
		} catch (e) {
			console.error('Failed loading GitHub status:', e);
			return null;
		}
	}

	async loadGitHubRepos(search?: string) {
		this.loadingGitHub = true;
		try {
			const repos = await api.listGitHubRepos(search);
			this.githubRepos = repos;
			return repos;
		} catch (e) {
			this.showToast(`Failed loading GitHub repositories: ${e}`, 'error');
			return [];
		} finally {
			this.loadingGitHub = false;
		}
	}

	async cloneGitHubRepo(payload: CloneRepoPayload) {
		this.cloningRepoFullName = payload.repo_full_name;
		try {
			const res = await api.cloneGitHubRepo(payload);
			this.showToast(`Cloned ${payload.repo_full_name} successfully!`, 'success');
			await this.loadGitHubRepos();
			await this.scanProjects();
			return res;
		} catch (e) {
			this.showToast(`Clone failed: ${e}`, 'error');
			throw e;
		} finally {
			this.cloningRepoFullName = null;
		}
	}

	async saveGitHubToken(token: string) {
		try {
			const status = await api.saveGitHubToken(token);
			this.githubStatus = status;
			this.showToast('GitHub token verified and saved.', 'success');
			await this.loadGitHubRepos();
			return status;
		} catch (e) {
			this.showToast(`Token verification failed: ${e}`, 'error');
			throw e;
		}
	}

	async disconnectGitHub() {
		try {
			await api.disconnectGitHub();
			this.githubStatus = {
				connected: false,
				user_login: null,
				user_name: null,
				user_avatar: null,
				auth_source: null,
				total_repos_count: null
			};
			this.githubRepos = [];
			this.showToast('GitHub disconnected.', 'info');
		} catch (e) {
			this.showToast(`Disconnect failed: ${e}`, 'error');
		}
	}

	async checkForUpdates(manual = false) {
		this.checkingUpdates = true;
		this.lastUpdateCheckAt = Date.now();
		try {
			const res = await api.checkForUpdates();
			this.updateInfo = res;
			if (res.update_available && res.latest_version) {
				if (manual || this.lastNotifiedUpdateVersion !== res.latest_version) {
					this.lastNotifiedUpdateVersion = res.latest_version;
					this.showToast(`Workbench v${res.latest_version} is available`, 'info');
				}
			} else if (manual) {
				if (res.checked) {
					this.showToast(`You're on the latest version (v${res.current_version})`, 'success');
				} else if (res.error) {
					this.showToast(res.error, 'error');
				}
			}
		} catch (e) {
			if (manual) {
				this.showToast(`Update check failed: ${e}`, 'error');
			}
		} finally {
			this.checkingUpdates = false;
		}
	}

	async discoverProjectsFast() {
		this.scanInFlight++;
		this.scanningProjects = true;
		try {
			const res = await api.discoverProjectsFast();
			// Only populate if full scan hasn't already completed with exact sizes
			if (this.projects.length === 0 || this.totalReclaimable === 0) {
				this.projects = res.projects;
			}
		} catch (e) {
			this.showToast(`Discovery failed: ${e}`, 'error');
		} finally {
			this.scanInFlight = Math.max(0, this.scanInFlight - 1);
			this.scanningProjects = this.scanInFlight > 0;
		}
	}

	async scanProjects() {
		this.scanInFlight++;
		this.scanningProjects = true;
		try {
			const res = await api.scanProjects();
			this.projects = res.projects;
			this.totalReclaimable = res.total_reclaimable_bytes;
			this.lastScanMs = res.scan_duration_ms;
		} catch (e) {
			this.showToast(`Scan failed: ${e}`, 'error');
		} finally {
			this.scanInFlight = Math.max(0, this.scanInFlight - 1);
			this.scanningProjects = this.scanInFlight > 0;
		}
	}

	async refreshCaches() {
		this.scanningCaches = true;
		try {
			this.caches = await api.scanGlobalCaches();
		} catch (e) {
			this.showToast(`Failed scanning caches: ${e}`, 'error');
		} finally {
			this.scanningCaches = false;
		}
	}

	async refreshStats() {
		try {
			this.stats = await api.getCleanupStats();
		} catch {
			// Ignore on fresh install
		}
	}

	async refreshShellStatus() {
		try {
			this.shellStatus = await api.getShellStatus();
		} catch {
			// Ignore
		}
	}

	async addWorkspaceFolder() {
		try {
			const folder = await api.pickFolder();
			if (!folder) return;
			this.config = await api.addScanRoot(folder);
			this.showToast(`Added workspace: ${folder}`, 'success');
			await this.discoverProjectsFast();
			void this.scanProjects();
		} catch (e) {
			this.showToast(`Could not add folder: ${e}`, 'error');
		}
	}

	async removeWorkspaceFolder(path: string) {
		try {
			this.config = await api.removeScanRoot(path);
			this.showToast('Removed workspace folder', 'info');
			if (this.config.scan_roots.length === 0) {
				this.projects = [];
				this.totalReclaimable = 0;
				return;
			}
			await this.discoverProjectsFast();
			void this.scanProjects();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async saveConfig(partial: WorkbenchConfigPatch) {
		const run = this.saveConfigChain.then(async () => {
			try {
				this.config = await api.updateConfig(partial);
				this.applyTheme(this.config.theme);
				this.showToast('Preferences saved', 'success');
			} catch (e) {
				this.showToast(`Failed saving config: ${e}`, 'error');
			}
		});
		this.saveConfigChain = run.catch(() => {});
		return run;
	}

	async hibernateOne(projectPath: string, selectedArtifacts?: string[], mode?: DeleteMode) {
		try {
			const res = await api.hibernateProject(projectPath, selectedArtifacts, mode);
			if (res.errors.length > 0) {
				this.showToast(`Hibernated with warnings: ${res.errors[0]}`, 'error');
			} else {
				this.showToast(`Hibernated ${res.project_name}`, 'success');
			}
			await Promise.all([this.scanProjects(), this.refreshStats()]);
			return res;
		} catch (e) {
			this.showToast(`Hibernate failed: ${e}`, 'error');
			return null;
		}
	}

	async hibernateBulk(projectPaths: string[], mode?: DeleteMode) {
		try {
			const results = await api.hibernateProjectsBulk(projectPaths, mode);
			const total = results.reduce((sum, r) => sum + r.bytes_reclaimed, 0);
			this.showToast(`Hibernated ${results.length} projects`, 'success');
			await Promise.all([this.scanProjects(), this.refreshStats()]);
			return { results, total };
		} catch (e) {
			this.showToast(`Bulk hibernate failed: ${e}`, 'error');
			return null;
		}
	}

	async wakeOne(projectPath: string) {
		if (this.terminalRunning) {
			this.terminalOpen = true;
			this.showToast('Another project wake is already running', 'info');
			return;
		}
		this.terminalProject = projectPath;
		this.terminalLogs = [];
		this.terminalOpen = true;
		this.terminalRunning = true;
		try {
			await api.wakeProject(projectPath);
		} catch (e) {
			this.terminalRunning = false;
			this.terminalLogs = [
				{ project_path: projectPath, line: `${e}`, stream: 'stderr' }
			];
			this.showToast(`Wake failed: ${e}`, 'error');
		}
	}

	async cleanCache(cacheId: string, mode?: DeleteMode) {
		try {
			await api.cleanGlobalCache(cacheId, mode);
			this.showToast(`Cleaned ${cacheId} cache`, 'success');
			await Promise.all([this.refreshCaches(), this.refreshStats()]);
		} catch (e) {
			this.showToast(`Clean cache failed: ${e}`, 'error');
		}
	}

	// --- Phase 2: Runtimes, Shims, Rustup & Project Pins ---

	async refreshRuntimes() {
		this.loadingRuntimes = true;
		try {
			this.runtimes = await api.listRuntimes();
		} catch (e) {
			this.showToast(`Failed loading runtimes: ${e}`, 'error');
		} finally {
			this.loadingRuntimes = false;
		}
	}

	async installRuntime(tool: string, version: string) {
		try {
			await api.installRuntime(tool, version);
			this.showToast(`Installed ${tool} ${version}`, 'success');
			await this.refreshRuntimes();
			if (tool === 'git') {
				await this.refreshGitStatus();
			} else if (tool === 'php') {
				await this.refreshVcRedistStatus();
			}
		} catch (e) {
			const key = `${tool}:${version}`;
			const next = { ...this.downloadProgress };
			delete next[key];
			this.downloadProgress = next;
			this.showToast(`Install failed: ${e}`, 'error');
		}
	}

	async uninstallRuntime(tool: string, version: string) {
		try {
			await api.uninstallRuntime(tool, version);
			this.showToast(`Uninstalled ${tool} ${version}`, 'info');
			await Promise.all([
				this.refreshRuntimes(),
				this.refreshStats(),
				tool === 'git' ? this.refreshGitStatus() : Promise.resolve()
			]);
		} catch (e) {
			this.showToast(`Uninstall failed: ${e}`, 'error');
		}
	}

	async setDefaultRuntime(tool: string, version: string) {
		try {
			await api.setDefaultRuntime(tool, version);
			this.showToast(`Default ${tool} set to ${version}`, 'success');
			await this.refreshRuntimes();
			if (tool === 'git') {
				await this.refreshGitStatus();
			}
		} catch (e) {
			this.showToast(`Failed setting default: ${e}`, 'error');
		}
	}

	async refreshGitStatus() {
		this.loadingGit = true;
		try {
			this.gitStatus = await api.getGitStatus();
		} catch {
			// Ignore if Git probe fails
		} finally {
			this.loadingGit = false;
		}
	}

	async refreshVcRedistStatus() {
		try {
			this.vcRedistStatus = await api.getVcRedistStatus();
		} catch {
			// Ignore on unsupported hosts
		}
	}

	async installVcRedist(): Promise<boolean> {
		if (this.installingVcRedist) return false;
		this.installingVcRedist = true;
		try {
			const status = await api.installVcRedist();
			this.vcRedistStatus = status;
			if (status.compatible) {
				this.showToast(
					`Visual C++ Redistributable updated${status.installed_version ? ` (v${status.installed_version})` : ''}`,
					'success'
				);
				return true;
			}
			this.showToast(
				'Visual C++ Redistributable installed. Restart Windows if PHP still reports an older DLL.',
				'info'
			);
			return true;
		} catch (e) {
			this.showToast(`VC++ Runtime install failed: ${e}`, 'error');
			return false;
		} finally {
			this.installingVcRedist = false;
		}
	}

	async saveGitConfig(config: GitGlobalConfig) {
		try {
			this.gitStatus = await api.updateGitConfig(config);
			this.showToast('Git global configuration saved', 'success');
			return this.gitStatus;
		} catch (e) {
			this.showToast(`Failed saving Git config: ${e}`, 'error');
			throw e;
		}
	}

	async setGitConfigEntry(key: string, value: string | null) {
		try {
			this.gitStatus = await api.setGitConfigEntry(key, value);
			this.showToast(
				value && value.trim() ? `Updated git config: ${key}` : `Removed git config: ${key}`,
				'success'
			);
			return this.gitStatus;
		} catch (e) {
			this.showToast(`Failed updating git config: ${e}`, 'error');
			throw e;
		}
	}

	async syncShims() {
		try {
			const report = await api.syncShims();
			this.showToast(
				`Synced ${report.shims_created.length} shims (${report.mode})`,
				'success'
			);
			return report;
		} catch (e) {
			this.showToast(`Shim sync failed: ${e}`, 'error');
			return null;
		}
	}

	async refreshRustup() {
		this.loadingRustup = true;
		try {
			this.rustup = await api.getRustupStatus();
		} catch {
			// Ignore if rustup is absent
		} finally {
			this.loadingRustup = false;
		}
	}

	async setProjectPin(projectPath: string, tool: string, version: string | null) {
		try {
			const updatedPins = await api.setProjectPin(projectPath, tool, version);
			this.projects = this.projects.map((p) =>
				p.path === projectPath
					? {
							...p,
							version_hints: applyProjectPinUpdate(p.version_hints, tool, version, updatedPins)
						}
					: p
			);
			this.showToast(
				version ? `Pinned ${tool} ${version} in .workbench.toml` : `Cleared ${tool} pin`,
				'success'
			);
		} catch (e) {
			this.showToast(`Failed updating pin: ${e}`, 'error');
		}
	}

	// --- Phase 3: Services & Local Sites ---

	private servicesRefreshPromise: Promise<void> | null = null;

	async refreshServices() {
		if (this.servicesRefreshPromise) {
			return this.servicesRefreshPromise;
		}
		this.loadingServices = true;
		this.servicesRefreshPromise = (async () => {
			try {
				this.services = await api.listServices();
			} catch (e) {
				this.showToast(`Failed loading services: ${e}`, 'error');
			} finally {
				this.loadingServices = false;
				this.servicesRefreshPromise = null;
			}
		})();
		return this.servicesRefreshPromise;
	}

	async installService(serviceId: string, version?: string) {
		try {
			const installedVer = await api.installService(serviceId, version);
			this.showToast(`Installed ${serviceId} v${installedVer}`, 'success');
			await this.refreshServices();
		} catch (e) {
			const next = { ...this.serviceProgress };
			delete next[serviceId];
			this.serviceProgress = next;
			this.showToast(`Install failed: ${e}`, 'error');
		}
	}

	async uninstallService(serviceId: string, version?: string) {
		try {
			await api.uninstallService(serviceId, version);
			this.showToast(
				version ? `Uninstalled ${serviceId} v${version}` : `Uninstalled managed ${serviceId}`,
				'info'
			);
			await this.refreshServices();
		} catch (e) {
			this.showToast(`Uninstall failed: ${e}`, 'error');
		}
	}

	isServiceDisabled(serviceId: string): boolean {
		return (this.config.disabled_services ?? []).includes(serviceId);
	}

	isRuntimeDisabled(tool: string): boolean {
		return (this.config.disabled_runtimes ?? []).includes(tool);
	}

	async toggleServiceDisabled(serviceId: string, disable: boolean) {
		try {
			const svc = this.services.find((s) => s.id === serviceId);
			if (disable && svc?.status === 'running') {
				await api.stopService(serviceId);
			}
			const current = new Set(this.config.disabled_services ?? []);
			if (disable) {
				current.add(serviceId);
			} else {
				current.delete(serviceId);
			}
			await this.saveConfig({ disabled_services: Array.from(current) });
			await this.refreshServices();
			const label = svc?.name ?? serviceId;
			this.showToast(disable ? `Disabled ${label}` : `Enabled ${label}`, 'info');
		} catch (e) {
			this.showToast(`Failed updating service state: ${e}`, 'error');
		}
	}

	async toggleRuntimeDisabled(tool: string, disable: boolean) {
		try {
			const current = new Set(this.config.disabled_runtimes ?? []);
			if (disable) {
				current.add(tool);
			} else {
				current.delete(tool);
			}
			await this.saveConfig({ disabled_runtimes: Array.from(current) });
			this.showToast(
				disable ? `Disabled ${tool} runtime` : `Enabled ${tool} runtime`,
				'info'
			);
		} catch (e) {
			this.showToast(`Failed updating runtime state: ${e}`, 'error');
		}
	}

	async switchServiceVersion(serviceId: string, version: string) {
		try {
			await api.switchServiceVersion(serviceId, version);
			this.showToast(`Switched ${serviceId} to v${version}`, 'success');
			await this.refreshServices();
		} catch (e) {
			this.showToast(`Switch failed: ${e}`, 'error');
		}
	}

	async upgradeService(serviceId: string) {
		try {
			const info = await api.upgradeService(serviceId);
			this.showToast(`Upgraded ${info.name} to v${info.version}`, 'success');
			await this.refreshServices();
		} catch (e) {
			const next = { ...this.serviceProgress };
			delete next[serviceId];
			this.serviceProgress = next;
			this.showToast(`Upgrade failed: ${e}`, 'error');
		}
	}

	async startService(serviceId: string, port?: number) {
		try {
			await api.startService(serviceId, port);
			this.showToast(`Started ${serviceId}`, 'success');
			await this.refreshServices();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async stopService(serviceId: string) {
		try {
			await api.stopService(serviceId);
			this.showToast(`Stopped ${serviceId} gracefully`, 'info');
			await this.refreshServices();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async restartService(serviceId: string, port?: number) {
		try {
			await api.restartService(serviceId, port);
			this.showToast(`Restarted ${serviceId}`, 'success');
			await this.refreshServices();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async startAllServices() {
		try {
			const started = await api.startAllServices();
			this.showToast(
				started.length > 0
					? `Started ${started.length} ${started.length === 1 ? 'service' : 'services'}`
					: 'No stopped installed services to start',
				'success'
			);
			await this.refreshServices();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async stopAllServices() {
		try {
			await api.stopAllServices();
			this.showToast('Stopped all services gracefully', 'info');
			await this.refreshServices();
		} catch (e) {
			this.showToast(`${e}`, 'error');
		}
	}

	async addLocalSite(site: LocalSite, previousDomain?: string): Promise<boolean> {
		try {
			const sites = await api.addLocalSite(site, previousDomain);
			this.config = { ...this.config, sites };
			await this.refreshNetworkStatus();
			const verb = !previousDomain
				? `Linked ${site.domain}`
				: previousDomain.toLowerCase() !== site.domain.toLowerCase()
					? `Renamed ${previousDomain} → ${site.domain}`
					: `Updated ${site.domain}`;
			this.showToast(verb, 'success');
			return true;
		} catch (e) {
			this.showToast(`Failed linking site: ${e}`, 'error');
			return false;
		}
	}

	async removeLocalSite(domain: string): Promise<boolean> {
		try {
			const sites = await api.removeLocalSite(domain);
			this.config = { ...this.config, sites };
			await this.refreshNetworkStatus();
			this.showToast(`Unlinked ${domain}`, 'info');
			return true;
		} catch (e) {
			this.showToast(`Failed removing site: ${e}`, 'error');
			return false;
		}
	}

	async installAppUpdate() {
		if (this.updatingApp) return;
		this.updatingApp = true;
		this.appUpdateProgress = {
			stage: 'downloading',
			percent: 0,
			message: 'Starting update...'
		};
		try {
			const tag = this.updateInfo.latest_version
				? `v${this.updateInfo.latest_version}`
				: undefined;
			await api.installAppUpdate(tag);
		} catch (e) {
			const msg = String(e);
			if (msg.startsWith('OPEN_RELEASE:')) {
				const url = msg.slice('OPEN_RELEASE:'.length);
				void api.openExternalUrl(url);
				this.showToast('Opened GitHub Release page for package update.', 'info');
			} else {
				this.showToast(`Update failed: ${msg}`, 'error');
			}
			this.updatingApp = false;
			this.appUpdateProgress = null;
		}
	}
}

export const wb = new WorkbenchStore();
