import { createHash } from 'node:crypto';
import { apiUrl } from '#lib/server/api-url.mjs';

// Every request needs a signed-in session unless it is listed here. Keep this
// an allowlist, so new pages and endpoints require sign-in without extra work.
// Built assets and files in static/ are served before this check runs.
const PUBLIC_REQUESTS = new Set([
  'GET /login',
  'GET /logout',
  'GET /signup',
  'POST /signup',
  // Linked from sign-up here and in companion apps, before there is an account.
  'GET /privacy',
  'GET /terms',
  'POST /api/accounts',
  'POST /api/sessions',
  'DELETE /api/sessions'
]);

// Page loads and media cannot send the API's bearer token, so the browser also
// holds it in an HttpOnly cookie.
export const SESSION_COOKIE = 'swartzit_session';
const COOKIE_MAX_AGE = 60 * 60 * 24 * 30; // The API's session lifetime.
const CHECK_MS = 10_000;
const MAX_CHECKED = 1_000;
const TOKEN = /^[a-f\d]{64}$/i;
const checked = new Map();

export function isPublicRequest(method, pathname) {
  return PUBLIC_REQUESTS.has(`${method === 'HEAD' ? 'GET' : method} ${pathname}`);
}

/** The presented session token; an explicit header wins over the cookie. */
export function requestToken(request, cookies) {
  const authorization = request.headers.get('authorization');
  const token = authorization === null
    ? cookies.get(SESSION_COOKIE) ?? ''
    : authorization.startsWith('Bearer ') ? authorization.slice(7) : '';
  return TOKEN.test(token) ? token : '';
}

const cacheKey = token => createHash('sha256').update(token).digest('hex');

/** Asks the API whether the token is current. Throws when the API cannot say. */
export async function sessionIsValid(token, fetchImpl = fetch, now = Date.now()) {
  if (!token) return false;
  const key = cacheKey(token);
  if (checked.get(key) > now) return true;
  checked.delete(key);
  const response = await fetchImpl(new URL('/api/me', apiUrl()), {
    headers: { authorization: `Bearer ${token}` },
    redirect: 'error',
    signal: AbortSignal.timeout(5000)
  });
  await response.body?.cancel();
  if (response.status === 401) return false;
  if (!response.ok) throw new Error(`Session check failed: HTTP ${response.status}`);
  if (checked.size >= MAX_CHECKED) checked.delete(checked.keys().next().value);
  checked.set(key, now + CHECK_MS);
  return true;
}

export function forgetSession({ request, cookies }, token) {
  if (token) checked.delete(cacheKey(token));
  cookies.delete(SESSION_COOKIE, cookieOptions(request));
}

// The edge reports the visitor's scheme. `url.protocol` follows ORIGIN, which
// may differ from a plain-HTTP LAN or onion address where a Secure cookie would
// be dropped and nobody could stay signed in.
const cookieOptions = request => ({
  path: '/', sameSite: 'lax', httpOnly: true,
  secure: (request.headers.get('x-forwarded-proto') ?? '').split(',')[0].trim() === 'https'
});

/** Keeps the cookie in step with a token that was accepted from the header. */
export function rememberSession({ request, cookies }, token) {
  if (cookies.get(SESSION_COOKIE) === token) return;
  cookies.set(SESSION_COOKIE, token, { ...cookieOptions(request), maxAge: COOKIE_MAX_AGE });
}

/** Page visits go to the sign-in form; data and media requests get a 401. */
export function wantsPage({ request, url, isDataRequest }) {
  if (isDataRequest) return true;
  if (!['GET', 'HEAD'].includes(request.method) || url.pathname.startsWith('/api/')) return false;
  const destination = request.headers.get('sec-fetch-dest');
  if (destination) return destination === 'document';
  const accept = request.headers.get('accept') ?? '*/*';
  return accept === '*/*' || accept.includes('text/html');
}
