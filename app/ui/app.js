'use strict';
const T = window.__TAURI__, $ = s => document.querySelector(s), PLATFORMS = ['twitch', 'kick'];
let S = null;                                   // the app's state, sent whole after every change
let page = 'live', chatTab = false, side = null, filter = 'All', query = '', target = 'twitch', picked = null, fixedError = '', fixedSeen = null;
const act = (name, args = {}) => T.core.invoke('act', { name, args }).catch(e => console.error(name, e));
const set = (key, value) => act('set', { key, value });

// ---------------------------------------------------------------- small helpers
/** Builds an element. Strings always become text, never HTML: names, titles and chat come from strangers. */
function h(tag, props, ...kids) {
  const [name, ...cls] = tag.split('.'), e = document.createElement(name || 'div');
  if (cls.length) e.className = cls.join(' ');
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v); else if (k in e && k !== 'list') e[k] = v; else e.setAttribute(k, v);
  }
  e.append(...kids.flat(9).filter(k => k != null && k !== false && k !== ''));
  return e;
}
function icon(name, cls = '') {
  const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg'), [kind, d] = ICONS[name] || ICONS.pad;
  s.setAttribute('viewBox', '0 0 24 24'); s.setAttribute('class', `${kind} ${cls}`); s.setAttribute('aria-hidden', 'true');
  s.innerHTML = d;                              // our own icons.js only
  return s;
}
const btn = (label, onclick, cls = '', ic, props) => h('button.btn' + (cls && '.' + cls.split(' ').join('.')), { type: 'button', onclick, ...props }, ic && icon(ic), label);
const iconBtn = (ic, label, onclick, cls = '') => h('button.icon' + (cls && '.' + cls.split(' ').join('.')), { type: 'button', title: label, ariaLabel: label, onclick }, icon(ic));
const badge = k => h(`span.badge.${k}`, null, icon(k));
const plural = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`, platName = p => p === 'Other' ? 'Added by you' : p, platLine = g => g.platforms.map(platName).join(' · ');
const linked = () => PLATFORMS.filter(k => S[k].connected);

/** Redraws one part of the page, and only when something it shows has changed. Keyboard focus stays where it was. */
const drawn = {}, FOCUS = 'button, input, a';
function part(id, deps, build) {
  const key = JSON.stringify(deps);
  if (drawn[id] === key) return;
  drawn[id] = key;
  const e = $('#' + id), at = [...e.querySelectorAll(FOCUS)].indexOf(document.activeElement);
  e.replaceChildren(...[build()].flat(9).filter(Boolean));
  if (at >= 0) e.querySelectorAll(FOCUS)[at]?.focus({ preventScroll: true });
}

const pad = n => String(n).padStart(2, '0'), secs = () => Date.now() / 1000;
const clock = since => { const s = Math.max(0, Math.floor(secs() - since)); return `${pad(Math.floor(s / 3600))}:${pad(Math.floor(s / 60) % 60)}:${pad(s % 60)}`; };
function ago(t) {
  const s = secs() - t;
  if (s < 45) return 'just now';
  if (s < 3600) return `${Math.max(1, Math.floor(s / 60))} min ago`;
  return s < 86400 ? `${Math.floor(s / 3600)} h ago` : `${Math.floor(s / 86400)} d ago`;
}
const left = t => { const s = Math.floor(t - secs()); return s > 0 ? `Expires in ${Math.floor(s / 60)}:${pad(s % 60)}` : 'Expired'; };
const TIMES = { clock, ago, synced: t => `Synced ${ago(t)}`, left };
const timer = (kind, t, tag = 'span.mono') => h(tag, { 'data-timer': kind, 'data-t': t }, TIMES[kind](t));
setInterval(() => { if (!document.hidden) for (const e of document.querySelectorAll('[data-timer]')) { const v = TIMES[e.dataset.timer](+e.dataset.t); if (e.textContent !== v) e.textContent = v; } }, 1000);

/** A game's picture: its initial until the picture is there. */
const artSrc = (id, v = 0) => `http://art.localhost/${id.split('/').map(encodeURIComponent).join('/')}?${v}`;
function picture(kind, g) {
  const id = `${kind}/${g.key}`, ch = [...g.name].find(c => /[\p{L}\p{N}]/u.test(c)) || '?';
  return h('div.cover', { 'data-art': id }, h('span', { ariaHidden: 'true' }, ch.toUpperCase()), artImg(id, artSeen[id]));
}
const artSeen = {};
const artImg = (id, v) => h('img', { alt: '', loading: 'lazy', decoding: 'async', src: artSrc(id, v), onerror() { this.remove(); } });
function artReady({ kind, key }) {
  const id = `${kind}/${key}`;
  artSeen[id] = (artSeen[id] || 0) + 1;
  for (const e of document.querySelectorAll(`[data-art="${CSS.escape(id)}"]`)) { e.querySelector('img')?.remove(); e.append(artImg(id, artSeen[id])); }
  if (kind === 'cover' && S?.current && currentGame()?.key === key) { delete drawn.onair; draw(); }
}

/** Switch rows are made once, so a switch can finish its animation while the rest updates. */
function toggles(id, rows) {
  const box = $('#' + id);
  if (!box.children.length) box.append(...rows.map(([key, title, sub]) => h('label.toggle', null, h('span', null, h('b', null, title), h('small', null, sub)),
    h('input.switch', { type: 'checkbox', id: `${id}-${key}`, onchange() { set(key, this.checked); } }))));
  for (const [key] of rows) $(`#${id}-${key}`).checked = !!S.settings[key];
}

