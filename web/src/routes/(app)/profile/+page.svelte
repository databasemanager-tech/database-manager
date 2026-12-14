<script lang="ts">
	import { onMount, type Component } from 'svelte';
	import ApiTokens from '#lib/components/ApiTokens.svelte';
	import SplitTitle from '#lib/components/SplitTitle.svelte';
	import Workspaces from '#lib/components/Workspaces.svelte';
	import { request } from '#lib/api/http.ts';
	import Devices from '#lib/components/Devices.svelte';
	import Preferences from '#lib/components/Preferences.svelte';
	import ProfileForm from '#lib/components/ProfileForm.svelte';
	import NewPassword from '#lib/components/NewPassword.svelte';
	import PasswordInput from '#lib/components/PasswordInput.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import { toast } from '#lib/components/toast.svelte.ts';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { session } from '#lib/session.svelte.ts';

	let current = $state('');
	let next = $state('');
	let error = $state('');
	// Hosted service only; the self-hosted copy has no such file, and the glob matches nothing.
	const twoStepParts = import.meta.glob<Component>('../../../lib/cloud/Mfa.svelte', { import: 'default' });
	let TwoStep = $state<Component>();
	onMount(() => {
		if (session.twoStep) twoStepParts['../../../lib/cloud/Mfa.svelte']?.().then((c) => (TwoStep = c));
	});

	async function save(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
		event.preventDefault();
		const form = event.currentTarget;
		try {
			await request('POST', '/auth/password', { current, new: next });
			// reset() also clears the browser's red "already touched" state, not just the values.
			form.reset();
			current = next = error = '';
			toast(t('toast.password'));
		} catch (e) {
			error = errorText(e);
		}
	}
</script>

<PageHeader title={t('menu.profile')} />

<ProfileForm />

<Preferences />

{#if TwoStep}<TwoStep />{/if}

<form class="card" onsubmit={save}>
	<SplitTitle text={t('profile.password')} class="mb-3 font-semibold" />
	<label for="current-password" class="mb-1 block text-sm font-medium">{t('profile.current')}</label>
	<PasswordInput id="current-password" class="mb-3" autocomplete="current-password" required bind:value={current} />
	<NewPassword label={t('profile.new')} bind:value={next} />
	<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
	<button type="submit" class="btn btn-primary">{t('action.save')}</button>
</form>

<Devices />

<Workspaces />

<ApiTokens />
