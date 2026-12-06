/** One CSV cell. Text a spreadsheet would read as a formula gets a leading quote. */
export function csvCell(value: string | number | boolean): string {
	let text = String(value);
	if (/^[=+\-@\t\r]/.test(text)) text = `'${text}`;
	return `"${text.replaceAll('"', '""')}"`;
}

/** Rows to a file body: a byte order mark so Excel reads UTF-8, CRLF between rows. */
export const toCsv = (rows: (string | number | boolean)[][]): string =>
	`﻿${rows.map((row) => row.map(csvCell).join(',')).join('\r\n')}\r\n`;
