export type DeleteMode = 'trash' | 'permanent';

export type ProjectKind = 'laravel' | 'php' | 'sveltekit' | 'node' | 'flutter' | 'rust';

export interface LocalSite {
	domain: string;
	project_path: string;
	server: 'caddy' | 'apache' | string;
	mode: 'php' | 'proxy' | 'static' | string;
	proxy_port?: number | null;
	docroot_subpath?: string | null;
	https?: boolean;
	expose_lan?: boolean;
}

export interface ShareStatus {
	site: string;
	state: 'starting' | 'running' | 'failed' | string;
	url: string | null;
	allow: string[];
	started_at: string;
	expires_at: string | null;
	error: string | null;
	log: string[];
}

export interface ViteHotStatus {
	domain: string;
	state: 'none' | 'running' | 'stale' | string;
	raw_url: string | null;
	upstream_addr: string | null;
	port: number | null;
	has_build: boolean;
}

export interface NetworkStatus {
	lan_ip: string | null;
	hosts_path: string;
	synced_domains: string[];
	missing_domains: string[];
	caddy_available: boolean;
	caddy_port: number;
	caddy_https_port: number;
	apache_port: number;
	portless_enabled: boolean;
	wildcard_dns_enabled: boolean;
	auto_sync_enabled: boolean;
	ca_trusted: boolean;
}

export interface DbServerProfile {
	id: string;
	name: string;
	engine?: 'mariadb' | 'mysql' | 'postgresql' | 'redis' | string;
	host: string;
	port: number;
	username: string;
	password: string;
}

export interface WorkbenchConfig {
	scan_roots: string[];
	delete_mode: DeleteMode;
	stale_days: number;
	theme: 'system' | 'light' | 'dark' | string;
	defaults?: Record<string, string>;
	service_ports?: Record<string, number>;
	active_service_versions?: Record<string, string>;
	disabled_services?: string[];
	disabled_runtimes?: string[];
	sites?: LocalSite[];
	db_servers?: DbServerProfile[];
	auto_profiles_seeded?: string[];
	github_token?: string | null;
	auto_check_updates?: boolean;
	initial_setup_completed?: boolean;
}

export interface WorkbenchConfigPatch {
	delete_mode?: DeleteMode;
	stale_days?: number;
	theme?: 'system' | 'light' | 'dark' | string;
	disabled_services?: string[];
	disabled_runtimes?: string[];
	auto_check_updates?: boolean;
	initial_setup_completed?: boolean;
}

export interface GitHubStatus {
	connected: boolean;
	user_login: string | null;
	user_name: string | null;
	user_email?: string | null;
	user_avatar: string | null;
	auth_source: 'token' | null;
	total_repos_count?: number | null;
}

export interface GitGlobalConfig {
	user_name: string;
	user_email: string;
	default_branch: string;
	pull_rebase: string;
	push_auto_setup_remote: boolean;
	fetch_prune: boolean;
	core_autocrlf: string;
	core_editor: string;
	credential_helper: string;
	commit_gpgsign: boolean;
	gpg_format: string;
	user_signingkey: string;
}

export interface GitConfigEntry {
	key: string;
	value: string;
}

export interface GitStatus {
	installed: boolean;
	version: string | null;
	binary_path: string | null;
	source: string | null;
	config_path: string;
	config: GitGlobalConfig;
	entries: GitConfigEntry[];
}

export interface GitHubRepo {
	id: number;
	name: string;
	full_name: string;
	owner: string;
	description: string | null;
	html_url: string;
	clone_url: string;
	ssh_url: string;
	default_branch: string;
	language: string | null;
	is_private: boolean;
	is_fork: boolean;
	stars_count: number;
	updated_at: string;
	is_cloned: boolean;
	local_path: string | null;
}

export interface CloneRepoPayload {
	repo_full_name: string;
	clone_url: string;
	ssh_url: string;
	target_parent_dir: string;
	custom_folder_name?: string | null;
	use_ssh?: boolean;
}

export interface CloneResult {
	success: boolean;
	project_path: string;
	repo_name: string;
	error?: string | null;
}

export interface ArtifactInfo {
	rel_path: string;
	abs_path: string;
	label: string;
	size_bytes: number;
	clean_contents_only: boolean;
}

