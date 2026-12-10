export const DB_CHARSET_COLLATIONS: Record<string, readonly string[]> = {
	utf8mb4: ['utf8mb4_unicode_ci', 'utf8mb4_general_ci', 'utf8mb4_0900_ai_ci'],
	utf8: ['utf8_unicode_ci', 'utf8_general_ci'],
	latin1: ['latin1_swedish_ci', 'latin1_general_ci']
};

export function collationsForCharset(charset: string): readonly string[] {
	return DB_CHARSET_COLLATIONS[charset] ?? DB_CHARSET_COLLATIONS.utf8mb4;
}

export function defaultCollationForCharset(charset: string): string {
	return collationsForCharset(charset)[0];
}

export function isCollationValidForCharset(charset: string, collation: string): boolean {
	return collationsForCharset(charset).includes(collation);
}
