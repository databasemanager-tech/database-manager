<script lang="ts">
	import { request, type Branding } from '#lib/api/http.ts';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import FormField from './FormField.svelte';
	import SplitTitle from './SplitTitle.svelte';
	import { toast } from './toast.svelte.ts';

	const MAX = 200 * 1024;
	let { brand, onchange }: { brand: Branding | null; onchange: () => Promise<void> } = $props();
	let name = $state('');
	let logo = $state<string>();
	let removeLogo = $state(false);
	let error = $state('');
	$effect(() => void (name = brand?.name ?? ''));

	function pick(event: Event & { currentTarget: HTMLInputElement }) {
		const file = event.currentTarget.files?.[0];
		logo = undefined;
		error = '';
		if (!file) return;
		if (file.size > MAX || !['image/png', 'image/jpeg'].includes(file.type)) {
			error = t('error.logo');
			event.currentTarget.value = '';
			return;
		}
		const reader = new FileReader();
		reader.onload = () => (logo = reader.result as string);
		reader.readAsDataURL(file);
	}

	async function save(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
		event.preventDefault();
		const form = event.currentTarget;
		try {
			await request('PUT', '/branding', { name, logo, remove_logo: removeLogo });
			form.reset();
			logo = undefined;
			removeLogo = false;
			error = '';
			toast(t('toast.updated', { name }));
			await onchange();
		} catch (e) {
			error = errorText(e);
		}
	}

	async function remove() {
		try {
			await request('DELETE', '/branding');
			error = '';
			await onchange();
		} catch (e) {
			error = errorText(e);
		}
	}
</script>

<section class="card mt-3" aria-labelledby="branding">
	<h2 id="branding"><SplitTitle text={t('branding.title')} class="mb-1 font-semibold" /></h2>
	<p class="mb-3 text-sm text-dim">{t('branding.desc')}</p>
	<form onsubmit={save}>
		<FormField label={t('branding.name')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="organization" required bind:value={name} />{/snippet}</FormField>
		<FormField label={t('branding.logo')} help={t('branding.logoHelp')}>{#snippet children(a)}<input {...a} class="input" type="file" accept="image/png,image/jpeg" onchange={pick} />{/snippet}</FormField>
		{#if brand?.logo}
			<div class="mb-3 flex flex-wrap items-center gap-3">
				<img src={brand.logo} alt={t('branding.current')} class="h-10 max-w-48 object-contain" />
				<label class="flex items-center gap-2 text-sm"><input type="checkbox" bind:checked={removeLogo} />{t('branding.removeLogo')}</label>
			</div>
		{/if}
		<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
		<div class="flex flex-wrap gap-2">
			<button type="submit" class="btn btn-primary">{t('action.save')}</button>
			{#if brand}<button type="button" class="btn" onclick={remove}>{t('branding.remove')}</button>{/if}
		</div>
	</form>
</section>
