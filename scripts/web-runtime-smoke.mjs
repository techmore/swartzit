import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { fileURLToPath } from 'node:url';

const webRoot = fileURLToPath(new URL('../apps/web/', import.meta.url));
const communities = [{ slug: 'general', name: 'Runtime endpoint fixture', description: 'Smoke fixture', post_count: 0 }];
const token = 'a'.repeat(64);
const authorization = `Bearer ${token}`;
const fixture = createServer((request, response) => {
  if (request.headers.authorization !== authorization) {
    response.writeHead(401, { 'content-type': 'application/json' });
    response.end(JSON.stringify({ error: 'Authentication required' }));
    return;
  }
  const path = new URL(request.url, 'http://fixture').pathname;
  const body = path === '/api/communities' ? communities
    : path === '/api/posts' ? { posts: [], has_more: false }
    : path === '/api/adsense/config' ? { enabled: false } : {};
  response.writeHead(200, { 'content-type': 'application/json' });
  response.end(JSON.stringify(body));
});
const listen = server => new Promise((resolve, reject) => {
  server.once('error', reject);
  server.listen(0, '127.0.0.1', resolve);
});
await listen(fixture);
const reservation = createServer();
await listen(reservation);
const webPort = reservation.address().port;
await new Promise(resolve => reservation.close(resolve));
const child = spawn(process.execPath, ['build/index.js'], {
  cwd: webRoot,
  env: { ...process.env, HOST: '127.0.0.1', PORT: String(webPort), API_URL: `http://127.0.0.1:${fixture.address().port}` },
  stdio: ['ignore', 'pipe', 'pipe']
});
let output = '';
child.stdout.on('data', data => output += data);
child.stderr.on('data', data => output += data);
const origin = `http://127.0.0.1:${webPort}`;
try {
  let ready = false;
  for (let attempt = 0; attempt < 40; attempt++) {
    try {
      const response = await fetch(`${origin}/api/communities`, { headers: { authorization }, signal: AbortSignal.timeout(1000) });
      assert.equal(response.status, 200);
      assert.deepEqual(await response.json(), communities);
      ready = true;
      break;
    } catch {
      if (child.exitCode !== null) throw new Error(`Web process exited: ${output}`);
      await new Promise(resolve => setTimeout(resolve, 100));
    }
  }
  assert.ok(ready, `Built app did not use runtime API_URL: ${output}`);
  const request = (path, headers = {}) => fetch(origin + path, { headers, redirect: 'manual', signal: AbortSignal.timeout(5000) });
  for (const path of ['/', '/communities', '/about', '/post/1', '/communities/__data.json']) {
    const response = await request(path);
    if (path.endsWith('__data.json')) assert.match((await response.json()).location, /^\/login/, `${path} is open`);
    else assert.match(`${response.status} ${response.headers.get('location')}`, /^303 \/login/, `${path} is open`);
  }
  assert.equal((await request('/api/communities')).status, 401);
  const signedIn = await request('/api/me', { authorization });
  const cookie = signedIn.headers.getSetCookie().find(value => value.startsWith('swartzit_session='))?.split(';')[0];
  assert.ok(cookie, 'A valid token did not start a page session');
  assert.equal((await request('/media/1', { cookie })).status, 200);
  assert.equal((await request('/api/communities', { cookie })).status, 200);
  for (const path of ['/login', '/signup', '/logout', '/privacy', '/terms']) {
    assert.equal((await request(path)).status, 200, `${path} needs an account`);
  }
  for (const path of ['/', '/communities', '/login', '/about']) {
    const response = await request(path, { cookie });
    assert.equal(response.status, 200, `${path} failed SSR`);
    assert.match(await response.text(), /swartzit/i);
  }
  console.log('Built web app honors runtime API_URL; pages require sign-in and render with a session.');
} finally {
  child.kill('SIGTERM');
  fixture.closeAllConnections();
  await new Promise(resolve => fixture.close(resolve));
}
