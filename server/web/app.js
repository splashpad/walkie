'use strict';
let csrf = '', state = null;
const $ = id => document.getElementById(id);
const notice = text => { $('notice').textContent = text; };
const node = (tag, text, className) => { const n = document.createElement(tag); if (text !== undefined) n.textContent = text; if (className) n.className = className; return n; };
function signedOut() { csrf = ''; state = null; $('dashboard').hidden = true; $('login').hidden = false; $('new-invite').hidden = true; $('invite-phrase').textContent = ''; for (const id of ['channel-list','member-list','invite-list','message-list','stats']) $(id).replaceChildren(); }
async function api(path, data) {
  const headers = {}; if (data !== undefined) { headers['Content-Type'] = 'application/json'; if (csrf) headers['X-CSRF-Token'] = csrf; }
  const r = await fetch('/admin/api/' + path, {method:data === undefined ? 'GET':'POST', headers, credentials:'same-origin', cache:'no-store', body:data === undefined ? undefined:JSON.stringify(data)});
  const value = await r.json(); if (!r.ok) { if (r.status === 401) signedOut(); throw new Error(value.error || 'Request failed'); } return value;
}
async function action(button, work) { button.disabled = true; try { await work(); } catch (e) { notice(e.message); } finally { button.disabled = false; } }
const button = (label, fn, className='secondary') => { const b = node('button', label, className); b.type = 'button'; b.addEventListener('click', () => action(b, fn)); return b; };
const date = value => value ? new Date(value * 1000).toLocaleString() : 'Legacy invitation';
async function refresh() { state = await api('state'); $('login').hidden = true; $('dashboard').hidden = false; render(); }
function render() {
  const channels = state.channels, active = channels.filter(c => !c.archived);
  $('stats').replaceChildren(...[[active.length,'active channels'],[state.members.filter(m=>!m.revoked).length,'approved people'],[state.voice_configured?'Ready':'Not configured','voice relay']].map(([v,l])=>{const n=node('div',undefined,'stat');n.append(node('strong',String(v)),node('span',l));return n;}));
  $('channel-list').replaceChildren(...channels.map(c => {
    const form=node('form',undefined,'card channel'+(c.archived?' archived':''));const name=node('input');name.value=c.name;name.maxLength=32;name.required=true;name.setAttribute('aria-label','Name for '+c.name);
    const order=node('input');order.type='number';order.min='0';order.max='10000';order.value=c.position;order.required=true;order.setAttribute('aria-label','Order for '+c.name);
    const nameLabel=node('label','Name');nameLabel.append(name);const orderLabel=node('label','Order');orderLabel.append(order);
    const actions=node('div',undefined,'actions');const save=node('button','Save');save.type='submit';actions.append(save,button(c.archived?'Restore':'Archive',async()=>{if(!c.archived&&!confirm('Archive '+c.name+'? History is kept.'))return;await api('channels/update',{id:c.id,archived:!c.archived});await refresh();notice(c.archived?'Channel restored.':'Channel archived.');}));
    form.append(node('span',(c.kind==='voice'?'VOICE':'TEXT')+(c.archived?' · ARCHIVED':''),'kind'),nameLabel,orderLabel,actions);
    form.addEventListener('submit',e=>{e.preventDefault();action(save,async()=>{await api('channels/update',{id:c.id,name:name.value,position:Number(order.value)});await refresh();notice('Channel saved.');});});return form;
  }));
  $('member-list').replaceChildren(...state.members.map(m=>{const row=node('div',undefined,'card row');const info=node('div',undefined,'body');info.append(node('strong',m.name),node('p',m.revoked?'Access removed':m.role==='admin'?'Server owner':'Member','muted'));row.append(info);if(m.id!=='parent'&&!m.revoked)row.append(button('Remove access',async()=>{if(!confirm('Remove access for '+m.name+'? They will need a new invitation.'))return;await api('revoke',{member_id:m.id});await refresh();notice('Member access removed.');},'danger'));return row;}));
  $('invite-list').replaceChildren(...state.invites.map(i=>{const status=i.used?'Used':i.revoked?'Revoked':i.expires_at&&i.expires_at<=Date.now()/1000?'Expired':'Available';const row=node('div',undefined,'card row');const info=node('div');info.append(node('strong','Invitation '+i.id+' · '+status),node('p',i.expires_at?'Expires '+date(i.expires_at):'Legacy code · no expiry','muted small'));row.append(info);if(status==='Available')row.append(button('Revoke',async()=>{await api('revoke-invite',{id:i.id});await refresh();notice('Invitation revoked.');}));return row;}));
  const selected=$('message-channel').value;const all=node('option','All channels');all.value='';$('message-channel').replaceChildren(all,...channels.map(c=>{const o=node('option',c.name+(c.archived?' (archived)':''));o.value=c.id;return o;}));if(channels.some(c=>c.id===selected))$('message-channel').value=selected;
  renderMessages();
}
function renderMessages() { const selected=$('message-channel').value;const messages=state.messages.filter(m=>!selected||m.channel_id===selected).slice().reverse();$('message-list').replaceChildren(...messages.map(m=>{const row=node('div',undefined,'card row');const body=node('div',undefined,'body');const c=state.channels.find(c=>c.id===m.channel_id);body.append(node('strong',m.name+' · #'+(c?c.name:m.channel_id)),node('p',m.body,'message-text'),node('small',date(m.created_at),'muted'));row.append(body,button('Remove',async()=>{if(!confirm('Permanently remove this message?'))return;await api('delete-message',{message_id:m.id});await refresh();notice('Message removed.');},'danger'));return row;}));if(!messages.length)$('message-list').append(node('p','No messages here yet.','muted')); }
$('login-form').addEventListener('submit',e=>{e.preventDefault();const b=e.submitter;action(b,async()=>{try{const v=await api('login',{password:$('password').value});csrf=v.csrf;await refresh();notice('Welcome home.');}finally{$('password').value='';}});});
$('channel-form').addEventListener('submit',e=>{e.preventDefault();action(e.submitter,async()=>{await api('channels/create',{name:$('channel-name').value,kind:$('channel-kind').value});$('channel-name').value='';await refresh();notice('Channel created.');});});
$('refresh').addEventListener('click',()=>action($('refresh'),async()=>{await refresh();notice('Up to date.');}));
$('logout').addEventListener('click',()=>action($('logout'),async()=>{await api('logout',{});signedOut();notice('Signed out.');}));
$('create-invite').addEventListener('click',()=>action($('create-invite'),async()=>{const v=await api('invites',{});$('invite-phrase').textContent=v.invite;$('invite-expiry').textContent='Expires '+date(v.expires_at);$('new-invite').hidden=false;await refresh();notice('Invitation ready. Share it privately.');}));
$('copy-invite').addEventListener('click',()=>action($('copy-invite'),async()=>{await navigator.clipboard.writeText($('invite-phrase').textContent);notice('Phrase copied.');}));
$('message-channel').addEventListener('change',renderMessages);
for(const b of document.querySelectorAll('[data-tab]'))b.addEventListener('click',()=>{for(const p of document.querySelectorAll('.panel'))p.hidden=p.id!==b.dataset.tab;for(const n of document.querySelectorAll('[data-tab]'))n.classList.toggle('active',n===b);});
(async()=>{try{const v=await api('session');csrf=v.csrf;await refresh();}catch(e){signedOut();if(!e.message.includes('Sign in')&&!e.message.includes('expired'))notice(e.message);}})();
