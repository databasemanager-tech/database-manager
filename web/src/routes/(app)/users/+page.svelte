<script lang="ts">
	import IconButton from '#lib/components/IconButton.svelte';
	import { onMount } from 'svelte';
	import { invalidateAll } from '$app/navigation';
	import { request, type Invitation, type Role, type User } from '#lib/api/http.ts';
	import ConfirmDialog from '#lib/components/ConfirmDialog.svelte';
	import DataTable from '#lib/components/DataTable.svelte';
	import FormField from '#lib/components/FormField.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import NewPassword from '#lib/components/NewPassword.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import Select from '#lib/components/Select.svelte';
	import { toast } from '#lib/components/toast.svelte.ts';
	import { errorText } from '#lib/errors.ts';
	import { t } from '#lib/i18n/index.svelte.ts';
	import { live } from '#lib/events.ts';
	import { session } from '#lib/session.svelte.ts';

	const blank = () => ({ name: '', email: '', password: '', role: 'viewer' as string });
	type Person = User & { guest: boolean; mfa: boolean; job_title: string; phone: string };
	let users = $state<Person[]>([]);
	let invitations = $state<Invitation[]>([]);
	let invite = $state({ email: '', role: 'viewer' as string });
	let inviteError = $state('');
	let inviteModal: Modal;
	let loadError = $state('');
	let actionError = $state('');
	let form = $state(blank());
	let formError = $state('');
	let removing = $state<Person>();
	let editing = $state<Person>();
	let modal: Modal;
	let confirm: ConfirmDialog;
	let resetting = $state<Person>();
	let resetConfirm: ConfirmDialog;

	async function load() {
		try {
			users = await request<Person[]>('GET', '/users');
			invitations = await request<Invitation[]>('GET', '/invitations');
			loadError = '';
		} catch (e) {
			loadError = errorText(e);
		}
	}
	onMount(() => {
		load();
		return live(['users', 'memberships', 'invitations'], load);
	});

	function open(user?: Person) {
		editing = user;
		form = user ? { ...blank(), name: user.name, email: user.email, role: user.role } : blank();
		formError = '';
		modal.open();
	}

	async function create(event: SubmitEvent & { currentTarget: HTMLFormElement }, close: () => void) {
		event.preventDefault();
		const element = event.currentTarget;
		try {
			const { name, email, password } = form;
			const role = form.role as Role;
			if (editing) await request('PUT', `/users/${editing.id}`, { name, email, role });
			else await request('POST', '/users', { name, email, password, role });
			close();
			element.reset();
			toast(t(editing ? 'toast.updated' : 'toast.created', { name: email }));
			// The name shown in the menu is the signed-in user's.
			if (editing?.id === session.user?.id) await invalidateAll();
			await load();
		} catch (e) {
			formError = errorText(e);
		}
	}

	async function sendInvite(event: SubmitEvent & { currentTarget: HTMLFormElement }, close: () => void) {
		event.preventDefault();
		const element = event.currentTarget;
		try {
			await request('POST', '/invitations', invite);
			close();
			element.reset();
			toast(t('users.invited'));
			await load();
		} catch (e) {
			inviteError = errorText(e);
		}
	}

	async function withdraw(invitation: Invitation) {
		try {
			await request('DELETE', `/invitations/${invitation.id}`);
			toast(t('toast.deleted', { name: invitation.email }));
			actionError = '';
			await load();
		} catch (e) {
			actionError = errorText(e);
		}
	}

	async function resetTwoStep() {
		try {
			await request('POST', `/users/${resetting!.id}/mfa/reset`);
			toast(t('users.mfaReset.done', { name: resetting!.email }));
			actionError = '';
			await load();
		} catch (e) {
			actionError = errorText(e);
		}
	}

	async function remove() {
		try {
			await request('DELETE', `/users/${removing!.id}`);
			toast(t('toast.deleted', { name: removing!.email }));
		} catch (e) {
			actionError = errorText(e);
			return;
		}
		actionError = '';
		await load();
	}
</script>

