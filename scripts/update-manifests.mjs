#!/usr/bin/env node
/**
 * Refreshes Workbench's remote runtimes.json & services.json manifests from
 * official upstream release feeds, populates SHA-256 checksums, validates URLs,
 * and signs both files with Ed25519.
 *
 * Usage:
 *   node scripts/update-manifests.mjs --keygen
 *   MANIFEST_SIGNING_PRIVATE_KEY="<base64-pkcs8-der>" node scripts/update-manifests.mjs --out-dir dist-manifests
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, '..');

const args = process.argv.slice(2);
if (args.includes('--keygen')) {
	const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
	const pubDer = publicKey.export({ format: 'der', type: 'spki' });
	// Raw 32-byte Ed25519 public key is the last 32 bytes of SPKI DER
	const pubHex = pubDer.subarray(pubDer.length - 32).toString('hex');
	const privB64 = privateKey.export({ format: 'der', type: 'pkcs8' }).toString('base64');
	console.log('=== Workbench Manifest Signing Keypair (Ed25519) ===');
	console.log('GitHub Secret MANIFEST_SIGNING_PRIVATE_KEY (keep secret):');
	console.log(privB64);
	console.log('\nBuild env WORKBENCH_MANIFEST_PUBKEY (embed in app):');
	console.log(pubHex);
	process.exit(0);
}

const outIdx = args.indexOf('--out-dir');
const outDir = outIdx >= 0 && args[outIdx + 1] ? path.resolve(args[outIdx + 1]) : path.join(ROOT, 'manifests');

async function fetchJson(url, headers = {}) {
	const res = await fetch(url, {
		headers: { 'User-Agent': 'Workbench-Manifest-Bot/1.0', ...headers }
	});
	if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`);
	return res.json();
}

async function fetchText(url, headers = {}) {
	const res = await fetch(url, {
		headers: { 'User-Agent': 'Workbench-Manifest-Bot/1.0', ...headers }
	});
	if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`);
	return res.text();
}

function seriesOf(kind, version) {
	const clean = String(version).replace(/^v/i, '');
	const [major = clean, minor] = clean.split('.');
	if (kind === 'node' || kind === 'caddy' || kind === 'redis') return major;
	return minor ? `${major}.${minor}` : major;
}

function parseChecksumFile(text, filename) {
	for (const line of text.split(/\r?\n/)) {
		const m = line.trim().match(/^([a-fA-F0-9]{64})\s+\*?(.+)$/);
		if (m && m[2].trim().endsWith(filename)) {
			return m[1].toLowerCase();
		}
	}
	return null;
}

async function refreshNodeRuntimes(existingRuntimes) {
	try {
		const index = await fetchJson('https://nodejs.org/dist/index.json');
		const wantedMajors = new Set(
			existingRuntimes.filter((r) => r.tool === 'node').map((r) => seriesOf('node', r.version))
		);
		const updated = [];
		for (const major of wantedMajors) {
			const match = index.find((e) => e.version.startsWith(`v${major}.`));
			if (!match) continue;
			const ver = match.version.replace(/^v/, '');
			const shasums = await fetchText(`https://nodejs.org/dist/v${ver}/SHASUMS256.txt`).catch(() => '');
			const macFile = `node-v${ver}-darwin-arm64.tar.gz`;
			const linFile = `node-v${ver}-linux-x64.tar.xz`;
			const winFile = `node-v${ver}-win-x64.zip`;
			const prev = existingRuntimes.find((r) => r.tool === 'node' && seriesOf('node', r.version) === major);
			updated.push({
				tool: 'node',
				series: major,
				version: ver,
				label: prev?.label ?? `Node.js ${major} LTS`,
				channel: match.lts ? 'lts' : (prev?.channel ?? 'stable'),
				size_hint_mb: prev?.size_hint_mb ?? 44,
				targets: {
					'macos-aarch64': {
						url: `https://nodejs.org/dist/v${ver}/${macFile}`,
						format: 'tar.gz',
						strip_components: 1,
						sha256: parseChecksumFile(shasums, macFile) ?? undefined
					},
					'linux-x86_64': {
						url: `https://nodejs.org/dist/v${ver}/${linFile}`,
						format: 'tar.xz',
						strip_components: 1,
						sha256: parseChecksumFile(shasums, linFile) ?? undefined
					},
					'windows-x86_64': {
						url: `https://nodejs.org/dist/v${ver}/${winFile}`,
						format: 'zip',
						strip_components: 1,
						sha256: parseChecksumFile(shasums, winFile) ?? undefined
					}
				}
			});
		}
		if (updated.length > 0) {
			return [
				...existingRuntimes.filter((r) => r.tool !== 'node'),
				...updated
			];
		}
	} catch (err) {
		console.warn(`[warn] Node.js refresh skipped: ${err.message}`);
	}
	return existingRuntimes;
}

async function refreshComposerRuntimes(existingRuntimes) {
	try {
		const versions = await fetchJson('https://getcomposer.org/versions');
		const latest = versions?.stable?.[0];
		if (latest?.version) {
			const ver = latest.version;
			const url = `https://getcomposer.org/download/${ver}/composer.phar`;
			const shaText = await fetchText(`${url}.sha256sum`).catch(() => '');
			const sha = shaText.trim().split(/\s+/)[0];
			const validSha = /^[a-fA-F0-9]{64}$/.test(sha) ? sha.toLowerCase() : undefined;
			const target = { url, format: 'raw', filename: 'composer.phar', strip_components: 0, sha256: validSha };
			const others = existingRuntimes.filter((r) => !(r.tool === 'composer' && r.channel === 'stable'));
			return [
				...others,
				{
					tool: 'composer',
					series: seriesOf('composer', ver),
					version: ver,
					label: `Composer ${seriesOf('composer', ver)} (Latest)`,
					channel: 'stable',
					size_hint_mb: 3,
					targets: {
						'macos-aarch64': target,
						'linux-x86_64': target,
						'windows-x86_64': target
					}
				}
			];
		}
	} catch (err) {
		console.warn(`[warn] Composer refresh skipped: ${err.message}`);
	}
	return existingRuntimes;
}

async function refreshCaddyService(services) {
	try {
		const ghHeaders = process.env.GITHUB_TOKEN ? { Authorization: `Bearer ${process.env.GITHUB_TOKEN}` } : {};
		const rel = await fetchJson('https://api.github.com/repos/caddyserver/caddy/releases/latest', ghHeaders);
		const ver = String(rel.tag_name || '').replace(/^v/i, '');
		if (!ver) return services;
		const checksumAsset = (rel.assets || []).find((a) => a.name.endsWith('checksums.txt'));
		const checksums = checksumAsset ? await fetchText(checksumAsset.browser_download_url).catch(() => '') : '';
		const macFile = `caddy_${ver}_mac_arm64.tar.gz`;
		const linFile = `caddy_${ver}_linux_amd64.tar.gz`;
		const winFile = `caddy_${ver}_windows_amd64.zip`;
		return services.map((s) => {
			if (s.id !== 'caddy') return s;
			return {
				...s,
				series: seriesOf('caddy', ver),
				version: ver,
				targets: {
					'macos-aarch64': {
						url: `https://github.com/caddyserver/caddy/releases/download/v${ver}/${macFile}`,
						format: 'tar.gz',
						strip_components: 0,
						sha256: parseChecksumFile(checksums, macFile) ?? undefined
					},
					'linux-x86_64': {
						url: `https://github.com/caddyserver/caddy/releases/download/v${ver}/${linFile}`,
						format: 'tar.gz',
						strip_components: 0,
						sha256: parseChecksumFile(checksums, linFile) ?? undefined
					},
					'windows-x86_64': {
						url: `https://github.com/caddyserver/caddy/releases/download/v${ver}/${winFile}`,
						format: 'zip',
						strip_components: 0,
						sha256: parseChecksumFile(checksums, winFile) ?? undefined
					}
				}
			};
		});
	} catch (err) {
		console.warn(`[warn] Caddy refresh skipped: ${err.message}`);
		return services;
	}
}

async function refreshPhpMyAdminService(services) {
	try {
		const info = await fetchJson('https://www.phpmyadmin.net/home_page/version.json');
		const ver = info?.version;
		if (!ver) return services;
		const url = `https://files.phpmyadmin.net/phpMyAdmin/${ver}/phpMyAdmin-${ver}-all-languages.zip`;
		const shaText = await fetchText(`${url}.sha256`).catch(() => '');
		const sha = shaText.trim().split(/\s+/)[0];
		const validSha = /^[a-fA-F0-9]{64}$/.test(sha) ? sha.toLowerCase() : undefined;
		const target = { url, format: 'zip', strip_components: 1, sha256: validSha };
		return services.map((s) =>
			s.id === 'phpmyadmin'
				? {
						...s,
						series: seriesOf('phpmyadmin', ver),
						version: ver,
						targets: {
							'macos-aarch64': target,
							'linux-x86_64': target,
							'windows-x86_64': target
						}
					}
				: s
		);
	} catch (err) {
		console.warn(`[warn] phpMyAdmin refresh skipped: ${err.message}`);
		return services;
	}
}

function signPayloadHex(payloadBytes, privB64) {
	const privateKey = crypto.createPrivateKey({
		key: Buffer.from(privB64.trim(), 'base64'),
		format: 'der',
		type: 'pkcs8'
	});
	return crypto.sign(null, payloadBytes, privateKey).toString('hex');
}

async function main() {
	const runtimesPath = path.join(ROOT, 'manifests', 'runtimes.json');
	const servicesPath = path.join(ROOT, 'manifests', 'services.json');

	const runtimesManifest = JSON.parse(fs.readFileSync(runtimesPath, 'utf8'));
	const servicesManifest = JSON.parse(fs.readFileSync(servicesPath, 'utf8'));

	let runtimes = runtimesManifest.runtimes || [];
	runtimes = await refreshNodeRuntimes(runtimes);
	runtimes = await refreshComposerRuntimes(runtimes);
	runtimes = runtimes.map((r) => ({
		...r,
		series: r.series || seriesOf(r.tool, r.version)
	}));

	let services = servicesManifest.services || [];
	services = await refreshCaddyService(services);
	services = await refreshPhpMyAdminService(services);
	services = services.map((s) => ({
		...s,
		series: s.series || seriesOf(s.id, s.version)
	}));

	const now = new Date().toISOString();
	const nextRuntimes = { schema_version: 2, generated_at: now, runtimes };
	const nextServices = { schema_version: 2, generated_at: now, services };

	fs.mkdirSync(outDir, { recursive: true });
	const rtBytes = Buffer.from(JSON.stringify(nextRuntimes, null, 2) + '\n', 'utf8');
	const svcBytes = Buffer.from(JSON.stringify(nextServices, null, 2) + '\n', 'utf8');

	fs.writeFileSync(path.join(outDir, 'runtimes.json'), rtBytes);
	fs.writeFileSync(path.join(outDir, 'services.json'), svcBytes);

	const privKey = process.env.MANIFEST_SIGNING_PRIVATE_KEY;
	if (privKey && privKey.trim()) {
		const rtSig = signPayloadHex(rtBytes, privKey);
		const svcSig = signPayloadHex(svcBytes, privKey);
		fs.writeFileSync(path.join(outDir, 'runtimes.json.sig'), rtSig + '\n');
		fs.writeFileSync(path.join(outDir, 'services.json.sig'), svcSig + '\n');
		console.log(`Signed runtimes.json & services.json into ${outDir}`);
	} else {
		console.log(`Wrote unsigned runtimes.json & services.json into ${outDir} (set MANIFEST_SIGNING_PRIVATE_KEY to sign)`);
	}
}

main().catch((err) => {
	console.error(err);
	process.exit(1);
});
