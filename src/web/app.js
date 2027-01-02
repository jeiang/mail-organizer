// Keyboard-first driver for the page: tabs, a cursor per list, answers posted
// in the background in order, undo for review answers, and list reloads
// after each sync.
const $ = (s, el = document) => el.querySelector(s);
const $$ = (s, el = document) => [...el.querySelectorAll(s)];
document.documentElement.classList.add('js');

const csrf = $('input[name=csrf]').value;
let folders = JSON.parse($('#folders').textContent);
let version = document.body.dataset.version;
let reviewTotal = Number($('[data-total]')?.dataset.total ?? 0);
const tabs = ['inbox', 'review', 'rules'];
const cur = { inbox: null, review: null };
let tab;

const items = (t) => (t === 'inbox' ? $$('#inbox .row') : t === 'review' ? $$('#review .group') : []);

function show(t) {
  tab = t;
  for (const x of tabs) {
    $('#' + x).hidden = x !== t;
    const link = $(`[data-tab=${x}]`);
    if (x === t) link.setAttribute('aria-current', 'page');
    else link.removeAttribute('aria-current');
  }
  history.replaceState(null, '', '#' + t);
  if (t !== 'rules' && !cur[t]?.isConnected) select(t, items(t)[0]);
}

function select(t, el) {
  cur[t]?.classList.remove('cur');
  cur[t] = el ?? null;
  if (t === 'inbox') $('#pane').innerHTML = el ? $('.detail', el).innerHTML : '';
  if (!el) return;
  el.classList.add('cur');
  el.scrollIntoView({ block: 'nearest' });
}

function step(d) {
  const list = items(tab);
  if (!list.length) return;
  const i = list.indexOf(cur[tab]);
  select(tab, list[Math.max(0, Math.min(list.length - 1, i + d))]);
}

/** Takes a row or group out, moving the cursor on; returns how to put it back. */
function takeOut(t, el) {
  const list = items(t);
  const i = list.indexOf(el);
  const [parent, next] = [el.parentNode, el.nextSibling];
  el.remove();
  if (cur[t] === el || !cur[t]?.isConnected) select(t, list[i + 1] ?? list[i - 1]);
  return () => {
    parent.insertBefore(el, next?.isConnected ? next : null);
    if (tab !== t) show(t);
    select(t, el);
  };
}

function counts() {
  $('[data-count=inbox]').textContent = items('inbox').length;
  $('[data-count=review]').textContent = reviewTotal;
  const total = $('[data-total]');
  if (total) total.textContent = reviewTotal;
}

let toastTimer;
function toast(message, { error = false, undoable = false } = {}) {
  const t = $('#toast');
  t.replaceChildren(message);
  if (undoable) {
    const b = Object.assign(document.createElement('button'), { type: 'button', onclick: undo });
    b.innerHTML = 'Undo <kbd>u</kbd>';
    t.append(b);
  }
  t.className = 'show' + (error ? ' error' : '');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.className = ''; }, error ? 8000 : 4000);
}

// Posts run one at a time, in the order they were made.
let chain = Promise.resolve();
let pending = 0;
let sent = 0;
let stale = false;
function post(url, fields) {
  const body = new URLSearchParams({ csrf, js: '1', ...fields }).toString();
  const headers = { 'content-type': 'application/x-www-form-urlencoded' };
  pending++;
  sent++;
  const p = chain
    .then(async () => {
      const r = await fetch(url, { method: 'POST', headers, body });
      if (!r.ok) throw new Error((await r.text()) || r.statusText);
    })
    .finally(() => {
      pending--;
      if (!pending && stale) reload();
    });
  chain = p.catch(() => {});
  return p;
}

function move(row, fields) {
  if (!row) return;
  const folder = fields.folder ?? fields.create;
  const restore = takeOut('inbox', row);
  counts();
  toast(`Moved to ${folder}`);
  post(`/move/${row.dataset.key}`, fields).catch((err) => {
    restore();
    counts();
    toast(err.message, { error: true });
  });
}

function retry(url) {
  post(url, {}).then(() => toast('Will retry'), (err) => toast(err.message, { error: true }));
}

function refresh() {
  post('/refresh', {}).then(() => { toast('Syncing…'); watch(); }, (err) => toast(err.message, { error: true }));
}

function setKeys(group, keys) {
  group.dataset.keys = keys.join(' ');
  $('.n', group).textContent = keys.length;
  for (const b of $$('[data-group]', group)) b.value = `${b.dataset.group}|${group.dataset.keys}`;
}

