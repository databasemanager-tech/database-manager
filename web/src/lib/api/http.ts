import { goto } from '$app/navigation';
import { resolve } from '$app/paths';
import { CONTENT_TYPE, GZIP_HEADER, HEADER, STREAM_CONTENT_TYPE, sealRequest, type Sealed } from '../e2ee.ts';
import type { Plan } from '../schedule.ts';
import type { Engine } from './index.ts';

/** `code` matches the server's error codes and is translated as `error.<code>`. */
export class ApiError extends Error {
	constructor(readonly code: string) {
		super(code);
	}
}

export type E2eeInfo = { required: boolean; public_key: string; fingerprint: string };

let encryption: Promise<E2eeInfo> | undefined;

/** Whether the server wants encrypted payloads, and the key to encrypt to. */
export function e2eeInfo(): Promise<E2eeInfo> {
	return (encryption ??= fetch('/api/e2ee')
		.then((response) => (response.ok ? (response.json() as Promise<E2eeInfo>) : Promise.reject(new ApiError('internal'))))
		.catch((error) => {
			encryption = undefined; // ask again next time
			throw error instanceof ApiError ? error : new ApiError('network');
		}));
}

type Raw = { status: number; data: any }; // eslint-disable-line @typescript-eslint/no-explicit-any

const parse = (body: string) => {
	try {
		return JSON.parse(body);
	} catch {
		return undefined;
	}
};

async function send(method: string, url: string, init: RequestInit): Promise<Response> {
	try {
		return await fetch(url, { ...init, method });
	} catch {
		throw new ApiError('network');
	}
}

async function plain(method: string, url: string, body: string): Promise<Raw> {
	const response = await send(method, url, {
		headers: { 'x-dbm-csrf': '1', ...(body ? { 'content-type': 'application/json' } : {}) },
		body: body || undefined
	});
	return { status: response.status, data: parse(await response.text()) };
}

/** Whether the last encrypted reply said the server reads compressed requests. */
let serverGzip = false;

async function encrypted(method: string, url: string, body: string, key: string): Promise<Raw> {
	// WebCrypto only exists on https and localhost.
	if (!window.isSecureContext) throw new ApiError('insecure_context');
	const sealed = await sealRequest(key, method, url, body, undefined, serverGzip);
	const response = await send(method, url, {
		headers: {
			'x-dbm-csrf': '1',
			[HEADER]: sealed.header,
			[GZIP_HEADER]: '1',
			...(sealed.body ? { 'content-type': CONTENT_TYPE } : {})
		},
		body: sealed.body
	});
	serverGzip = response.headers.has(GZIP_HEADER);
	return reply(sealed, response);
}

async function reply(sealed: Sealed, response: Response): Promise<Raw> {
	if (response.headers.get('content-type') === CONTENT_TYPE) {
		const opened = await sealed.open(await response.arrayBuffer()).catch(() => {
			throw new ApiError('e2ee_invalid');
		});
		return { status: opened.status, data: parse(opened.body) };
	}
	// Refused before decryption. Plain text is never accepted as success.
	if (response.ok) throw new ApiError('e2ee_invalid');
	return { status: response.status, data: parse(await response.text()) };
}

async function fail({ data }: Raw): Promise<never> {
	const code: string = data?.error ?? 'internal';
	// The setting or key changed while the app was open: fetch it again next time.
	if (code === 'e2ee_required' || code === 'e2ee_invalid') encryption = undefined;
	// The session ended while the app was open.
	if (code === 'unauthorized') await goto(resolve('login'), { invalidateAll: true });
	throw new ApiError(code);
}

export async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
	const config = await e2eeInfo();
	// Exactly what the browser will put on the request line: it is part of what gets signed.
	const target = new URL(`/api${path}`, location.origin);
	const url = target.pathname + target.search;
	const json = body ? JSON.stringify(body) : '';
	const raw = config.required
		? await encrypted(method, url, json, config.public_key)
		: await plain(method, url, json);

	if (raw.status >= 200 && raw.status < 300) return raw.data as T;
	return fail(raw);
}

/**
 * A response without an end (server events), one call of `onLine` per line, encrypted like every
 * other payload. Resolves when the server closes it; `EventSource` cannot send the encryption header.
 */
export async function openStream(path: string, onLine: (line: string) => void, signal: AbortSignal): Promise<void> {
	const config = await e2eeInfo();
	const url = `/api${path}`;
	if (config.required && !window.isSecureContext) throw new ApiError('insecure_context');
	const sealed = config.required ? await sealRequest(config.public_key, 'GET', url, '') : undefined;
	const response = await send('GET', url, { headers: sealed ? { [HEADER]: sealed.header } : {}, signal });

	const type = response.headers.get('content-type') ?? '';
	if (sealed ? type !== STREAM_CONTENT_TYPE : !response.ok) {
		await fail(sealed ? await reply(sealed, response) : { status: response.status, data: parse(await response.text()) });
	}

	const open = sealed?.stream();
	const decoder = new TextDecoder();
	let rest = '';
	const reader = response.body!.getReader();
	for (;;) {
		const { done, value } = await reader.read();
		if (done) return;
		rest += open ? (await open(value)).join('') : decoder.decode(value, { stream: true });
		const lines = rest.split('\n');
		rest = lines.pop()!;
		lines.forEach(onLine);
	}
}

