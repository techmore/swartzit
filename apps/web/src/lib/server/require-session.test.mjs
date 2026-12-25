import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { handle, handleFetch } from '../../hooks.server.js';
import { startWebSession } from '../auth-session.mjs';

const routesDir = fileURLToPath(new URL('../../routes', import.meta.url));
const live = 'a'.repeat(64);
const expired = 'b'.repeat(64);

const api = createServer((request, response) => {
  const known = request.headers.authorization === `Bearer ${live}`;
  response.writeHead(known ? 200 : 401, { 'content-type': 'application/json' });
  response.end(JSON.stringify(known ? { handle: 'owner' } : { error: 'Authentication required' }));
});
test.before(async () => {
  await new Promise(resolve => api.listen(0, '127.0.0.1', resolve));
  process.env.API_URL = `http://127.0.0.1:${api.address().port}`;
});
test.after(() => { api.closeAllConnections(); api.close(); });

function eventFor(method, pathname, { cookie, headers = {}, isDataRequest = false } = {}) {
  const jar = new Map(cookie ? [['swartzit_session', cookie]] : []);
  const set = [];
  const url = new URL(pathname, 'https://swartzit.example');
  return {
    url, isDataRequest, isSubRequest: false, locals: {}, set,
    request: new Request(url, { method, headers }),
    cookies: {
      get: name => jar.get(name),
      set: (name, value, options) => { jar.set(name, value); set.push({ name, value, options }); },
      delete: name => { jar.delete(name); set.push({ name, value: '' }); }
    }
  };
}
/** 'open' when the request reaches its route, otherwise what the visitor gets. */
async function visit(event) {
  let reached = false;
  try {
    const response = await handle({ event, resolve: async () => { reached = true; return new Response('ok', { headers: { 'cache-control': 'public, max-age=60' } }); } });
    return { result: reached ? 'open' : String(response.status), response };
  } catch (thrown) {
    if (!thrown.location) throw thrown;
    return { result: `${thrown.status} ${thrown.location}` };
  }
}

/** Every page and endpoint in src/routes, so new ones are covered. */
function routeTable() {
  const requests = [];
  for (const file of readdirSync(routesDir, { recursive: true })) {
    const name = path.basename(file);
    if (!/^\+(page\.svelte|page\.server\.js|server\.js)$/.test(name)) continue;
    const pathname = '/' + path.dirname(file).replace(/^\.$/, '').replace(/\[\.\.\.\w+\]/g, 'posts').replace(/\[\w+\]/g, '1');
    const source = readFileSync(path.join(routesDir, file), 'utf8');
    if (name === '+page.svelte') requests.push(['GET', pathname]);
    else if (name === '+page.server.js') { if (/export const actions/.test(source)) requests.push(['POST', pathname]); }
    else for (const [, method] of source.matchAll(/export (?:async function|const) (GET|POST|PUT|PATCH|DELETE)\b/g)) requests.push([method, pathname]);
  }
  return requests;
}

test('every route needs a session except the allowlist', async () => {
  const table = [...routeTable(), ['POST', '/api/accounts'], ['POST', '/api/sessions'], ['DELETE', '/api/sessions'], ['GET', '/api/sessions'], ['GET', '/not-a-route']];
  assert.ok(table.length > 35, `found only ${table.length} routes`);
  for (const cookie of [undefined, expired, 'not-a-token']) {
    const open = [];
    for (const [method, pathname] of table) {
      const { result } = await visit(eventFor(method, pathname, { cookie }));
      if (result === 'open') open.push(`${method} ${pathname}`);
      else assert.match(result, /^(401|303 \/login(\?next=.*)?)$/, `${method} ${pathname}`);
    }
    assert.deepEqual(open.sort(), [
      'DELETE /api/sessions', 'GET /login', 'GET /logout', 'GET /privacy', 'GET /signup', 'GET /terms',
      'POST /api/accounts', 'POST /api/sessions', 'POST /signup'
    ]);
  }
});

test('pages go to sign-in and come back; data and media get a 401', async () => {
  assert.equal((await visit(eventFor('GET', '/post/abc?x=1', { headers: { accept: 'text/html' } }))).result, '303 /login?next=%2Fpost%2Fabc%3Fx%3D1');
  assert.equal((await visit(eventFor('GET', '/communities', { isDataRequest: true }))).result, '303 /login?next=%2Fcommunities');
  assert.equal((await visit(eventFor('GET', '/api/posts', { headers: { accept: 'text/html' } }))).result, '401');
  assert.equal((await visit(eventFor('GET', '/media/1', { headers: { accept: 'image/webp,*/*;q=0.8' } }))).result, '401');
  assert.equal((await visit(eventFor('GET', '/bible/data/library', { headers: { accept: 'application/json' } }))).result, '401');
});

test('a session opens every route from the cookie or the header', async () => {
  for (const [method, pathname] of routeTable()) {
    assert.equal((await visit(eventFor(method, pathname, { cookie: live }))).result, 'open', `${method} ${pathname}`);
  }
  const { result, response } = await visit(eventFor('GET', '/media/1', { cookie: live }));
  assert.equal(result, 'open');
  assert.equal(response.headers.get('cache-control'), 'private, max-age=60');
});

test('a token sent in the header becomes the session cookie', async () => {
  const authorization = `Bearer ${live}`;
  const plain = eventFor('GET', '/api/me', { headers: { authorization } });
  assert.equal((await visit(plain)).result, 'open');
  assert.equal(plain.set[0].value, live);
  assert.deepEqual([plain.set[0].options.httpOnly, plain.set[0].options.sameSite, plain.set[0].options.secure], [true, 'lax', false]);
  const secure = eventFor('GET', '/api/me', { headers: { authorization, 'x-forwarded-proto': 'https' } });
  await visit(secure);
  assert.equal(secure.set[0].options.secure, true);
  const rejected = eventFor('GET', '/api/me', { cookie: live, headers: { authorization: `Bearer ${expired}` } });
  assert.equal((await visit(rejected)).result, '401');
  assert.deepEqual(rejected.set, []);
  const signOut = eventFor('DELETE', '/api/sessions', { cookie: live });
  await visit(signOut);
  assert.equal(signOut.set[0].value, '');
  assert.equal(signOut.locals.sessionToken, live);
});

test('an unreachable API is reported instead of sending people to sign in', async () => {
  const configured = process.env.API_URL;
  process.env.API_URL = 'http://127.0.0.1:1';
  try { assert.equal((await visit(eventFor('GET', '/', { cookie: 'c'.repeat(64) }))).result, '503'); }
  finally { process.env.API_URL = configured; }
});

test('server-side requests carry the session to the API only', async () => {
  const event = { locals: { sessionToken: live } };
  const sent = async url => handleFetch({ event, request: new Request(url), fetch: async request => request.headers.get('authorization') });
  assert.equal(await sent(`${process.env.API_URL}/media/1`), `Bearer ${live}`);
  assert.equal(await sent('https://api.fxtwitter.com/2/profile/someone'), null);
});

test('the sign-in page only continues once the cookie works', async () => {
  const answers = (...statuses) => async () => new Response('{}', { status: statuses.shift() });
  assert.equal(await startWebSession(live, { fetch: answers(200, 200) }), 'ready');
  assert.equal(await startWebSession(live, { fetch: answers(200, 401) }), 'blocked');
  assert.equal(await startWebSession(live, { fetch: answers(401) }), 'invalid');
  assert.equal(await startWebSession('', { fetch: answers() }), 'invalid');
});