// ---------------------------------------------------------------- pages
function go(p) {
  if (p === 'chat' && !chatTab) return;
  if (p !== page) {
    page = p;
    for (const s of document.querySelectorAll('.page')) s.hidden = s.id !== p;
    const e = $('#' + p); e.classList.add('enter'); setTimeout(() => e.classList.remove('enter'), 700); // cards come in one after the other, only when a page opens
  }
  draw();
}
function openChat() { chatTab = true; closeSide(); go('chat'); toEnd(); }
function closeChat() { chatTab = false; picked = null; page === 'chat' ? go('live') : draw(); }

function draw() {
  if (!S) return;
  if (!S.settings.chat && chatTab) { chatTab = false; if (page === 'chat') return go('live'); }
  drawHeader();
  ({ live: drawLive, games: drawGames, chat: drawChat, settings: drawSettings })[page]();
  drawSide();
  drawPopup();
}

function drawHeader() {
  $('#chat-tab').hidden = !chatTab;
  $('#games-count').textContent = S.games.length || '';
  $('#attention').hidden = linked().length && !S.update;
  $('#detection').checked = S.settings.detection;
  $('#rail').classList.toggle('on-air', !!S.current && S.settings.detection);
  $('#watching').textContent = !S.settings.detection ? 'Off' : S.current ? 'On air' : 'Watching for games';
  for (const b of document.querySelectorAll('nav [data-page]')) {
    if (b.dataset.page !== page) { b.removeAttribute('aria-current'); continue; }
    b.setAttribute('aria-current', 'page');
    $('#pill').style.transform = `translateY(${(b.closest('#chat-tab') || b).offsetTop}px)`;
  }
}

// ---------------------------------------------------------------- live
const currentGame = () => S.games.find(g => g.name === S.current);
const KINDS = { follow: ['Follow', '#7ab8ff'], sub: ['Sub', '#ab90ff'], gift: ['Gift', '#f08ab6'], raid: ['Raid', '#f0b849'], cheer: ['Cheer', '#43d394'], first: ['New', '#5fd3e0'], note: ['Note', '#b6b6c2'] };

function drawLive() {
  const on = linked(), st = S.settings, setup = [S.setup.account, S.setup.games, st.detection];
  part('setup', [setup, S.scanning, S.games.length, on.map(k => S[k].login)], () => {
    if (setup.every(Boolean)) return null;
    const next = setup.indexOf(false), n = S.games.length;
    const step = (i, title, sub, label, fn) => h('div.step' + (setup[i] ? '.done' : ''), null, h('span.num', null, setup[i] ? icon('check') : String(i + 1)), h('div', null, h('b', null, title)),
      h('small' + (setup[i] ? '.green' : ''), null, sub), i === next && label && btn(label, fn, 'main small'));
    return h('div.glass', null, h('div', null, h('h2', null, 'Finish setting up'), h('small', null, 'Three steps, then your category follows your game')),
      step(0, 'Connect an account', setup[0] ? 'Signed in as ' + on.map(k => S[k].login).join(', ') : 'Twitch, Kick or both', 'Connect', () => go('settings')),
      step(1, 'Find your games', n ? `${plural(n, 'game')} found` : S.scanning ? 'Scanning…' : 'Scan this PC', !S.scanning && 'Scan', () => act('scan')),
      step(2, 'Turn on detection', setup[2] ? 'Watching for games' : 'Switches your category', 'Turn on', () => act('detection', { on: true })));
  });
  drawOnAir(on);

  const boxes = $('#boxes');
  boxes.classList.toggle('activity', st.activity); boxes.classList.toggle('chat', st.chat && !!on.length);
  sizeBoxes(st.live_box);
  $('#events').hidden = !st.activity;
  const showing = st.chat && on.length > 0;
  $('#grip').hidden = !showing && !st.activity;
  part('chatbox-head', [showing, on.map(k => [S[k].login, S[k].chat_state])], () => [h('h3', null, 'Chat'), showing && chatStatus('small.cut'), showing && h('div.row', null, chatTools(), btn('Open', openChat, 'ghost small'))]);
  const slot = $('#chatbox .slot');
  if (showing) { if (lines.parentNode !== slot) { slot.replaceChildren(lines); toEnd(); } }
  else if (!slot.querySelector('.blurb') || slot.dataset.on !== String(on.length)) {
    slot.dataset.on = on.length;
    slot.replaceChildren(h('div.blurb', null, h('p', null, 'Read your chat right here, with 7TV and BetterTTV emotes and badges'),
      on.length ? btn('Turn on chat', () => set('chat', true), 'main small') : btn('Connect an account', () => go('settings'), 'small')));
  }
  if (st.activity) drawEvents(on);
  toggles('stream-toggles', [['back_to_chatting', 'Back to Just Chatting', 'When you close a game'], ['live_only', "Only while I'm live", "Nothing changes while you're offline"],
    ['notifications', 'Notifications', "Silent, when the window isn't in front"]]);
  drawFixed();
}

