<script lang="ts">
	import IconButton from '#lib/components/IconButton.svelte';
	import { onMount } from 'svelte';
	import { e2eeInfo, request, type Agent } from '#lib/api/http.ts';
	import ConfirmDialog from '#lib/components/ConfirmDialog.svelte';
	import DataTable from '#lib/components/DataTable.svelte';
	import EmptyState from '#lib/components/EmptyState.svelte';
	import FormField from '#lib/components/FormField.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import StatusBadge from '#lib/components/StatusBadge.svelte';
	import { toast } from '#lib/components/toast.svelte.ts';
	import { errorText } from '#lib/errors.ts';
	import { dateTime } from '#lib/format.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { live } from '#lib/events.ts';
	import { isAdmin } from '#lib/session.svelte.ts';

	let agents = $state<Agent[]>();
	let loadError = $state('');
	let actionError = $state('');
	let name = $state('');
	let token = $state('');
	let formError = $state('');
	let serverFingerprint = $state('');
	let agentVersion = $state('');
	let removing = $state<Agent>();
	let revoking = $state<Agent>();
	let relink = $state('');
	let revokeConfirm: ConfirmDialog;
	let relinkModal: Modal;
	let renaming = $state<Agent>();
	let newName = $state('');
	let renameError = $state('');
	let renameModal: Modal;
	let modal: Modal;
	let confirm: ConfirmDialog;

	// Customers' hosts cannot reach this page's address when it is plain http or localhost.
	const reachable = !(location.protocol !== 'https:' || ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname));
	const installer = (secret: string) =>
		`curl -fsSL ${location.origin}/install.sh | DBM_SERVER_URL=${location.origin} ${secret} DBM_SERVER_FINGERPRINT=${serverFingerprint} DBM_AGENT_VERSION=${agentVersion} sh`;
	const command = $derived(installer(`DBM_ENROLL_TOKEN=${token}`));
	const manual = $derived(
		`DBM_SERVER_URL=${location.origin} \\\nDBM_ENROLL_TOKEN=${token} \\\nDBM_SERVER_FINGERPRINT=${serverFingerprint} \\\nDBM_STATE_FILE=./agent-state \\\ndbm-agent`
	);
	const relinkCommand = $derived(installer(`DBM_RELINK_TOKEN=${relink}`));

	async function load() {
		try {
			agents = await request<Agent[]>('GET', '/agents');
			loadError = '';
		} catch (e) {
			loadError = errorText(e);
		}
	}

	onMount(() => {
		load();
		return live(['agents'], load, { every: 30_000 });
	});

	function open() {
		name = token = formError = '';
		modal.open();
	}

	async function createToken(event: SubmitEvent) {
		event.preventDefault();
		try {
			serverFingerprint = (await e2eeInfo()).fingerprint;
			const created = await request<{ token: string; version: string }>('POST', '/agents/tokens', { name });
			token = created.token;
			agentVersion = created.version;
			formError = '';
		} catch (e) {
			formError = errorText(e);
		}
	}

	function rename(agent: Agent) {
		renaming = agent;
		newName = agent.name;
		renameError = '';
		renameModal.open();
	}

	async function saveName(close: () => void) {
		try {
			await request('PUT', `/agents/${renaming!.id}`, { name: newName });
			close();
			toast(t('toast.updated', { name: newName }));
			await load();
		} catch (e) {
			renameError = errorText(e);
		}
	}

	async function copy() {
		try {
			await navigator.clipboard.writeText(command);
			toast(t('toast.copied'));
		} catch {
			formError = t('toast.copyFailed');
		}
	}

	async function revoke() {
		try {
			serverFingerprint = (await e2eeInfo()).fingerprint;
			const relinked = await request<{ token: string; version: string }>('POST', `/agents/${revoking!.id}/revoke`);
			relink = relinked.token;
			agentVersion = relinked.version;
			actionError = '';
			relinkModal.open();
		} catch (e) {
			actionError = errorText(e);
		}
	}

	async function remove() {
		try {
			await request('DELETE', `/agents/${removing!.id}`);
			toast(t('toast.deleted', { name: removing!.name }));
		} catch (e) {
			actionError = errorText(e);
			return;
		}
		actionError = '';
		await load();
	}
</script>

