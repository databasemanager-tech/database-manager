<script lang="ts">
	import Logo from '#lib/components/Logo.svelte';
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { asset, resolve } from '$app/paths';
	import { ApiError, e2eeInfo, PLAN_KEY, request, type AuthState } from '#lib/api/http.ts';
	import BrandIcon from '#lib/components/BrandIcon.svelte';
	import Icon from '#lib/components/Icon.svelte';
	import LoginShowcase from '#lib/components/LoginShowcase.svelte';
	import NewPassword from '#lib/components/NewPassword.svelte';
	import PasswordInput from '#lib/components/PasswordInput.svelte';
	import Turnstile from '#lib/components/Turnstile.svelte';
	import { errorText } from '#lib/errors.ts';
	import { chosenLocale, locale, setLocale, t } from '#lib/i18n/index.svelte.ts';
	import { enter, shake } from '#lib/motion.ts';
	import { prefs, setAppearance } from '#lib/prefs.svelte.ts';
	import { forgetVerifier, keptChallenge, ownChallenge, verifier } from '#lib/sso.ts';

	let setup = $state(false);
	let signup = $state(false);
	let forgot = $state(false);
	let resetEnabled = $state(false);
	let resetToken = $state('');
	let verifyToken = $state('');
	let notice = $state('');
	let signupEnabled = $state(false);
	let sent = $state(false);
	let company = $state('');
	let name = $state('');
	let email = $state('');
	let password = $state('');
	let error = $state('');
	let busy = $state(false);
	let done = $state(false);
	let capsLock = $state(false);
	let server = $state<'checking' | 'online' | 'offline'>('checking');
	let card: HTMLFormElement;
	let siteKey = $state('');
	let encrypted = $state(false);
	let token = $state('');
	let widget = $state<Turnstile>();
	let acceptTerms = $state(false);
	let legalUrl = $state('');
	let providers = $state<AuthState['providers']>([]);
	// On the central sign-in host: the app's challenge, and the token of a first provider sign-in.
	let challenge = $state('');
	let join = $state('');
	// The terms and privacy pages, in the language of the form.
	const legal = (page: string) => `${legalUrl}${locale.current === 'id' ? '/id' : ''}/${page}`;
	// A plan picked on the landing page is bought from Settings.
	const home = () => (localStorage.getItem(PLAN_KEY) ? resolve('/(app)/settings') : resolve('/(app)'));

	const hour = new Date().getHours();
	const greeting = hour < 11 ? 'morning' : hour < 15 ? 'noon' : hour < 18 ? 'afternoon' : 'evening';
	const dark = $derived(prefs.appearance === 'dark' || (prefs.appearance === 'system' && matchMedia('(prefers-color-scheme: dark)').matches));

	async function check() {
		server = 'checking';
		try {
			const state = await request<AuthState>('GET', '/auth/state');
			server = 'online';
			error = '';
			encrypted = (await e2eeInfo()).required;
			const params = new URLSearchParams(location.search);
			// From the landing page: remember the plan to offer once signed in.
			const plan = params.get('plan');
			if (plan === 'plus' || plan === 'max' || plan === 'starter') localStorage.setItem(PLAN_KEY, plan);
			const hash = new URLSearchParams(location.hash.slice(1));
			if (location.hash) history.replaceState(history.state, '', location.pathname + location.search);
			const code = hash.get('code');
			if (code) return await redeem(code);
			join = hash.get('join') ?? '';
			const failed = hash.get('oauth_error');
			const mailed = params.has('verify') || params.has('reset');
			if (state.sso_url && state.app_url) {
				if (new URL(state.sso_url).origin === location.origin) {
					challenge = keptChallenge(params);
					// Without a challenge there is nowhere to go afterwards: start at the app.
					if (!challenge && !join && !failed && !mailed) return location.replace(`${state.app_url}/login${location.search}`);
					if ((state.user || state.mfa_step) && challenge) return await handOver();
				} else if (!state.user && !state.mfa_step && !state.setup_required && !join && !failed && !mailed) {
					const query = new URLSearchParams(location.search);
					query.set('challenge', await ownChallenge());
					return location.replace(`${state.sso_url}/login?${query}`);
				}
			}
			if (state.user) return void (await goto(home()));
			if (state.mfa_step) return void (await goto('/mfa'));
			providers = state.providers;
			setup = state.setup_required;
			signupEnabled = state.signup_enabled;
			resetEnabled = state.reset_enabled;
			if (signupEnabled && params.has('signup')) signup = true;
			legalUrl = state.legal_url ?? '';
			const reset = new URLSearchParams(location.search).get('reset');
			if (reset && resetEnabled) resetToken = reset;
			siteKey = state.turnstile_site_key ?? '';
			const link = new URLSearchParams(location.search).get('verify');
			if (link && signupEnabled) {
				verifyToken = link;
				setup = false;
			}
			if (failed) error = errorText(new ApiError(failed));
		} catch (e) {
			server = 'offline';
			error = errorText(e);
		}
	}
	onMount(check);

	// Back on the app with a one-time code from the sign-in host.
	async function redeem(code: string) {
		await request('POST', '/auth/handoff', { code, verifier: verifier() });
		forgetVerifier();
		await goto(home(), { invalidateAll: true });
	}

	// Signed in on the sign-in host: it keeps no session, the app gets one.
	async function handOver() {
		const { url } = await request<{ url: string }>('POST', '/auth/sso/continue', { challenge });
		location.replace(url);
	}

	async function provider(name: 'google' | 'github') {
		busy = true;
		error = '';
		try {
			const { url } = await request<{ url: string }>('POST', '/auth/oauth/start', { provider: name, challenge: challenge || (await ownChallenge()), lang: locale.current });
			location.assign(url);
		} catch (e) {
			error = errorText(e);
			busy = false;
		}
	}

	const keys = (event: Event) => {
		if (event instanceof KeyboardEvent) capsLock = event.getModifierState?.('CapsLock') ?? false;
	};

	async function submit(event: SubmitEvent) {
		event.preventDefault();
		busy = true;
		error = '';
		try {
			if (join) {
				const { url } = await request<{ url: string }>('POST', '/auth/oauth/join', { token: join, company, accept_terms: acceptTerms });
				done = true;
				return location.assign(url);
			}
			// The link in the confirmation e-mail opens /login?verify=<token>.
			if (verifyToken) {
				await request('POST', '/auth/verify', { token: verifyToken, password });
				done = true;
				return await goto(home(), { invalidateAll: true });
			}
			if (resetToken) {
				await request('POST', '/auth/reset', { token: resetToken, password });
				resetToken = '';
				password = '';
				history.replaceState(null, '', location.pathname);
				notice = t('login.resetDone');
				return;
			}
			const credentials = forgot ? { email } : signup ? { company, name, email, password, accept_terms: acceptTerms } : setup ? { name, email, password } : { email, password };
			await request('POST', forgot ? '/auth/forgot' : signup ? '/auth/signup' : setup ? '/auth/setup' : '/auth/login', { ...credentials, lang: signup || forgot || setup ? locale.current : chosenLocale(), turnstile_token: token || undefined });
			if (signup || forgot) {
				sent = true;
				return;
			}
			done = true;
			if (challenge) return await handOver();
			await new Promise((r) => setTimeout(r, 500)); // let the success state be seen
			await goto(home(), { invalidateAll: true });
		} catch (e) {
			error = errorText(e);
			// A dead link: back to the usual form.
			if (e instanceof ApiError && e.code === 'signup_token') {
				verifyToken = '';
				history.replaceState(null, '', location.pathname);
			}
			widget?.reset();
			shake(card);
		} finally {
			busy = false;
		}
	}