function drawOnAir(on) {
  const g = currentGame(), det = S.settings.detection, rows = on.length ? on : ['twitch'];
  const cats = rows.map(k => { const { name, connected, category, live_wait, stream } = S[k]; return { k, name, connected, category, live_wait, stream }; });
  const fan = g ? [] : S.games.slice(0, 3);
  $('#onair').classList.toggle('lit', !!g);
  part('onair', [g, S.current, det, S.on_air_since, S.settings.viewers, cats, fan.map(f => f.key)], () => {
    const info = h('div.info', null,
      h('div.state' + (!det || !S.current ? '' : '.green'), null, h('span.dot'), !det ? 'Detection is off' : S.current ? 'On air' : 'Idle', det && S.current && timer('clock', S.on_air_since), S.settings.viewers && on.length > 0 && viewers(cats)),
      S.current ? h('h1.cut', { title: S.current }, S.current) : h('h1.idle', null, det ? 'Waiting for a game' : 'Turn on game detection to switch categories automatically'),
      g ? h('div.plats', null, g.platforms.map(p => h('span', null, icon(p), platName(p)))) : det && !S.current && h('div.plats', null, 'Start a game and your category switches to it'),
      h('div.cats', null, cats.map(category)),
      g?.profile && h('div.prof', null, h('span', null, 'Profile'), g.profile.title && h('span.cut', { dir: 'auto' }, g.profile.title), (g.profile.tags || []).map(t => h('span.tag', null, t))));
    const cover = g ? picture('cover', g) : fan.length ? h('div.fan', { ariaHidden: 'true' }, fan.map(f => picture('cover', f))) : h('div.cover', null, icon('pad'));
    return [g && h('img.light', { alt: '', src: artSrc(`cover/${g.key}`, artSeen[`cover/${g.key}`]), onerror() { this.remove(); } }), cover, info];
  });
}
function viewers(cats) {
  const live = cats.filter(c => c.stream?.live), since = Math.min(...live.map(c => c.stream.since).filter(Boolean));
  if (!live.length) return h('span.right', null, h('small', null, cats.some(c => !c.stream) ? 'Checking viewers…' : `Offline on ${cats.map(c => c.name).join(' and ')}`));
  const n = live[0].stream.viewers;
  return h('span.right', null, h('span.row.red', null, h('span.dot'), live.length === 1 ? `Live on ${live[0].name}` : 'Live'), isFinite(since) && timer('clock', since),
    h('span.mono', null, live.length === 1 ? `${n.toLocaleString('en')} viewer${n === 1 ? '' : 's'}` : live.map(c => `${c.name} ${c.stream.viewers.toLocaleString('en')}`).join('  ')));
}
function category({ k, name, connected, category: c, live_wait }) {
  let right;
  if (!connected) right = h('button.right.amber', { onclick: () => go('settings') }, 'Connect Twitch or Kick in Settings');
  else if (live_wait) right = h('span.right.amber', null, live_wait === 'offline' ? 'Waiting for you to go live' : "Can't check if you're live, retrying");
  else if (c.busy) right = h('span.right', null, 'Updating…');
  else if (c.error) right = h('span.right.red', null, c.error);
  else if (c.kept) right = h('span.right', null, `You picked this on ${name}, so it stays`);
  else right = c.at ? timer('synced', c.at, 'span.right') : h('span.right', null, 'Changes when a game starts');
  return h('div.cat', null, badge(k), h('div.cut', null, h('small', null, `${name} category`), h('b', null, connected ? c.name || 'Unknown' : 'Not connected')), right);
}

let newest = null;
function drawEvents(on) {
  const ask = S.twitch.connected && !S.twitch.followers_ok;
  part('events', [ask, on.length, S.events], () => {
    const seen = newest ?? Infinity;
    newest = S.events[0]?.id ?? 0;
    return [h('div.boxhead', null, h('h3', null, 'Stream activity'), ask && h('div.row', null, btn('Allow', () => act('connect', { platform: 'twitch' }), 't-twitch small'))),
      h('div', { id: 'feed' }, ask && h('p.note.amber', null, 'New followers need one more Twitch permission'),
        !S.events.length && h('p.note', null, on.length ? 'New followers, subs, gifted subs, raids, cheers and first-time chatters show up here as they happen' : 'Connect Twitch or Kick in Settings to see followers, subs, raids and cheers'),
        S.events.map(e => {
          const [label, color] = KINDS[e.kind] || KINDS.note, text = e.text + (e.msg ? `  ·  ${e.msg}` : ''), d = new Date(e.t * 1000);
          return h('div.ev' + (e.id > seen ? '.new' : ''), null, h('time.mono', null, `${pad(d.getHours())}:${pad(d.getMinutes())}`), h('span.kind', { style: `color:${color}` }, label), on.length > 1 && icon(e.platform, e.platform),
            h('span.cut', { title: text }, h('bdi', { dir: 'ltr' }, e.text), e.msg && '  ·  ', e.msg && h('bdi', null, e.msg)));
        }))];
  });
}

/** The box's size, kept within what fits the window: the chat stays 440 or wider. */
function sizeBoxes([w, tall]) {
  const lo = S.settings.activity ? 260 : 340;   // the switches need more room than the feed
  w = Math.round(Math.max(lo, Math.min($('#boxes').clientWidth - 456, w))); tall = Math.round(Math.max(200, Math.min(1200, tall)));
  $('#boxes').style.setProperty('--side', w + 'px'); $('#boxes').style.setProperty('--tall', tall + 'px');
  return [w, tall];
}
{
  const live = $('#live'), grip = $('#grip'), now = () => [$('#boxes').lastElementChild.previousElementSibling.offsetWidth || $('#streaming').offsetWidth, $('#chatbox').offsetHeight];
  let from = null, size = null;
  const done = () => { if (size) { S.settings.live_box = size; set('live_box', size); } from = size = null; };
  /** The edge or corner under the pointer, as how the right column's width and the height follow it. */
  const edge = ({ clientX: x, clientY: y }) => {
    if (!grip.hidden) for (const id of ['chatbox', 'events']) {
      const r = $('#' + id).getBoundingClientRect(), near = d => d >= -8 && d < 3;      // mostly outside, clear of the scrollbars
      if (!r.width || x < r.left - 8 || x > r.right + 8 || y < r.top - 8 || y > r.bottom + 8) continue;
      const dx = near(r.right - x) ? 1 : near(x - r.left) ? -1 : 0, dy = near(r.bottom - y) ? 1 : near(y - r.top) ? -1 : 0;
      if (dx || dy) return { side: id === 'events' ? dx : -dx, tall: dy, cursor: !dy ? 'ew-resize' : !dx ? 'ns-resize' : dx === dy ? 'nwse-resize' : 'nesw-resize' };
    }
  };
  const hover = at => { live.classList.toggle('sizing', !!at); if (at) live.style.setProperty('--cursor', at.cursor); };
  live.addEventListener('pointerdown', e => {
    const at = e.button === 0 && edge(e);
    if (at) { e.preventDefault(); from = { ...at, x: e.clientX, y: e.clientY, now: now() }; hover(at); live.setPointerCapture(e.pointerId); }
  });
  live.addEventListener('pointermove', e => {
    if (!from) return hover(edge(e));
    size = sizeBoxes([from.now[0] + from.side * (e.clientX - from.x), from.now[1] + from.tall * (e.clientY - from.y)]);
  });
  live.onpointerup = live.onpointercancel = done;
  live.onpointerleave = () => { if (!from) hover(); };
  grip.onkeydown = e => {
    const d = { ArrowLeft: [20, 0], ArrowRight: [-20, 0], ArrowUp: [0, -20], ArrowDown: [0, 20] }[e.key];
    if (d) { e.preventDefault(); const n = now(); size = sizeBoxes([n[0] + d[0], n[1] + d[1]]); done(); }
  };
  addEventListener('resize', () => { if (S && page === 'live') sizeBoxes(S.settings.live_box); if (S) drawHeader(); });
}

