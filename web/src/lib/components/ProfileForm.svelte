<script lang="ts">
	import { onMount } from 'svelte';
	import { invalidateAll } from '$app/navigation';
	import { request, type Profile } from '#lib/api/http.ts';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { session } from '#lib/session.svelte.ts';
	import AvatarPicker from './AvatarPicker.svelte';
	import FormField from './FormField.svelte';
	import SplitTitle from './SplitTitle.svelte';
	import { toast } from './toast.svelte.ts';

	const blank = () => ({ name: '', job_title: '', phone: '', avatar: null as string | null });
	let saved = $state(blank());
	let form = $state(blank());
	let ready = $state(false);
	let busy = $state(false);
	let error = $state('');
	const changed = $derived(JSON.stringify(form) !== JSON.stringify(saved));

	async function load() {
		try {
			const profile = await request<Profile>('GET', '/auth/profile');
			saved = { name: session.user?.name ?? '', ...profile };
			form = { ...saved };
			ready = true;
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	async function save(event: SubmitEvent) {
		event.preventDefault();
		busy = true;
		try {
			const { avatar, ...fields } = form;
			await request('PUT', '/auth/profile', { ...fields, avatar: avatar !== saved.avatar ? avatar : undefined, remove_avatar: !avatar && !!saved.avatar });
			// The sidebar and menu show the new name and picture.
			await invalidateAll();
			await load();
			toast(t('profile.saved'));
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
</script>

<form class="card mb-3" aria-labelledby="profile-details" onsubmit={save}>
	<div id="profile-details"><SplitTitle text={t('profile.details')} class="mb-3 font-semibold" /></div>
	<fieldset disabled={!ready || busy}>
		<legend class="sr-only">{t('profile.details')}</legend>
		<div class="mb-4"><AvatarPicker name={form.name} value={form.avatar} onchange={(next) => (form.avatar = next)} /></div>
		<div class="grid gap-x-4 md:grid-cols-2">
			<FormField label={t('col.name')}>{#snippet children(a)}<input {...a} class="input" maxlength="100" autocomplete="name" required bind:value={form.name} />{/snippet}</FormField>
			<FormField label="Email" help={t('profile.emailHint')}>{#snippet children(a)}<input {...a} class="input" type="email" readonly value={session.user?.email ?? ''} />{/snippet}</FormField>
			<FormField label={t('profile.jobTitle')}>{#snippet children(a)}<input {...a} class="input" maxlength="80" autocomplete="organization-title" bind:value={form.job_title} />{/snippet}</FormField>
			<FormField label={t('profile.phone')} help={t('profile.phoneHint')}>{#snippet children(a)}<input {...a} class="input" type="tel" maxlength="32" autocomplete="tel" pattern={'[0-9+\\-\\(\\). ]*'} bind:value={form.phone} />{/snippet}</FormField>
		</div>
	</fieldset>
	<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
	<div class="flex flex-wrap items-center gap-3">
		<button type="submit" class="btn btn-primary" disabled={!ready || busy}>{t('action.save')}</button>
		{#if changed}<span class="text-sm text-warn" role="status">{t('profile.unsaved')}</span>{/if}
	</div>
</form>
