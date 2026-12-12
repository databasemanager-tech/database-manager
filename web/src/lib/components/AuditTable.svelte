<script lang="ts">
	import type { AuditEntry } from '#lib/api/http.ts';
	import DataTable from '#lib/components/DataTable.svelte';
	import { device, network } from '#lib/client.ts';
	import { exactTime } from '#lib/format.ts';
	import { t, type Key } from '#lib/i18n/index.svelte.ts';
	import { messages } from '#lib/i18n/messages.ts';

	/** `team` adds the column for which tenant a line belongs to, for the operator's view. */
	let { rows, label, team = false }: { rows: AuditEntry[]; label: string; team?: boolean } = $props();

	const action = (name: string) => (`audit.${name}` in messages ? t(`audit.${name}` as Key) : name);
	const columns = $derived([t('audit.time'), ...(team ? [t('audit.team')] : []), t('audit.user'), t('audit.action'), t('col.target'), t('audit.from'), t('audit.result')]);
</script>

<DataTable {label} {columns} rows={rows.map((r) => ({ ...r, id: String(r.id) }))}>
	{#snippet cell(log, column)}
		<!-- Without the team column, the cells after the first move up by one. -->
		{@const i = column > 0 && !team ? column + 1 : column}
		{#if i === 0}<span class="whitespace-nowrap">{exactTime(log.created_at)}</span>
		{:else if i === 1}{log.tenant ?? t('audit.noTeam')}
		{:else if i === 2}
			<div>
				<span class="block">{log.user_name}</span>
				{#if log.user_email}<span class="block text-xs break-all text-dim">{log.user_email}</span>{/if}
			</div>
		{:else if i === 3}{action(log.action)}
		{:else if i === 4}{log.target}
		{:else if i === 5}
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
