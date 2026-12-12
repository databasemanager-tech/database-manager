import { resolve } from '$app/paths';
import { request, type Teams } from './api/http.ts';

/** The teams of the signed-in account, shared by the menu and the profile page. */
export const teams = $state<{ mine?: Teams }>({});

export async function loadTeams() {
	teams.mine = await request<Teams>('GET', '/me/teams');
}

// Every tab shares the session: one that stayed on the old team would write into the new one.
const channel = new BroadcastChannel('dbm-team');
channel.onmessage = () => location.reload();

export async function switchTeam(id: string) {
	await request('POST', '/me/teams/active', { tenant_id: id });
	channel.postMessage(id);
	// A fresh load: nothing of the old team stays on screen or in memory.
	location.assign(resolve('/(app)'));
}