let last = null;
function answer(button) {
  const group = button.closest('.group');
  const item = button.closest('.item');
  const [yes, keys] = button.value.split('|');
  const n = keys.split(' ').length;
  let restore;
  if (item) {
    const rest = group.dataset.keys.split(' ').filter((k) => k !== keys);
    const [parent, next] = [item.parentNode, item.nextSibling];
    item.remove();
    setKeys(group, rest);
    const putGroup = rest.length ? null : takeOut('review', group);
    restore = () => {
      putGroup?.();
      parent.insertBefore(item, next?.isConnected ? next : null);
      setKeys(group, [...group.dataset.keys.split(' ').filter(Boolean), keys]);
    };
  } else {
    restore = takeOut('review', group);
  }
  reviewTotal -= n;
  counts();
  const l = { pick: button.value, n, undone: false };
  l.restore = () => { restore(); reviewTotal += n; counts(); };
  l.done = post('/review/apply', { pick: button.value });
  last = l;
  toast(`${yes === 'yes' ? 'Yes' : 'No'} to ${n} message${n === 1 ? '' : 's'}`, { undoable: true });
  l.done.then(refill, (err) => {
    if (last === l) last = null;
    if (!l.undone) l.restore();
    toast(err.message, { error: true });
  });
  // Marking a filing wrong leaves the mail where it is, so ask where it belongs.
  const account = $('[data-refile]', group)?.dataset.account;
  if (yes === 'yes' || !account) return;
  openPicker(account, (folder, create) => refile(keys, folder, create).then(
    () => { if (last === l) last = null; refill(); },
    (err) => toast(err.message, { error: true, undoable: last === l }),
  ), 'Where does it belong? Esc leaves it there');
}

/** Loads more groups once the shown ones are answered. */
function refill() {
  if (!items('review').length && reviewTotal > 0) reload();
}

/** Moves filings to a picked folder; the server applies it at once. */
function refile(keys, folder, create) {
  toast(`Moving ${keys.split(' ').length} to ${folder}`);
  return post('/review/refile', { keys, [create ? 'create' : 'folder']: folder });
}

function refileGroup(group, folder, create) {
  const { keys } = group.dataset;
  const n = keys.split(' ').length;
  const restore = takeOut('review', group);
  reviewTotal -= n;
  counts();
  refile(keys, folder, create).then(refill, (err) => {
    restore();
    reviewTotal += n;
    counts();
    toast(err.message, { error: true });
  });
}

function undo() {
  const l = last;
  if (!l) return;
  last = null;
  l.undone = true;
  l.restore();
  post('/review/undo', { pick: l.pick })
    .then(() => toast('Undone'), (err) => { toast(err.message, { error: true }); reload(); });
}

function ages() {
  const now = Date.now() / 1000;
  for (const t of $$('time[data-ts]')) {
    const s = now - Number(t.dataset.ts);
    if (!t.dataset.ts || Number.isNaN(s)) continue;
    t.textContent = s < 60 ? 'just now' : s < 3600 ? `${Math.floor(s / 60)}m ago`
      : s < 86400 ? `${Math.floor(s / 3600)}h ago` : s < 30 * 86400 ? `${Math.floor(s / 86400)}d ago` : t.title.slice(0, 10);
  }
}

// Swaps in fresh lists, keeping each cursor on the same message where it still exists.
let reloading = false;
async function reload() {
  if (reloading) return;
  reloading = true;
  try {
    const before = sent;
    const doc = new DOMParser().parseFromString(await (await fetch('/')).text(), 'text/html');
    if (pending || sent !== before) { stale = true; return; }
    stale = false;
    version = doc.body.dataset.version;
    folders = JSON.parse($('#folders', doc).textContent);
    $('#status').replaceWith($('#status', doc));
    const keep = { inbox: cur.inbox?.dataset.key, review: cur.review?.dataset.keys.split(' ')[0] };
    $('#inbox .list').replaceWith($('#inbox .list', doc));
    $('#review form').replaceWith($('#review form', doc));
    $('#rules').replaceChildren(...$('#rules', doc).childNodes);
    reviewTotal = Number($('[data-total]')?.dataset.total ?? 0);
    counts();
    cur.inbox = cur.review = null;
    select('inbox', items('inbox').find((r) => r.dataset.key === keep.inbox) ?? items('inbox')[0]);
    select('review', items('review').find((g) => g.dataset.keys.split(' ').includes(keep.review)) ?? items('review')[0]);
    last = null;
    ages();
  } catch (err) {
    toast(`Could not reload: ${err.message}`, { error: true });
  } finally {
    reloading = false;
  }
}

async function poll() {
  ages();
  if (document.hidden) return;
  try {
    const r = await fetch('/status');
    if (!r.ok) return;
    const { version: v } = await r.json();
    if (v !== version) { stale = true; if (!pending) reload(); }
  } catch {}
}
setInterval(poll, 15000);
document.addEventListener('visibilitychange', poll);
let fast;
/** Polls every 3 s for a minute, to show a requested sync soon after it ends. */
function watch() {
  let n = 0;
  clearInterval(fast);
  fast = setInterval(() => { poll(); if (++n >= 20) clearInterval(fast); }, 3000);
}

