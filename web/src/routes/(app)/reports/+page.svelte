<script lang="ts">
	import { onMount, tick } from 'svelte';
	import { request, type Branding, type Recovery } from '#lib/api/http.ts';
	import FormField from '#lib/components/FormField.svelte';
	import IconButton from '#lib/components/IconButton.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import { toCsv } from '#lib/csv.ts';
	import { canOperate, isAdmin } from '#lib/session.svelte.ts';
	import { toast } from '#lib/components/toast.svelte.ts';
	import DataTable from '#lib/components/DataTable.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import ReportBranding from '#lib/components/ReportBranding.svelte';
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

	// The company shown on exported reports, on plans that include it.
	let brand = $state<Branding | null>(null);
	let brandable = $state(false);
	async function loadBrand() {
		try {
			brandable = (await request<{ limits: { workspaces: boolean } }>('GET', '/plan')).limits.workspaces;
			brand = await request<Branding | null>('GET', '/branding');
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(() => void loadBrand());
	onMount(() => live(['tenant_branding'], loadBrand));
	onMount(() => live(['snapshots', 'jobs', 'backup_configs'], () => load(days), { every: 60_000 }));

	const worstRpo = $derived(Math.max(0, ...rows.map((r) => r.rpo_secs ?? 0)));
	const worstRto = $derived(Math.max(0, ...rows.map((r) => r.max_restore_secs ?? 0)));
	const untested = $derived(rows.filter((r) => r.restores === 0).length);

	const over = (secs: number | null, mins: number | null) => mins !== null && secs !== null && secs > mins * 60;
	const missed = $derived(rows.filter((r) => over(r.rpo_secs, r.rpo_target_mins) || over(r.max_restore_secs, r.rto_target_mins)).length);

	let editing = $state<Recovery>();
	let rpo = $state<number | null>(null);
	let rto = $state<number | null>(null);
	let formError = $state('');
	let modal: Modal;
	function edit(r: Recovery) {
		editing = r;
		rpo = r.rpo_target_mins;
		rto = r.rto_target_mins;
		formError = '';
		modal.open();
	}
	async function save(rpoMins: number | null, rtoMins: number | null) {
		try {
			await request('PUT', `/reports/recovery/${editing?.id}/targets`, { rpo_mins: rpoMins, rto_mins: rtoMins });
			modal.close();
			toast(t('reports.targetsSaved'));
			await load(days);
		} catch (e) {
			formError = errorText(e);
		}
	}

	// Asked again with `export`, so the server records who saved the report.
	const forFile = () => request<Recovery[]>('GET', `/reports/recovery?days=${days}&export=true`);
	async function exportCsv() {
		try {
			const list = await forFile();
			const head = [t('col.name'), t('col.source'), 'RPO (s)', t('reports.rpoTarget'), t('reports.countHead'), 'RTO last (s)', 'RTO avg (s)', 'RTO max (s)', t('reports.rtoTarget'), t('reports.restoresHead')];
			const body = list.map((r) => [r.name, `${r.server} / ${r.database_name}`, r.rpo_secs ?? '', r.rpo_target_mins ?? '', r.backups, r.last_restore_secs ?? '', r.avg_restore_secs ?? '', r.max_restore_secs ?? '', r.rto_target_mins ?? '', r.restores]);
			const link = document.createElement('a');
			link.href = URL.createObjectURL(new Blob([toCsv([...(brand ? [[brand.name]] : []), head, ...body])], { type: 'text/csv;charset=utf-8' }));
			link.download = `${brand ? 'recovery' : 'dbm-recovery'}-${new Date().toISOString().slice(0, 10)}.csv`;
			link.click();
			URL.revokeObjectURL(link.href);
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	// The browser's print dialog saves as PDF.
	async function exportPdf() {
		try {
			rows = await forFile();
			error = '';
			await tick();
			// The title becomes the file name the print dialog suggests.
			const title = document.title;
			if (brand) document.title = `${brand.name} - ${t('nav.reports')}`;
			window.print();
			document.title = title;
		} catch (e) {
			error = errorText(e);
		}
	}
</script>

<PageHeader title={t('nav.reports')} description={t('reports.desc')} />
<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>

<search class="mb-3 flex flex-wrap items-center gap-2">
	<Select class="w-56" aria-label={t('reports.window')} bind:value={days} options={[7, 30, 90, 365].map((n) => ({ value: String(n), label: t('reports.days', { n }) }))} />
	<button type="button" class="btn" onclick={exportCsv}>{t('reports.csv')}</button>
	<button type="button" class="btn" onclick={exportPdf}>{t('reports.pdf')}</button>
</search>

<div class="printable">
{#if brand}
	<div class="mb-3 hidden items-center gap-3 print:flex">
		{#if brand.logo}<img src={brand.logo} alt="" class="h-12 max-w-48 object-contain" />{/if}
		<p class="text-xl font-semibold">{brand.name}</p>
	</div>
{/if}
<h1 class="mb-3 hidden text-lg font-semibold print:block">{t('nav.reports')} · {t('reports.days', { n: days })} · {dateTime(new Date().toISOString())}</h1>

<dl class="mb-4 grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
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
	<div class="card p-4">
		<dt class="text-sm text-dim">{t('reports.missed')}</dt>
		<dd class="text-2xl font-semibold {missed ? 'text-bad' : ''}">{missed}</dd>
		<dd class="text-xs text-dim">{t('reports.withTarget', { n: rows.filter((r) => r.rpo_target_mins ?? r.rto_target_mins).length })}</dd>
	</div>
</dl>

<DataTable label={t('nav.reports')} columns={[t('col.source'), t('reports.rpo'), t('reports.rto'), ...(canOperate() ? [t('col.actions')] : [])]} {rows}>
	{#snippet cell(r, i)}
		{#if i === 0}<strong>{r.name}</strong>
			<span class="block text-xs text-dim">{r.server} / {r.database_name}</span>
		{:else if i === 1}
			{#if r.rpo_secs === null}<span class="text-dim">{t('reports.noBackup')}</span>
			{:else}<span class="font-medium">{span(r.rpo_secs)}</span>
				<span class="block text-xs text-dim">{t('reports.count', { n: r.backups })} · {t('reports.sinceLast', { age: span(r.age_secs ?? 0) })}</span>
				{#if r.last_backup_at}<span class="block text-xs text-dim">{dateTime(r.last_backup_at)}</span>{/if}
			{/if}
			{@render target(r.rpo_secs, r.rpo_target_mins)}
		{:else if i === 3}
			<IconButton icon="edit" label={t('reports.setTargets', { name: r.name })} onclick={() => edit(r)} />
		{:else}
			{#if r.restores === 0}<span class="text-dim">{t('reports.noRestore')}</span>
			{:else}<span class="font-medium">{span(r.last_restore_secs ?? 0)} / {span(r.avg_restore_secs ?? 0)} / {span(r.max_restore_secs ?? 0)}</span>
			<span class="block text-xs text-dim">{t('reports.restoreCount', { n: r.restores })}</span>
			{/if}
			{@render target(r.max_restore_secs, r.rto_target_mins)}
		{/if}
	{/snippet}
</DataTable>
</div>

{#if isAdmin() && brandable}<ReportBranding {brand} onchange={loadBrand} />{/if}

{#snippet target(secs: number | null, mins: number | null)}
	{#if mins !== null}
		<span class="block text-xs {over(secs, mins) ? 'font-medium text-bad' : 'text-dim'}">
			{t(secs === null ? 'reports.targetUnknown' : over(secs, mins) ? 'reports.targetMissed' : 'reports.targetMet', { target: span(mins * 60) })}
		</span>
	{/if}
{/snippet}

<Modal bind:this={modal} title={t('reports.targets')}>
	{#snippet children(close)}
		<form onsubmit={(e) => { e.preventDefault(); save(rpo, rto); }}>
			<p class="mb-3 text-sm text-dim">{editing?.name}</p>
			<FormField label={t('reports.rpoTarget')} help={t('reports.targetHelp')}>
				{#snippet children(field)}<input {...field} class="input w-full" type="number" min="1" max="525600" step="1" bind:value={rpo} />{/snippet}
			</FormField>
			<FormField label={t('reports.rtoTarget')} help={t('reports.targetHelp')}>
				{#snippet children(field)}<input {...field} class="input w-full" type="number" min="1" max="525600" step="1" bind:value={rto} />{/snippet}
			</FormField>
			<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{formError}</p>
			<div class="flex flex-wrap justify-end gap-2">
				{#if editing?.rpo_target_mins != null || editing?.rto_target_mins != null}<button type="button" class="btn btn-danger mr-auto" onclick={() => save(null, null)}>{t('reports.removeTargets')}</button>{/if}
				<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
				<button type="submit" class="btn btn-primary">{t('action.save')}</button>
			</div>
		</form>
	{/snippet}
</Modal>
