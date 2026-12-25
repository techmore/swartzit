import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { inviteCode, inviteLink, inviteStatus } from './invite-link.mjs';

const code = 'ab'.repeat(20);

test('an invite link keeps its code out of the request', () => {
  const link = new URL(inviteLink('https://example.test', code));
  assert.equal(link.pathname + link.search, '/signup');
  assert.equal(inviteCode(link.hash), code);
});

test('a code or a whole link can be pasted', () => {
  assert.equal(inviteCode(` ${code}\n`), code);
  assert.equal(inviteCode(inviteLink('https://example.test', code)), code);
  for (const empty of [undefined, null, '', '#', '#other=1']) assert.equal(inviteCode(empty), '');
});

test('the referrer policy lets the sign-up form post to its own site', () => {
  const page = readFileSync(new URL('../app.html', import.meta.url), 'utf8');
  assert.match(page, /<meta name="referrer" content="same-origin" \/>/);
});

test('invite status covers waiting, used and expired', () => {
  assert.equal(inviteStatus({ used_at: null, expired: false }), 'Waiting');
  assert.equal(inviteStatus({ used_at: null, expired: true }), 'Expired');
  assert.equal(inviteStatus({ used_at: 'x', used_by: 'alice', expired: false }), 'Used by u/alice');
});
