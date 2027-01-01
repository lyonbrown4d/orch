const assert = require('node:assert/strict');
const { existsSync, readFileSync, writeFileSync } = require('node:fs');
const { test } = require('node:test');
const input = require('./value.cjs');

test('matches current input', async () => {
  if (existsSync('overlap.txt')) {
    await new Promise(resolve => setTimeout(resolve, 3000));
  }
  const actual = String(input);
  writeFileSync('observed.txt', actual);
  assert.equal(actual, readFileSync('expected.txt', 'utf8').trim());
});