function drawFixed() {
  const e = $('#fixed-title'), hint = $('#fixed-hint'), saved = S.settings.fixed_title || '';
  if (saved !== fixedSeen) { fixedSeen = saved; e.value = saved; }     // only when the setting itself changed: never wipes what you're typing
  const typing = e.value.trim() !== saved;
  hint.textContent = fixedError || (typing ? 'Press Enter or Save' : saved ? 'Always goes back to this' : 'Goes back to your title from before the game');
  hint.className = fixedError ? 'red' : typing ? 'amber' : '';
}
$('#fixed-title').oninput = () => { fixedError = ''; drawFixed(); };
$('#fixed').onsubmit = async e => {
  e.preventDefault();
  fixedError = (await set('fixed_title', $('#fixed-title').value))?.error || '';
  if (!fixedError) { fixedSeen = S.settings.fixed_title = $('#fixed-title').value.trim(); $('#fixed-title').blur(); }
  drawFixed();
};

// ---------------------------------------------------------------- chat
const CAP = 300, COLORS = ['#ff7a7a', '#7ab8ff', '#7ee08f', '#f2b45c', '#c592ff', '#ff8fd1', '#5fd6d6', '#e6e36b'];
const lines = h('div', { id: 'lines', tabIndex: 0, role: 'log', ariaLabel: 'Chat messages' });
let msgs = [], waiting = [], stuck = true, look = '';
const toEnd = () => { stuck = true; lines.scrollTop = lines.scrollHeight; };
lines.onscroll = () => { stuck = lines.scrollHeight - lines.scrollTop - lines.clientHeight < 24; };
lines.addEventListener('load', () => { if (stuck) toEnd(); }, true);    // an emote made its line taller
new ResizeObserver(() => { if (stuck) toEnd(); }).observe(lines);

function nameColor(m) {
  let c = /^#[0-9a-f]{6}$/i.test(m.color) ? m.color : COLORS[[...m.login].reduce((a, x) => (a * 31 + x.codePointAt(0)) >>> 0, 7) % COLORS.length];
  const [r, g, b] = [1, 3, 5].map(i => parseInt(c.slice(i, i + 2), 16));
  return .299 * r + .587 * g + .114 * b < 120 ? `color-mix(in srgb, ${c}, #fff 50%)` : c;    // too dark to read
}
/** Every line starts at the left with the name; <bdi> lets the words after it run in their own direction. */
function line(m) {
  const still = !S.settings.chat_anim, e = h('div.msg' + (m.event ? '.event' : ''));
  e.m = m;
  if (m.reply) e.append(h('div.reply.cut', { dir: 'auto' }, `Replying to ${m.reply}`));
  if (m.event) e.append(h('div.what', { dir: 'auto' }, m.event));
  if (m.parts.length) e.append(...[linked().length > 1 && icon(m.platform, m.platform), ...(m.badges || []).map(src => h('img.bdg', { src, alt: '' })),
    h('bdi', null, h('b', { style: `color:${nameColor(m)}` }, m.name)), ' ',
    h('bdi', null, m.parts.map(p => p[0] === 't' ? p[1] : h('img', { src: still ? p[3] : p[1], alt: p[2], title: p[2], onerror() { this.replaceWith(p[2]); } })))].filter(Boolean));
  return e;
}
/** Everything that arrived since the last frame goes in at once, so a busy chat can't slow the window down. */
function flush() {
  if (!waiting.length || !S) return;
  const add = waiting.splice(0).slice(-CAP);
  msgs = msgs.concat(add).slice(-CAP);
  lines.append(...add.map(line));
  if (stuck || lines.childElementCount > CAP * 2) while (lines.childElementCount > CAP) lines.firstChild.remove();
  if (stuck) toEnd();
}
function gotChat(m) {
  if (waiting.push(m) === 1) requestAnimationFrame(flush);
  if (waiting.length > CAP) waiting.shift();                           // minimised: nothing is drawn, keep the newest only
}
function removeChat(gone) {
  flush();
  msgs = msgs.filter(m => !gone(m));
  for (const e of [...lines.children]) if (gone(e.m)) e.remove();
  if (picked && gone(picked)) { picked = null; draw(); }
}
function restyle() {                                                    // still or moving emotes, one platform or two
  const now = JSON.stringify([S.settings.chat_anim, linked().length > 1]);
  document.documentElement.style.setProperty('--chat', S.settings.chat_font + 'px');
  if (!S.settings.chat) msgs = waiting = [];
  if (look !== now || !S.settings.chat) { look = now; lines.replaceChildren(...msgs.map(line)); toEnd(); }
}
function chatStatus(tag) {
  const on = linked(), off = on.some(k => S[k].chat_state === 'offline');
  return h(tag + (off || !on.length ? '.amber' : ''), null, !on.length ? 'Connect Twitch or Kick in Settings to read your chat' : on.map(k => {
    const { name, login, chat_state: s } = S[k];
    return (on.length > 1 ? `${name}: ${login}` : login) + (s === 'connected' ? '' : s === 'offline' ? ' (reconnecting…)' : ' (connecting…)');
  }).join(' · '));
}
const zoom = d => { const n = Math.max(10, Math.min(28, S.settings.chat_font + d)); if (n !== S.settings.chat_font) { S.settings.chat_font = n; restyle(); set('chat_font', n); if (stuck) toEnd(); } };
const chatTools = () => [btn('A\u2212', () => zoom(-1), 'ghost small', null, { ariaLabel: 'Smaller chat text' }), btn('A+', () => zoom(1), 'ghost small', null, { ariaLabel: 'Larger chat text' }),
  btn('Clear', () => { act('clear_chat'); removeChat(() => true); }, 'ghost small')];
