<script lang="ts">
	import { onMount } from 'svelte';
	import { e2eeInfo, request, type ApiToken } from '#lib/api/http.ts';
	import { live } from '#lib/events.ts';
	import { errorText } from '#lib/errors.ts';
	import { dateTime } from '#lib/format.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import ConfirmDialog from './ConfirmDialog.svelte';
	import DataTable from './DataTable.svelte';
	import FormField from './FormField.svelte';
	import IconButton from './IconButton.svelte';
	import Select from './Select.svelte';
	import SplitTitle from './SplitTitle.svelte';
	import { toast } from './toast.svelte.ts';

	let allowed = $state<boolean>();
	let tokens = $state<ApiToken[]>([]);
	let loadError = $state('');
	let error = $state('');
	let name = $state('');
	let days = $state('90');
	/** The new token with what the CLI needs beside it; shown until the page is left. */
	let setup = $state('');
	let removing = $state<ApiToken>();
	let confirm: ConfirmDialog;

	async function load() {
		try {
			allowed = (await request<{ limits: { api: boolean } }>('GET', '/plan')).limits.api;
			tokens = await request<ApiToken[]>('GET', '/api-tokens');
			loadError = '';
		} catch (e) {
			loadError = errorText(e);
		}
	}
	onMount(() => {
		load();
		return live(['api_tokens'], load);
	});

	async function create(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
		event.preventDefault();
		const form = event.currentTarget;
		try {
			const { token } = await request<{ token: string }>('POST', '/api-tokens', { name, days: Number(days) });
			const { fingerprint } = await e2eeInfo();
			setup = `export DBM_SERVER_URL=${location.origin}\nexport DBM_SERVER_FINGERPRINT=${fingerprint}\nexport DBM_API_TOKEN=${token}`;
			// reset() also clears the browser's red "already touched" state, not just the value.
			form.reset();
			name = error = '';
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}

	async function copy() {
		try {
			await navigator.clipboard.writeText(setup);
			toast(t('toast.copied'));
		} catch {
			error = t('toast.copyFailed');
		}
	}

	async function remove() {
		try {
			await request('DELETE', `/api-tokens/${removing!.id}`);
			toast(t('toast.deleted', { name: removing!.name }));
			error = '';
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}
</script>

<section class="card mt-3" aria-labelledby="api-tokens">
	<h2 id="api-tokens"><SplitTitle text={t('tokens.title')} class="mb-1 font-semibold" /></h2>
	<p class="mb-3 text-sm text-dim">{t('tokens.desc')}</p>
	<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error || loadError}</p>
	{#if allowed === false}
		<p class="text-sm">{t('error.plan_api')}</p>
	{:else if allowed}
		<form class="grid gap-x-3 sm:grid-cols-[1fr_12rem_auto] sm:items-end" onsubmit={create}>
			<FormField label={t('col.name')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="off" required bind:value={name} />{/snippet}</FormField>
			<FormField label={t('tokens.expires')}>{#snippet children(a)}<Select {...a} bind:value={days} options={['30', '90', '365'].map((d) => ({ value: d, label: t('tokens.days', { n: d }) }))} />{/snippet}</FormField>
			<button type="submit" class="btn btn-primary mb-3">{t('tokens.create')}</button>
		</form>
		{#if setup}
			<div class="mb-3">
				<p class="mb-2 text-sm">{t('tokens.once')}</p>
				<pre class="overflow-x-auto rounded-lg bg-muted p-3 text-xs">{setup}</pre>
				<button type="button" class="btn mt-2" onclick={copy}>{t('action.copy')}</button>
			</div>
		{/if}
	{/if}
</section>

{#if tokens.length}
	<div class="mt-3">
		<DataTable label={t('tokens.title')} columns={[t('col.name'), t('tokens.owner'), t('tokens.expires'), t('tokens.used'), t('col.actions')]} rows={tokens}>
			{#snippet cell(token, i)}
				{#if i === 0}<strong>{token.name}</strong>
				{:else if i === 1}{token.owner}
				{:else if i === 2}{dateTime(token.expires_at)}
				{:else if i === 3}{token.last_used_at ? dateTime(token.last_used_at) : '-'}
				{:else}<IconButton icon="trash" label={t('action.delete')} onclick={() => { removing = token; confirm.open(); }} danger />{/if}
			{/snippet}
		</DataTable>
	</div>
{/if}

<ConfirmDialog bind:this={confirm} title={t('action.delete')} message={t('tokens.deleteWarning', { name: removing?.name ?? '' })} confirmLabel={t('action.delete')} onconfirm={remove} />
