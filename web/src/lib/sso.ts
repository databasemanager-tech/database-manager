/**
 * Central sign-in (see crates/server/src/oauth.rs). The app keeps a secret in this tab and sends
 * only its hash to the sign-in host, so the one-time code that comes back works here alone.
 */
const VERIFIER = 'dbm.sso.verifier';
const CHALLENGE = 'dbm.sso.challenge';

const hex = (bytes: Uint8Array) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');

/** The secret this tab already keeps, or a new one, and its SHA-256. */
export async function ownChallenge(): Promise<string> {
	let verifier = sessionStorage.getItem(VERIFIER);
	if (!verifier) {
		verifier = hex(crypto.getRandomValues(new Uint8Array(32)));
		sessionStorage.setItem(VERIFIER, verifier);
	}
	return hex(new Uint8Array(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(verifier))));
}

export const verifier = () => sessionStorage.getItem(VERIFIER) ?? '';
export const forgetVerifier = () => sessionStorage.removeItem(VERIFIER);

/** On the sign-in host: the challenge the app sent along, kept across a trip to a provider. */
export function keptChallenge(params: URLSearchParams): string {
	const given = params.get('challenge');
	if (given) sessionStorage.setItem(CHALLENGE, given);
	return given ?? sessionStorage.getItem(CHALLENGE) ?? '';
}