<PageHeader title={t('nav.users')} description={t('users.desc')}>
	{#snippet actions()}
		<button type="button" class="btn" onclick={() => { invite = { email: '', role: 'viewer' }; inviteError = ''; inviteModal.open(); }}>{t('users.invite')}</button>
		<button type="button" class="btn btn-primary" onclick={() => open()}>{t('users.new')}</button>
	{/snippet}
</PageHeader>

<p class="mb-3 text-sm text-bad empty:hidden" role="alert">{actionError || loadError}</p>

<DataTable label={t('nav.users')} columns={[t('col.name'), 'Email', 'Role', ...(session.twoStep ? ['MFA'] : []), t('col.actions')]} rows={users}>
	{#snippet cell(user, i)}
		{#if i === 0}<strong>{user.name}</strong>{#if user.guest}<span class="ml-2 text-xs text-dim">{t('users.guest')}</span>{/if}{#if user.job_title || user.phone}<span class="block text-xs text-dim">{[user.job_title, user.phone].filter(Boolean).join(' · ')}</span>{/if}
		{:else if i === 1}{user.email}
		{:else if i === 2}<span class="capitalize">{user.role}</span>
		{:else if i === 3 && session.twoStep}<span class={user.mfa ? 'text-ok' : 'text-warn'}>{t(user.mfa ? 'users.mfaOn' : 'users.mfaOff')}</span>
		{:else}<span class="flex flex-wrap items-center justify-end gap-1">
			{#if user.id === session.user?.id}<span class="text-xs text-dim">{t('users.you')}</span>{/if}
			<IconButton icon="edit" label={t('action.edit')} onclick={() => open(user)} />
			{#if session.twoStep && user.mfa && !user.guest && user.id !== session.user?.id}<IconButton icon="restore" label={t('users.mfaReset')} onclick={() => { resetting = user; resetConfirm.open(); }} />{/if}
			{#if user.id !== session.user?.id}<IconButton icon="trash" label={t(user.guest ? 'users.removeGuest' : 'action.delete')} onclick={() => { removing = user; confirm.open(); }} danger />{/if}
		</span>{/if}
	{/snippet}
</DataTable>

<Modal bind:this={modal} title={editing ? `${t('action.edit')}: ${editing.email}` : t('users.new')}>
	{#snippet children(close)}
		<form onsubmit={(e) => create(e, close)}>
			<FormField label={t('col.name')}>{#snippet children(a)}<input {...a} class="input" maxlength="100" autocomplete="off" required disabled={editing?.guest} bind:value={form.name} />{/snippet}</FormField>
			<FormField label="Email">{#snippet children(a)}<input {...a} class="input" type="email" autocomplete="off" required disabled={editing?.guest} bind:value={form.email} />{/snippet}</FormField>
			{#if !editing}<NewPassword label="Password" bind:value={form.password} />{/if}
			<FormField label="Role">{#snippet children(a)}<Select {...a} disabled={editing?.id === session.user?.id} bind:value={form.role} options={(['viewer', 'operator', 'admin'] as const).map((r) => ({ value: r, label: r, description: t(`role.${r}`) }))} />{/snippet}</FormField>
			<p class="text-sm text-bad empty:hidden" role="alert">{formError}</p>
			<div class="mt-4 flex justify-end gap-2">
				<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
				<button type="submit" class="btn btn-primary">{t('action.save')}</button>
			</div>
		</form>
	{/snippet}
</Modal>

{#if invitations.length}
	<h2 class="mt-4 mb-2 font-semibold">{t('users.pending')}</h2>
	<DataTable label={t('users.pending')} columns={['Email', 'Role', t('col.actions')]} rows={invitations}>
		{#snippet cell(invitation, i)}
			{#if i === 0}{invitation.email}
			{:else if i === 1}<span class="capitalize">{invitation.role}</span>
			{:else}<IconButton icon="trash" label={t('action.delete')} onclick={() => withdraw(invitation)} danger />{/if}
		{/snippet}
	</DataTable>
{/if}

<Modal bind:this={inviteModal} title={t('users.invite')}>
	{#snippet children(close)}
		<form onsubmit={(e) => sendInvite(e, close)}>
			<FormField label="Email" help={t('users.inviteHelp')}>{#snippet children(a)}<input {...a} class="input" type="email" autocomplete="off" required bind:value={invite.email} />{/snippet}</FormField>
			<FormField label="Role">{#snippet children(a)}<Select {...a} bind:value={invite.role} options={(['viewer', 'operator', 'admin'] as const).map((r) => ({ value: r, label: r, description: t(`role.${r}`) }))} />{/snippet}</FormField>
			<p class="text-sm text-bad empty:hidden" role="alert">{inviteError}</p>
			<div class="mt-4 flex justify-end gap-2">
				<button type="button" class="btn" onclick={close}>{t('action.cancel')}</button>
				<button type="submit" class="btn btn-primary">{t('users.invite')}</button>
			</div>
		</form>
	{/snippet}
</Modal>

<ConfirmDialog bind:this={confirm} title={t(removing?.guest ? 'users.removeGuest' : 'action.delete')} message={t(removing?.guest ? 'users.removeGuestWarning' : 'confirm.delete', { name: removing?.email ?? '' })} confirmLabel={t(removing?.guest ? 'users.removeGuest' : 'action.delete')} onconfirm={remove} />

<ConfirmDialog bind:this={resetConfirm} title={t('users.mfaReset')} message={t('users.mfaReset.warning', { name: resetting?.email ?? '' })} confirmLabel={t('users.mfaReset')} onconfirm={resetTwoStep} />
