import test from 'node:test';
import assert from 'node:assert/strict';

import {
	buildSiteUrl,
	formatBytes,
	formatIdleDays,
	formatRelativeTime,
	kindLabel
} from '../src/lib/format.ts';
import {
	collationsForCharset,
	defaultCollationForCharset,
	isCollationValidForCharset
} from '../src/lib/dbCharsets.ts';
import { parseLogLine } from '../src/lib/logParser.ts';
import { applyProjectPinUpdate } from '../src/lib/projectHelpers.ts';
import {
	normalizeDomainBase,
	normalizeProjectPath,
	resolveTestDomain,
	validateDomainForm
} from '../src/lib/domainHelpers.ts';

test('formatBytes handles zero, invalid, and scaled units', () => {
	assert.equal(formatBytes(0), '0 B');
	assert.equal(formatBytes(-5), '0 B');
	assert.equal(formatBytes(Number.NaN), '0 B');
	assert.equal(formatBytes(512), '512 B');
	assert.equal(formatBytes(1024), '1.0 KB');
	assert.equal(formatBytes(150 * 1024), '150 KB');
	assert.equal(formatBytes(1024 * 1024), '1.0 MB');
});

test('buildSiteUrl handles portless, custom ports, default ports, and Apache HTTPS via Caddy', () => {
	const caddyHttps = {
		domain: 'app.test',
		project_path: '/work/app',
		server: 'caddy',
		mode: 'php',
		https: true,
		expose_lan: false
	};
	const apacheHttp = {
		domain: 'legacy.test',
		project_path: '/work/legacy',
		server: 'apache',
		mode: 'php',
		https: false,
		expose_lan: false
	};
	const apacheHttps = { ...apacheHttp, https: true };

	const nonPortless = {
		lan_ip: null,
		hosts_path: '/etc/hosts',
		synced_domains: [],
		missing_domains: [],
		caddy_available: true,
		caddy_port: 8080,
		caddy_https_port: 8443,
		apache_port: 8081,
		portless_enabled: false,
		wildcard_dns_enabled: false,
		auto_sync_enabled: true,
		ca_trusted: true
	};
	assert.equal(buildSiteUrl(caddyHttps, nonPortless), 'https://app.test:8443');
	assert.equal(buildSiteUrl(apacheHttp, nonPortless), 'http://legacy.test:8081');
	assert.equal(buildSiteUrl(apacheHttps, nonPortless), 'https://legacy.test:8443');

	const portless = { ...nonPortless, portless_enabled: true };
	assert.equal(buildSiteUrl(caddyHttps, portless), 'https://app.test');
	assert.equal(buildSiteUrl(apacheHttp, portless), 'http://legacy.test');

	const standardPorts = {
		...nonPortless,
		caddy_port: 80,
		caddy_https_port: 443,
		apache_port: 80
	};
	assert.equal(buildSiteUrl(caddyHttps, standardPorts), 'https://app.test');
	assert.equal(buildSiteUrl(apacheHttp, standardPorts), 'http://legacy.test');
});

test('formatIdleDays, kindLabel, and formatRelativeTime return expected labels', () => {
	assert.equal(formatIdleDays(0), 'Today');
	assert.equal(formatIdleDays(1), '1d ago');
	assert.equal(formatIdleDays(12), '12d idle');
	assert.equal(formatIdleDays(45), '1mo idle');
	assert.equal(kindLabel('laravel'), 'Laravel');
	assert.equal(kindLabel('sveltekit'), 'SvelteKit');
	assert.equal(formatRelativeTime(''), '');
});

test('dbCharsets enforces matching collations per charset', () => {
	assert.deepEqual(collationsForCharset('utf8mb4'), [
		'utf8mb4_unicode_ci',
		'utf8mb4_general_ci',
		'utf8mb4_0900_ai_ci'
	]);
	assert.deepEqual(collationsForCharset('utf8'), ['utf8_unicode_ci', 'utf8_general_ci']);
	assert.deepEqual(collationsForCharset('latin1'), ['latin1_swedish_ci', 'latin1_general_ci']);

	assert.equal(defaultCollationForCharset('utf8'), 'utf8_unicode_ci');
	assert.equal(defaultCollationForCharset('latin1'), 'latin1_swedish_ci');
	assert.equal(defaultCollationForCharset('unknown'), 'utf8mb4_unicode_ci');

	assert.equal(isCollationValidForCharset('utf8', 'utf8mb4_unicode_ci'), false);
	assert.equal(isCollationValidForCharset('utf8', 'utf8_general_ci'), true);
});

