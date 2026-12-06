// Calendar days and wall-clock times in a chosen IANA time zone. No argument means the
// zone of this device. Plain functions (no runes), so a script can run them directly.

export const systemZone = () => Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';

/** Every zone the browser knows. */
export const zones = ['UTC', ...Intl.supportedValuesOf('timeZone')];

const formats = new Map<string, Intl.DateTimeFormat>();
function wallMs(ms: number, zone: string): number {
	let f = formats.get(zone);
	if (!f) {
		f = new Intl.DateTimeFormat('en-US', { timeZone: zone, hourCycle: 'h23', year: 'numeric', month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', second: '2-digit' });
		formats.set(zone, f);
	}
	const p: Record<string, number> = {};
	for (const { type, value } of f.formatToParts(new Date(ms))) if (type !== 'literal') p[type] = Number(value);
	return Date.UTC(p.year, p.month - 1, p.day, p.hour, p.minute, p.second);
}

/** What the clock on the wall of `zone` reads at that instant, as if it were UTC, minus the instant. */
const offset = (ms: number, zone: string) => wallMs(ms, zone) - Math.floor(ms / 1000) * 1000;

const stamp = (ms: number) => new Date(ms).toISOString().slice(0, 19);

/** The calendar day of an instant in `zone`, as YYYY-MM-DD (what <input type="date"> uses). */
export const dayIn = (d: Date, zone = systemZone()) => stamp(wallMs(d.getTime(), zone)).slice(0, 10);

/** YYYY-MM-DD plus whole days. */
export function addDays(day: string, n: number): string {
	const [y, m, d] = day.split('-').map(Number);
	return new Date(Date.UTC(y, m - 1, d + n)).toISOString().slice(0, 10);
}

/** The instant a wall-clock `YYYY-MM-DD[THH:mm[:ss]]` happens in `zone`. */
export function wallToInstant(wall: string, zone = systemZone()): Date {
	const m = /^(\d{4})-(\d{2})-(\d{2})(?:T(\d{2}):(\d{2})(?::(\d{2}))?)?$/.exec(wall);
	if (!m) return new Date(NaN);
	const guess = Date.UTC(+m[1], +m[2] - 1, +m[3], +(m[4] ?? 0), +(m[5] ?? 0), +(m[6] ?? 0));
	// Twice: the offset at the guess can differ from the offset at the answer around a clock change.
	return new Date(guess - offset(guess - offset(guess, zone), zone));
}

/** Midnight at the start of `day` plus `plusDays`, as an instant. */
export const startOfDay = (day: string, plusDays = 0, zone = systemZone()) => wallToInstant(addDays(day, plusDays), zone);

/** The value a `datetime-local` field takes for an instant (plus seconds), read in `zone`. */
export function instantToWall(iso: string, addSeconds = 0, zone = systemZone()): string {
	return stamp(wallMs(Date.parse(iso) + addSeconds * 1000, zone));
}