$('#chatbox .slot').onclick = e => { if (S.settings.chat && linked().length && !e.target.closest('button')) openChat(); };

function drawChat() {
  const on = linked(), slot = $('#chat .slot');
  if (lines.parentNode !== slot) { slot.append(lines); toEnd(); }
  $('#chat-status').replaceChildren(chatStatus('span'));
  part('chat-tools', 0, chatTools);
  if (!on.includes(target)) target = on[0];
  const ok = target && S[target].chat_ok;
  $('#say').hidden = !target; $('#message').hidden = !ok;
  part('say-buttons', [target, ok, on.length], () => target && [!ok && h('span.why.amber', null, `Typing, timeouts and bans need one more ${S[target].name} approval`),
    on.length > 1 && btn(`To ${S[target].name}`, () => { target = target === 'twitch' ? 'kick' : 'twitch'; draw(); }, '', target),
    ok ? h('button.btn.main', null, 'Send') : btn('Allow', () => act('connect', { platform: target }), `t-${target}`)]);
  const m = picked && S[picked.platform].connected && S[picked.platform].chat_ok ? picked : null;
  part('picked', m && m.id, () => {
    if (!m) return null;
    const ban = minutes => { act('ban', { platform: m.platform, uid: m.uid, name: m.name, minutes }); picked = null; pick(); };
    return [h('b.cut', null, h('bdi', null, m.name)), btn('Timeout 10 min', () => ban(10), 'small'), btn('Ban', () => ban(), 'danger small'), iconBtn('x', 'Close', () => { picked = null; pick(); })];
  });
}
function pick() { for (const e of lines.children) e.classList.toggle('on', !!picked && e.m === picked); draw(); }
lines.onclick = e => {
  if (page !== 'chat') return;
  const m = e.target.closest('.msg')?.m;                               // never yourself
  picked = m && m.id && m.uid && m !== picked && m.login.toLowerCase() !== S[m.platform].login.toLowerCase() ? m : null;
  pick();
};
$('#say').onsubmit = async e => {
  e.preventDefault();
  const box = $('#message'), text = box.value.trim();
  if (!text || !target) return;
  box.value = '';                                                       // straight away; it comes back if it can't be sent
  const r = await act('send', { platform: target, text });
  if (r?.error) { toast({ text: r.error, kind: 'error' }); box.value ||= text; }
};

