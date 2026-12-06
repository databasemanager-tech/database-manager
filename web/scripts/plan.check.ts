import assert from 'node:assert/strict';
import { messages } from '../src/lib/i18n/messages.ts';
import { span } from '../src/lib/span.ts';

// Minutes and days show in the largest whole unit, in either language.
assert.equal(span(1, 'minute', 'en'), '1 minute');
assert.equal(span(60, 'minute', 'en'), '1 hour');
assert.equal(span(90, 'minute', 'en'), '90 minutes');
assert.equal(span(1440, 'minute', 'en'), '1 day');
assert.equal(span(30, 'day', 'en'), '30 days');
assert.equal(span(365, 'day', 'en'), '1 year');
assert.equal(span(3 * 365, 'day', 'en'), '3 years');
assert.equal(span(3650, 'day', 'en'), '10 years');
assert.equal(span(400, 'day', 'en'), '400 days'); // not a whole number of years
assert.equal(span(1440, 'minute', 'id'), '1 hari');
assert.equal(span(10 * 365, 'day', 'id'), '10 tahun');

// Every text the plan card can ask for exists, in both languages, and is not empty.
const features = ['incremental', 'gfs', 'ssh_tunnel', 'alerts', 'email_alerts', 'download_links', 'audit_export'];
const keys = [
	'plan.title', 'plan.current', 'plan.usage', 'plan.interval', 'plan.retention', 'plan.audit',
	'plan.features', 'plan.included', 'plan.notIncluded',
	...['agents', 'databases', 'destinations', 'users'].map((k) => `plan.${k}`),
	...['lite', 'plus', 'max'].map((k) => `plan.name.${k}`),
	...features.map((k) => `plan.feature.${k}`),
];
for (const key of keys) {
	const pair = (messages as Record<string, [string, string]>)[key];
	assert.ok(pair, `missing ${key}`);
	for (const text of pair) assert.ok(text.trim().length > 0, `empty ${key}`);
}
// A state is told in words, so the two cannot read alike.
assert.notEqual(messages['plan.included'][1], messages['plan.notIncluded'][1]);
assert.notEqual(messages['plan.included'][0], messages['plan.notIncluded'][0]);
console.log('plan ok');