</script>

<svelte:head><title>{t(verifyToken ? 'login.verifyTitle' : resetToken ? 'login.resetTitle' : forgot ? 'login.forgotTitle' : signup ? 'login.signup' : setup ? 'login.setup' : 'login.title')} · KeepProven</title></svelte:head>

<div class="grid min-h-dvh lg:grid-cols-[1.1fr_1fr]">
	<!-- Form first in the DOM: it is what people came for, and what a phone shows first. -->
	<main class="flex flex-col p-4 lg:order-2">
		<div class="flex flex-wrap items-center justify-end gap-2">
			<span class="mr-auto inline-flex items-center gap-2 text-xs text-dim" role="status">
				<span class="size-2 rounded-full {server === 'online' ? 'bg-green-500' : server === 'offline' ? 'bg-red-500' : 'bg-amber-500 motion-safe:animate-pulse'}" aria-hidden="true"></span>
				{t(`login.server.${server}`)}
			</span>
			{#if encrypted}
				<span class="inline-flex items-center gap-1 rounded-full border border-line px-2 py-0.5 text-xs text-ok" title={t('login.encryptedHint')}>
					<Icon name="shield" size={13} /><span class="max-sm:sr-only">{t('login.encrypted')}</span>
				</span>
			{/if}
			{#if server === 'offline'}<button type="button" class="btn min-h-9 text-xs" onclick={check}>{t('action.retry')}</button>{/if}
			<button type="button" class="btn min-h-9 px-2.5" aria-label={t(dark ? 'theme.light' : 'theme.dark')} title={t(dark ? 'theme.light' : 'theme.dark')} onclick={() => setAppearance(dark ? 'light' : 'dark')}>
				<Icon name={dark ? 'sun' : 'moon'} />
			</button>
			<button type="button" class="btn min-h-9" onclick={() => setLocale(locale.current === 'id' ? 'en' : 'id')}>
				<Icon name="globe" />{locale.current === 'id' ? 'English' : 'Indonesia'}
			</button>
		</div>

		<div class="grid flex-1 place-items-center py-6">
			<!-- svelte-ignore a11y_no_noninteractive_element_interactions (only reads Caps Lock state from keys typed in the fields) -->
			<form bind:this={card} class="card w-full max-w-md p-6 shadow-xl sm:p-8" onsubmit={submit} onkeydown={keys} onkeyup={keys} {@attach enter}>
				<Logo size={48} class="mb-4" />
				<p class="text-sm font-medium text-brand" data-enter>{t(`login.greeting.${greeting}`)}</p>
				<h1 class="text-2xl font-bold tracking-tight">{t(join ? 'login.joinTitle' : verifyToken ? 'login.verifyTitle' : resetToken ? 'login.resetTitle' : forgot ? 'login.forgotTitle' : signup ? 'login.signup' : setup ? 'login.setup' : 'login.welcome')}</h1>
				<p class="mt-1 mb-5 text-sm text-dim" data-enter>{t(join ? 'login.joinHint' : verifyToken ? 'login.verifyHint' : resetToken ? 'login.resetHint' : forgot ? 'login.forgotHint' : signup ? 'login.signupHint' : setup ? 'login.setupHint' : 'login.hint')}</p>
				{#if sent}
					<div class="mb-3 rounded-lg border border-line p-4 text-sm" role="status">
						<p class="flex items-center gap-2 text-base font-semibold"><Icon name="send" class="text-ok" />{t('login.sentTitle')}</p>
						<p class="mt-1 text-dim">{t(signup ? 'login.signupSent' : 'login.forgotSent')}</p>
						<p class="mt-2 font-medium break-all">{t('login.sentTo', { email })}</p>
						{#if signup}
							<ol class="mt-3 list-decimal space-y-1 pl-5">
								<li>{t('login.sentStep1')}</li>
								<li>{t('login.sentStep2')}</li>
								<li>{t('login.sentStep3')}</li>
							</ol>
						{/if}
						<button type="button" class="mt-3 text-brand underline underline-offset-2" onclick={() => (sent = false)}>{t('login.sentAgain')}</button>
					</div>
				{:else}
					{#if notice}<p class="mb-3 flex items-center gap-2 rounded-lg border border-line p-3 text-sm text-ok" role="status"><Icon name="check" size={16} />{notice}</p>{/if}

				<div data-enter>
					{#if signup || join}
						<label class="mb-3 block text-sm font-medium">{t('login.company')}<input class="input mt-1 min-h-11" name="organization" autocomplete="organization" maxlength="100" required bind:value={company} /></label>
					{/if}
					{#if setup || signup}
						<label class="mb-3 block text-sm font-medium">{t('col.name')}<input class="input mt-1 min-h-11" name="name" autocomplete="name" maxlength="100" required bind:value={name} /></label>
					{/if}
					{#if !resetToken && !verifyToken && !join}<label class="mb-3 block text-sm font-medium">Email<input class="input mt-1 min-h-11" type="email" name="email" autocomplete="username" required bind:value={email} /></label>{/if}
					{#if join}
						<!-- The provider already proved who this is. -->
					{:else if setup || signup || resetToken}
						<NewPassword label="Password" bind:value={password} />
					{:else if !forgot}
						<label for="password" class="mb-1 block text-sm font-medium">Password</label>
						<PasswordInput id="password" name="password" autocomplete="current-password" required bind:value={password} />
					{/if}
					<p class="mt-1 flex min-h-5 items-center gap-1.5 text-xs text-warn" role="status">
						{#if capsLock}<Icon name="alert" size={14} />{t('login.capsLock')}{/if}
					</p>
				</div>

				{#if signup || join}
					<label class="mb-3 flex items-start gap-2 text-sm">
						<input type="checkbox" class="mt-1 size-4 accent-brand" required bind:checked={acceptTerms} />
						<span>
							{t('login.agree')}
							{#if legalUrl}
								<a class="text-brand underline underline-offset-2" href={legal('terms')} target="_blank" rel="noopener">{t('login.terms')}</a>
								{t('login.and')}
								<a class="text-brand underline underline-offset-2" href={legal('privacy')} target="_blank" rel="noopener">{t('login.privacy')}</a>.
							{:else}
								{t('login.terms')} {t('login.and')} {t('login.privacy')}.
							{/if}
						</span>
					</label>
				{/if}
				{#if siteKey && !resetToken && !verifyToken && !join}<Turnstile bind:this={widget} {siteKey} action={forgot ? 'forgot' : signup ? 'signup' : setup ? 'setup' : 'login'} bind:token />{/if}

				<p class="mb-3 flex items-center gap-2 rounded-lg border border-bad p-3 text-sm text-bad empty:hidden" role="alert">{error}</p>

				<div data-enter>
					<button type="submit" class="btn btn-primary min-h-11 w-full text-base" disabled={busy || server === 'offline' || (!!siteKey && !resetToken && !verifyToken && !join && !token)}>
						{#if done}
							<Icon name="check" />{t('login.success')}
						{:else if busy}
							<Icon name="spin" class="motion-safe:animate-spin" />{t('login.checking')}
						{:else}
							{t(verifyToken ? 'login.verifySave' : resetToken ? 'login.resetSave' : forgot ? 'login.forgotSend' : join ? 'login.joinCreate' : signup ? 'login.signupCreate' : setup ? 'login.create' : 'login.title')}<Icon name="chevron" size={16} />
						{/if}
					</button>
					{#if !setup && !signup && !resetToken && !verifyToken && !join}
						{#if resetEnabled}
							<p class="mt-4 text-center text-sm"><button type="button" class="text-brand underline underline-offset-2" onclick={() => { forgot = !forgot; sent = false; notice = ''; error = ''; }}>{t(forgot ? 'login.backToSignIn' : 'login.forgotLink')}</button></p>
						{:else}
							<p class="mt-4 text-center text-xs text-dim">{t('login.forgot')}</p>
						{/if}
					{/if}
				</div>
				{/if}
				{#if providers.length && !setup && !forgot && !resetToken && !verifyToken && !join && !sent}
					<p class="my-4 flex items-center gap-3 text-xs text-dim before:h-px before:flex-1 before:bg-line after:h-px after:flex-1 after:bg-line">{t('login.or')}</p>
					<div class="grid gap-2">
						{#each providers as name (name)}
							<button type="button" class="btn min-h-11 w-full justify-center gap-2" disabled={busy} onclick={() => provider(name)}>
								<BrandIcon name={name === 'google' ? 'Google' : 'GitHub'} size={18} />{t('login.with', { provider: name === 'google' ? 'Google' : 'GitHub' })}
							</button>
						{/each}
					</div>
				{/if}
				{#if signupEnabled && !setup && !forgot && !resetToken && !verifyToken && !join}
					<p class="mt-4 text-center text-sm">
						<button type="button" class="text-brand underline underline-offset-2" onclick={() => { signup = !signup; forgot = false; sent = false; notice = ''; error = ''; }}>{t(signup ? 'login.haveAccount' : 'login.noAccount')}</button>
					</p>
				{/if}
			</form>
		</div>
	</main>

	<aside class="showcase grid place-items-center border-line p-6 max-lg:border-t lg:order-1 lg:border-r lg:p-12">
		<LoginShowcase />
	</aside>
</div>
