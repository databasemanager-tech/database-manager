import assert from 'node:assert/strict';
import { bounds, dateParams, emptyDate, inDate } from '../src/lib/daterange.ts';

const now = new Date(2026, 2, 3, 10, 0);
const at = (m: number, d: number, h = 12) => new Date(2026, m, d, h).toISOString();
assert.deepEqual(bounds({ ...emptyDate(), preset: '7d' }, now), ['2026-02-25', '2026-03-03']);
assert.ok(inDate(at(2, 3, 23), { ...emptyDate(), preset: 'today' }, now));
assert.ok(!inDate(at(2, 2, 23), { ...emptyDate(), preset: 'today' }, now));
assert.ok(inDate(at(0, 15, 0), { ...emptyDate(), preset: 'date', date: '2026-01-15' }, now));
assert.ok(inDate(at(0, 31), { ...emptyDate(), preset: 'range', from: '2026-01-01', to: '2026-01-31' }, now));
assert.ok(!inDate(at(1, 1), { ...emptyDate(), preset: 'range', from: '2026-01-01', to: '2026-01-31' }, now));
assert.ok(inDate(at(1, 1), { ...emptyDate(), preset: 'range', from: '2026-01-01' }, now));
assert.ok(inDate(at(1, 1), emptyDate(), now));
// In a chosen zone the day follows that zone, not this machine.
const instant = new Date('2026-03-03T18:00:00Z'); // 01:00 on the 4th in Jakarta
assert.deepEqual(bounds({ ...emptyDate(), preset: 'today' }, instant, 'Asia/Jakarta'), ['2026-03-04', '2026-03-04']);
assert.deepEqual(bounds({ ...emptyDate(), preset: 'today' }, instant, 'UTC'), ['2026-03-03', '2026-03-03']);
assert.ok(inDate('2026-03-03T18:00:00Z', { ...emptyDate(), preset: 'date', date: '2026-03-04' }, instant, 'Asia/Jakarta'));
assert.ok(!inDate('2026-03-03T18:00:00Z', { ...emptyDate(), preset: 'date', date: '2026-03-03' }, instant, 'Asia/Jakarta'));
assert.equal(dateParams({ ...emptyDate(), preset: 'date', date: '2026-03-04' }, 'Asia/Jakarta').get('from'), '2026-03-03T17:00:00.000Z');
assert.equal(dateParams({ ...emptyDate(), preset: 'date', date: '2026-03-04' }, 'Asia/Jakarta').get('to'), '2026-03-04T17:00:00.000Z');
console.log('daterange ok');
