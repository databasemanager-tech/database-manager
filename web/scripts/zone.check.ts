import assert from 'node:assert/strict';
import { addDays, dayIn, instantToWall, startOfDay, wallToInstant } from '../src/lib/zone.ts';

// Jakarta is UTC+7 all year.
assert.equal(dayIn(new Date('2026-01-31T18:00:00Z'), 'Asia/Jakarta'), '2026-02-01');
assert.equal(dayIn(new Date('2026-01-31T18:00:00Z'), 'UTC'), '2026-01-31');
assert.equal(startOfDay('2026-02-01', 0, 'Asia/Jakarta').toISOString(), '2026-01-31T17:00:00.000Z');
assert.equal(startOfDay('2026-02-01', 1, 'Asia/Jakarta').toISOString(), '2026-02-01T17:00:00.000Z');
// Clock changes: New York is UTC-5 in winter, UTC-4 in summer; the day is 23 hours long on 2026-03-08.
assert.equal(startOfDay('2026-03-08', 0, 'America/New_York').toISOString(), '2026-03-08T05:00:00.000Z');
assert.equal(startOfDay('2026-03-08', 1, 'America/New_York').toISOString(), '2026-03-09T04:00:00.000Z');
assert.equal(addDays('2026-02-28', 1), '2026-03-01');
assert.equal(addDays('2026-03-01', -1), '2026-02-28');
// A wall time and back.
const at = wallToInstant('2026-07-04T09:30:15', 'Asia/Jakarta');
assert.equal(at.toISOString(), '2026-07-04T02:30:15.000Z');
assert.equal(instantToWall(at.toISOString(), 0, 'Asia/Jakarta'), '2026-07-04T09:30:15');
assert.equal(instantToWall(at.toISOString(), 60, 'Asia/Jakarta'), '2026-07-04T09:31:15');
assert.ok(Number.isNaN(wallToInstant('not a date', 'UTC').getTime()));
console.log('zone ok');
