import { redirect } from '@sveltejs/kit';
import { resolve } from '$app/paths';
import { request, type AuthState } from '#lib/api/http.ts';
import { setLocale } from '#lib/i18n/index.svelte.ts';
import { applyTimezone } from '#lib/prefs.svelte.ts';
import { session } from '#lib/session.svelte.ts';

// The server enforces permissions; this only avoids showing pages that would fail.
const adminOnly = ['/users', '/audit', '/settings', '/notifications'];

export async function load({ url }) {
	const { user, platform_admin, timezone, lang } = await request<AuthState>('GET', '/auth/state');
	session.user = user;
	session.platform = platform_admin;
	if (!user) redirect(307, resolve('login'));
	applyTimezone(timezone);
	if (lang) setLocale(lang);
	if (!platform_admin && url.pathname.startsWith('/platform')) redirect(307, resolve('/(app)'));
	if (user.role !== 'admin' && adminOnly.some((path) => url.pathname.startsWith(path))) redirect(307, resolve('/(app)'));
}
