<script lang="ts">
	import { onMount } from 'svelte';
	import { request, type Recovery } from '#lib/api/http.ts';
	import DataTable from '#lib/components/DataTable.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import Select from '#lib/components/Select.svelte';
	import { errorText } from '#lib/errors.ts';
	import { dateTime, span } from '#lib/format.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { live } from '#lib/events.ts';

	let days = $state('30');
	let rows = $state<Recovery[]>([]);
	let error = $state('');

	async function load(window: string) {
		try {
			const list = await request<Recovery[]>('GET', `/reports/recovery?days=${window}`);
			if (window === days) rows = list;
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	$effect(() => void load(days));
	onMount(() => live(['snapshots', 'jobs', 'backup_configs'], () => load(days), { every: 60_000 }));

	const worstRpo = $derived(Math.max(0, ...rows.map((r) => r.rpo_secs ?? 0)));
	const worstRto = $derived(Math.max(0, ...rows.map((r) => r.max_restore_secs ?? 0)));
	const untested = $derived(rows.filter((r) => r.restores === 0).length);
</script>

<PageHeader title={t('nav.reports')} description={t('reports.desc')} />
<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>

<search class="mb-3">
	<Select class="w-56" aria-label={t('reports.window')} bind:value={days} options={[7, 30, 90, 365].map((n) => ({ value: String(n), label: t('reports.days', { n }) }))} />
</search>

<dl class="mb-4 grid gap-3 sm:grid-cols-3">
	<div class="card p-4">
		<dt class="text-sm text-dim">{t('reports.worstRpo')}</dt>
		<dd class="text-2xl font-semibold">{rows.some((r) => r.rpo_secs !== null) ? span(worstRpo) : '-'}</dd>
		<dd class="text-xs text-dim">{t('reports.rpoHelp')}</dd>
	</div>
	<div class="card p-4">
		<dt class="text-sm text-dim">{t('reports.worstRto')}</dt>
		<dd class="text-2xl font-semibold">{rows.some((r) => r.restores > 0) ? span(worstRto) : '-'}</dd>
		<dd class="text-xs text-dim">{t('reports.rtoHelp')}</dd>
	</div>
	<div class="card p-4">
		<dt class="text-sm text-dim">{t('reports.untested')}</dt>
		<dd class="text-2xl font-semibold">{untested}</dd>
		<dd class="text-xs text-dim">{t('reports.entries', { n: rows.length })}</dd>
	</div>
</dl>

<DataTable label={t('nav.reports')} columns={[t('col.source'), t('reports.rpo'), t('reports.rto')]} {rows}>
	{#snippet cell(r, i)}
		{#if i === 0}<strong>{r.name}</strong>
			<span class="block text-xs text-dim">{r.server} / {r.database_name}</span>
		{:else if i === 1}
			{#if r.rpo_secs === null}<span class="text-dim">{t('reports.noBackup')}</span>
			{:else}<span class="font-medium">{span(r.rpo_secs)}</span>
				<span class="block text-xs text-dim">{t('reports.count', { n: r.backups })} · {t('reports.sinceLast', { age: span(r.age_secs ?? 0) })}</span>
				{#if r.last_backup_at}<span class="block text-xs text-dim">{dateTime(r.last_backup_at)}</span>{/if}
			{/if}
		{:else if r.restores === 0}<span class="text-dim">{t('reports.noRestore')}</span>
		{:else}<span class="font-medium">{span(r.last_restore_secs ?? 0)} / {span(r.avg_restore_secs ?? 0)} / {span(r.max_restore_secs ?? 0)}</span>
			<span class="block text-xs text-dim">{t('reports.restoreCount', { n: r.restores })}</span>
		{/if}
	{/snippet}
</DataTable>