export interface ProjectInfo {
	name: string;
	path: string;
	kind: ProjectKind;
	secondary_kinds: ProjectKind[];
	artifacts: ArtifactInfo[];
	total_reclaimable_bytes: number;
	last_modified_epoch: number;
	idle_days: number;
	hibernated: boolean;
	version_hints: Record<string, string>;
	wake_commands: string[];
}

export interface ScanResult {
	projects: ProjectInfo[];
	total_reclaimable_bytes: number;
	scan_duration_ms: number;
}

export interface HibernateResult {
	project_path: string;
	project_name: string;
	bytes_reclaimed: number;
	deleted_artifacts: string[];
	errors: string[];
}

export interface GlobalCacheInfo {
	id: string;
	name: string;
	ecosystem: string;
	path: string;
	size_bytes: number;
	exists: boolean;
	description: string;
}

export interface CleanupRecord {
	id: number;
	target_path: string;
	target_name: string;
	category: string;
	bytes_reclaimed: number;
	delete_mode: string;
	created_at: string;
}

export interface CleanupStats {
	total_bytes_reclaimed: number;
	total_cleanups: number;
	recent: CleanupRecord[];
}

export interface ShellIntegrationStatus {
	shell_name: string;
	profile_path: string;
	shims_path: string;
	installed: boolean;
	workbench_home: string;
	os_platform: 'macos' | 'windows' | 'linux' | string;
}

export interface McpSnippets {
	claude_code: string;
	claude_desktop: string;
	gemini_cli: string;
	codex: string;
	chatgpt_http: string;
}

export interface McpInfo {
	binary_path: string;
	binary_installed: boolean;
	bridge_running: boolean;
	bridge_port: number | null;
	default_http_port: number;
	snippets: McpSnippets;
}

export interface McpServerEntry {
	id: string;
	name: string;
	transport: 'stdio' | 'http' | string;
	command?: string | null;
	args: string[];
	env: Record<string, string>;
	url?: string | null;
	headers: Record<string, string>;
	enabled: boolean;
	clients: string[];
}

export interface McpHttpStatus {
	running: boolean;
	pid: number | null;
	host: string;
	port: number;
	endpoint_url: string;
	token: string | null;
}

export interface McpClientStatus {
	id: string;
	name: string;
	format: 'json' | 'toml' | string;
	config_path: string;
	config_exists: boolean;
	cli_installed: boolean;
	supports_http: boolean;
	workbench_connected: boolean;
	connected_server_ids: string[];
	snippet: string;
}

export interface McpOverview {
	binary_path: string;
	binary_installed: boolean;
	bridge_running: boolean;
	bridge_port: number | null;
	http: McpHttpStatus;
	clients: McpClientStatus[];
	servers: McpServerEntry[];
}

export interface UninstallReport {
	shell_profiles_cleaned: string[];
	workbench_home_removed: boolean;
	removed_path: string;
	user_projects_touched: boolean;
}

export interface DetectedTool {
	id: string;
	name: string;
	category: 'runtime' | 'service' | string;
	installed: boolean;
	version: string | null;
	binary_path: string | null;
	source: string | null;
}

export interface WakeLogEvent {
	project_path: string;
	line: string;
	stream: 'stdout' | 'stderr' | 'info' | string;
}

export interface WakeDoneEvent {
	project_path: string;
	success: boolean;
	message: string;
}

export interface CatalogSyncStatus {
	synced: boolean;
	runtimes_count: number;
	services_count: number;
	generated_at: string | null;
	signature_verified: boolean;
	error: string | null;
}

export interface RuntimeVersionEntry {
	tool: string;
	series: string;
	version: string;
	label: string;
	channel: string;
	size_hint_mb: number;
	installed: boolean;
	is_default: boolean;
	is_external: boolean;
	source: string | null;
	disk_bytes: number;
	available_on_platform: boolean;
	install_path: string | null;
	update_available: string | null;
}

export interface RuntimeProgressEvent {
	tool: string;
	version: string;
	stage: 'downloading' | 'extracting' | 'done' | string;
	percent: number;
	downloaded_bytes: number;
	total_bytes: number;
}

export interface RustupToolchain {
	name: string;
	is_default: boolean;
}