export type Role = 'admin' | 'operator' | 'viewer';
export type User = { id: string; name: string; email: string; role: Role };
export type AuthState = { setup_required: boolean; user: User | null; turnstile_site_key: string | null; signup_enabled: boolean; reset_enabled: boolean; platform_admin: boolean; timezone: string; lang: 'id' | 'en' | null; appearance: '' | 'system' | 'light' | 'dark'; accent: '' | 'indigo' | 'emerald' | 'rose' | 'amber'; avatar: number | null; legal_url: string | null; sso_url: string | null; app_url: string | null; providers: ('google' | 'github')[]; two_step: boolean; mfa_step: 'setup' | 'verify' | null };
export type Profile = { job_title: string; phone: string; avatar: string | null };
export type Device = { id: string; current: boolean; created_at: string; seen_at: string | null; ip: string; user_agent: string };
/** What a plan costs, in US cents. */
export type Price = { plan: 'plus' | 'max' | 'starter'; usd_cents: number };
export type AddonKind = 'agent' | 'databases' | 'destinations' | 'users';
export type AddonPrice = { kind: AddonKind; usd_cents: number };
export type AddonInfo = { kind: AddonKind; unit: number; cap: number; held: number; usd_cents: number | null; until: string | null };
/** The plan picked on the landing page, kept until Settings has offered it. */
export const PLAN_KEY = 'dbm.plan';
export type PriceRow = { id: string } & Price;
export type PlatformTenant = { id: string; name: string; slug: string; plan: string; suspended: boolean; created_at: string; users: number; agents: number; databases: number };
export type Team = { id: string; name: string; role: string; home: boolean };
export type Teams = { active: string; teams: Team[]; invitations: { id: string; team: string; role: string }[]; unproven: boolean; can_create: boolean };
export type Branding = { name: string; logo: string | null };
export type Invitation = { id: string; email: string; role: string };
export type ApiToken = { id: string; name: string; owner: string; configure: boolean; created_at: string; expires_at: string; last_used_at: string | null };
export type Agent = { id: string; name: string; version: string; last_seen_at: string; online: boolean; fingerprint: string | null; key: string | null; outdated: boolean };
export type AuditEntry = { id: number; created_at: string; user_name: string; user_email: string; user_agent: string; action: string; target: string; ip: string; ok: boolean; tenant?: string | null };
export type AuditPage = { items: AuditEntry[]; next: number | null };

export type DbServer = { id: string; name: string; engine: Engine; agent_id: string; agent: string; host: string; port: number; username: string; ssl_mode: string | null; ssh_config_id: string | null; ssh: string | null };
export type SshConfig = { id: string; name: string; agent_id: string; agent: string; host: string; port: number; username: string; auth: 'password' | 'key'; used: number };
export type Destination = { id: string; name: string; kind: 's3' | 'sftp' | 'ftp' | 'smb'; agent_id: string; agent: string; endpoint: string; bucket: string; prefix: string; region: string | null; virtual_host: boolean | null; public_endpoint: string | null; username: string | null; lock_mode: '' | 'governance' | 'compliance'; lock_days: number };
export type Channel = { id: string; name: string; kind: 'telegram' | 'mattermost' | 'slack' | 'webhook' | 'email'; target: string; events: string[]; lang: 'id' | 'en'; last_error: string | null; last_sent_at: string | null };
export type Backup = Plan & { id: string; name: string; server_id: string; server: string; database_name: string; destination_id: string; destination: string; compression: string; level: number; next_run_at: string | null; base_id: string | null; base: string | null; restarts: number; restore_test: boolean; restore_tested_at: string | null; restore_test_ok: boolean | null; replica_ids: string[]; wal: boolean };
export type Snapshot = { id: string; server_name: string; database_name: string; destination: string; agent_id: string; object_key: string; size: number; sha256: string; compression: string; engine: Engine; storage: Destination['kind']; created_at: string; expires_at: string | null; parent_id: string | null; chain_started_at: string | null; verified_at: string | null; verify_failed_at: string | null; locked_until: string | null; copy_ids: string[]; copy_names: string[]; copy_failed: boolean[] };
export type JobKind = 'backup' | 'restore' | 'test_database' | 'test_destination' | 'test_ssh' | 'delete_snapshot' | 'presign_snapshot' | 'verify_snapshot' | 'copy_snapshot' | 'drop_slot';
export type JobStatus = 'pending' | 'running' | 'completed' | 'failed' | 'cancelled' | 'restarted';
export type Job = { id: string; kind: JobKind; status: JobStatus; target: string; agent: string; bytes: number; error: string | null; created_by: string; cancel_requested: boolean; created_at: string; started_at: string | null; finished_at: string | null };
export type JobLine = { id: number; level: string; message: string };
export type Recovery = { id: string; name: string; server: string; database_name: string; schedule: string | null; last_backup_at: string | null; age_secs: number | null; rpo_secs: number | null; backups: number; restores: number; last_restore_secs: number | null; avg_restore_secs: number | null; max_restore_secs: number | null; restore_test: boolean; restore_tested_at: string | null; restore_test_ok: boolean | null; rpo_target_mins: number | null; rto_target_mins: number | null };
export type Page<T> = { items: T[]; next: string | null };
export type Queued = { job_id: string };
export type Dashboard = {
	completed_24h: number;
	failed_24h: number;
	activity: { day: string; completed: number; failed: number }[];
	volumes: { name: string; bytes: number }[];
	agents: { name: string; online: boolean }[];
	jobs: { id: string; kind: JobKind; status: JobStatus; target: string; bytes: number; created_at: string }[];
	failing: { name: string; error: string | null }[];
};