test('parseLogLine extracts timestamps and classifies severity', () => {
	const mariadbErr = parseLogLine('2026-12-09 04:00:00 0 [ERROR] InnoDB: page corruption', 0);
	assert.equal(mariadbErr.level, 'error');
	assert.equal(mariadbErr.badge, 'ERR');
	assert.equal(mariadbErr.timestamp, '2026-12-09 04:00:00');
	assert.equal(mariadbErr.message, '0 [ERROR] InnoDB: page corruption');

	const redisWarn = parseLogLine('1234:M 09 Dec 2026 04:00:00.123 * WARNING overcommit_memory', 1);
	assert.equal(redisWarn.level, 'warn');
	assert.equal(redisWarn.badge, 'WARN');

	const apacheHttp = parseLogLine('[Tue Dec 09 04:00:00 2026] GET /index.php 200 OK', 2);
	assert.equal(apacheHttp.level, 'http');
	assert.equal(apacheHttp.badge, 'HTTP');

	const infoLine = parseLogLine('2026-12-09T04:00:00Z [Note] ready for connections', 3);
	assert.equal(infoLine.level, 'info');
	assert.equal(infoLine.badge, 'INFO');

	const plainLine = parseLogLine('starting worker', 4);
	assert.equal(plainLine.level, 'plain');
	assert.equal(plainLine.badge, null);
});

test('applyProjectPinUpdate clears deleted keys instead of keeping stale hints', () => {
	const afterSet = applyProjectPinUpdate({ php: '8.3.17', node: '20' }, 'php', '8.4.4', {
		php: '8.4.4',
		node: '20'
	});
	assert.deepEqual(afterSet, { php: '8.4.4', node: '20' });

	const afterClear = applyProjectPinUpdate({ php: '8.4.4', node: '20' }, 'php', null, {});
	assert.deepEqual(afterClear, { node: '20' });
	assert.equal('php' in afterClear, false);
});

test('domainHelpers normalizes domains, Windows paths, and validates renames cleanly', () => {
	assert.equal(normalizeDomainBase('https://My_App.test/dashboard'), 'my-app');
	assert.equal(normalizeDomainBase('foo..bar.test'), 'foo.bar');
	assert.equal(resolveTestDomain('  accounts.malayali.test  '), 'accounts.malayali.test');
	assert.equal(resolveTestDomain('...'), '');

	assert.equal(
		normalizeProjectPath('C:\\Users\\Aquinas\\Work\\app\\'),
		normalizeProjectPath('c:/users/aquinas/work/app')
	);

	const sites = [
		{
			domain: 'app.test',
			project_path: 'C:\\Work\\app',
			server: 'caddy',
			mode: 'proxy',
			proxy_port: 5173,
			https: true,
			expose_lan: false
		},
		{
			domain: 'api.test',
			project_path: 'C:\\Work\\api',
			server: 'caddy',
			mode: 'proxy',
			proxy_port: 5174,
			https: true,
			expose_lan: false
		}
	];

	// Reserved domain rejected
	assert.ok(
		validateDomainForm({
			domainInput: 'phpmyadmin',
			sites,
			mode: 'php',
			proxyPort: 5173
		})
	);

	// Renaming app.test -> app2.test keeping port 5173 is allowed
	assert.equal(
		validateDomainForm({
			domainInput: 'app2',
			sites,
			editingOriginalDomain: 'app.test',
			mode: 'proxy',
			proxyPort: 5173
		}),
		null
	);

	// Renaming app.test onto api.test or stealing api.test's proxy port 5174 is rejected
	assert.ok(
		validateDomainForm({
			domainInput: 'api',
			sites,
			editingOriginalDomain: 'app.test',
			mode: 'proxy',
			proxyPort: 5173
		})
	);
	assert.ok(
		validateDomainForm({
			domainInput: 'app2',
			sites,
			editingOriginalDomain: 'app.test',
			mode: 'proxy',
			proxyPort: 5174
		})
	);
});