export interface RustupStatus {
	available: boolean;
	toolchains: RustupToolchain[];
}

export interface ShimSyncReport {
	shims_dir: string;
	mode: string;
	shims_created: string[];
}

export interface VcRedistStatus {
	applicable: boolean;
	installed: boolean;
	compatible: boolean;
	installed_version: string | null;
	required_version: string;
	download_url: string;
}

export interface ServiceAvailableVersion {
	version: string;
	series: string;
	size_hint_mb: number;
	installed: boolean;
	active: boolean;
	downloadable: boolean;
}

export interface ServiceStatusInfo {
	id: string;
	name: string;
	version: string;
	description: string;
	port: number;
	status: 'running' | 'stopped' | 'external_running' | string;
	pid: number | null;
	disabled: boolean;
	installed_managed: boolean;
	installed_versions: string[];
	available_versions: ServiceAvailableVersion[];
	active_version: string | null;
	available_version: string | null;
	update_available: boolean;
	host_binary: string | null;
	host_source: string | null;
	downloadable: boolean;
	size_hint_mb: number;
	disk_bytes: number;
	url: string | null;
	logs: string[];
}

export interface ServiceLogEvent {
	service_id: string;
	line: string;
}

export interface ServiceLogsResponse {
	service_id: string;
	source_path: string | null;
	lines: string[];
}

export interface ServiceProgressEvent {
	service_id: string;
	stage: 'downloading' | 'extracting' | 'done' | string;
	percent: number;
}

export interface PhpExtensionInfo {
	name: string;
	loaded: boolean;
	built_in: boolean;
	available_dynamic: boolean;
	enabled_in_ini: boolean;
	is_laravel_core: boolean;
	is_zend: boolean;
}

export interface PhpIniSettings {
	memory_limit: string;
	upload_max_filesize: string;
	post_max_size: string;
	max_execution_time: string;
	opcache_enable: boolean;
}

export interface PhpVersionDetails {
	version: string;
	ini_path: string;
	extensions: PhpExtensionInfo[];
	settings: PhpIniSettings;
}

export interface DatabaseInfo {
	name: string;
	table_count: number;
	size_bytes: number;
	charset: string;
	collation: string;
	is_system: boolean;
}

export interface DbUserGrant {
	database: string;
	privilege: string;
}

export interface DbUserInfo {
	username: string;
	host: string;
	is_protected: boolean;
	grants: DbUserGrant[];
}

export interface DbServerInspection {
	server: DbServerProfile;
	connected: boolean;
	server_version: string | null;
	error: string | null;
	databases: DatabaseInfo[];
	users: DbUserInfo[];
}

export interface DbTableInfo {
	name: string;
	table_type: string;
	engine: string;
	row_count: number;
	size_bytes: number;
	collation: string;
	truncated?: boolean;
}

export interface DbColumnInfo {
	name: string;
	col_type: string;
	nullable: boolean;
	key: string;
	default_value: string | null;
	extra: string;
}

export interface DbTablePreview {
	table: string;
	columns: DbColumnInfo[];
	rows: string[][];
	total_rows: number;
	limit: number;
	offset: number;
}

export interface UpdateCheckResult {
	current_version: string;
	latest_version: string | null;
	update_available: boolean;
	release_url: string | null;
	checked: boolean;
	error: string | null;
}

export interface AppUpdateProgressEvent {
	stage: 'downloading' | 'installing' | 'restarting' | 'error';
	percent: number;
	message: string;
}

export interface DbTransferProgressEvent {
	op: 'export' | 'import' | string;
	target: string;
	stage: 'running' | 'done' | 'warning' | 'error' | string;
	bytes_processed: number;
	total_bytes: number;
	percent: number;
	file_path: string | null;
	message: string;
}

export interface SystemStats {
	cpu_percent: number;
	cpu_cores: number;
	cpu_brand: string;
	load_avg_one: number;
	load_avg_five: number;
	load_avg_fifteen: number;
	memory_used_bytes: number;
	memory_total_bytes: number;
	memory_percent: number;
	swap_used_bytes: number;
	swap_total_bytes: number;
	net_rx_bytes_per_sec: number;
	net_tx_bytes_per_sec: number;
	uptime_secs: number;
	os_name: string;
}
