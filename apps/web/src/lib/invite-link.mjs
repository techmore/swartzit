// The code travels in the fragment, which browsers never send to a server, so
// it stays out of access logs and referrers.
export function inviteLink(origin, code) {
  return `${origin}/signup#invite=${encodeURIComponent(code)}`;
}

/** The invite code from a link's fragment, or from a whole link pasted in. */
export function inviteCode(value) {
  const text = String(value ?? '').trim();
  const at = text.indexOf('#');
  if (at === -1) return text;
  return (new URLSearchParams(text.slice(at + 1)).get('invite') ?? '').trim();
}

/** What an administrator sees next to an invite. */
export function inviteStatus(invite) {
  if (invite.used_at) return invite.used_by ? `Used by u/${invite.used_by}` : 'Used';
  return invite.expired ? 'Expired' : 'Waiting';
}
