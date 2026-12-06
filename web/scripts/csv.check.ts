import assert from 'node:assert/strict';
import { csvCell, toCsv } from '../src/lib/csv.ts';

assert.equal(csvCell('plain'), '"plain"');
assert.equal(csvCell('say "hi", ok'), '"say ""hi"", ok"');
assert.equal(csvCell('=HYPERLINK("x")'), '"\'=HYPERLINK(""x"")"'); // formulas stay text
for (const lead of ['+1', '-1', '@sum', '\tx']) assert.ok(csvCell(lead).startsWith('"\''), lead);
assert.equal(csvCell(true), '"true"');
assert.equal(csvCell(7), '"7"');
assert.equal(csvCell('line\nbreak'), '"line\nbreak"');
assert.equal(toCsv([['a', 1], ['b', 2]]), '﻿"a","1"\r\n"b","2"\r\n');
console.log('csv ok');
