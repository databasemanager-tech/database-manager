<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { asset, resolve } from '$app/paths';
	import { e2eeInfo, PLAN_KEY, request, type AuthState } from '#lib/api/http.ts';
	import Icon from '#lib/components/Icon.svelte';
	import LoginShowcase from '#lib/components/LoginShowcase.svelte';
	import NewPassword from '#lib/components/NewPassword.svelte';
	import PasswordInput from '#lib/components/PasswordInput.svelte';
	import Turnstile from '#lib/components/Turnstile.svelte';
	import { errorText } from '#lib/errors.ts';
	import { chosenLocale, locale, setLocale, t } from '#lib/i18n/index.svelte.ts';
	import { enter, shake } from '#lib/motion.ts';
	import { prefs, setAppearance } from '#lib/prefs.svelte.ts';

	let setup = $state(false);
	let signup = $state(false);
	let forgot = $state(false);
	let resetEnabled = $state(false);
	let resetToken = $state('');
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
			if (state.user) return void (await goto(home()));
			setup = state.setup_required;
			signupEnabled = state.signup_enabled;
			resetEnabled = state.reset_enabled;
			if (signupEnabled && params.has('signup')) signup = true;
			legalUrl = state.legal_url ?? '';
			const reset = new URLSearchParams(location.search).get('reset');
			if (reset && resetEnabled) resetToken = reset;
			siteKey = state.turnstile_site_key ?? '';
			const link = new URLSearchParams(location.search).get('verify');
			if (link && signupEnabled) await confirm(link);
		} catch (e) {
			server = 'offline';
			error = errorText(e);
		}
	}
	onMount(check);

	// The link in the confirmation e-mail opens /login?verify=<token>.
	async function confirm(token: string) {
		busy = true;
		try {
			await request('POST', '/auth/verify', { token });
			done = true;
			await goto(home(), { invalidateAll: true });
		} catch (e) {
			error = errorText(e);
			history.replaceState(null, '', location.pathname);
		} finally {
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
			await new Promise((r) => setTimeout(r, 500)); // let the success state be seen
			await goto(home(), { invalidateAll: true });
		} catch (e) {
			error = errorText(e);
			widget?.reset();
			shake(card);
		} finally {
			busy = false;
		}
	}

	const logo = asset('favicon.svg');
</script>

<svelte:head><title>{t(resetToken ? 'login.resetTitle' : forgot ? 'login.forgotTitle' : signup ? 'login.signup' : setup ? 'login.setup' : 'login.title')} · DB Manager</title></svelte:head>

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
				<img src={logo} alt="" width="48" height="48" class="mb-4" data-enter />
				<p class="text-sm font-medium text-brand" data-enter>{t(`login.greeting.${greeting}`)}</p>
				<h1 class="text-2xl font-bold tracking-tight">{t(resetToken ? 'login.resetTitle' : forgot ? 'login.forgotTitle' : signup ? 'login.signup' : setup ? 'login.setup' : 'login.welcome')}</h1>
				<p class="mt-1 mb-5 text-sm text-dim" data-enter>{t(resetToken ? 'login.resetHint' : forgot ? 'login.forgotHint' : signup ? 'login.signupHint' : setup ? 'login.setupHint' : 'login.hint')}</p>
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
					{#if signup}
						<label class="mb-3 block text-sm font-medium">{t('login.company')}<input class="input mt-1 min-h-11" name="organization" autocomplete="organization" maxlength="100" required bind:value={company} /></label>
					{/if}
					{#if setup || signup}
						<label class="mb-3 block text-sm font-medium">{t('col.name')}<input class="input mt-1 min-h-11" name="name" autocomplete="name" maxlength="100" required bind:value={name} /></label>
					{/if}
					{#if !resetToken}<label class="mb-3 block text-sm font-medium">Email<input class="input mt-1 min-h-11" type="email" name="email" autocomplete="username" required bind:value={email} /></label>{/if}
					{#if setup || signup || resetToken}
						<NewPassword label="Password" bind:value={password} />
					{:else if !forgot}
						<label for="password" class="mb-1 block text-sm font-medium">Password</label>
						<PasswordInput id="password" name="password" autocomplete="current-password" required bind:value={password} />
					{/if}
					<p class="mt-1 flex min-h-5 items-center gap-1.5 text-xs text-warn" role="status">
						{#if capsLock}<Icon name="alert" size={14} />{t('login.capsLock')}{/if}
					</p>
				</div>

				{#if signup}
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
				{#if siteKey && !resetToken}<Turnstile bind:this={widget} {siteKey} action={forgot ? 'forgot' : signup ? 'signup' : setup ? 'setup' : 'login'} bind:token />{/if}

				<p class="mb-3 flex items-center gap-2 rounded-lg border border-bad p-3 text-sm text-bad empty:hidden" role="alert">{error}</p>

				<div data-enter>
					<button type="submit" class="btn btn-primary min-h-11 w-full text-base" disabled={busy || server === 'offline' || (!!siteKey && !resetToken && !token)}>
						{#if done}
							<Icon name="check" />{t('login.success')}
						{:else if busy}
							<Icon name="spin" class="motion-safe:animate-spin" />{t('login.checking')}
						{:else}
							{t(resetToken ? 'login.resetSave' : forgot ? 'login.forgotSend' : signup ? 'login.signupCreate' : setup ? 'login.create' : 'login.title')}<Icon name="chevron" size={16} />
						{/if}
					</button>
					{#if !setup && !signup && !resetToken}
						{#if resetEnabled}
							<p class="mt-4 text-center text-sm"><button type="button" class="text-brand underline underline-offset-2" onclick={() => { forgot = !forgot; sent = false; notice = ''; error = ''; }}>{t(forgot ? 'login.backToSignIn' : 'login.forgotLink')}</button></p>
						{:else}
							<p class="mt-4 text-center text-xs text-dim">{t('login.forgot')}</p>
						{/if}
					{/if}
				</div>
				{/if}
				{#if signupEnabled && !setup && !forgot && !resetToken}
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