// ---------------------------------------------------------------- games
function drawGames() {
  const n = S.games.length, counts = {};
  for (const g of S.games) for (const p of g.platforms) counts[p] = (counts[p] || 0) + 1;
  if (filter === 'hidden' ? !S.hidden.length : !counts[filter]) filter = 'All';
  const hidden = filter === 'hidden', grid = S.settings.view !== 'list';
  const shown = S.games.filter(g => g.name.toLowerCase().includes(query) && (filter === 'All' || g.platforms.includes(filter)));
  $('#games-sub').textContent = hidden ? 'Hidden games are never tracked. Restore one to bring it back' : !n ? 'No games yet, scan your PC to find them'
    : shown.length !== n ? `Showing ${shown.length} of ${plural(n, 'game')}` : `${plural(n, 'game')} on ${plural(Object.keys(counts).length, 'platform')}`;
  part('games-actions', [S.scanning, S.scan_label], () => [btn('Add game', () => openSide({ add: true, folder: '', name: '' }), '', 'plus'),
    btn(S.scanning ? S.scan_label || 'Scanning…' : 'Scan for games', () => act('scan'), 'main', !S.scanning && 'scan', { disabled: S.scanning })]);
  const chips = [['All', n], ...Object.entries(counts).sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])), ...(S.hidden.length ? [['hidden', S.hidden.length]] : [])];
  part('chips', [chips, filter], () => chips.map(([name, count]) => h('button.chip', { 'aria-pressed': String(name === filter), onclick() { filter = name; draw(); } },
    name !== 'All' && icon(name === 'hidden' ? 'hide' : name), name === 'hidden' ? 'Hidden' : platName(name), h('span.mono', null, String(count)))));
  part('view', grid, () => [['list', 'List'], ['grid', 'Grid']].map(([v, label]) => { const b = iconBtn(v, label, () => { S.settings.view = v; set('view', v); draw(); }); b.setAttribute('aria-pressed', String((v === 'grid') === grid)); return b; }));
  part('library', [hidden ? S.hidden : shown, grid, hidden, n], () => {
    if (hidden) return S.hidden.map(name => h('div.item', null, h('div.cover', null, icon('hide')), h('b.txt.cut', null, name), btn('Restore', () => act('restore', { name }), 'small', 'restore')));
    if (!n) return h('div.empty', null, h('h2', null, 'No games yet'), 'Scan this PC to find what\'s installed', h('div', null, btn('Scan for games', () => act('scan'), 'main')));
    if (!shown.length) return h('div.empty', null, h('h2', null, 'No games match'), 'Try a different search or platform');
    return grid ? h('div.grid', null, shown.map(card)) : shown.map(row);
  });
}
const openGame = (g, focus) => openSide({ key: g.key, title: g.profile?.title || '', tags: (g.profile?.tags || []).join(', ') }, focus);
const hit = g => h('button.hit', { ariaLabel: g.name, onclick: () => openGame(g) });
const playing = () => h('span.playing', null, h('span.dot'), 'Playing');
function place(e, css) { e.classList.add('over'); e.style.cssText = css; return e; }
const card = (g, i) => h('div.card', { style: `--i:${Math.min(i, 14)}` }, h('div.art', null, picture('cover', g), hit(g),
  g.profile && place(h('span.chiplet', null, 'Profile'), 'left:8px;top:8px'),
  g.playing ? place(h('span.chiplet', null, playing()), 'left:8px;bottom:8px') : place(h('button.go.on-hover', { ariaLabel: `Play ${g.name}`, title: 'Play', onclick: () => act('play', { key: g.key }) }, icon('play')), 'right:10px;bottom:10px'),
  place(h('div.row.on-hover', null, iconBtn('edit', 'Edit profile', () => openGame(g, true)), iconBtn('hide', 'Hide game', () => act('hide', { key: g.key }))), 'right:8px;top:8px;gap:4px')),
  h('p.cut', { title: g.name }, g.name), h('small.cut', null, platLine(g)));
const row = g => h('div.item', null, picture('icon', g), hit(g), h('div.txt', null, h('b.cut', { style: 'display:block' }, g.name), h('small.cut', null, platLine(g) + (g.profile ? ' · Profile' : ''))),
  g.playing && playing(), h('div.row.on-hover', null, !g.playing && iconBtn('play', 'Play', () => act('play', { key: g.key })), iconBtn('edit', 'Edit profile', () => openGame(g, true)), iconBtn('hide', 'Hide game', () => act('hide', { key: g.key }))));
$('#search').oninput = e => { query = e.target.value.trim().toLowerCase(); drawGames(); };

// ---------------------------------------------------------------- side panel: one game, or add a game
function openSide(s, focus) {
  side = s; delete drawn.side;
  $('#side').classList.add('open'); $('#side').inert = false; $('#side').scrollTop = 0;
  drawSide();
  $(focus || s.add ? '#side form input, #side form button' : '#side .x')?.focus({ preventScroll: true });
}
function closeSide() { side = null; delete drawn.side; $('#side').classList.remove('open'); $('#side').inert = true; }
function field(label, key, extra) {
  return h('label', null, label, extra, h('input', { value: side[key], dir: 'auto', autocomplete: 'off', oninput() { side[key] = this.value; count(); } }));
}
function count() { const c = $('#side .count'); if (c) { const n = [...side.title.trim()].length; c.textContent = `${n}/140`; c.classList.toggle('red', n > 140); } }
function drawSide() {
  if (!side) return;
  const s = side, close = () => iconBtn('x', 'Close', closeSide, 'x');
  if (s.add) return part('side', [s.folder, s.error], () => [close(), h('h2', null, 'Add a game'), h('small', null, "For games the scan didn't find. Anything launched from inside its folder counts as this game"),
    h('form', { async onsubmit(e) { e.preventDefault(); const r = await act('add', { name: s.name, folder: s.folder }); if (r?.error) { s.error = r.error; draw(); } else closeSide(); } },
      h('label', null, 'Game folder'), h('div.row', { style: 'margin-top:6px' }, h('span.path.cut' + (s.folder ? '' : '.dim'), { title: s.folder }, s.folder || 'No folder selected'), btn('Browse', async () => {
        const d = await T.core.invoke('pick_folder');
        if (d && side === s) { s.folder = d; s.name = s.name.trim() || d.replace(/[\\/]+$/, '').split(/[\\/]/).pop(); draw(); }
      }, '', 'folder')),
      field('Game name, as it appears on Twitch or Kick', 'name'), s.error && h('p.note.red', { role: 'alert' }, s.error),
      h('div.row', null, h('button.btn.main', null, 'Add game'), btn('Cancel', closeSide, 'ghost')))]);
  const g = S.games.find(g => g.key === s.key);
  if (!g) return closeSide();
  part('side', [g, s.error], () => [close(),
    h('div.top', null, picture('cover', g), h('div', null, h('h2', { style: 'margin-right:32px' }, g.name), h('small', null, platLine(g)), g.playing && playing())),
    h('div.row', null, !g.playing && btn('Play', () => act('play', { key: g.key }), 'main', 'play'), btn('Hide game', () => { closeSide(); act('hide', { key: g.key }); }, 'ghost', 'hide')),
    h('section', null, h('h3', null, 'Game profile'), h('small', null, 'Set together with the category when you launch this game. Empty fields are left as they are'),
      h('form', { async onsubmit(e) { e.preventDefault(); s.error = (await act('profile', { key: g.key, title: s.title, tags: s.tags }))?.error; draw(); } },
        field('Stream title', 'title', h('span.mono.count', null, `${[...s.title.trim()].length}/140`)), field('Tags', 'tags'),
        h('small', { style: 'margin-top:8px' }, 'Separate with commas, e.g. English, Chill. Up to 10 tags, letters and numbers only'), s.error && h('p.note.red', { role: 'alert' }, s.error),
        h('div.row', null, h('button.btn.main', null, 'Save profile'), g.profile && btn('Clear', () => { s.title = s.tags = ''; s.error = null; act('profile', { key: g.key, title: '', tags: '' }); }, 'ghost')))),
    h('section', null, h('h3', null, 'Install folders'), (g.dirs.length ? g.dirs : ['None']).map(d => h('p.mono', { style: 'margin-top:8px' }, d)))]);
  count();
}

