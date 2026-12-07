import { locale } from './i18n/index.svelte';
import { zone } from './prefs.svelte.ts';

export function bytes(n: number): string {
	const units = ['B', 'KB', 'MB', 'GB', 'TB'];
	const i = n > 0 ? Math.min(Math.floor(Math.log(n) / Math.log(1024)), units.length - 1) : 0;
	return `${(n / 1024 ** i).toFixed(i ? 1 : 0)} ${units[i]}`;
}

export function dateTime(iso: string): string {
	return new Intl.DateTimeFormat(locale.current, { dateStyle: 'medium', timeStyle: 'short', timeZone: zone() }).format(new Date(iso));
}

/** With seconds: events in one minute have to be told apart. */
export function exactTime(iso: string): string {
	return new Intl.DateTimeFormat(locale.current, { dateStyle: 'medium', timeStyle: 'medium', timeZone: zone() }).format(new Date(iso));
}

export function date(value: string | Date): string {
	return new Intl.DateTimeFormat(locale.current, { dateStyle: 'medium', timeZone: zone() }).format(new Date(value));
}

/** A length of time in its two largest units: `2 d 5 h`, `3 min 10 s`. */
export function span(secs: number): string {
	const units: [number, string][] = [[86400, 'd'], [3600, 'h'], [60, 'min'], [1, 's']];
	const parts: string[] = [];
	let left = Math.max(0, Math.round(secs));
	for (const [size, name] of units) {
		const n = Math.floor(left / size);
		if (n > 0 && parts.length < 2) parts.push(`${n} ${name}`);
		left -= n * size;
	}
	return parts.join(' ') || '0 s';
}
