<script lang="ts">
	import { onMount } from 'svelte';
	import { resolve } from '$app/paths';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { loadTeams, switchTeam, teams } from '#lib/teams.svelte.ts';
	import Select from './Select.svelte';
	import { toast } from './toast.svelte.ts';

	let active = $state('');
	onMount(async () => {
		// Without it the menu simply has no switcher; the profile page shows the error.
		await loadTeams().catch(() => {});
		active = teams.mine?.active ?? '';
	});
	const waiting = $derived(teams.mine?.invitations.length ?? 0);

	async function change() {
		try {
			await switchTeam(active);
		} catch (e) {
			active = teams.mine?.active ?? '';
			toast(errorText(e));
		}
	}
</script>

{#if teams.mine && teams.mine.teams.length > 1}
	<Select class="mb-3 w-full text-sm" aria-label={t('teams.current')} bind:value={active} onchange={change} options={teams.mine.teams.map((team) => ({ value: team.id, label: team.name }))} />
{/if}
{#if waiting}
	<a class="mb-3 block rounded-lg bg-muted px-2 py-2 text-sm font-medium text-brand" href={resolve('/(app)/profile')}>{t('teams.waiting', { n: waiting })}</a>
{/if}