// ---------------------------------------------------------------- settings
const ERRORS = {
  denied: ['You declined on {n}', "Nothing was changed. Try again when you're ready."], expired: ['The sign-in expired', 'It took too long. Start a new one to try again.'],
  offline: ["Can't reach {n}", 'Check your internet connection, then try again.'], refused: ['{n} had a problem', "{n} didn't accept the request. Try again in a moment."],
  wrong_token: ["That sign-in can't be used", "{n} didn't grant the permission this app needs. Try again and approve everything it asks for."],
  busy: ["The sign-in couldn't start", 'Another program on this PC is using the address the browser comes back to. Close it, then try again.'],
};
function drawSettings() {
  for (const k of PLATFORMS) { const { stream, chat_state, live_wait, ...p } = S[k]; part('acc-' + k, p, () => account(k, p)); }
  toggles('behaviour', [['back_to_chatting', 'Switch to Just Chatting when I close a game', "Off keeps the last game's category until you start another one"],
    ['live_only', "Only switch while I'm live", 'Nothing changes on your channel until you go live. Checked about once a minute'],
    ['notifications', 'Show a notification when a game is detected', "Silent Windows notification when the window isn't in front"]]);
  part('test', 0, () => [btn('Send a test notification', () => act('test_notification'), 'small'),
    h('span', null, "Notifications show when the window isn't in front. Windows holds them while Do not disturb is on, which it can switch on by itself during full-screen games")]);
  toggles('extras', [['chat', 'Chat', 'Your chat on the Live tab, with badges and 7TV and BetterTTV emotes'], ['chat_anim', 'Animated emotes', 'Play moving emotes in chat. Off shows them still and uses less memory'],
    ['activity', 'Activity feed', 'New followers, subs, gifts, raids, cheers and first-time chatters to greet'], ['viewers', 'Viewer count and uptime', "On the Live tab while you're live, checked every 10 seconds"]]);
  $('#extras-chat_anim').closest('label').hidden = !S.settings.chat;
  $('#extras-note').textContent = "Each one is only loaded while it's on, so off costs no memory or CPU" + (linked().length ? '' : '. They need Twitch or Kick connected');
  part('updates', [S.update, S.update_state], () => h('div.body', null, S.update ? updateBody(false)
    : h('div.row', { style: 'margin:0' }, h('div', { style: 'flex:1' }, h('b', null, 'GameCue '), h('span.mono', null, S.version), h('small', null, "Checked automatically every 24 hours. The installer's checksum is verified")),
      btn('Check for updates', () => act('check_updates'), 'small'), btn('Send feedback', () => act('feedback'), 'ghost small'))));
}
function account(k, p) {
  const N = p.name, kick = k === 'kick', point = (ic, text) => h('div.point', null, icon(ic), h('span', null, text)), a = name => () => act(name, { platform: k });
  const connect = () => { act('connect', { platform: k }); toast({ text: `Opening ${N}…`, kind: 'info', ms: 1600 }); };
  let body;
  if (p.device) {
    body = [h('h2', null, `Approve on ${N}`), h('small', null, `${N} opened in your browser. Allow access there, and this app connects by itself`),
      h('p.note', null, 'Waiting for your approval', timer('left', p.device.expires_at)),
      h('div.row', null, btn(`Open ${N} again`, a('activation'), `t-${k}`, 'external'), btn('Cancel', a('cancel'), 'ghost'))];
  } else if (p.error) {
    const [t, s] = (ERRORS[p.error] || ERRORS.refused).map(x => x.replaceAll('{n}', N));
    body = [h('h2', null, t), h('small', null, s), point('shield', `Your ${N} account wasn't changed`), h('div.row', null, btn('Try again', connect, `t-${k}`), btn('Back', a('cancel'), 'ghost'))];
  } else if (p.connected) {
    const fact = (label, v) => h('div.cut', null, h('small', null, label), h('b', null, v));
    body = [h('h2', null, `Connected as ${p.login || 'your channel'}`), h('small', null, "Your category follows the game you're playing while game detection is on"),
      h('div.facts', null, fact('Current category', p.category.name || 'Checking…'), fact('Permission', kick ? 'Update channel' : p.followers_ok ? 'Broadcast, followers' : 'Manage broadcast'),
        fact('Last checked', p.checked ? timer('ago', p.checked, 'span') : 'Not yet')),
      point('lock', `Stored encrypted on this PC. Disconnecting also cancels the sign-in on ${N}'s side`),
      h('div.row', null, btn('Open my channel', a('channel'), '', 'external'), btn('Disconnect', a('disconnect'), 'danger', 'logout'))];
  } else body = [h('h2', null, `Connect your ${N} account`), h('small', null, `You approve it on ${kick ? 'kick.com' : 'twitch.tv'}. This app never sees your password`),
    point('shield', kick ? 'It can read your profile and channel, change your category, title and tags, and send messages, time out and ban in your chat when you do'
      : 'It can manage your broadcast (category, title and tags), read your followers, and send messages, time out and ban in your chat when you do'),
    point('lock', kick ? 'Your sign-in is encrypted on this PC. Our sign-in server passes it to Kick and never stores it' : 'Your sign-in is encrypted for your Windows account and never leaves this PC'),
    p.lost_login && h('p.note.amber', null, 'Your previous sign-in expired or came from an older version, connect again'),
    h('div.row', null, btn(`Connect with ${N}`, connect, `t-${k}`, k), h('small', null, 'You can disconnect any time'))];
  return [badge(k), h('div.body', null, body)];
}

