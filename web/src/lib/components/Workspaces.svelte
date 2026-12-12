<script lang="ts">
	import { onMount } from 'svelte';
	import { request, type Team } from '#lib/api/http.ts';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { isAdmin } from '#lib/session.svelte.ts';
	import { loadTeams, switchTeam, teams } from '#lib/teams.svelte.ts';
	import ConfirmDialog from './ConfirmDialog.svelte';
	import DataTable from './DataTable.svelte';
	import FormField from './FormField.svelte';
	import IconButton from './IconButton.svelte';
	import SplitTitle from './SplitTitle.svelte';
	import { toast } from './toast.svelte.ts';

	let error = $state('');
	let name = $state('');
	let current = $state('');
	let leaving = $state<Team>();
	let confirm: ConfirmDialog;

	async function run(action: () => Promise<unknown>) {
		try {
			await action();
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	const refresh = async () => {
		await loadTeams();
		current = teams.mine?.teams.find((team) => team.id === teams.mine?.active)?.name ?? '';
	};
	onMount(() => void run(refresh));

	function create(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
		event.preventDefault();
		const form = event.currentTarget;
		run(async () => {
			await request('POST', '/me/teams', { name });
			form.reset();
			toast(t('toast.created', { name }));
			name = '';
			await refresh();
		});
	}

	function rename(event: SubmitEvent) {
		event.preventDefault();
		run(async () => {
			await request('PUT', '/me/teams/current', { name: current });
			toast(t('toast.updated', { name: current }));
			await refresh();
		});
	}
</script>

{#if teams.mine}
	<section class="card mt-3" aria-labelledby="workspaces">
		<h2 id="workspaces"><SplitTitle text={t('teams.title')} class="mb-1 font-semibold" /></h2>
		<p class="mb-3 text-sm text-dim">{t('teams.desc')}</p>
		<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
		{#if teams.mine.unproven}<p class="mb-3 text-sm">{t('teams.unproven')}</p>{/if}
		{#each teams.mine.invitations as invitation (invitation.id)}
			<div class="mb-3 flex flex-wrap items-center gap-2 rounded-lg bg-muted p-3 text-sm">
				<span class="min-w-0 flex-1">{t('teams.invited', { team: invitation.team, role: invitation.role })}</span>
				<button type="button" class="btn btn-primary" onclick={() => run(async () => { await request('POST', `/me/invitations/${invitation.id}`); await refresh(); })}>{t('teams.accept')}</button>
				<button type="button" class="btn" onclick={() => run(async () => { await request('DELETE', `/me/invitations/${invitation.id}`); await refresh(); })}>{t('teams.decline')}</button>
			</div>
		{/each}
		{#if isAdmin()}
			<form class="grid gap-x-3 sm:grid-cols-[1fr_auto] sm:items-end" onsubmit={rename}>
				<FormField label={t('teams.rename')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="off" required bind:value={current} />{/snippet}</FormField>
				<button type="submit" class="btn mb-3">{t('action.save')}</button>
			</form>
		{/if}
		{#if teams.mine.can_create}
			<form class="grid gap-x-3 sm:grid-cols-[1fr_auto] sm:items-end" onsubmit={create}>
				<FormField label={t('teams.new')} help={t('teams.newHelp')}>{#snippet children(a)}<input {...a} class="input" maxlength="64" autocomplete="off" required bind:value={name} />{/snippet}</FormField>
				<button type="submit" class="btn btn-primary mb-3">{t('teams.create')}</button>
			</form>
		{/if}
	</section>

	{#if teams.mine.teams.length > 1}
		<div class="mt-3">
			<DataTable label={t('teams.title')} columns={[t('col.name'), 'Role', t('col.actions')]} rows={teams.mine.teams}>
				{#snippet cell(team, i)}
					{#if i === 0}<strong>{team.name}</strong>{#if team.id === teams.mine?.active}<span class="ml-2 text-xs text-dim">{t('teams.open')}</span>{/if}
					{:else if i === 1}<span class="capitalize">{team.role}</span>
					{:else}<span class="flex flex-wrap justify-end gap-1">
						{#if team.id !== teams.mine?.active}<IconButton icon="updown" label={t('teams.switch', { name: team.name })} onclick={() => run(() => switchTeam(team.id))} />{/if}
						{#if !team.home}<IconButton icon="logout" label={t('teams.leave', { name: team.name })} onclick={() => { leaving = team; confirm.open(); }} danger />{/if}
					</span>{/if}
				{/snippet}
			</DataTable>
		</div>
	{/if}
{:else}
	<p class="mt-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
{/if}

<ConfirmDialog bind:this={confirm} title={t('teams.leave', { name: leaving?.name ?? '' })} message={t('teams.leaveWarning')} confirmLabel={t('teams.leaveConfirm')} onconfirm={() => run(async () => {
	const left = leaving!;
	await request('DELETE', `/me/teams/${left.id}`);
	// The session was working there: back to the account's own team.
	if (left.id === teams.mine?.active) await switchTeam(teams.mine.teams.find((team) => team.home)!.id);
	else await refresh();
})} />
