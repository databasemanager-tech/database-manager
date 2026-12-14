<script lang="ts">
	import { onMount } from 'svelte';
	import { request, type Device } from '#lib/api/http.ts';
	import { errorText } from '#lib/errors.ts';
	import { dateTime } from '#lib/format.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import ConfirmDialog from './ConfirmDialog.svelte';
	import IconButton from './IconButton.svelte';
	import SplitTitle from './SplitTitle.svelte';
	import { toast } from './toast.svelte.ts';

	let devices = $state<Device[]>([]);
	let error = $state('');
	/** The device to sign out; none means all the others. */
	let leaving = $state<Device>();
	let confirm: ConfirmDialog;

	// Order matters: Edge and Opera also call themselves Chrome, and Chrome calls itself Safari.
	const browsers = [['Edg', 'Edge'], ['OPR', 'Opera'], ['Firefox', 'Firefox'], ['Chrome', 'Chrome'], ['Safari', 'Safari']];
	const systems = [['iPhone', 'iOS'], ['iPad', 'iPadOS'], ['Android', 'Android'], ['Windows', 'Windows'], ['Mac OS X', 'macOS'], ['Linux', 'Linux']];
	function deviceName(agent: string): string {
		const found = [browsers, systems].map((list) => list.find(([mark]) => agent.includes(mark))?.[1]).filter(Boolean);
		return found.join(' · ') || t('devices.unknown');
	}

	async function load() {
		try {
			devices = await request<Device[]>('GET', '/auth/sessions');
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	function ask(device?: Device) {
		leaving = device;
		confirm.open();
	}

	async function signOut() {
		try {
			await request('DELETE', leaving ? `/auth/sessions/${leaving.id}` : '/auth/sessions');
			toast(t('devices.done'));
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}
</script>

<section class="card mt-3" aria-label={t('devices.title')}>
	<SplitTitle text={t('devices.title')} class="mb-1 font-semibold" />
	<p class="mb-3 text-sm text-dim">{t('devices.hint')}</p>
	<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
	<ul class="divide-y divide-line">
		{#each devices as device (device.id)}
			<li class="flex items-center gap-3 py-3">
				<div class="min-w-0 flex-1">
					<p class="font-medium">
						{deviceName(device.user_agent)}
						{#if device.current}<span class="ml-2 rounded-full border border-line px-2 py-0.5 text-xs text-ok">{t('devices.this')}</span>{/if}
					</p>
					<p class="text-sm break-words text-dim">
						{[device.ip, t('devices.since', { time: dateTime(device.created_at) }), device.seen_at && !device.current ? t('devices.seen', { time: dateTime(device.seen_at) }) : ''].filter(Boolean).join(' · ')}
					</p>
				</div>
				{#if !device.current}<IconButton icon="logout" label={t('devices.signOut')} onclick={() => ask(device)} danger />{/if}
			</li>
		{/each}
	</ul>
	{#if devices.some((d) => !d.current)}<button type="button" class="btn btn-danger mt-3" onclick={() => ask()}>{t('devices.signOutOthers')}</button>{/if}
</section>

<ConfirmDialog bind:this={confirm} title={t(leaving ? 'devices.signOut' : 'devices.signOutOthers')} message={t('devices.warning', { name: leaving ? deviceName(leaving.user_agent) : t('devices.all') })} confirmLabel={t(leaving ? 'devices.signOut' : 'devices.signOutOthers')} onconfirm={signOut} />
