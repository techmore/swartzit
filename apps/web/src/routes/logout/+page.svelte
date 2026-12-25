<script>
  import { onMount } from 'svelte';
  import { SESSION_STORAGE_KEY, resetCurrentUser } from '#lib/session-store.js';
  let message = 'Signing out…', note = '';
  onMount(async () => {
    let token = '';
    try { token = localStorage.getItem(SESSION_STORAGE_KEY) ?? ''; } catch { token = ''; }
    // Always ask the server, which also clears the browser's session cookie.
    try {
      const response = await fetch('/api/sessions', { method: 'DELETE', headers: token ? { authorization: `Bearer ${token}` } : {} });
      if (token && !response.ok && response.status !== 400 && response.status !== 401) note = 'The session could not be revoked on the server, but it has been removed from this browser.';
    } catch {
      note = 'Swartzit could not be reached, so the session was only removed from this browser. It expires on its own within 30 days.';
    }
    try { localStorage.removeItem(SESSION_STORAGE_KEY); } catch { /* Nothing to forget when storage is unavailable. */ }
    resetCurrentUser();
    message = 'You are signed out.';
  });
</script>
<svelte:head><title>Signed out — Swartzit</title><meta name="robots" content="noindex" /></svelte:head>
<main id="main-content" class="auth"><h1 aria-live="polite">{message}</h1><p class="lede">Sign in again to keep reading.</p>{#if note}<p class="form-message" role="status">{note}</p>{/if}<p><a class="btn" href="/login">Sign in</a></p></main>
