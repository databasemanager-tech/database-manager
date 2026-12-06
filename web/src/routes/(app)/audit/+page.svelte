<script lang="ts">
	import { onMount } from 'svelte';
	import { request, type AuditEntry, type AuditPage, type User } from '#lib/api/http.ts';
	import DataTable from '#lib/components/DataTable.svelte';
	import DateFilter from '#lib/components/DateFilter.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import Select from '#lib/components/Select.svelte';
	import { device, network } from '#lib/client.ts';
	import { toCsv } from '#lib/csv.ts';
	import { bounds, emptyDate } from '#lib/daterange.ts';
	import { zone } from '#lib/prefs.svelte.ts';
	import { startOfDay } from '#lib/zone.ts';
	import { errorText } from '#lib/errors.ts';
	import { exactTime } from '#lib/format.ts';
	import { t, type Key } from '#lib/i18n/index.svelte.ts';
	import { messages } from '#lib/i18n/messages.ts';
	import { live } from '#lib/events.ts';

	const actions = ['login', 'backup', 'restore', 'create', 'update', 'delete', 'download'] as const;
	const label = (action: string) => (`audit.${action}` in messages ? t(`audit.${action}` as Key) : action);

	let date = $state(emptyDate());
	let user = $state('');
	let action = $state('');
	let query = $state('');
	let users = $state<User[]>([]);
	let rows = $state<AuditEntry[]>([]);
	let next = $state<number | null>(null);
	let error = $state('');
	let sequence = 0;
	let paged = false; // older pages are on screen; a refresh would drop them

	request<User[]>('GET', '/users').then((list) => (users = list), (e) => (error = errorText(e)));

	/** Midnight of the chosen day in the chosen zone, as the instant the server compares against. */
	const instant = (day: string, plusDays = 0) => startOfDay(day, plusDays, zone()).toISOString();

	const params = $derived.by(() => {
		const [from, to] = bounds(date, new Date(), zone());
		const p = new URLSearchParams();
		if (from) p.set('from', instant(from));
		if (to) p.set('to', instant(to, 1));
		if (user) p.set('user', user);
		if (action) p.set('action', action);
		if (query) p.set('q', query);
		return p.toString();
	});

	async function load(filter: string, before: number | null) {
		const mine = ++sequence;
		paged = before !== null;
		try {
			const page = await request<AuditPage>('GET', `/audit?${filter}${before ? `&before=${before}` : ''}`);
			if (mine !== sequence) return; // a newer filter already replaced this one
			rows = before ? [...rows, ...page.items] : page.items;
			next = page.next;
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}

	const EXPORT_PAGES = 100; // 50 000 lines: a file the browser can still hold
	let exporting = $state(false);
	let exportNote = $state('');

	/** Every line the filter matches, fetched page by page (each page stays encrypted) and saved as CSV. */
	async function exportCsv() {
		exporting = true;
		error = exportNote = '';
		const lines: AuditEntry[] = [];
		try {
			let before: number | null = null;
			for (let i = 0; i < EXPORT_PAGES; i++) {
				const page: AuditPage = await request('GET', `/audit/export?${params}${before ? `&before=${before}` : ''}`);
				lines.push(...page.items);
				exportNote = t('audit.exporting', { n: lines.length });
				before = page.next;
				if (!before) break;
			}
			const head = [t('audit.time'), t('audit.user'), 'Email', t('audit.action'), t('col.target'), t('audit.from'), t('audit.result')];
			const body = lines.map((l) => [l.created_at, l.user_name, l.user_email, l.action, l.target, l.ip, l.ok]);
			const link = document.createElement('a');
			link.href = URL.createObjectURL(new Blob([toCsv([head, ...body])], { type: 'text/csv;charset=utf-8' }));
			link.download = `dbm-audit-${new Date().toISOString().slice(0, 10)}.csv`;
			link.click();
			URL.revokeObjectURL(link.href);
			exportNote = t(before ? 'audit.exportCapped' : 'audit.exported', { n: lines.length });
		} catch (e) {
			error = errorText(e);
			exportNote = '';
		} finally {
			exporting = false;
		}
	}

	// Short delay so typing in the search box does not send a request per key.
	$effect(() => {
		const filter = params;
		const timer = setTimeout(() => load(filter, null), 250);
		return () => clearTimeout(timer);
	});
	onMount(() => live(['audit_logs'], () => paged || load(params, null)));
</script>

<PageHeader title={t('nav.audit')} description={t('audit.desc')} />

<search class="mb-3 flex flex-wrap items-center gap-2">
	<DateFilter bind:value={date} />
	<Select class="w-52" aria-label={t('audit.user')} bind:value={user} options={[{ value: '', label: t('audit.allUsers'), icon: 'users' as const }, ...users.map((u) => ({ value: u.id, label: u.name, description: u.email }))]} />
	<Select class="w-56" aria-label={t('audit.action')} bind:value={action} options={[{ value: '', label: t('audit.allActions'), icon: 'list' as const }, ...actions.map((a) => ({ value: a, label: t(`audit.${a}`) }))]} />
	<input class="input min-h-11 w-full sm:w-80" type="search" aria-label={t('audit.search')} placeholder={t('audit.search')} bind:value={query} />
	<button type="button" class="btn" disabled={exporting} onclick={exportCsv}>{t('audit.export')}</button>
</search>

<p class="mb-2 text-sm text-bad empty:hidden" role="alert">{error}</p>
<p class="mb-2 text-xs text-dim" role="status">{exportNote || t('audit.shown', { n: rows.length })}</p>

<DataTable label={t('nav.audit')} columns={[t('audit.time'), t('audit.user'), t('audit.action'), t('col.target'), t('audit.from'), t('audit.result')]} rows={rows.map((r) => ({ ...r, id: String(r.id) }))}>
	{#snippet cell(log, i)}
		{#if i === 0}<span class="whitespace-nowrap">{exactTime(log.created_at)}</span>
		{:else if i === 1}
			<div>
				<span class="block">{log.user_name}</span>
				{#if log.user_email}<span class="block text-xs break-all text-dim">{log.user_email}</span>{/if}
			</div>
		{:else if i === 2}{label(log.action)}
		{:else if i === 3}{log.target}
		{:else if i === 4}
			{@const kind = network(log.ip)}
			<div class="whitespace-nowrap">
				{#if kind !== 'console' && kind !== 'system'}<code class="block text-xs">{log.ip}</code>{/if}
				<span class="block text-xs text-dim">{t(`audit.net.${kind}`)}</span>
				{#if log.user_agent}<span class="block text-xs text-dim" title={log.user_agent}>{device(log.user_agent)}</span>{/if}
			</div>
		{:else}<span class="inline-flex rounded-full bg-muted px-2 py-0.5 text-xs font-medium {log.ok ? 'text-ok' : 'text-bad'}">{log.ok ? '✓' : '✕'} {t(log.ok ? 'status.completed' : 'status.failed')}</span>{/if}
	{/snippet}
</DataTable>

{#if rows.some((r) => network(r.ip) === 'private')}
	<p class="mt-2 text-xs text-dim">{t('audit.privateNote')}</p>
{/if}

{#if next}
	<button type="button" class="btn mt-3" onclick={() => load(params, next)}>{t('action.more')}</button>
{/if}
