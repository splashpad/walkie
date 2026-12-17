'use strict';
let csrf = '', state = null, noticeTimer = 0;
const $ = id => document.getElementById(id);
const clearNotice = () => {
  clearTimeout(noticeTimer);
  noticeTimer = 0;
  const el = $('notice');
  el.textContent = '';
  el.classList.remove('is-error');
};
const notice = (text, isError = false) => {
  clearTimeout(noticeTimer);
  noticeTimer = 0;
  const el = $('notice');
  el.classList.toggle('is-error', Boolean(isError && text));
  el.textContent = text || '';
  if (text) noticeTimer = setTimeout(clearNotice, 5000);
};
const node = (tag, text, className) => {
  const n = document.createElement(tag);
  if (text !== undefined) n.textContent = text;
  if (className) n.className = className;
  return n;
};
function signedOut() {
  csrf = '';
  state = null;
  $('dashboard').hidden = true;
  $('login').hidden = false;
  $('new-invite').hidden = true;
  $('invite-phrase').textContent = '';
  for (const id of ['channel-list', 'member-list', 'invite-list', 'message-list', 'stats']) $(id).replaceChildren();
}
async function api(path, data) {
  const headers = {};
  if (data !== undefined) {
    headers['Content-Type'] = 'application/json';
    if (csrf) headers['X-CSRF-Token'] = csrf;
  }
  const r = await fetch('/admin/api/' + path, {
    method: data === undefined ? 'GET' : 'POST',
    headers,
    credentials: 'same-origin',
    cache: 'no-store',
    body: data === undefined ? undefined : JSON.stringify(data)
  });
  const value = await r.json();
  if (!r.ok) {
    if (r.status === 401) signedOut();
    throw new Error(value.error || 'Request failed');
  }
  return value;
}
async function action(btn, work, after) {
  btn.disabled = true;
  try {
    await work();
  } catch (e) {
    notice(e.message, true);
  } finally {
    btn.disabled = false;
    if (after) after();
  }
}
const button = (label, fn, className = 'secondary') => {
  const b = node('button', label, className);
  b.type = 'button';
  b.addEventListener('click', () => action(b, fn));
  return b;
};
const date = value => value ? new Date(value * 1000).toLocaleString() : 'Legacy invitation';
const sortChannels = list => list
  .map((channel, index) => ({ channel, index }))
  .sort((a, b) => (a.channel.position - b.channel.position) || (a.index - b.index))
  .map(entry => entry.channel);

async function refresh() {
  state = await api('state');
  $('login').hidden = true;
  $('dashboard').hidden = false;
  render();
}

function renderChannelRow(c) {
  const form = node('form', undefined, 'card channel' + (c.archived ? ' archived' : ''));
  const savedName = c.name;
  const savedPosition = c.position;

  const kindLabel = c.archived
    ? (c.kind === 'voice' ? 'ARCHIVED · VOICE' : 'ARCHIVED · TEXT')
    : (c.kind === 'voice' ? 'VOICE' : '# TEXT');
  const kindClass = 'kind ' + (c.archived ? 'kind-archived' : (c.kind === 'voice' ? 'kind-voice' : 'kind-text'));

  const name = node('input');
  name.value = savedName;
  name.maxLength = 32;
  name.required = true;
  name.setAttribute('aria-label', 'Name for ' + savedName);

  const order = node('input');
  order.type = 'number';
  order.min = '0';
  order.max = '10000';
  order.value = String(savedPosition);
  order.required = true;
  order.setAttribute('aria-label', 'Order for ' + savedName);

  const nameLabel = node('label', 'Name');
  nameLabel.append(name);
  const orderLabel = node('label', 'Order');
  orderLabel.append(order);

  const actions = node('div', undefined, 'actions');
  const save = node('button');
  save.type = 'submit';

  const isDirty = () => name.value !== savedName || order.value === '' || Number(order.value) !== savedPosition;
  const syncDirty = () => {
    const dirty = isDirty();
    form.classList.toggle('dirty', dirty);
    save.disabled = !dirty;
    save.className = dirty ? 'save-btn' : ('save-btn clean' + (c.archived ? ' archived-state' : ''));
    save.textContent = dirty ? 'Save' : (c.archived ? 'Archived' : 'Saved');
  };
  syncDirty();

  name.addEventListener('input', syncDirty);
  name.addEventListener('change', syncDirty);
  order.addEventListener('input', syncDirty);
  order.addEventListener('change', syncDirty);

  actions.append(save, button(c.archived ? 'Restore' : 'Archive', async () => {
    if (!c.archived && !confirm('Archive ' + c.name + '? History is kept.')) return;
    await api('channels/update', { id: c.id, archived: !c.archived });
    await refresh();
    notice(c.archived ? 'Channel restored.' : 'Channel archived.');
  }));

  form.append(node('span', kindLabel, kindClass), nameLabel, orderLabel, actions);
  form.addEventListener('submit', e => {
    e.preventDefault();
    if (!isDirty()) return;
    action(save, async () => {
      await api('channels/update', { id: c.id, name: name.value, position: Number(order.value) });
      await refresh();
      notice('Channel saved.');
    }, syncDirty);
  });
  return form;
}

