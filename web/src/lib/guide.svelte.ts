// The steps of the guide page and of the on-screen tour, in the order a new team does them.
import type { IconName } from '#lib/components/Icon.svelte';

export const steps = [
	{ key: 'agent', path: 'agents', icon: 'server', shot: true },
	{ key: 'database', path: 'databases', icon: 'database', shot: true },
	{ key: 'destination', path: 'destinations', icon: 'cloud', shot: true },
	{ key: 'backup', path: 'backups', icon: 'calendar', shot: true },
	{ key: 'monitor', path: 'jobs', icon: 'list', shot: true },
	{ key: 'restore', path: 'snapshots', icon: 'archive', shot: true },
	{ key: 'alert', path: 'notifications', icon: 'bell', shot: false },
	{ key: 'ai', path: 'profile', icon: 'key', shot: true }
] as const satisfies readonly { key: string; path: string; icon: IconName; shot: boolean }[];

/** The step the tour is showing, or `null` when it is closed. */
export const tour = $state<{ step: number | null }>({ step: null });
