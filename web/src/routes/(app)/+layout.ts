import { redirect } from '@sveltejs/kit';
import { resolve } from '$app/paths';
import { request, type AuthState, type Profile } from '#lib/api/http.ts';
import { setLocale } from '#lib/i18n/index.svelte.ts';
import { applyLook, applyTimezone } from '#lib/prefs.svelte.ts';
import { session } from '#lib/session.svelte.ts';

// The picture is fetched again only when the account says it changed.
let pictured = '';

// The server enforces permissions; this only avoids showing pages that would fail.
const adminOnly = ['/users', '/audit', '/settings', '/notifications'];

export async function load({ url }) {
	const { user, platform_admin, timezone, lang, appearance, accent, avatar, legal_url, sso_url, two_step, mfa_step } = await request<AuthState>('GET', '/auth/state');
	session.user = user;
	session.platform = platform_admin;
	session.twoStep = two_step;
	// Signed in, but the second step is still to be set up or passed.
	if (mfa_step) redirect(307, '/mfa');
	// The hosted service (it has legal pages) greets a stranger with its prices, not a login form.
	// A plain string: the self-hosted copy has no pricing route, and never takes this branch.
	if (!user) redirect(307, legal_url && url.pathname === '/' && sso_url !== url.origin ? '/pricing' : resolve('login'));
	applyTimezone(timezone);
	if (lang) setLocale(lang);
	applyLook(appearance, accent);
	const picture = `${user.id}:${avatar}`;
	if (avatar === null) session.avatar = null;
	else if (picture !== pictured) {
		session.avatar = (await request<Profile>('GET', '/auth/profile')).avatar;
	}
	pictured = picture;
	if (!platform_admin && url.pathname.startsWith('/platform')) redirect(307, resolve('/(app)'));
	if (user.role !== 'admin' && adminOnly.some((path) => url.pathname.startsWith(path))) redirect(307, resolve('/(app)'));
}
