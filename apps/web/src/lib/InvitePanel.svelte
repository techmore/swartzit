<script>
  import { onMount } from 'svelte';
  import { inviteLink, inviteStatus } from '#lib/invite-link.mjs';
  let { api } = $props();
  let invites = $state([]), note = $state(''), link = $state(''), message = $state(''), busy = $state(false);
  const day = value => new Date(value).toLocaleDateString(undefined, { dateStyle: 'medium' });

  async function load() {
    try { invites = await api('invites'); } catch (e) { message = e.message; }
  }
  onMount(load);
  async function create(event) {
    event.preventDefault(); busy = true; message = ''; link = '';
    try {
      const invite = await api('invites', 'POST', { note });
      link = inviteLink(location.origin, invite.code); note = '';
      await load();
    } catch (e) { message = e.message; } finally { busy = false; }
  }
  async function copy() {
    try { await navigator.clipboard.writeText(link); message = 'Link copied.'; }
    catch { message = 'Select the link and copy it.'; }
  }
  async function withdraw(invite) {
    if (!window.confirm('Withdraw this invite? Its link will stop working.')) return;
    busy = true; message = '';
    try { await api('invites/' + invite.id, 'DELETE'); link = ''; await load(); }
    catch (e) { message = e.message; } finally { busy = false; }
  }
</script>

<section class="panel" aria-labelledby="invites-heading">
  <h3 id="invites-heading">Invites</h3>
  <p class="muted">New accounts need an invite. Each link creates one account and works for 7 days.</p>
  <form class="admin-toolbar" onsubmit={create}>
    <input aria-label="Who the invite is for (optional)" placeholder="Who is it for? (optional)" bind:value={note} maxlength="100" />
    <button type="submit" disabled={busy}>Create invite</button>
  </form>
  {#if link}
    <div class="invite-link">
      <label for="invite-link">Send this link. It is shown only once.</label>
      <div><input id="invite-link" readonly value={link} onfocus={event => event.currentTarget.select()} /><button type="button" onclick={copy}>Copy link</button></div>
    </div>
  {/if}
  {#if message}<p class="form-message" role="status">{message}</p>{/if}
  {#if invites.length}
    <div class="table-wrap"><table><thead><tr><th>For</th><th>Status</th><th>Created</th><th>Expires</th><th>Action</th></tr></thead><tbody>
      {#each invites as invite (invite.id)}<tr><td>{invite.note || '—'}</td><td><span class="badge">{inviteStatus(invite)}</span></td><td>{day(invite.created_at)}</td><td>{day(invite.expires_at)}</td><td>{#if !invite.used_at}<button type="button" class="danger" disabled={busy} onclick={() => withdraw(invite)}>Withdraw</button>{/if}</td></tr>{/each}
    </tbody></table></div>
  {/if}
</section>

<style>
  .panel { margin-bottom: 20px; }
  .invite-link { display: grid; gap: 6px; margin: 12px 0; }
  .invite-link label { font-weight: 650; color: var(--heading); font-size: .85rem; }
  .invite-link div { display: flex; gap: 8px; }
  .invite-link input { flex: 1; min-width: 0; }
</style>
