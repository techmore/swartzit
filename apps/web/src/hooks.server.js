import { redirect } from '@sveltejs/kit';
import { loginHref } from '#lib/auth-session.mjs';
import { apiUrl } from '#lib/server/api-url.mjs';
import { bibleMode, viewerMode, MODE_COOKIE } from '#lib/server/bible-mode.mjs';
import {
  forgetSession, isPublicRequest, rememberSession, requestToken, sessionIsValid, wantsPage
} from '#lib/server/web-session.mjs';

export async function handle({ event, resolve }) {
  const { request, url, cookies } = event;
  const token = requestToken(request, cookies);
  const signingOut = request.method === 'DELETE' && url.pathname === '/api/sessions';
  if (signingOut) forgetSession(event, token);
  if (isPublicRequest(request.method, url.pathname)) {
    // Only sign-out acts on a session here; public pages render without one.
    if (signingOut) event.locals.sessionToken = token;
    return resolve(event);
  }

  let valid;
  try {
    valid = await sessionIsValid(token);
  } catch {
    return Response.json({ error: 'Swartzit is temporarily unavailable. Please try again.' }, { status: 503 });
  }
  if (!valid) {
    if (wantsPage(event)) redirect(303, loginHref(url.pathname + url.search));
    return Response.json({ error: 'Authentication required' }, { status: 401, headers: { 'cache-control': 'no-store' } });
  }
  event.locals.sessionToken = token;
  if (!event.isSubRequest) rememberSession(event, token);

  // API proxy and media routes do not render HTML.
  if (url.pathname.startsWith('/api/')) return resolve(event);
  const authorized = (input, init) => fetch(input, { ...init, headers: { authorization: `Bearer ${token}` } });
  const bible = viewerMode(await bibleMode(authorized), cookies.get(MODE_COOKIE));
  event.locals.bible = bible;
  const response = await resolve(event, bible.enabled ? {
    transformPageChunk: ({ html }) => html.replace('<html lang="en">', '<html lang="en" data-mode="reformed">')
  } : undefined);
  // Shared caches must not keep a copy of something that needs a session, and a
  // browser must check again before showing a page after sign-out.
  const caching = response.headers.get('cache-control') ?? 'private, no-cache';
  response.headers.set('cache-control', caching.replace(/^public/, 'private'));
  return response;
}

// Server-side loads call the API directly; pass the visitor's session along,
// and only to the API.
export async function handleFetch({ event, request, fetch }) {
  const token = event.locals.sessionToken;
  if (token && new URL(request.url).origin === new URL(apiUrl()).origin && !request.headers.has('authorization')) {
    request.headers.set('authorization', `Bearer ${token}`);
  }
  return fetch(request);
}
