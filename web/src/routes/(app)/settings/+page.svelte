<script lang="ts">
	import { request } from '#lib/api/http.ts';
	import ConfirmDialog from '#lib/components/ConfirmDialog.svelte';
	import FormField from '#lib/components/FormField.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import PasswordInput from '#lib/components/PasswordInput.svelte';
	import Select from '#lib/components/Select.svelte';
	import SplitTitle from '#lib/components/SplitTitle.svelte';
	import { errorText } from '#lib/errors.ts';
	import { date } from '#lib/format.ts';
	import { span } from '#lib/span.ts';
	import Icon from '#lib/components/Icon.svelte';
	import { locale, t } from '#lib/i18n/index.svelte.ts';
	import { live } from '#lib/events.ts';
	import { prefs, setTimezone } from '#lib/prefs.svelte.ts';
	import { isAdmin } from '#lib/session.svelte.ts';
	import { systemZone, zones } from '#lib/zone.ts';
	import { onMount, type Component } from 'svelte';

	// Buying a plan exists only in the hosted service; its source is not in the self-hosted
	// one, where this glob is empty.
	const cloudParts = import.meta.glob<Component>('../../../lib/cloud/Billing.svelte', { import: 'default' });
	let Billing = $state<Component>();

	let password = $state('');
	let error = $state('');
	let busy = $state(false);

	type Edition = 'community' | 'starter' | 'enterprise';
	type License = {
		edition: Edition;
		license: { customer: string; edition: Edition; issued_at: number; expires_at: number; status: 'active' | 'expiring' | 'grace' | 'expired' } | null;
	};
	type Plan = {
		// Cloud plan; a self-hosted installation has `license` instead.
		plan: 'lite' | 'plus' | 'max' | null;
		license: License | null;
		limits: Record<'agents' | 'databases' | 'destinations' | 'users', number> & {
			incremental: string[];
			min_interval_minutes: number;
			max_retention_days: number;
			audit_days: number;
			gfs: boolean;
			ssh_tunnel: boolean;
			alerts: boolean;
			email_alerts: boolean;
			download_links: boolean;
			audit_export: boolean;
		};
		usage: Record<'agents' | 'databases' | 'destinations' | 'users', number>;
	};
	let plan = $state<Plan>();
	const meters = ['agents', 'databases', 'destinations', 'users'] as const;
	const features = ['incremental', 'gfs', 'ssh_tunnel', 'alerts', 'email_alerts', 'download_links', 'audit_export'] as const;
	const included = (p: Plan, key: (typeof features)[number]) => (key === 'incremental' ? p.limits.incremental.length > 0 : p.limits[key]);
	// Self-hosted editions send i64::MAX for "no limit".
	const unlimited = (n: number) => n >= 1e15;
	// Honoured this long after the end (server: GRACE_DAYS).
	const GRACE_DAYS = 14;
	const day = (unix: number, extra = 0) => date(new Date((unix + extra * 86_400) * 1000));

	let licenseModal: Modal;
	let removeDialog: ConfirmDialog;
	let licenseKey = $state('');
	let licenseError = $state('');
	let licenseBusy = $state(false);

	async function installLicense(event: SubmitEvent, close: () => void) {
		event.preventDefault();
		licenseBusy = true;
		licenseError = '';
		try {
			await request('PUT', '/license', { key: licenseKey });
			licenseKey = '';
			close();
			await load();
		} catch (e) {
			licenseError = errorText(e);
		} finally {
			licenseBusy = false;
		}
	}

	async function removeLicense() {
		error = '';
		try {
			await request('DELETE', '/license');
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}

	async function load() {
		try {
			plan = await request<Plan>('GET', '/plan');
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(() => {
		cloudParts['../../../lib/cloud/Billing.svelte']?.().then((c) => (Billing = c));
		load();
		return live(['agents', 'enrollment_tokens', 'database_servers', 'destinations', 'users', 'license'], load);
	});

	// The keys are only ever written to a file on this computer.
	async function download(event: SubmitEvent & { currentTarget: HTMLFormElement }) {
		event.preventDefault();
		const form = event.currentTarget;
		busy = true;
		try {
			const keys = await request<{ recipient: string; identity: string }[]>('POST', '/backup-keys/export', { password });
			const text = keys.map((k) => `# public key: ${k.recipient}\n${k.identity}\n`).join('');
			const link = document.createElement('a');
			link.href = URL.createObjectURL(new Blob([text], { type: 'text/plain' }));
			link.download = 'dbm-backup-keys.txt';
			link.click();
			URL.revokeObjectURL(link.href);
			form.reset();
			password = error = '';
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
</script>

<PageHeader title={t('nav.settings')} />

{#if plan}
	<section class="card mb-4" aria-label={t('plan.title')}>
		<SplitTitle text={t('plan.title')} class="mb-1 font-semibold" />
		<p class="mb-3 text-sm text-dim">
			{plan.plan ? t('plan.current', { plan: t(`plan.name.${plan.plan}`) }) : t('edition.current', { edition: t(`edition.name.${plan.license?.edition ?? 'community'}`) })}
		</p>
		<ul class="grid gap-3 sm:grid-cols-2">
			{#each meters as key (key)}
				<li>
					<label for="plan-{key}" class="mb-1 flex justify-between text-sm">
						<span class="font-medium">{t(`plan.${key}`)}</span>
						<span class="text-dim">{unlimited(plan.limits[key]) ? t('plan.unlimited', { used: plan.usage[key] }) : t('plan.usage', { used: plan.usage[key], limit: plan.limits[key] })}</span>
					</label>
					{#if !unlimited(plan.limits[key])}
						<progress id="plan-{key}" class="w-full accent-brand" max={plan.limits[key]} value={Math.min(plan.usage[key], plan.limits[key])}></progress>
					{/if}
				</li>
			{/each}
		</ul>
		<dl class="mt-4 grid gap-x-6 gap-y-1 text-sm sm:grid-cols-3">
			<div><dt class="text-dim">{t('plan.interval')}</dt><dd class="font-medium">{span(plan.limits.min_interval_minutes, 'minute', locale.current)}</dd></div>
			<div><dt class="text-dim">{t('plan.retention')}</dt><dd class="font-medium">{span(plan.limits.max_retention_days, 'day', locale.current)}</dd></div>
			<div><dt class="text-dim">{t('plan.audit')}</dt><dd class="font-medium">{span(plan.limits.audit_days, 'day', locale.current)}</dd></div>
		</dl>
		<ul role="list" class="mt-4 grid gap-x-6 gap-y-1 text-sm sm:grid-cols-2" aria-label={t('plan.features')}>
			{#each features as key (key)}
				{@const on = included(plan, key)}
				<li class="flex items-center gap-2 {on ? '' : 'text-dim'}">
					<Icon name={on ? 'check' : 'close'} size={15} />
					<span>{t(`plan.feature.${key}`)}</span>
					<span class="sr-only">{t(on ? 'plan.included' : 'plan.notIncluded')}</span>
				</li>
			{/each}
		</ul>
	</section>
{/if}

{#if plan?.license}
	{@const current = plan.license.license}
	<section class="card mb-4" aria-label={t('edition.title')}>
		<SplitTitle text={t('edition.title')} class="mb-1 font-semibold" />
		{#if current}
			<dl class="mb-3 grid gap-x-6 gap-y-1 text-sm sm:grid-cols-3">
				<div><dt class="text-dim">{t('edition.key')}</dt><dd class="font-medium">{t(`edition.name.${current.edition}`)}</dd></div>
				<div><dt class="text-dim">{t('edition.customer')}</dt><dd class="font-medium break-words">{current.customer}</dd></div>
				<div><dt class="text-dim">{t('edition.until')}</dt><dd class="font-medium">{day(current.expires_at)}</dd></div>
			</dl>
			{#if current.status !== 'active'}
				<p class="mb-3 flex items-start gap-2 rounded-lg border border-line p-3 text-sm {current.status === 'expiring' ? '' : 'text-bad'}" role="status">
					<Icon name="alert" size={16} class="mt-0.5 shrink-0" />
					{t(`edition.status.${current.status}`, { date: day(current.expires_at), grace: day(current.expires_at, GRACE_DAYS) })}
				</p>
			{/if}
		{:else}
			<p class="mb-3 text-sm text-dim">{t('edition.none')}</p>
		{/if}
		{#if isAdmin()}
			<div class="flex flex-wrap gap-2">
				<button type="button" class="btn btn-primary" onclick={() => { licenseError = ''; licenseModal.open(); }}>{t(current ? 'edition.replace' : 'edition.install')}</button>
				{#if current}
					<button type="button" class="btn" onclick={() => removeDialog.open()}>{t('edition.remove')}</button>
				{/if}
			</div>
		{/if}
	</section>
{/if}

{#if Billing}<Billing />{/if}

<section class="card mb-4" aria-label={t('settings.timezone')}>
	<SplitTitle text={t('settings.timezone')} class="mb-1 font-semibold" />
	<p class="mb-3 text-sm text-dim">{t('settings.timezoneHint')}</p>
	<label for="display-zone" class="mb-1 block text-sm font-medium">{t('settings.timezone')}</label>
	<Select id="display-zone" value={prefs.timezone} onchange={(e) => setTimezone(e.currentTarget.value)} options={[{ value: '', label: t('settings.timezoneSystem', { zone: systemZone() }) }, ...zones.map((zone) => ({ value: zone, label: zone }))]} />
</section>

<form class="card" onsubmit={download}>
	<SplitTitle text={t('settings.keys')} class="mb-1 font-semibold" />
	<p class="mb-3 text-sm text-dim">{t('settings.keysHint')}</p>
	<label for="export-password" class="mb-1 block text-sm font-medium">{t('profile.current')}</label>
	<PasswordInput id="export-password" class="mb-3" autocomplete="current-password" required bind:value={password} />
	<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{error}</p>
	<button type="submit" class="btn btn-primary" disabled={busy}>{t('settings.download')}</button>
</form>

<Modal bind:this={licenseModal} title={t('edition.install')}>
	{#snippet children(close)}
		<form onsubmit={(e) => installLicense(e, close)}>
			<FormField label={t('edition.keyLabel')} help={t('edition.keyHelp')}>
				{#snippet children(a)}<textarea {...a} class="input py-2 font-mono text-xs" rows="5" maxlength="4096" autocomplete="off" spellcheck="false" required bind:value={licenseKey}></textarea>{/snippet}
			</FormField>
			<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{licenseError}</p>
			<div class="flex justify-end gap-2">
				<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
				<button type="submit" class="btn btn-primary" disabled={licenseBusy}>{t('edition.installAction')}</button>
			</div>
		</form>
	{/snippet}
</Modal>

<ConfirmDialog bind:this={removeDialog} title={t('edition.remove')} message={t('edition.removeConfirm')} confirmLabel={t('edition.remove')} onconfirm={removeLicense} />