// ---------------------------------------------------------------- updates: in Settings, and the pop-up
function updateBody(popup) {
  const u = S.update, st = S.update_state, p = st.progress || 0;
  return [h('h2', null, `Version ${u.version} is ${popup ? 'available' : 'ready'}`), h('small', null, `You have ${S.version}. Your games, settings and sign-ins are kept`),
    h('div.notes', { dir: 'auto', tabIndex: 0 }, (u.notes || 'No release notes.').trim()),
    st.busy && [h('div.bar', { role: 'progressbar', ariaValueNow: p }, h('i', { style: `transform:scaleX(${p / 100})` })), h('small', null, `Downloading… ${p}%`)],
    st.done && h('p.green', null, 'Installing, the app will restart'), st.error && h('p.red', { role: 'alert' }, st.error), !u.url && h('small', null, 'No installer attached to this release. Use the release page'),
    h('div.row', { style: 'margin-top:16px' }, btn(st.error ? 'Try again' : 'Install update', () => act('install_update'), 'main', 'download', { disabled: !u.url || st.busy || st.done }),
      popup && btn(st.busy ? 'Hide' : 'Later', () => act('update_later')), u.page && btn('Release page', () => act('release_page'), 'ghost'))];
}
function drawPopup() {
  const d = $('#popup'), on = !!(S.update && S.update_popup);
  if (on) part('popup', [S.update, S.update_state], () => updateBody(true));
  if (on && !d.open) { d.showModal(); d.querySelector('.btn')?.focus(); } else if (!on && d.open) d.close();
}
$('#popup').addEventListener('cancel', e => { e.preventDefault(); act('update_later'); });

// ---------------------------------------------------------------- toasts
let toastJob;
function toast({ text, kind, ms, action, id }) {
  const e = $('#toast'), hide = () => e.classList.remove('on');
  e.replaceChildren(h('span.dot' + ({ ok: '.green', game: '.green', warn: '.amber', error: '.red' }[kind] || '')), h('span', { dir: 'auto' }, text), action ? btn(action, () => { act('toast_action', { id }); hide(); }, 'ghost small') : '');
  e.classList.remove('on'); void e.offsetWidth; e.classList.add('on');
  clearTimeout(toastJob); toastJob = setTimeout(hide, ms || 3800);
}
function flash() { const e = $('#onair'); e.classList.remove('flash'); void e.offsetWidth; e.classList.add('flash'); }

// ---------------------------------------------------------------- window and keys
{
  const w = T.window.getCurrentWindow();
  for (const [id, ic, fn] of [['min', 'min', () => w.minimize()], ['max', 'max', () => w.toggleMaximize()], ['close', 'x', () => w.close()]]) { $('#w-' + id).append(icon(ic)); $('#w-' + id).onclick = fn; }
}
$('#close-chat').append(icon('x')); $('#close-chat').onclick = closeChat;
$('.search span').append(icon('search'));
for (const b of document.querySelectorAll('nav [data-page]')) { const p = b.dataset.page; b.prepend(icon(p === 'games' ? 'grid' : p)); b.onclick = () => go(p); }
$('#detection').onchange = e => act('detection', { on: e.target.checked });
addEventListener('pointermove', e => {                                   // the light on a button follows the pointer
  const b = e.target.closest?.('.btn');
  if (b) { const r = b.getBoundingClientRect(); b.style.setProperty('--x', `${e.clientX - r.left}px`); b.style.setProperty('--y', `${e.clientY - r.top}px`); }
}, { passive: true });
addEventListener('pointerdown', e => { if (side && !e.target.closest('#side, .hit, .icon, #toast, #rail, header, dialog')) closeSide(); });
addEventListener('contextmenu', e => { if (!e.target.closest('input, .notes, .code')) e.preventDefault(); });
addEventListener('keydown', e => {
  if (e.ctrlKey && e.key.toLowerCase() === 'f') { e.preventDefault(); go('games'); $('#search').focus(); $('#search').select(); }
  else if (e.key === 'Escape' && !$('#popup').open) {
    if (side) closeSide();
    else if (document.activeElement === $('#search')) { $('#search').value = query = ''; $('#search').blur(); drawGames(); }
  }
});

// ---------------------------------------------------------------- start: listen first, then ask, so nothing falls in between
(async () => {
  let early = [];
  const on = {
    state(s) { S = s; restyle(); draw(); }, toast, flash, art: artReady, goto: go,
    chat(m) { early ? early.push(m) : gotChat(m); },
    chat_clear: c => removeChat(m => m.platform === c.platform && (!c.login || m.login === c.login)), chat_delete: id => removeChat(m => m.id === id),
    unsent(t) { $('#message').value ||= t; },
  };
  await Promise.all(Object.entries(on).map(([k, f]) => T.event.listen(k, e => f(e.payload))));
  const d = await T.core.invoke('init'), last = d.chat.at(-1)?.n || 0;
  document.documentElement.classList.toggle('solid', !d.glass);
  on.state(d.state);
  waiting = d.chat.concat(early.filter(m => m.n > last)); early = null;
  flush();
})();
