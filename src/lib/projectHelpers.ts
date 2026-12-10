export function applyProjectPinUpdate(
	currentHints: Record<string, string>,
	tool: string,
	version: string | null,
	updatedPins: Record<string, string>
): Record<string, string> {
	const next = { ...currentHints };
	if (!version || !version.trim()) {
		delete next[tool];
	}
	return { ...next, ...updatedPins };
}
