import { addDays, dayIn, startOfDay } from './zone.ts';

export const presets = ['all', 'today', '7d', '30d', 'date', 'range'] as const;
export type DateValue = { preset: (typeof presets)[number]; date: string; from: string; to: string };

export const emptyDate = (): DateValue => ({ preset: 'all', date: '', from: '', to: '' });

/** Inclusive day bounds; an empty string means unbounded. The real API takes the same two parameters. */
export function bounds(v: DateValue, now = new Date(), zone?: string): [from: string, to: string] {
	const back = (days: number) => addDays(dayIn(now, zone), -days);
	switch (v.preset) {
		case 'today': return [back(0), back(0)];
		case '7d': return [back(6), back(0)];
		case '30d': return [back(29), back(0)];
		case 'date': return [v.date, v.date];
		case 'range': return [v.from, v.to];
		default: return ['', ''];
	}
}

export function inDate(iso: string, v: DateValue, now = new Date(), zone?: string): boolean {
	const [from, to] = bounds(v, now, zone);
	const d = dayIn(new Date(iso), zone);
	return (!from || d >= from) && (!to || d <= to);
}

/** Query parameters for the API: midnight instants in `zone`, `to` exclusive. */
export function dateParams(v: DateValue, zone?: string): URLSearchParams {
	const [from, to] = bounds(v, new Date(), zone);
	const params = new URLSearchParams();
	if (from) params.set('from', startOfDay(from, 0, zone).toISOString());
	if (to) params.set('to', startOfDay(to, 1, zone).toISOString());
	return params;
}
