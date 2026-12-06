import { request } from '../api/http.ts';
import { messages, type Key } from './messages';

export type Locale = 'id' | 'en';

function stored(): Locale {
	try {
		return localStorage.getItem('locale') === 'en' ? 'en' : 'id';
	} catch {
		return 'id';
	}
}

export const locale = $state({ current: stored() });

export function setLocale(next: Locale) {
	locale.current = next;
	try {
		localStorage.setItem('locale', next);
	} catch {
		/* private mode: choice lasts for this tab only */
	}
}

/** The choice made in this browser, if any. */
export function chosenLocale(): Locale | undefined {
	try {
		const value = localStorage.getItem('locale');
		return value === 'en' || value === 'id' ? value : undefined;
	} catch {
		return undefined;
	}
}

/** For a signed-in person: also tells the server, so mails come in the same language. */
export function chooseLocale(next: Locale) {
	setLocale(next);
	request('POST', '/auth/lang', { lang: next }).catch(() => {
		/* the next sign-in sends it again */
	});
}

export function t(key: Key, vars: Record<string, string | number> = {}): string {
	const text = messages[key][locale.current === 'id' ? 0 : 1];
	return text.replace(/\{(\w+)\}/g, (_, name) => String(vars[name] ?? ''));
}

export type { Key };
