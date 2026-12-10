export type LogLevel = 'error' | 'warn' | 'info' | 'http' | 'plain';

export interface ParsedLine {
	idx: number;
	level: LogLevel;
	timestamp: string | null;
	badge: string | null;
	message: string;
	raw: string;
}

export function parseLogLine(raw: string, idx: number): ParsedLine {
	const lower = raw.toLowerCase();

	// Extract leading timestamp (ISO, MariaDB YYYY-MM-DD HH:MM:SS, Redis, Apache [Date])
	let timestamp: string | null = null;
	let rest = raw;
	const tsMatch = raw.match(
		/^(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?|\d+:[A-Z]\s+\d+\s+[A-Za-z]+\s+\d{4}\s+\d{2}:\d{2}:\d{2}\.\d+|\[[A-Z][a-z]{2}\s+[A-Z][a-z]{2}\s+\d+\s+\d{2}:\d{2}:\d{2}[^\]]*\])\s*(.*)$/
	);
	if (tsMatch) {
		timestamp = tsMatch[1];
		rest = tsMatch[2];
	}

	// Classify severity
	let level: LogLevel = 'plain';
	let badge: string | null = null;
	if (
		lower.includes('[error]') ||
		lower.includes('error:') ||
		lower.includes('fatal') ||
		lower.includes('emerg') ||
		lower.includes('crit') ||
		lower.includes('exception') ||
		/\s5\d{2}\s/.test(raw)
	) {
		level = 'error';
		badge = 'ERR';
	} else if (
		lower.includes('[warning]') ||
		lower.includes('warn') ||
		/\s4\d{2}\s/.test(raw)
	) {
		level = 'warn';
		badge = 'WARN';
	} else if (
		/\b(GET|POST|PUT|PATCH|DELETE|HEAD)\b/.test(raw) ||
		/\s2\d{2}\s/.test(raw) ||
		/\s3\d{2}\s/.test(raw)
	) {
		level = 'http';
		badge = 'HTTP';
	} else if (
		lower.includes('[note]') ||
		lower.includes('info') ||
		lower.includes('notice') ||
		lower.includes('ready for connections') ||
		lower.includes('started ') ||
		lower.includes('listening') ||
		lower.includes('server initialized')
	) {
		level = 'info';
		badge = 'INFO';
	}

	return { idx, level, timestamp, badge, message: rest, raw };
}