function render() {
  const channels = state.channels;
  const active = sortChannels(channels.filter(c => !c.archived));
  const archived = sortChannels(channels.filter(c => c.archived));
  const orderedChannels = [...active, ...archived];
  const voiceReady = Boolean(state.voice_configured);

  const statCount = (value, label) => {
    const stat = node('div', undefined, 'stat');
    stat.append(node('strong', String(value)), node('span', label));
    return stat;
  };
  const voiceStat = node('div', undefined, 'stat');
  const voiceStrong = node('strong', undefined, voiceReady ? 'stat-status' : 'stat-status off');
  const voiceDot = node('span', undefined, 'status-dot ' + (voiceReady ? 'ready' : 'off'));
  voiceDot.setAttribute('aria-hidden', 'true');
  voiceStrong.append(voiceDot, document.createTextNode(voiceReady ? 'Ready' : 'Not configured'));
  voiceStat.append(voiceStrong, node('span', 'peer voice'));

  $('stats').replaceChildren(
    statCount(active.length, 'active channels'),
    statCount(state.members.filter(m => !m.revoked).length, 'approved people'),
    voiceStat
  );

  const channelNodes = active.map(renderChannelRow);
  if (archived.length) {
    channelNodes.push(node('h3', 'ARCHIVED (' + archived.length + ')', 'list-divider'));
    channelNodes.push(...archived.map(renderChannelRow));
  }
  $('channel-list').replaceChildren(...channelNodes);

  $('member-list').replaceChildren(...state.members.map(m => {
    const row = node('div', undefined, 'card row');
    const info = node('div', undefined, 'body');
    info.append(node('strong', m.name), node('p', m.revoked ? 'Access removed' : m.role === 'admin' ? 'Server owner' : 'Member', 'muted'));
    row.append(info);
    if (m.id !== 'parent' && !m.revoked) {
      row.append(button('Remove access', async () => {
        if (!confirm('Remove access for ' + m.name + '? They will need a new invitation.')) return;
        await api('revoke', { member_id: m.id });
        await refresh();
        notice('Member access removed.');
      }, 'danger'));
    }
    return row;
  }));

  $('invite-list').replaceChildren(...state.invites.map(i => {
    const status = i.used ? 'Used' : i.revoked ? 'Revoked' : i.expires_at && i.expires_at <= Date.now() / 1000 ? 'Expired' : 'Available';
    const row = node('div', undefined, 'card row');
    const info = node('div');
    info.append(node('strong', 'Invitation ' + i.id + ' · ' + status), node('p', i.expires_at ? 'Expires ' + date(i.expires_at) : 'Legacy code · no expiry', 'muted small'));
    row.append(info);
    if (status === 'Available') {
      row.append(button('Revoke', async () => {
        await api('revoke-invite', { id: i.id });
        await refresh();
        notice('Invitation revoked.');
      }));
    }
    return row;
  }));

  const selected = $('message-channel').value;
  const all = node('option', 'All channels');
  all.value = '';
  $('message-channel').replaceChildren(all, ...orderedChannels.map(c => {
    const o = node('option', c.name + (c.archived ? ' (archived)' : ''));
    o.value = c.id;
    return o;
  }));
  if (orderedChannels.some(c => c.id === selected)) $('message-channel').value = selected;
  renderMessages();
}

function renderMessages() {
  const selected = $('message-channel').value;
  const messages = state.messages.filter(m => !selected || m.channel_id === selected).slice().reverse();
  $('message-list').replaceChildren(...messages.map(m => {
    const row = node('div', undefined, 'card row');
    const body = node('div', undefined, 'body');
    const c = state.channels.find(ch => ch.id === m.channel_id);
    body.append(node('strong', m.name + ' · #' + (c ? c.name : m.channel_id)), node('p', m.body, 'message-text'), node('small', date(m.created_at), 'muted'));
    row.append(body, button('Remove', async () => {
      if (!confirm('Permanently remove this message?')) return;
      await api('delete-message', { message_id: m.id });
      await refresh();
      notice('Message removed.');
    }, 'danger'));
    return row;
  }));
  if (!messages.length) $('message-list').append(node('p', 'No messages here yet.', 'muted'));
}

$('notice').addEventListener('click', clearNotice);
$('login-form').addEventListener('submit', e => {
  e.preventDefault();
  const b = e.submitter;
  action(b, async () => {
    try {
      const v = await api('login', { password: $('password').value });
      csrf = v.csrf;
      await refresh();
      notice('Welcome home.');
    } finally {
      $('password').value = '';
    }
  });
});
$('channel-form').addEventListener('submit', e => {
  e.preventDefault();
  action(e.submitter, async () => {
    await api('channels/create', { name: $('channel-name').value, kind: $('channel-kind').value });
    $('channel-name').value = '';
    await refresh();
    notice('Channel created.');
  });
});
$('refresh').addEventListener('click', () => action($('refresh'), async () => {
  await refresh();
  notice('Up to date.');
}));
$('logout').addEventListener('click', () => action($('logout'), async () => {
  await api('logout', {});
  signedOut();
  notice('Signed out.');
}));
$('create-invite').addEventListener('click', () => action($('create-invite'), async () => {
  const v = await api('invites', {});
  $('invite-phrase').textContent = v.invite;
  $('invite-expiry').textContent = 'Expires ' + date(v.expires_at);
  $('new-invite').hidden = false;
  await refresh();
  notice('Invitation ready. Share it privately.');
}));
$('copy-invite').addEventListener('click', () => action($('copy-invite'), async () => {
  await navigator.clipboard.writeText($('invite-phrase').textContent);
  notice('Phrase copied.');
}));
$('message-channel').addEventListener('change', renderMessages);
for (const b of document.querySelectorAll('[data-tab]')) {
  b.addEventListener('click', () => {
    for (const p of document.querySelectorAll('.panel')) p.hidden = p.id !== b.dataset.tab;
    for (const n of document.querySelectorAll('[data-tab]')) n.classList.toggle('active', n === b);
  });
}
(async () => {
  try {
    const v = await api('session');
    csrf = v.csrf;
    await refresh();
  } catch (e) {
    signedOut();
    if (!e.message.includes('Sign in') && !e.message.includes('expired')) notice(e.message, true);
  }
})();