<PageHeader title={t('nav.agents')} description={t('agents.desc')}>
	{#snippet actions()}{#if isAdmin()}<button type="button" class="btn btn-primary" onclick={open}>{t('agents.new')}</button>{/if}{/snippet}
</PageHeader>

<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{actionError || loadError}</p>

{#if agents?.length === 0}
	<EmptyState title={t('agents.none')} hint={t('agents.noneHint')} />
{:else if agents}
	<DataTable label={t('nav.agents')} columns={[t('col.name'), t('col.status'), t('col.version'), t('col.seen'), t('agents.fingerprint'), ...(isAdmin() ? [t('col.actions')] : [])]} rows={agents}>
		{#snippet cell(agent, i)}
			{#if i === 0}<strong>{agent.name}</strong>
			{:else if i === 1}<StatusBadge status={agent.online ? 'online' : 'offline'} />
			{:else if i === 2}{agent.version}{#if agent.outdated} <span class="text-xs font-medium text-warn">{t('agents.outdated')}</span>{/if}
			{:else if i === 3}{dateTime(agent.last_seen_at)}
			{:else if i === 4}<code class="text-xs">{agent.fingerprint ?? t('agents.noKey')}</code>
			{:else}<span class="flex flex-wrap justify-end gap-1">
				<IconButton icon="edit" label={t('action.edit')} onclick={() => rename(agent)} />
				<IconButton icon="logout" label={t('agents.revoke')} onclick={() => { revoking = agent; revokeConfirm.open(); }} danger />
				<IconButton icon="trash" label={t('action.delete')} onclick={() => { removing = agent; confirm.open(); }} danger />
			</span>{/if}
		{/snippet}
	</DataTable>
{/if}

<Modal bind:this={modal} title={t('agents.new')}>
	{#snippet children(close)}
		{#if token}
			<p class="mb-2 text-sm">{t('agents.install')}</p>
			{#if !reachable}<p class="mb-2 text-sm text-bad" role="alert">{t('agents.unreachable', { origin: location.origin })}</p>{/if}
			<pre class="overflow-x-auto rounded-lg bg-muted p-3 text-xs">{command}</pre>
			<p class="mt-2 text-xs text-dim">{t('agents.network')}</p>
			<details class="mt-3 text-sm">
				<summary class="cursor-pointer">{t('agents.manual')}</summary>
				<pre class="mt-2 overflow-x-auto rounded-lg bg-muted p-3 text-xs">{manual}</pre>
			</details>
			<p class="mt-2 text-sm text-bad empty:hidden" role="alert">{formError}</p>
			<div class="mt-4 flex justify-end gap-2">
				<button type="button" class="btn" onclick={() => { close(); load(); }}>{t('action.close')}</button>
				<button type="button" class="btn btn-primary" onclick={copy}>{t('action.copy')}</button>
			</div>
		{:else}
			<form onsubmit={createToken}>
				<FormField label={t('agents.name')} help={t('agents.nameHelp')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="off" required bind:value={name} />{/snippet}</FormField>
				<p class="text-sm text-bad empty:hidden" role="alert">{formError}</p>
				<div class="mt-4 flex justify-end gap-2">
					<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
					<button type="submit" class="btn btn-primary">{t('agents.createToken')}</button>
				</div>
			</form>
		{/if}
	{/snippet}
</Modal>

<Modal bind:this={renameModal} title="{t('action.edit')}: {renaming?.name ?? ''}">
	{#snippet children(close)}
		<form onsubmit={(e) => { e.preventDefault(); saveName(close); }}>
			<FormField label={t('agents.name')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="off" required bind:value={newName} />{/snippet}</FormField>
			<p class="text-sm text-bad empty:hidden" role="alert">{renameError}</p>
			<div class="mt-4 flex justify-end gap-2">
				<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
				<button type="submit" class="btn btn-primary">{t('action.save')}</button>
			</div>
		</form>
	{/snippet}
</Modal>

<Modal bind:this={relinkModal} title={t('agents.relinkTitle', { name: revoking?.name ?? '' })}>
	{#snippet children(close)}
		<p class="mb-2 text-sm">{t('agents.relinkHelp')}</p>
		{#if !reachable}<p class="mb-2 text-sm text-bad" role="alert">{t('agents.unreachable', { origin: location.origin })}</p>{/if}
		<pre class="overflow-x-auto rounded-lg bg-muted p-3 text-xs">{relinkCommand}</pre>
		<details class="mt-3 text-sm">
			<summary class="cursor-pointer">{t('agents.relinkCompose')}</summary>
			<pre class="mt-2 overflow-x-auto rounded-lg bg-muted p-3 text-xs">DBM_RELINK_TOKEN={relink} docker compose --profile agent up -d agent</pre>
		</details>
		<div class="mt-4 flex justify-end">
			<button type="button" class="btn btn-primary" onclick={() => { relink = ''; close(); }}>{t('action.close')}</button>
		</div>
	{/snippet}
</Modal>

<ConfirmDialog bind:this={revokeConfirm} title={t('agents.revoke')} message={t('agents.revokeWarning', { name: revoking?.name ?? '' })} confirmLabel={t('agents.revoke')} onconfirm={revoke} />
<ConfirmDialog bind:this={confirm} title={t('action.delete')} message={t('agents.confirmDelete', { name: removing?.name ?? '' })} confirmLabel={t('action.delete')} onconfirm={remove} />