// Folder picker.
const picker = $('#picker');
const q = $('#picker-q');
const list = $('#picker-list');
let choices = [];
let chosen = 0;
let pickAccount;
let onPick;
function openPicker(account, cb, hint = 'Move to… type to filter, Enter to pick') {
  [pickAccount, onPick, chosen, q.value, q.placeholder] = [account, cb, 0, '', hint];
  draw();
  picker.showModal();
  q.focus();
}
function draw() {
  const text = q.value.trim();
  const lower = text.toLowerCase();
  const all = folders[pickAccount] ?? [];
  const fuzzy = (f) => { let i = 0; for (const ch of f.toLowerCase()) if (ch === lower[i]) i++; return i === lower.length; };
  const rank = (f) => { const l = f.toLowerCase(); return l === lower ? 0 : l.startsWith(lower) ? 1 : l.includes(lower) ? 2 : 3; };
  choices = all.filter(fuzzy).sort((a, b) => rank(a) - rank(b)).map((f) => ({ f }));
  if (text && !all.some((f) => f.toLowerCase() === lower)) choices.push({ f: text, create: true });
  list.replaceChildren(...choices.map((c, i) => {
    const li = document.createElement('li');
    li.setAttribute('role', 'option');
    li.setAttribute('aria-selected', String(i === chosen));
    li.textContent = c.create ? `Create “${c.f}” and move` : c.f;
    li.onclick = () => choose(c);
    return li;
  }));
  list.children[chosen]?.scrollIntoView({ block: 'nearest' });
}
function choose(c) {
  if (!c || !picker.open) return;
  picker.close();
  onPick(c.f, Boolean(c.create));
}
q.addEventListener('input', () => { chosen = 0; draw(); });
q.addEventListener('keydown', (e) => {
  const d = e.key === 'ArrowDown' || (e.ctrlKey && e.key === 'n') ? 1 : e.key === 'ArrowUp' || (e.ctrlKey && e.key === 'p') ? -1 : 0;
  if (d) { chosen = Math.max(0, Math.min(choices.length - 1, chosen + d)); draw(); e.preventDefault(); }
  else if (e.key === 'Enter') { choose(choices[chosen]); e.preventDefault(); }
});
picker.addEventListener('click', (e) => { if (e.target === picker) picker.close(); });

document.addEventListener('submit', (e) => {
  const form = e.target;
  if (!form.hasAttribute('data-js')) return;
  e.preventDefault();
  const b = e.submitter;
  const url = b?.getAttribute('formaction') || form.getAttribute('action');
  if (url === '/refresh') refresh();
  else if (url === '/review/apply') answer(b);
  else if (url.startsWith('/retry/')) retry(url);
  else if (url.startsWith('/move/')) move(b.closest('.row') ?? cur.inbox, { [b.name]: b.value });
});

document.addEventListener('click', (e) => {
  const refiller = e.target.closest('[data-refile]');
  if (refiller) {
    openPicker(refiller.dataset.account, (f, create) => refileGroup(refiller.closest('.group'), f, create));
    return;
  }
  const mover = e.target.closest('[data-move]');
  if (mover) {
    const row = mover.closest('.row') ?? cur.inbox;
    openPicker(row.dataset.account, (f, create) => move(row, { [create ? 'create' : 'folder']: f }));
    return;
  }
  const row = e.target.closest('#inbox .row');
  if (row && !e.target.closest('button,a')) return select('inbox', row);
  const group = e.target.closest('#review .group');
  if (group) select('review', group);
});

document.addEventListener('keydown', (e) => {
  if (picker.open || e.metaKey || e.ctrlKey || e.altKey || e.target.closest?.('input,textarea,select')) return;
  const k = e.key;
  if (tabs[Number(k) - 1]) return show(tabs[Number(k) - 1]);
  if (k === 'r') return refresh();
  if (k === 'u') return undo();
  if (k === '?') { $('#help').hidden = !$('#help').hidden; return; }
  if (k === 'j' || k === 'ArrowDown') { e.preventDefault(); return step(1); }
  if (k === 'k' || k === 'ArrowUp') { e.preventDefault(); return step(-1); }
  const scope = tab === 'inbox' ? (window.matchMedia('(max-width:760px)').matches ? cur.inbox : $('#pane')) : cur[tab];
  const target = scope && $(`[data-key="${CSS.escape(k)}"]`, scope);
  if (target) { e.preventDefault(); target.click(); }
});

window.addEventListener('hashchange', () => { const t = location.hash.slice(1); if (tabs.includes(t)) show(t); });

const themeButton = $('#theme'), systemTheme = matchMedia('(prefers-color-scheme: dark)');
function savedTheme() { try { return localStorage.getItem('theme'); } catch { return null; } }
function setTheme(mode, save = true) {
  const dark = mode === 'dark';
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  if (save) try { localStorage.setItem('theme', dark ? 'dark' : 'light'); } catch {}
  themeButton.setAttribute('aria-pressed', String(dark));
  themeButton.title = dark ? 'Switch to light mode' : 'Switch to dark mode';
}
const initialTheme = document.documentElement.dataset.theme;
setTheme(initialTheme === 'dark' || initialTheme === 'light' ? initialTheme : systemTheme.matches ? 'dark' : 'light', false);
systemTheme.addEventListener('change', (e) => { if (!savedTheme()) setTheme(e.matches ? 'dark' : 'light', false); });
themeButton.addEventListener('click', () => setTheme(document.documentElement.dataset.theme === 'dark' ? 'light' : 'dark'));

const want = location.hash.slice(1);
show(tabs.includes(want) ? want : items('inbox').length ? 'inbox' : 'review');
if (!cur.review) select('review', items('review')[0]);
ages();
