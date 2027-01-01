#!/usr/bin/env node
/**
 * Refreshes Workbench's remote runtimes.json & services.json manifests from
 * official upstream release feeds, populates SHA-256 checksums, validates URLs,
 * and signs both files with Ed25519.
 *
 * Usage:
 *   node scripts/update-manifests.mjs --keygen
 *   MANIFEST_SIGNING_PRIVATE_KEY="<base64-pkcs8-der>" node scripts/update-manifests.mjs --out-dir dist-manifests [--compare-dir prev-manifests]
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

const cmpIdx = args.indexOf('--compare-dir');
const compareDir = cmpIdx >= 0 && args[cmpIdx + 1] ? path.resolve(args[cmpIdx + 1]) : null;

async function fetchJson(url, headers = {}) {
	const res = await fetch(url, {
		headers: { 'User-Agent': 'Workbench-Manifest-Bot/1.0', ...headers },
		signal: AbortSignal.timeout(20000)
	});
	if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`);
	return res.json();
}

async function fetchText(url, headers = {}) {
	const res = await fetch(url, {
		headers: { 'User-Agent': 'Workbench-Manifest-Bot/1.0', ...headers },
		signal: AbortSignal.timeout(20000)
	});
	if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`);
	return res.text();
}

async function urlExists(url) {
	try {
		const res = await fetch(url, {
			method: 'HEAD',
			headers: { 'User-Agent': 'Workbench-Manifest-Bot/1.0' },
			redirect: 'follow',
			signal: AbortSignal.timeout(12000)
		});
		return res.ok;
	} catch {
		return false;
	}
}

function seriesOf(kind, version) {
	const clean = String(version).replace(/^v/i, '');
	const [major = clean, minor] = clean.split('.');
	if (kind === 'node' || kind === 'pnpm' || kind === 'caddy' || kind === 'redis' || kind === 'postgresql') return major;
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

function assetSha256(assets, filename, checksumsText) {
	const asset = (assets || []).find((a) => a.name === filename);
	if (asset?.digest && typeof asset.digest === 'string' && asset.digest.startsWith('sha256:')) {
		const hex = asset.digest.slice('sha256:'.length).trim();
		if (/^[a-fA-F0-9]{64}$/.test(hex)) return hex.toLowerCase();
	}
	return parseChecksumFile(checksumsText, filename) ?? undefined;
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
			return [...existingRuntimes.filter((r) => r.tool !== 'node'), ...updated];
		}
	} catch (err) {
		console.warn(`[warn] Node.js refresh skipped: ${err.message}`);
	}
	return existingRuntimes;
}

async function refreshPnpmRuntimes(existingRuntimes) {
	try {
		const ghHeaders = process.env.GITHUB_TOKEN ? { Authorization: `Bearer ${process.env.GITHUB_TOKEN}` } : {};
		const releases = await fetchJson('https://api.github.com/repos/pnpm/pnpm/releases?per_page=100', ghHeaders);
		if (!Array.isArray(releases)) return existingRuntimes;

		const pnpmEntries = existingRuntimes.filter((r) => r.tool === 'pnpm');
		if (pnpmEntries.length === 0) return existingRuntimes;

		const compareSemverTuple = (a, b) => {
			if (a[0] !== b[0]) return a[0] - b[0];
			if (a[1] !== b[1]) return a[1] - b[1];
			return a[2] - b[2];
		};

		const pickTarget = (assets, specs) => {
			for (const spec of specs) {
				const asset = (assets || []).find((a) => a?.name === spec.name);
				if (asset?.browser_download_url) {
					return {
						url: asset.browser_download_url,
						format: spec.format,
						...(spec.filename ? { filename: spec.filename } : {}),
						strip_components: 0,
						sha256: assetSha256(assets, asset.name, ''),
						size: asset.size || 0
					};
				}
			}
			return null;
		};

		const latestByMajor = new Map();
		for (const rel of releases) {
			if (rel?.prerelease || rel?.draft) continue;
			const tag = String(rel?.tag_name || '').trim();
			const m = tag.match(/^v?(\d+)\.(\d+)\.(\d+)$/);
			if (!m) continue;
			const major = m[1];
			const tuple = [Number.parseInt(m[1], 10), Number.parseInt(m[2], 10), Number.parseInt(m[3], 10)];
			const assets = rel.assets || [];
			const mac = pickTarget(assets, [
				{ name: 'pnpm-darwin-arm64.tar.gz', format: 'tar.gz' },
				{ name: 'pnpm-macos-arm64', format: 'raw', filename: 'pnpm' }
			]);
			const lin = pickTarget(assets, [
				{ name: 'pnpm-linux-x64.tar.gz', format: 'tar.gz' },
				{ name: 'pnpm-linuxstatic-x64', format: 'raw', filename: 'pnpm' }
			]);
			const win = pickTarget(assets, [
				{ name: 'pnpm-win32-x64.zip', format: 'zip' },
				{ name: 'pnpm-win-x64.exe', format: 'raw', filename: 'pnpm.exe' }
			]);
			if (!mac || !lin || !win) continue;

			const prev = latestByMajor.get(major);
			if (!prev || compareSemverTuple(tuple, prev.tuple) > 0) {
				latestByMajor.set(major, {
					ver: `${m[1]}.${m[2]}.${m[3]}`,
					tuple,
					mac,
					lin,
					win
				});
			}
		}

		const next = [];
		for (const rt of existingRuntimes) {
			if (rt.tool !== 'pnpm') {
				next.push(rt);
				continue;
			}
			const major = rt.series || seriesOf('pnpm', rt.version);
			const match = latestByMajor.get(major);
			if (!match) {
				next.push(rt);
				continue;
			}
			const stripSize = ({ size: _ignored, ...rest }) => rest;
			next.push({
				...rt,
				series: major,
				version: match.ver,
				size_hint_mb: match.mac.size
					? Math.max(1, Math.round(match.mac.size / (1024 * 1024)))
					: (rt.size_hint_mb ?? 26),
				targets: {
					'macos-aarch64': stripSize(match.mac),
					'linux-x86_64': stripSize(match.lin),
					'windows-x86_64': stripSize(match.win)
				}
			});
		}
		return next;
	} catch (err) {
		console.warn(`[warn] pnpm refresh skipped: ${err.message}`);
		return existingRuntimes;
	}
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

function windowsPhpToolset(series) {
	const [majorRaw, minorRaw] = String(series).split('.');
	const major = Number.parseInt(majorRaw, 10);
	const minor = Number.parseInt(minorRaw ?? '0', 10);
	if (Number.isFinite(major) && (major < 8 || (major === 8 && minor <= 3))) {
		return 'vs16';
	}
	return 'vs17';
}

async function refreshPhpRuntimes(existingRuntimes) {
	try {
		const [activePhp, brewPhp] = await Promise.all([
			fetchJson('https://www.php.net/releases/active.php').catch(() => null),
			fetchJson('https://formulae.brew.sh/api/formula/php.json').catch(() => null)
		]);
		const php8Map = activePhp?.['8'] ?? {};
		const brewStable = brewPhp?.versions?.stable ?? null;

		const next = [];
		for (const rt of existingRuntimes) {
			if (rt.tool !== 'php') {
				next.push(rt);
				continue;
			}
			const series = rt.series || seriesOf('php', rt.version);
			const toolset = windowsPhpToolset(series);
			const isBrew = rt.targets?.['macos-aarch64']?.format === 'homebrew-bottle';

			if (isBrew && brewStable && seriesOf('php', brewStable) === series) {
				const winUrl = `https://windows.php.net/downloads/releases/php-${brewStable}-nts-Win32-${toolset}-x64.zip`;
				const winArchiveUrl = `https://windows.php.net/downloads/releases/archives/php-${brewStable}-nts-Win32-${toolset}-x64.zip`;
				let nextWin = rt.targets?.['windows-x86_64'];
				if (brewStable !== rt.version && nextWin) {
					if (await urlExists(winUrl)) {
						nextWin = { ...nextWin, url: winUrl };
					} else if (await urlExists(winArchiveUrl)) {
						nextWin = { ...nextWin, url: winArchiveUrl };
					}
				}
				next.push({
					...rt,
					series,
					version: brewStable,
					targets: {
						...rt.targets,
						...(nextWin ? { 'windows-x86_64': nextWin } : {})
					}
				});
				continue;
			}

			const upstreamVer = php8Map[series]?.version;
			if (!isBrew && upstreamVer && upstreamVer !== rt.version) {
				const macUrl = `https://dl.static-php.dev/static-php-cli/bulk/php-${upstreamVer}-cli-macos-aarch64.tar.gz`;
				const linUrl = `https://dl.static-php.dev/static-php-cli/bulk/php-${upstreamVer}-cli-linux-x86_64.tar.gz`;
				const [macOk, linOk] = await Promise.all([urlExists(macUrl), urlExists(linUrl)]);
				if (macOk && linOk) {
					const winUrl = `https://windows.php.net/downloads/releases/php-${upstreamVer}-nts-Win32-${toolset}-x64.zip`;
					const winArchiveUrl = `https://windows.php.net/downloads/releases/archives/php-${upstreamVer}-nts-Win32-${toolset}-x64.zip`;
					let winTarget = rt.targets?.['windows-x86_64'];
					if (winTarget) {
						if (await urlExists(winUrl)) {
							winTarget = { ...winTarget, url: winUrl };
						} else if (await urlExists(winArchiveUrl)) {
							winTarget = { ...winTarget, url: winArchiveUrl };
						}
					}
					next.push({
						...rt,
						series,
						version: upstreamVer,
						targets: {
							'macos-aarch64': { ...rt.targets['macos-aarch64'], url: macUrl },
							'linux-x86_64': { ...rt.targets['linux-x86_64'], url: linUrl },
							...(winTarget ? { 'windows-x86_64': winTarget } : {})
						}
					});
					continue;
				}
			}

			next.push(rt);
		}
		return next;
	} catch (err) {
		console.warn(`[warn] PHP refresh skipped: ${err.message}`);
		return existingRuntimes;
	}
}

async function refreshFlutterRuntimes(existingRuntimes) {
	try {
		const base = 'https://storage.googleapis.com/flutter_infra_release/releases';
		const [macFeed, linFeed, winFeed] = await Promise.all([
			fetchJson(`${base}/releases_macos.json`),
			fetchJson(`${base}/releases_linux.json`),
			fetchJson(`${base}/releases_windows.json`)
		]);

		const findRelease = (feed, version, arch) =>
			(feed?.releases || []).find(
				(r) => r.channel === 'stable' && r.version === version && (!arch || r.dart_sdk_arch === arch)
			);

		const findLatestInSeries = (feed, series, arch) =>
			(feed?.releases || []).find(
				(r) =>
					r.channel === 'stable' &&
					seriesOf('flutter', r.version) === series &&
					(!arch || r.dart_sdk_arch === arch)
			);

		const next = [];
		for (const rt of existingRuntimes) {
			if (rt.tool !== 'flutter') {
				next.push(rt);
				continue;
			}
			const series = rt.series || seriesOf('flutter', rt.version);
			const macRel = findLatestInSeries(macFeed, series, 'arm64');
			if (!macRel) {
				next.push(rt);
				continue;
			}
			const ver = macRel.version;
			const linRel = findRelease(linFeed, ver, null);
			const winRel = findRelease(winFeed, ver, null);
			if (!linRel || !winRel) {
				next.push(rt);
				continue;
			}
			next.push({
				...rt,
				series,
				version: ver,
				targets: {
					'macos-aarch64': {
						url: `${macFeed.base_url}/${macRel.archive}`,
						format: 'zip',
						strip_components: 1,
						sha256: macRel.sha256 || undefined
					},
					'linux-x86_64': {
						url: `${linFeed.base_url}/${linRel.archive}`,
						format: 'tar.xz',
						strip_components: 1,
						sha256: linRel.sha256 || undefined
					},
					'windows-x86_64': {
						url: `${winFeed.base_url}/${winRel.archive}`,
						format: 'zip',
						strip_components: 1,
						sha256: winRel.sha256 || undefined
					}
				}
			});
		}
		return next;
	} catch (err) {
		console.warn(`[warn] Flutter refresh skipped: ${err.message}`);
		return existingRuntimes;
	}
}

async function refreshGitRuntimes(existingRuntimes) {
	try {
		const ghHeaders = process.env.GITHUB_TOKEN ? { Authorization: `Bearer ${process.env.GITHUB_TOKEN}` } : {};
		const [brewGit, winRel] = await Promise.all([
			fetchJson('https://formulae.brew.sh/api/formula/git.json').catch(() => null),
			fetchJson('https://api.github.com/repos/git-for-windows/git/releases/latest', ghHeaders).catch(() => null)
		]);

		const brewVer = brewGit?.versions?.stable ?? null;
		const winTag = String(winRel?.tag_name || '');
		const winVerMatch = winTag.match(/^v?(\d+\.\d+\.\d+)/);
		const winVer = winVerMatch ? winVerMatch[1] : null;
		const ver = brewVer || winVer;
		if (!ver) return existingRuntimes;

		const minGitAsset = (winRel?.assets || []).find(
			(a) => /^MinGit-[\d.]+-64-bit\.zip$/i.test(a.name) && !a.name.toLowerCase().includes('busybox')
		);
		const prev = existingRuntimes.find((r) => r.tool === 'git');
		const winTarget = minGitAsset
			? {
					url: minGitAsset.browser_download_url,
					format: 'zip',
					strip_components: 0,
					sha256: assetSha256(winRel?.assets, minGitAsset.name, '')
				}
			: prev?.targets?.['windows-x86_64'];

		const series = seriesOf('git', ver);
		const updatedGit = {
			tool: 'git',
			series,
			version: ver,
			label: `Git ${series} (Latest)`,
			channel: 'stable',
			size_hint_mb: minGitAsset?.size ? Math.max(1, Math.round(minGitAsset.size / (1024 * 1024))) : (prev?.size_hint_mb ?? 52),
			targets: {
				'macos-aarch64': {
					url: 'https://formulae.brew.sh/api/formula/git.json',
					format: 'homebrew-bottle',
					strip_components: 2
				},
				'linux-x86_64': {
					url: 'https://formulae.brew.sh/api/formula/git.json',
					format: 'homebrew-bottle',
					strip_components: 2
				},
				...(winTarget ? { 'windows-x86_64': winTarget } : {})
			}
		};

		const others = existingRuntimes.filter((r) => r.tool !== 'git');
		return [...others, updatedGit];
	} catch (err) {
		console.warn(`[warn] Git refresh skipped: ${err.message}`);
		return existingRuntimes;
	}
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
						sha256: assetSha256(rel.assets, macFile, checksums)
					},
					'linux-x86_64': {
						url: `https://github.com/caddyserver/caddy/releases/download/v${ver}/${linFile}`,
						format: 'tar.gz',
						strip_components: 0,
						sha256: assetSha256(rel.assets, linFile, checksums)
					},
					'windows-x86_64': {
						url: `https://github.com/caddyserver/caddy/releases/download/v${ver}/${winFile}`,
						format: 'zip',
						strip_components: 0,
						sha256: assetSha256(rel.assets, winFile, checksums)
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

async function refreshHomebrewBackedServices(services) {
	const next = [];
	for (const svc of services) {
		const brewTarget = svc.targets?.['macos-aarch64'];
		if (!brewTarget || brewTarget.format !== 'homebrew-bottle') {
			next.push(svc);
			continue;
		}
		try {
			const formula = await fetchJson(brewTarget.url);
			const ver = formula?.versions?.stable;
			if (!ver) {
				next.push(svc);
				continue;
			}
			const updatedTargets = { ...svc.targets };
			if (svc.id === 'mariadb' && ver !== svc.version) {
				const linUrl = `https://archive.mariadb.org/mariadb-${ver}/bintar-linux-systemd-x86_64/mariadb-${ver}-linux-systemd-x86_64.tar.gz`;
				const winUrl = `https://archive.mariadb.org/mariadb-${ver}/winx64-packages/mariadb-${ver}-winx64.zip`;
				const [linOk, winOk] = await Promise.all([urlExists(linUrl), urlExists(winUrl)]);
				if (linOk && updatedTargets['linux-x86_64']) {
					updatedTargets['linux-x86_64'] = { ...updatedTargets['linux-x86_64'], url: linUrl };
				}
				if (winOk && updatedTargets['windows-x86_64']) {
					updatedTargets['windows-x86_64'] = { ...updatedTargets['windows-x86_64'], url: winUrl };
				}
			}
			if (svc.id === 'postgresql' && ver !== svc.version && updatedTargets['windows-x86_64']) {
				for (const rev of [1, 2, 3]) {
					const winUrl = `https://get.enterprisedb.com/postgresql/postgresql-${ver}-${rev}-windows-x64-binaries.zip`;
					if (await urlExists(winUrl)) {
						updatedTargets['windows-x86_64'] = { ...updatedTargets['windows-x86_64'], url: winUrl };
						break;
					}
				}
			}
			next.push({
				...svc,
				series: svc.series || seriesOf(svc.id, ver),
				version: ver,
				targets: updatedTargets
			});
		} catch (err) {
			console.warn(`[warn] ${svc.id} (${svc.version}) Homebrew refresh skipped: ${err.message}`);
			next.push(svc);
		}
	}
	return next;
}

function signPayloadHex(payloadBytes, privB64) {
	const privateKey = crypto.createPrivateKey({
		key: Buffer.from(privB64.trim(), 'base64'),
		format: 'der',
		type: 'pkcs8'
	});
	return crypto.sign(null, payloadBytes, privateKey).toString('hex');
}

function readPrevJson(filePath) {
	try {
		if (fs.existsSync(filePath)) {
			return JSON.parse(fs.readFileSync(filePath, 'utf8'));
		}
	} catch {
		// ignore malformed prior file
	}
	return null;
}

function stripGeneratedAt(obj) {
	if (!obj || typeof obj !== 'object') return obj;
	const { generated_at: _ignored, ...rest } = obj;
	return rest;
}

async function main() {
	const runtimesPath = path.join(ROOT, 'manifests', 'runtimes.json');
	const servicesPath = path.join(ROOT, 'manifests', 'services.json');

	const runtimesManifest = JSON.parse(fs.readFileSync(runtimesPath, 'utf8'));
	const servicesManifest = JSON.parse(fs.readFileSync(servicesPath, 'utf8'));

	let runtimes = runtimesManifest.runtimes || [];
	runtimes = await refreshNodeRuntimes(runtimes);
	runtimes = await refreshPnpmRuntimes(runtimes);
	runtimes = await refreshComposerRuntimes(runtimes);
	runtimes = await refreshPhpRuntimes(runtimes);
	runtimes = await refreshFlutterRuntimes(runtimes);
	runtimes = await refreshGitRuntimes(runtimes);
	runtimes = runtimes.map((r) => ({
		...r,
		series: r.series || seriesOf(r.tool, r.version)
	}));

	let services = servicesManifest.services || [];
	services = await refreshCaddyService(services);
	services = await refreshPhpMyAdminService(services);
	services = await refreshHomebrewBackedServices(services);
	services = services.map((s) => ({
		...s,
		series: s.series || seriesOf(s.id, s.version)
	}));

	const now = new Date().toISOString();
	const prevRuntimes = compareDir ? readPrevJson(path.join(compareDir, 'runtimes.json')) : null;
	const prevServices = compareDir ? readPrevJson(path.join(compareDir, 'services.json')) : null;

	const nextRuntimesCandidate = { schema_version: 2, runtimes };
	const nextServicesCandidate = { schema_version: 2, services };

	const rtUnchanged =
		prevRuntimes &&
		JSON.stringify(stripGeneratedAt(prevRuntimes)) === JSON.stringify(nextRuntimesCandidate);
	const svcUnchanged =
		prevServices &&
		JSON.stringify(stripGeneratedAt(prevServices)) === JSON.stringify(nextServicesCandidate);

	const nextRuntimes = {
		schema_version: 2,
		generated_at: rtUnchanged && prevRuntimes.generated_at ? prevRuntimes.generated_at : now,
		runtimes
	};
	const nextServices = {
		schema_version: 2,
		generated_at: svcUnchanged && prevServices.generated_at ? prevServices.generated_at : now,
		services
	};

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
		console.log(
			`Signed runtimes.json (${rtUnchanged ? 'unchanged' : 'updated'}) & services.json (${svcUnchanged ? 'unchanged' : 'updated'}) into ${outDir}`
		);
	} else {
		console.log(
			`Wrote unsigned runtimes.json (${rtUnchanged ? 'unchanged' : 'updated'}) & services.json (${svcUnchanged ? 'unchanged' : 'updated'}) into ${outDir}`
		);
	}
}

main().catch((err) => {
	console.error(err);
	process.exit(1);
});
