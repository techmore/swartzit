<script>
  import { onMount } from 'svelte';
  import { safeNextPath, signIn, startWebSession, storeSessionToken } from '#lib/auth-session.mjs';
  import { readSessionToken } from '#lib/session-store.js';
  let handle = '', password = '', message = '', error = '', busy = false, next = '/', visible = false;
  const blocked = 'Signed in, but this browser blocks cookies, so the session could not be kept. Allow cookies for this site and try again.';
  onMount(async () => {
    next = safeNextPath(location.search);
    if (new URLSearchParams(location.search).has('created')) { message = 'Account created. Sign in with your new password.'; return; }
    // A browser that is already signed in continues without a second prompt.
    if (await startWebSession(readSessionToken()) === 'ready') window.location.replace(next);
  });
  async function submit(event) {
    event.preventDefault();
    if (busy) return;
    error = ''; message = ''; busy = true;
    try {
      const result = await signIn({ handle, password });
      if (!result.ok) { error = result.error; return; }
      if (!storeSessionToken(result.token)) {
        error = 'Signed in, but this browser blocks site storage, so the session could not be kept. Allow storage for this site and try again.';
        return;
      }
      if (await startWebSession(result.token) !== 'ready') { error = blocked; return; }
      window.location.assign(next);
    } finally { busy = false; }
  }
</script>
<svelte:head><title>Sign in — Swartzit</title></svelte:head>
<main id="main-content" class="auth">
  <p class="eyebrow">Welcome back</p><h1>Sign in</h1>
  <p class="lede">Sign in to read and take part.</p>
  {#if message}<p class="form-message" role="status">{message}</p>{/if}
  <form onsubmit={submit} aria-busy={busy} aria-describedby={error ? 'login-error' : undefined}>
    <label>Handle<input id="login-username" name="username" bind:value={handle} autocomplete="username" autocapitalize="none" spellcheck="false" required disabled={busy} /></label>
    <div class="field">
      <div class="label-row"><label for="login-password">Password</label><button type="button" class="link-button" aria-pressed={visible} onclick={() => visible = !visible}>{visible ? 'Hide' : 'Show'}</button></div>
      <input id="login-password" name="password" type={visible ? 'text' : 'password'} bind:value={password} autocomplete="current-password" required disabled={busy} />
    </div>
    {#if error}<p id="login-error" class="form-error" role="alert">{error}</p>{/if}
    <button type="submit" class="btn-block" disabled={busy}>{busy ? 'Signing in…' : 'Sign in'}</button>
  </form>
  <p class="switch">Have an invite? <a href={next === '/' ? '/signup' : `/signup?next=${encodeURIComponent(next)}`}>Create an account</a>.</p>
</main>
<style>
  .label-row { display: flex; justify-content: space-between; align-items: baseline; }
  .link-button { font-size: .85rem; }
</style>
