import type { LocalSite } from './types';

export const RESERVED_DOMAINS = new Set([
	'phpmyadmin.test',
	'pma.test',
	'localhost.test',
	'workbench.test'
]);

export const RESERVED_PROXY_PORTS = new Set([8080, 8443, 8081, 8088, 3306, 6379, 15353]);

export function normalizeDomainBase(raw: string): string {
	return raw
		.trim()
		.toLowerCase()
		.replace(/^https?:\/\//, '')
		.replace(/\/.*$/, '')
		.replace(/\.test$/i, '')
		.replace(/[^a-z0-9.-]+/g, '-')
		.replace(/\.{2,}/g, '.')
		.replace(/^[.-]+|[.-]+$/g, '');
}

export function resolveTestDomain(raw: string): string {
	const base = normalizeDomainBase(raw);
	return base ? `${base}.test` : '';
}

export function normalizeProjectPath(path: string): string {
	let normalized = path.trim().replace(/\\/g, '/');
	while (normalized.length > 1 && normalized.endsWith('/')) {
		if (/^[a-zA-Z]:\/$/.test(normalized)) break;
		normalized = normalized.slice(0, -1);
	}
	if (/^[a-zA-Z]:\//.test(normalized)) {
		return normalized.toLowerCase();
	}
	return normalized;
}

export interface DomainFormValidationParams {
	domainInput: string;
	sites: LocalSite[];
	editingOriginalDomain?: string | null;
	mode: 'php' | 'proxy' | 'static';
	proxyPort: number;
}

export function validateDomainForm(params: DomainFormValidationParams): string | null {
	const { domainInput, sites, editingOriginalDomain, mode, proxyPort } = params;
	if (!domainInput.trim()) return null;

	const dom = resolveTestDomain(domainInput);
	if (!dom) return 'Enter a valid domain name (letters, numbers, hyphens).';
	if (dom.length > 253) return 'Domain exceeds 253 characters.';

	for (const label of dom.split('.')) {
		if (!label || label.length > 63 || label.startsWith('-') || label.endsWith('-')) {
			return 'Domain labels cannot be empty or start/end with a hyphen.';
		}
	}

	if (RESERVED_DOMAINS.has(dom)) {
		return `'${dom}' is a reserved system domain.`;
	}

	const prevLower = (editingOriginalDomain ?? '').trim().toLowerCase();
	const conflict = sites.find(
		(s) => s.domain.toLowerCase() === dom && s.domain.toLowerCase() !== prevLower
	);
	if (conflict) {
		return `'${dom}' is already linked to ${conflict.project_path}.`;
	}

	if (mode === 'proxy') {
		if (!Number.isInteger(proxyPort) || proxyPort < 1024 || proxyPort > 65535) {
			return 'Proxy port must be between 1024 and 65535.';
		}
		if (RESERVED_PROXY_PORTS.has(proxyPort)) {
			return `Port ${proxyPort} conflicts with a Workbench internal service port.`;
		}
		const portConflict = sites.find(
			(s) =>
				s.mode === 'proxy' &&
				s.proxy_port === proxyPort &&
				s.domain.toLowerCase() !== dom &&
				s.domain.toLowerCase() !== prevLower
		);
		if (portConflict) {
			return `Port ${proxyPort} is already assigned to '${portConflict.domain}'.`;
		}
	}

	return null;
}
