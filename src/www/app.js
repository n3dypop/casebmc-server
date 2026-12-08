'use strict';
// casebmc-server dashboard: the stacks, and casebmc's readings, history,
// settings and actions. Plain DOM, no external resources. Every value from
// the machine is inserted as text, never as HTML.
const $ = (id) => document.getElementById(id);
const el = (tag, props, ...kids) => { const e = document.createElement(tag); Object.assign(e, props || {}); for (const k of kids) if (k != null && k !== '') e.append(k); return e; };
const NS = 'http://www.w3.org/2000/svg';
const svgEl = (tag, attrs) => { const e = document.createElementNS(NS, tag); for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, v); return e; };
const fmtBytes = (b) => { const u = ['B', 'K', 'M', 'G', 'T']; let i = 0; while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; } return b.toFixed(i ? 1 : 0) + u[i]; };
const when = (secs) => new Date(secs * 1000).toLocaleString();
const clock = (secs, sec) => new Date(secs * 1000).toLocaleTimeString([], sec ? { hour: '2-digit', minute: '2-digit', second: '2-digit' } : { hour: '2-digit', minute: '2-digit' });
const ago = (secs) => {
  const d = Date.now() / 1000 - secs;
  if (d < 60) return 'just now';
  if (d < 3600) return Math.floor(d / 60) + ' min ago';
  if (d < 86400) return Math.floor(d / 3600) + ' h ago';
  return Math.floor(d / 86400) + ' d ago';
};
const span = (secs) => (secs < 3600 ? Math.round(secs / 60) + ' min' : secs < 86400 ? (secs / 3600).toFixed(1) + ' h' : (secs / 86400).toFixed(1) + ' d');
let token = sessionStorage.getItem('casebmc-server-token') || '';
let status = null;
let stacks = null;
let host = 'casebmc-server';
let version = '';
// Stacks with an operation going (name -> op): their buttons stay off across redraws.
const busy = new Map();
let unit = 'C';
const toUnit = (c) => (unit === 'F' ? c * 9 / 5 + 32 : c);
const tText = (c) => (c == null ? '--' : toUnit(c).toFixed(unit === 'F' ? 0 : 1) + '°' + unit);

// --- Icons (drawn here, one stroke) --------------------------------------
const ICONS = {
  ok: 'M8 1.6a6.4 6.4 0 1 1 0 12.8A6.4 6.4 0 0 1 8 1.6zM5 8.3l2 2 4-4.5',
  bad: 'M8 1.6a6.4 6.4 0 1 1 0 12.8A6.4 6.4 0 0 1 8 1.6zM5.7 5.7l4.6 4.6M10.3 5.7l-4.6 4.6',
  info: 'M8 1.6a6.4 6.4 0 1 1 0 12.8A6.4 6.4 0 0 1 8 1.6zM8 4.8V8l2.2 1.5',
  idle: 'M8 1.6a6.4 6.4 0 1 1 0 12.8A6.4 6.4 0 0 1 8 1.6zM5.5 8h5',
  warn: 'M8 2.2l6.3 11.3H1.7zM8 6.6v3.2M8 11.6v.1',
  x: 'M4 4l8 8M12 4l-8 8',
};
function icon(kind) {
  const s = svgEl('svg', { class: 'i', viewBox: '0 0 16 16', 'aria-hidden': 'true' });
  s.append(svgEl('path', { d: ICONS[kind] || ICONS.idle }));
  return s;
}
const stateWord = (level, text) => el('span', { className: 'state k-' + level }, icon(level), text);

// --- Feedback: toasts and the live indicator --------------------------------
function toast(text, kind) {
  kind = kind || 'ok';
  const close = el('button', { type: 'button', className: 'quiet', title: 'Dismiss' }, icon('x'));
  close.setAttribute('aria-label', 'Dismiss');
  const t = el('div', { className: 'toast' }, el('span', { className: 'k-' + kind }, icon(kind)), el('p', { textContent: text }), close);
  close.onclick = () => t.remove();
  const box = $('toasts');
  box.append(t);
  while (box.children.length > 4) box.firstChild.remove();
  // Errors stay until dismissed; the rest go by themselves.
  if (kind !== 'bad') setTimeout(() => t.remove(), 5000);
}

function live(ok, text) {
  $('live').className = 'live' + (ok ? '' : ' off');
  $('livetext').textContent = text;
}

// --- Fetching -----------------------------------------------------------------
async function call(path, opt) {
  let r;
  try {
    r = await fetch(path, opt);
  } catch (_) {
    const e = new Error('the dashboard is not answering');
    e.network = true;
    throw e;
  }
  const j = await r.json().catch(() => ({ ok: false, error: 'HTTP ' + r.status }));
  return [r, j];
}

async function get(path) {
  const [r, j] = await call(path, { cache: 'no-store' });
  if (!j.ok) throw new Error(j.error || 'HTTP ' + r.status);
  return j.data;
}

// With the token. `body` makes it a POST.
async function api(path, body) {
  const opt = { headers: { Authorization: 'Bearer ' + token }, cache: 'no-store' };
  if (body) { opt.method = 'POST'; opt.headers['Content-Type'] = 'application/json'; opt.body = JSON.stringify(body); }
  const [r, j] = await call(path, opt);
  if (r.status === 401) forget();
  if (!j.ok) { const e = new Error(j.error || 'HTTP ' + r.status); e.output = j.data; throw e; }
  return j.data;
}

// --- What is wrong: in the rail, and listed above the work areas ------------
let stackAlerts = [];
let sysAlerts = [];
let shownAlerts = '';
function drawAlerts() {
  const all = stackAlerts.concat(sysAlerts);
  document.title = (all.length ? '(' + all.length + ') ' : '') + (host === 'casebmc-server' ? host : host + ' · casebmc-server');
  const key = JSON.stringify([all, !!(stacks && status)]);
  if (key === shownAlerts) return;
  shownAlerts = key;
  const ov = $('overall');
  if (all.length) {
    ov.className = 'overall k-bad';
    ov.replaceChildren(icon('bad'), el('a', { href: '#alerts', textContent: all.length === 1 ? '1 problem' : all.length + ' problems' }));
  } else if (stacks && status) {
    ov.className = 'overall k-ok';
    ov.replaceChildren(icon('ok'), 'All clear');
  } else ov.replaceChildren();
  const box = $('alerts');
  box.hidden = !all.length;
  if (!all.length) { box.replaceChildren(); return; }
  box.replaceChildren(icon('warn'), el('div', {},
    el('strong', { textContent: all.length === 1 ? 'Needs attention' : all.length + ' things need attention' }),
    el('ul', {}, ...all.map((t) => el('li', { textContent: t })))));
}

// --- Stacks ------------------------------------------------------------------
const ACTIVE = ['active', 'activating', 'reloading'];
const LEVEL = { up: 'ok', down: 'bad', starting: 'info', stopping: 'info', stopped: 'idle' };
const DOING = { start: 'Starting', stop: 'Stopping', restart: 'Restarting', reload: 'Reloading', run: 'Running' };
// The operation waiting for its second press, and where focus goes on redraw.
let confirming = null;
let focusKey = '';

async function loadStacks() {
  try {
    stacks = await get('/api/v1/stacks');
    // Someone selecting text in the list (to copy a value): redraw next time.
    const sel = getSelection();
    if (sel && !sel.isCollapsed && $('stacks').contains(sel.anchorNode)) return;
    drawStacks();
  } catch (e) {
    if (e.network) live(false, 'Offline, retrying');
    $('stacks').replaceChildren(el('p', { className: 'k-bad empty', textContent: 'Stacks unavailable: ' + e.message }));
  }
}

// Stacks whose details are open, kept across redraws.
const openStacks = new Set();
const dur = (s) => (s < 60 ? 'under a minute' : s < 3600 ? Math.floor(s / 60) + ' min'
  : s < 86400 ? Math.floor(s / 3600) + ' h ' + Math.floor((s % 3600) / 60) + ' min'
  : Math.floor(s / 86400) + ' d ' + Math.floor((s % 86400) / 3600) + ' h');
const KIND = { compose: 'Compose project', local: 'Command run as a service', unit: 'systemd unit', schedule: 'Timer' };
// Two kinds of stack, each with columns that fit it.
const GROUPS = [
  { id: 'svc', title: 'Services', test: (s) => s.mode !== 'schedule', cols: ['Stack', 'State', 'Health', 'In this state'] },
  { id: 'job', title: 'Scheduled jobs', test: (s) => s.mode === 'schedule', cols: ['Job', 'State', 'Last result', 'Schedule'] },
];

function drawStacks() {
  if (!stacks) return;
  const active = document.activeElement;
  const want = focusKey || (active && active.dataset ? active.dataset.key : '');
  focusKey = '';
  const counts = {};
  stackAlerts = [];
  if (!stacks.length) {
    $('stacks').replaceChildren(el('p', { className: 's empty', textContent: 'No stacks installed yet. Install one on the Pi with `sudo casebmc-server install <name>`.' }));
    $('stacksum').textContent = '';
    drawAlerts();
    return;
  }
  const out = [];
  for (const g of GROUPS) {
    const list = stacks.filter(g.test);
    if (!list.length) continue;
    const cols = el('div', { className: 'scols' }, ...g.cols.map((c) => el('span', { textContent: c })));
    cols.setAttribute('aria-hidden', 'true');
    const box = el('div', { className: 'sgroup' },
      el('h3', { className: 'gtitle', id: 'g-' + g.id }, g.title + ' ', el('span', { className: 's', textContent: String(list.length) })), cols);
    box.setAttribute('role', 'group');
    box.setAttribute('aria-labelledby', 'g-' + g.id);
    for (const s of list) {
      const word = s.error ? 'error' : (s.monitor && s.monitor.state) || 'no report';
      counts[word] = (counts[word] || 0) + 1;
      box.append(stackRow(s, word));
    }
    out.push(box);
  }
  $('stacks').replaceChildren(...out);
  const order = ['up', 'starting', 'stopping', 'stopped', 'down', 'error'];
  const parts = Object.keys(counts).sort((a, b) => order.indexOf(a) - order.indexOf(b)).map((k) => counts[k] + ' ' + k);
  $('stacksum').textContent = counts.up === stacks.length ? 'all ' + stacks.length + ' up' : parts.join(', ');
  if (want) {
    const b = $('stacks').querySelector('[data-key="' + CSS.escape(want) + '"]');
    if (b && !b.disabled) b.focus();
  }
  drawAlerts();
}

function stackRow(s, word) {
  const m = s.monitor || {};
  const level = s.error ? 'bad' : m.state ? LEVEL[m.state] || 'warn' : 'idle';
  if (s.error) stackAlerts.push(s.name + ': ' + s.error);
  else if (m.state === 'down') stackAlerts.push(s.name + ' is down' + (m.detail ? ': ' + m.detail : ''));
  else if (level === 'warn') stackAlerts.push(s.name + ': ' + m.state + (m.detail ? ' (' + m.detail + ')' : ''));

  // Name: it opens the details.
  const open = openStacks.has(s.name);
  const id = 'sd-' + s.name;
  const btn = el('button', { type: 'button', className: 'sopen' }, chevron(), el('span', { textContent: s.name }));
  btn.dataset.key = s.name + ':open';
  btn.setAttribute('aria-expanded', String(open));
  btn.setAttribute('aria-controls', id);
  btn.onclick = () => {
    if (openStacks.has(s.name)) {
      openStacks.delete(s.name);
      if (confirming && confirming.name === s.name) clearConfirm();
    } else openStacks.add(s.name);
    focusKey = s.name + ':open';
    drawStacks();
  };
  const name = el('div', { className: 'sname' }, btn, s.description ? el('div', { className: 's', textContent: s.description }) : '');
  // Its pages (stack.toml's links): only http and https, opened in a new tab.
  const links = (s.links || []).filter((l) => /^https?:\/\//i.test(l.url));
  if (links.length) {
    name.append(el('div', { className: 'slinks' }, ...links.map((l) => {
      const a = el('a', { href: l.url, target: '_blank', rel: 'noopener noreferrer', title: l.url }, el('span', { textContent: l.name }), outIcon());
      a.setAttribute('aria-label', l.name + ' of ' + s.name + ' (opens in a new tab)');
      a.dataset.key = s.name + ':link:' + l.name;
      return a;
    })));
  }

  // What its monitor says, on one line; the whole text is in the details.
  const said = s.error || m.detail || (m.state ? '' : 'Its monitor has not reported yet.');
  const sum = el('div', { className: 'ssum', textContent: said, title: said });

  // When: how long in this state, or for a job its time and last run.
  const time = el('div', { className: 'stime' });
  if (s.mode === 'schedule') {
    time.append(el('div', { textContent: s.schedule ? (/^\d{1,2}:\d{2}$/.test(s.schedule) ? 'daily at ' + s.schedule : s.schedule) : 'no timer' }));
    const r = s.last_run;
    time.append(el('div', { className: 's', textContent: r ? 'last run ' + ago(r.time) + (r.ok ? '' : ', failed') : 'no run yet', title: r ? when(r.time) : '' }));
  } else if (m.since && !s.error) {
    time.append(el('span', { textContent: 'for ' + dur(Date.now() / 1000 - m.since), title: 'since ' + when(m.since) }));
  }

  const row = el('div', { className: 'srow' + (level === 'bad' || level === 'warn' ? ' lv-' + level : '') + (open ? ' open' : '') },
    name, el('div', { className: 'sstate' }, stateWord(level, word)), sum, time);
  if (open) row.append(details(s, m, said, id));
  return row;
}

function outIcon() {
  const s = svgEl('svg', { class: 'i', viewBox: '0 0 16 16', 'aria-hidden': 'true' });
  s.append(svgEl('path', { d: 'M9.5 2.5h4v4M13.5 2.5L7.5 8.5M11.5 9.5v4h-9v-9h4' }));
  return s;
}

function chevron() {
  const s = svgEl('svg', { class: 'i chev', viewBox: '0 0 16 16', 'aria-hidden': 'true' });
  s.append(svgEl('path', { d: 'M6 3.5l4.5 4.5L6 12.5' }));
  return s;
}

// The details of one stack: what its monitor reports, its service, its buttons.
function details(s, m, said, id) {
  const facts = (title, pairs, lead) => {
    if (!pairs.length && !lead) return '';
    const dl = el('dl', { className: 'facts' });
    for (const [k, v, t] of pairs) dl.append(el('div', {}, el('dt', { textContent: k }), el('dd', { textContent: v, title: t || '' })));
    return el('div', { className: 'fgroup' }, el('h4', { textContent: title }), lead ? el('p', { className: 'report', textContent: lead }) : '', pairs.length ? dl : '');
  };
  const reported = Object.entries(m.values || {}).map(([k, v]) => [k, typeof v === 'string' ? v : JSON.stringify(v)]);
  const svc = s.mode ? [['kind', KIND[s.mode] || s.mode], ['service', s.running || 'unknown']] : [];
  if (m.checked) svc.push(['last check', ago(m.checked), when(m.checked)]);
  if (m.ok != null) svc.push(['checks', m.ok + ' passed, ' + (m.ng || 0) + ' failed']);
  if (m.since) svc.push(['since', when(m.since)]);
  if (s.last_run) svc.push(['last run', ago(s.last_run.time) + ', ' + (s.last_run.ok ? 'done' : 'failed (' + (s.last_run.result || '?') + ')'), when(s.last_run.time)]);
  if (s.critical) svc.push(['stop', 'from the command only']);
  const acts = token ? buttons(s) : el('p', { className: 's', textContent: 'Starting, stopping and logs need the token.' });
  return el('div', { className: 'sdet', id }, el('div', { className: 'fcols' }, facts('Reported by its monitor', reported, said.length > 40 ? said : ''), facts('Service', svc)), acts);
}

function clearConfirm() {
  if (confirming) clearTimeout(confirming.timer);
  confirming = null;
}
// The first press of a stop or restart asks, in place, for a second one.
function askFirst(s, what, text, ok, danger) {
  clearConfirm();
  confirming = { name: s.name, what, text, ok, danger, timer: setTimeout(() => { confirming = null; drawStacks(); }, 10000) };
  focusKey = s.name + ':confirm';
  drawStacks();
}

function buttons(s) {
  const box = el('div', { className: 'acts' });
  if (confirming && confirming.name === s.name) {
    const c = confirming;
    const yes = el('button', { type: 'button', className: c.danger ? 'go-danger' : 'press', textContent: c.ok });
    yes.dataset.key = s.name + ':confirm';
    yes.onclick = () => { clearConfirm(); op(s, c.what); };
    const no = el('button', { type: 'button', textContent: 'Cancel' });
    no.dataset.key = s.name + ':cancel';
    no.onclick = () => { clearConfirm(); focusKey = s.name + ':' + c.what; drawStacks(); };
    box.append(el('span', { className: 'ask', textContent: c.text }), yes, no);
    return box;
  }
  const doing = busy.get(s.name);
  const add = (what, label, fn, danger) => {
    const b = el('button', { type: 'button', className: danger ? 'danger' : '', disabled: !!doing });
    b.dataset.key = s.name + ':' + what;
    if (doing === what) { b.append(el('span', { className: 'spin' }), DOING[what] + '…'); b.setAttribute('aria-busy', 'true'); } else b.append(label);
    b.onclick = fn;
    box.append(b);
  };
  // `running` is unknown ('') for a unit of a user's manager: offer both.
  const active = ACTIVE.includes(s.running), known = s.running !== '';
  if (s.mode === 'schedule') add('run', 'Run now', () => op(s, 'run'));
  if (!active || !known) add('start', 'Start', () => op(s, 'start'));
  if (s.mode !== 'schedule' && (active || !known)) add('restart', 'Restart', () => askFirst(s, 'restart', 'Restart ' + s.name + '? Its service stops and starts again.', 'Restart'));
  if (s.reload && (active || !known)) add('reload', 'Reload', () => op(s, 'reload'));
  add('logs', 'Logs', () => openLogs(s.name));
  if ((active || !known) && !s.critical) add('stop', 'Stop', () => askFirst(s, 'stop', 'Stop ' + s.name + '? Its monitor runs on_down first, and it no longer starts at boot.', 'Stop', true), true);
  return box;
}

$('stacks').addEventListener('keydown', (e) => {
  if (e.key !== 'Escape' || !confirming) return;
  focusKey = confirming.name + ':' + confirming.what;
  clearConfirm();
  drawStacks();
});

async function op(s, what) {
  if (busy.has(s.name)) return;
  busy.set(s.name, what);
  focusKey = s.name + ':open';
  drawStacks();
  try {
    const out = await api('/api/v1/stacks/' + s.name + '/' + what, {});
    const last = String(out || '').trim().split('\n').pop();
    toast(s.name + ': ' + what + ' done' + (last ? ' (' + last + ')' : ''));
  } catch (e) {
    toast(s.name + ': ' + what + ' failed: ' + e.message, 'bad');
  }
  busy.delete(s.name);
  loadStacks();
}

let logOf = '';
async function loadLogs() {
  if (!logOf) return;
  $('logname').textContent = 'Logs of ' + logOf;
  $('log').textContent = 'loading…';
  try {
    const q = '?lines=' + $('loglines').value + ($('logmon').checked ? '&monitor=1' : '');
    $('log').textContent = (await api('/api/v1/stacks/' + logOf + '/logs' + q)) || 'No lines yet.';
  } catch (e) {
    $('log').textContent = e.message + (e.output ? '\n' + e.output : '');
  }
  $('log').scrollTop = $('log').scrollHeight;
}
function openLogs(name) {
  logOf = name;
  $('logbox').hidden = false;
  loadLogs();
  $('logbox').scrollIntoView({ block: 'nearest', behavior: matchMedia('(prefers-reduced-motion: reduce)').matches ? 'auto' : 'smooth' });
  $('logname').focus({ preventScroll: true });
}
$('logrefresh').onclick = loadLogs;
$('logmon').onchange = loadLogs;
$('loglines').onchange = loadLogs;
$('logclose').onclick = () => {
  const back = $('stacks').querySelector('[data-key="' + CSS.escape(logOf + ':logs') + '"]');
  logOf = '';
  $('logbox').hidden = true;
  if (back) back.focus();
};

// --- Readings: one row per channel, its value and its own trace --------------
const pct = (x) => x.toFixed(0);
const level = (x, warn, bad) => (x >= bad ? 'bad' : x >= warn ? 'warn' : '');
const RANGES = [['5 min', 300], ['30 min', 1800], ['1 h', 3600], ['6 h', 21600], ['24 h', 86400]];
const CSV_KEYS = ['cpu_temperature', 'cpu_percent', 'memory_percent', 'fan_rpm', 'fan_level', 'net_rx_bps', 'net_tx_bps', 'battery_percent'];
let range = 3600;
let samples = [];

function readingsOf(d) {
  const s = d.system, f = d.fan, out = [];
  const freq = s.cpu_freq_mhz != null ? (s.cpu_freq_mhz / 1000).toFixed(2) + ' GHz, ' : '';
  out.push({ key: 'cpu', name: 'CPU', sub: freq + 'load ' + s.load.map((x) => x.toFixed(2)).join(' '), value: pct(s.cpu_percent), unit: '%', level: level(s.cpu_percent, 85, 95), series: [{ k: 'cpu_percent', fmt: (x) => pct(x) + '%' }] });
  const t = s.cpu_temperature;
  const tl = t == null ? '' : level(t, 70, 80);
  out.push({ key: 'temp', name: 'Temperature', sub: s.nvme_temperature != null ? 'NVMe ' + tText(s.nvme_temperature) : 'CPU', value: tText(t), level: tl, tag: tl === 'bad' ? 'hot' : tl ? 'warm' : '', series: [{ k: 'cpu_temperature', fmt: tText, map: toUnit }] });
  out.push({ key: 'mem', name: 'Memory', sub: fmtBytes(s.memory_used) + ' of ' + fmtBytes(s.memory_total) + (s.swap_used ? ', swap ' + fmtBytes(s.swap_used) : ''), value: pct(s.memory_percent), unit: '%', level: level(s.memory_percent, 85, 95), series: [{ k: 'memory_percent', fmt: (x) => pct(x) + '%' }] });
  // The Pi 5's own fan and the case fans are separate: one row each, so
  // "off" for the one is not read as the other.
  const runBy = { kernel: 'run by the kernel', casebmc: 'run by casebmc', failsafe: 'failsafe: full speed' };
  const fanSub = [f.rpm != null ? f.rpm + ' RPM' : '', f.controller ? runBy[f.controller] || f.controller : ''].filter(Boolean).join(', ');
  // Case fans alone (no Pi 5 fan): their row says it all, unless something is wrong.
  if (f.pwm_present || f.gpio_fan_on == null || f.stalled || f.failsafe) out.push({ key: 'fan', name: f.pwm_present ? 'Pi 5 fan' : 'Fan', sub: fanSub, value: f.level_name, level: f.stalled || f.failsafe ? 'bad' : '', tag: f.stalled ? 'stalled' : f.failsafe ? 'failsafe' : '', series: [{ k: 'fan_rpm', fmt: (x) => x.toFixed(0) + ' RPM' }, { k: 'fan_level', fmt: (x) => 'level ' + x.toFixed(0) }] });
  if (f.gpio_fan_on != null) {
    out.push({ key: 'casefan', name: 'Case fans', sub: 'switched on GPIO', value: f.gpio_fan_on ? 'on' : 'off', series: [], note: 'on or off only, no speed sensor' });
  }
  for (const k of s.disks) {
    if (!k.mounted) continue;
    const lv = level(k.percent, 85, 95);
    out.push({ key: 'disk:' + k.name, name: 'Disk ' + k.name, sub: fmtBytes(k.fs_used) + ' of ' + fmtBytes(k.fs_total) + (k.temperature != null ? ', ' + tText(k.temperature) : ''), value: pct(k.percent), unit: '%', level: lv, tag: lv ? 'almost full' : '', bar: k.percent / 100 });
  }
  out.push({ key: 'rx', name: 'Download', sub: 'all interfaces', value: fmtBytes(s.net_rx_bps), unit: '/s', series: [{ k: 'net_rx_bps', fmt: (x) => fmtBytes(x) + '/s' }] });
  out.push({ key: 'tx', name: 'Upload', sub: 'all interfaces', value: fmtBytes(s.net_tx_bps), unit: '/s', series: [{ k: 'net_tx_bps', fmt: (x) => fmtBytes(x) + '/s' }] });
  if (d.ups) {
    const u = d.ups;
    out.push({ key: 'bat', name: 'Battery', sub: (u.charging ? 'charging' : u.on_battery ? 'discharging' : 'idle') + (u.runtime_secs ? ', ' + Math.round(u.runtime_secs / 60) + ' min left' : ''), value: String(u.percent), unit: '%', level: u.on_battery ? (u.percent <= 20 ? 'bad' : 'warn') : '', tag: u.on_battery ? 'on battery' : '', series: [{ k: 'battery_percent', fmt: (x) => pct(x) + '%' }] });
  }
  return out;
}

const rows = new Map();
let built = '';
function drawReadings(list) {
  const keys = list.map((r) => r.key).join('|');
  if (keys !== built) {
    built = keys;
    rows.clear();
    $('readings').replaceChildren(...list.map((r) => {
      const o = { sub: el('span', { className: 's' }), value: el('div', { className: 'rvalue' }), trace: el('div', { className: 'rtrace' }), range: el('div', { className: 'rrange' }) };
      o.title = el('h3');
      o.row = el('div', { className: 'rrow' }, el('div', { className: 'rlabel' }, o.title, o.sub), o.value, o.trace, o.range);
      rows.set(r.key, o);
      return o.row;
    }));
  }
  for (const r of list) {
    const o = rows.get(r.key);
    const first = !o.spec;
    o.spec = r;
    o.row.className = 'rrow' + (r.level ? ' lv-' + r.level : '');
    o.title.textContent = r.name;
    o.sub.textContent = r.sub || '';
    o.value.replaceChildren(r.value, r.unit ? el('small', { textContent: r.unit }) : '', r.tag ? el('span', { className: 'tag', textContent: r.tag }) : '');
    if (r.bar != null) {
      if (!o.bar) { o.bar = el('span'); o.trace.replaceChildren(el('div', { className: 'bar' }, o.bar)); }
      o.bar.style.transform = 'scaleX(' + Math.max(0, Math.min(1, r.bar)) + ')';
    } else if (first) drawTrace(o);
  }
}

function drawTrace(o) {
  const r = o.spec;
  if (!r || r.bar != null) return;
  const ser = r.series.find((x) => samples.some((p) => p[x.k] != null));
  const data = ser ? samples.filter((p) => p[ser.k] != null) : [];
  if (r.note) {
    o.trace.replaceChildren(el('div', { className: 'none', textContent: r.note }));
    o.range.textContent = '';
    return;
  }
  if (data.length < 2) {
    o.trace.replaceChildren(el('div', { className: 'none', textContent: samples.length && !ser ? 'not recorded by casebmcd' : 'collecting, the trace starts after a few readings' }));
    o.range.textContent = '';
    return;
  }
  // A trace shorter than the range (casebmcd started lately) fills the width.
  const now = Date.now() / 1000, t0 = Math.max(now - range, data[0].t), width = Math.max(now - t0, 1);
  const W = 300, H = 44;
  const val = (p) => (ser.map ? ser.map(p[ser.k]) : p[ser.k]);
  let low = data[0], high = data[0];
  for (const p of data) { if (val(p) < val(low)) low = p; if (val(p) > val(high)) high = p; }
  let lo = val(low), hi = val(high);
  if (hi - lo < 1e-9) { lo -= 1; hi += 1; }
  const pad = (hi - lo) * 0.12; lo -= pad; hi += pad;
  const x = (t) => (((t - t0) / width) * W).toFixed(1);
  const y = (v) => (H - 2 - ((v - lo) / (hi - lo)) * (H - 4)).toFixed(1);
  const pts = data.map((p) => x(p.t) + ',' + y(val(p))).join(' ');
  const lowText = ser.fmt(low[ser.k]), highText = ser.fmt(high[ser.k]);
  const rest = lowText === highText ? 'steady at ' + lowText + '\nover ' + span(now - t0) : 'high ' + highText + '\nlow ' + lowText;
  const svg = svgEl('svg', { viewBox: '0 0 ' + W + ' ' + H, preserveAspectRatio: 'none', role: 'img', 'aria-label': r.name + ' over the last ' + span(now - t0) + ': ' + rest.replace('\n', ', ') });
  svg.append(svgEl('line', { class: 'base', x1: 0, x2: W, y1: H - 0.5, y2: H - 0.5, 'vector-effect': 'non-scaling-stroke' }));
  svg.append(svgEl('polygon', { class: 'fill', points: x(data[0].t) + ',' + H + ' ' + pts + ' ' + x(data[data.length - 1].t) + ',' + H }));
  svg.append(svgEl('polyline', { class: 'line', points: pts, 'vector-effect': 'non-scaling-stroke' }));
  const cur = svgEl('line', { class: 'cursor', x1: 0, x2: 0, y1: 0, y2: H, visibility: 'hidden', 'vector-effect': 'non-scaling-stroke' });
  svg.append(cur);
  // Pointing at a trace shows the reading at that time, where low and high were.
  svg.onpointermove = (e) => {
    const b = svg.getBoundingClientRect();
    const t = t0 + ((e.clientX - b.left) / b.width) * width;
    let best = data[0];
    for (const p of data) if (Math.abs(p.t - t) < Math.abs(best.t - t)) best = p;
    cur.setAttribute('x1', x(best.t));
    cur.setAttribute('x2', x(best.t));
    cur.setAttribute('visibility', 'visible');
    o.range.textContent = ser.fmt(best[ser.k]) + '\nat ' + clock(best.t);
  };
  svg.onpointerleave = () => { cur.setAttribute('visibility', 'hidden'); o.range.textContent = rest; };
  o.trace.replaceChildren(svg);
  o.range.textContent = rest;
}

async function loadHistory() {
  try {
    samples = await get('/api/v1/history?seconds=' + range + '&points=300');
    $('hinfo').textContent = samples.length > 1
      ? 'Traces cover ' + span(samples[samples.length - 1].t - samples[0].t) + ' (' + samples.length + ' points), kept in memory by casebmcd from its last start.'
      : 'casebmcd keeps the traces in memory from its last start; they fill in as it reads.';
  } catch (e) {
    samples = [];
    $('hinfo').textContent = 'Traces unavailable: ' + e.message;
  }
  for (const o of rows.values()) drawTrace(o);
}

function buildRanges() {
  $('ranges').replaceChildren(...RANGES.map(([name, secs]) => {
    const b = el('button', { type: 'button', textContent: name });
    b.setAttribute('aria-pressed', String(secs === range));
    b.onclick = () => { range = secs; buildRanges(); loadHistory(); $('ranges').querySelector('[aria-pressed=true]').focus(); };
    return b;
  }));
}

$('csv').onclick = async () => {
  let data;
  try { data = await get('/api/v1/history?seconds=' + range); } catch (e) { toast('CSV: ' + e.message, 'bad'); return; }
  const lines = [['time'].concat(CSV_KEYS).join(',')];
  for (const p of data) lines.push([new Date(p.t * 1000).toISOString()].concat(CSV_KEYS.map((k) => (p[k] == null ? '' : p[k]))).join(','));
  const a = el('a', { href: URL.createObjectURL(new Blob([lines.join('\n') + '\n'], { type: 'text/csv' })), download: 'casebmc-history.csv' });
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
};

// --- Hardware details (drawn only while open) -------------------------------
function drawHardware() {
  if (!$('hw').open || !status) return;
  const d = status, s = d.system, f = d.fan;
  const group = (title, pairs) => {
    const kv = el('dl', { className: 'kv' });
    for (const [k, v] of pairs) if (v != null && v !== '') kv.append(el('dt', { textContent: k }), el('dd', { textContent: v }));
    return el('section', {}, el('h3', { textContent: title }), kv);
  };
  const th = s.throttle || {};
  const groups = [
    group('Processor', [
      ['cores', s.cpu_per_core.map((x) => x.toFixed(0) + '%').join(' ')],
      ['frequency', s.cpu_freq_mhz != null ? (s.cpu_freq_mhz / 1000).toFixed(2) + ' GHz (' + (s.cpu_freq_min_mhz / 1000).toFixed(1) + '–' + (s.cpu_freq_max_mhz / 1000).toFixed(1) + ')' : ''],
      ['load', s.load.map((x) => x.toFixed(2)).join(' ')],
      ['processes', String(s.processes)],
      ['throttling', th.undervoltage ? 'undervoltage' : th.throttled ? 'throttled' : th.throttled_occurred || th.undervoltage_occurred ? 'none now (it happened since boot)' : 'none'],
      ['up', span(s.uptime)],
    ]),
    group('Fan', [['level', f.level_name], ['speed', f.rpm != null ? f.rpm + ' RPM' : ''], ['case fans', f.gpio_fan_on == null ? '' : f.gpio_fan_on ? 'on' : 'off'], ['controlled by', f.controller], ['curve', f.curve]]),
  ];
  for (const k of s.disks) groups.push(group('Disk ' + k.name, [['kind', k.kind], ['size', fmtBytes(k.size)], ['used', k.mounted ? fmtBytes(k.fs_used) + ' of ' + fmtBytes(k.fs_total) : 'not mounted'], ['temperature', k.temperature != null ? tText(k.temperature) : ''], ['mounted at', (k.mountpoints || []).join(', ')]]));
  for (const n of s.net.filter((x) => x.up)) groups.push(group('Network ' + n.name, [['kind', n.kind], ['IPv4', n.ipv4.join(', ')], ['IPv6', n.ipv6.join('\n')], ['MAC', n.mac], ['now', fmtBytes(n.rx_bps) + '/s down, ' + fmtBytes(n.tx_bps) + '/s up']]));
  if (d.ups) {
    const u = d.ups;
    const v = (mv) => (mv / 1000).toFixed(2) + ' V';
    const w = (mv, ma) => ((mv * ma) / 1e6).toFixed(1) + ' W';
    groups.push(group('Power', [['battery', u.percent + '%, ' + v(u.battery_mv) + ', ' + (u.battery_ma / 1000).toFixed(2) + ' A'], ['input', u.input_present ? v(u.input_mv) + ', ' + w(u.input_mv, u.input_ma) : 'unplugged'], ['to the Pi', v(u.output_mv) + ', ' + w(u.output_mv, u.output_ma)], ['time left', u.runtime_secs ? Math.round(u.runtime_secs / 60) + ' min' : '']]));
  }
  groups.push(group('casebmc', [['version', d.version], ['model', d.model.name], ['running for', span(d.daemon_uptime)]]));
  $('hwlist').replaceChildren(...groups);
}
$('hw').addEventListener('toggle', drawHardware);

async function tick() {
  try {
    const d = (status = await get('/api/v1/status')), s = d.system, f = d.fan;
    unit = d.temperature_unit;
    host = d.hostname;
    $('host').textContent = d.hostname;
    $('model').textContent = d.model.name + ', casebmc ' + d.version + (version ? ', casebmc-server ' + version : '');
    sysAlerts = [];
    const t = s.cpu_temperature;
    if (t != null && t >= 80) sysAlerts.push('CPU temperature is ' + tText(t));
    if (f.stalled) sysAlerts.push('The fan has stalled');
    if (f.failsafe) sysAlerts.push('The fan is in failsafe: the temperature cannot be read');
    for (const k of s.disks) if (k.mounted && k.percent >= 95) sysAlerts.push('Disk ' + k.name + ' is ' + pct(k.percent) + '% full');
    if (d.ups && d.ups.on_battery) sysAlerts.push('Running on battery (' + d.ups.percent + '%)');
    if (d.ups && !d.ups.input_present) sysAlerts.push('The power input is unplugged');
    const th = s.throttle;
    if (th && th.undervoltage) sysAlerts.push('Undervoltage: the power supply is too weak');
    else if (th && th.throttled) sysAlerts.push('The CPU is throttled');
    drawReadings(readingsOf(d));
    drawHardware();
    live(true, 'Updated ' + clock(Date.now() / 1000, true));
  } catch (e) {
    status = null;
    if (e.network) { live(false, 'Offline, retrying'); return; }
    live(true, 'casebmc not answering');
    sysAlerts = ['casebmc is not answering: ' + e.message];
    built = '';
    rows.clear();
    $('readings').replaceChildren(el('div', { className: 'rrow' }, el('p', { className: 'k-bad', style: 'grid-column:1/-1;margin:0', textContent: 'No readings: casebmc is not answering (' + e.message + ').' })));
  }
  drawAlerts();
}

// --- casebmc settings and actions (token) ------------------------------------
const STYLES = ['solid', 'breathing', 'flow', 'flow_reverse', 'rainbow', 'rainbow_reverse', 'hue_cycle'];
const RGB = (d) => d.model.features.ws2812 || d.model.features.i2c_rgb;
const SETTINGS = [
  ['General', 'temperature_unit', 'Temperature unit', ['C', 'F']],
  ['General', 'log_level', 'Log level', ['error', 'warn', 'info', 'debug']],
  ['Fans', 'fan.gpio_mode', 'Case fans', ['always_on', 'performance', 'cool', 'balanced', 'quiet'], (d) => d.model.features.gpio_fan],
  ['Fans', 'fan.pwm_min_level', 'Pi 5 fan minimum level', ['0', '1', '2', '3', '4'], (d) => d.model.features.pwm_fan],
  ['Fans', 'fan.led', 'Fan LED', ['follow', 'on', 'off'], (d) => d.model.features.fan_led],
  ['LEDs', 'rgb.enable', 'LEDs on', 'bool', RGB],
  ['LEDs', 'rgb.style', 'Style', STYLES, RGB],
  ['LEDs', 'rgb.color', 'Color', 'color', RGB],
  ['LEDs', 'rgb.brightness', 'Brightness (0-100)', 'number', RGB],
  ['LEDs', 'rgb.speed', 'Speed (0-100)', 'number', RGB],
  ['LEDs', 'rgb.quality', 'Animation', ['eco', 'high'], (d) => d.model.features.ws2812],
  ['Display', 'oled.enable', 'Display on', 'bool', (d) => d.model.features.oled],
  ['Display', 'oled.rotation', 'Rotation', ['0', '180'], (d) => d.model.features.oled],
  ['Display', 'oled.sleep_timeout', 'Sleep after (s, 0 = never)', 'number', (d) => d.model.features.oled],
  ['Display', 'oled.pages', 'Pages (JSON list)', 'text', (d) => d.model.features.oled],
  ['UPS', 'ups.shutdown_percentage', 'Shut down at battery %', 'number', (d) => d.model.features.ups],
  ['UPS', 'ups.buzzer_volume', 'Buzzer volume (0-10)', 'number', (d) => d.model.features.ups],
];
const ACTIONS = [
  ['Next OLED page', { cmd: 'action', action: 'oled_next' }],
  ['Turn LEDs on or off', { cmd: 'action', action: 'rgb_toggle' }],
  ['Send a test notification', { cmd: 'notify_test' }],
  ['Clear history', { cmd: 'history_clear' }, ['casebmcd forgets the readings it keeps in memory.', 'Clear history']],
];
const POWER = [
  ['Reboot', { cmd: 'action', action: 'reboot' }, ['Every stack stops, and this page is gone until the Pi is back.', 'Reboot now']],
  ['Shut down', { cmd: 'action', action: 'shutdown' }, ['The Pi stays off until its power is cycled or its button is pressed.', 'Shut down now']],
];
const casebmc = (req) => api('/api/v1/casebmc', req);
const getKey = (obj, key) => key.split('.').reduce((o, k) => (o == null ? undefined : o[k]), obj);

function field(key, label, kind, cur) {
  const id = 'set-' + key.replace(/[^a-z0-9]/gi, '-');
  let input;
  if (Array.isArray(kind)) {
    input = el('select', {}, ...kind.map((o) => el('option', { value: o, textContent: o, selected: String(cur) === o })));
  } else if (kind === 'bool') {
    input = el('input', { type: 'checkbox', checked: !!cur });
  } else if (kind === 'color') {
    input = el('input', { type: 'color', value: /^#[0-9a-fA-F]{6}$/.test(cur) ? cur : '#000000' });
  } else {
    input = el('input', { type: kind === 'number' ? 'number' : 'text', value: kind === 'text' ? JSON.stringify(cur) : String(cur), inputMode: kind === 'number' ? 'numeric' : 'text' });
  }
  input.id = id;
  const note = el('span', { className: 'note', id: id + '-note' });
  input.setAttribute('aria-describedby', note.id);
  const said = (text, bad) => {
    note.className = 'note ' + (bad ? 'k-bad' : 'k-ok');
    note.textContent = text;
    input.setAttribute('aria-invalid', String(!!bad));
    if (!bad) setTimeout(() => { if (note.textContent === text) note.textContent = ''; }, 2500);
  };
  input.onchange = async () => {
    const value = kind === 'bool' ? String(input.checked) : input.value;
    try { await casebmc({ cmd: 'config_set', key, value }); said('Saved'); tick(); } catch (e) { said(e.message, true); }
  };
  const reset = el('button', { type: 'button', className: 'quiet', textContent: 'Reset', title: 'Back to the file or model default' });
  reset.setAttribute('aria-label', label + ': back to the default');
  reset.onclick = async () => {
    try { await casebmc({ cmd: 'config_unset', key }); toast(label + ' is back to its default'); loadPanel(); tick(); } catch (e) { said(e.message, true); }
  };
  return el('div', { className: 'field' }, el('label', { htmlFor: id, textContent: label }), el('div', { className: 'ctl' }, input, reset), note);
}

// A button whose action may ask, in place, for a second press.
function actionButton([name, body, confirmWith], danger) {
  const slot = el('span', { className: 'row' });
  const run = async (b) => {
    b.disabled = true;
    try { await casebmc(body); toast(name + ': done'); if (body.cmd === 'history_clear') loadHistory(); } catch (e) { toast(name + ': ' + e.message, 'bad'); }
    b.disabled = false;
  };
  const plain = () => {
    const b = el('button', { type: 'button', textContent: name, className: danger ? 'danger' : '' });
    b.onclick = () => (confirmWith ? asking() : run(b));
    slot.replaceChildren(b);
    return b;
  };
  const asking = () => {
    const [text, ok] = confirmWith;
    const timer = setTimeout(plain, 10000);
    const yes = el('button', { type: 'button', className: 'go-danger', textContent: ok });
    const no = el('button', { type: 'button', textContent: 'Cancel' });
    yes.onclick = () => { clearTimeout(timer); run(plain()); };
    no.onclick = () => { clearTimeout(timer); plain().focus(); };
    slot.onkeydown = (e) => { if (e.key === 'Escape' && slot.contains(yes)) no.onclick(); };
    slot.replaceChildren(el('span', { className: 's', textContent: text }), yes, no);
    yes.focus();
  };
  plain();
  return slot;
}

async function loadPanel() {
  $('needtoken').hidden = !!token;
  if (!token) { $('panel').hidden = true; return; }
  try {
    const cfg = await casebmc({ cmd: 'config_get' });
    const groups = new Map();
    for (const [group, key, label, kind, show] of SETTINGS) {
      if (show && status && !show(status)) continue;
      if (!groups.has(group)) groups.set(group, el('fieldset', {}, el('legend', { textContent: group })));
      groups.get(group).append(field(key, label, kind, getKey(cfg, key)));
    }
    $('settings').replaceChildren(...groups.values());
    $('actions').replaceChildren(...ACTIONS.map((a) => actionButton(a)));
    $('power').replaceChildren(...POWER.map((a) => actionButton(a, true)));
    const ev = await casebmc({ cmd: 'events', n: 50 });
    $('events').textContent = ev.map((e) => when(e.time) + '  ' + e.name + (e.detail ? '  ' + e.detail : '')).join('\n') || 'No events since casebmcd started.';
    $('panel').hidden = false;
  } catch (e) {
    $('panel').hidden = true;
    toast('casebmc: ' + e.message, 'bad');
  }
}

// --- Token -------------------------------------------------------------------
function openAuth(open) {
  $('authform').hidden = !open;
  $('login').setAttribute('aria-expanded', String(open));
  $('autherr').textContent = '';
  if (open) $('token').focus();
}
function signedIn() {
  $('logout').hidden = $('tokenon').hidden = !token;
  $('login').hidden = !!token;
  if (token) openAuth(false);
  clearConfirm();
  drawStacks();
  if ($('control').open) loadPanel(); else $('needtoken').hidden = !!token;
}
function forget() {
  token = '';
  sessionStorage.removeItem('casebmc-server-token');
  $('panel').hidden = true;
  if (logOf) $('logclose').onclick();
  signedIn();
}
$('login').onclick = () => openAuth($('authform').hidden);
$('needlogin').onclick = () => { openAuth(true); };
$('authcancel').onclick = () => { openAuth(false); $('login').focus(); };
$('authform').onkeydown = (e) => { if (e.key === 'Escape') $('authcancel').onclick(); };
$('authform').onsubmit = async (e) => {
  e.preventDefault();
  const given = $('token').value.trim();
  if (!given) { $('autherr').textContent = 'Paste the token first.'; return; }
  token = given;
  try {
    await api('/api/v1/auth');
    sessionStorage.setItem('casebmc-server-token', token);
    $('token').value = '';
    toast('Token accepted: changes and logs are on');
    signedIn();
  } catch (err) {
    token = '';
    openAuth(true);
    $('autherr').textContent = err.message === 'wrong token' ? 'That is not the dashboard\'s token. Check it, or make a new one with `sudo casebmc-server web-token`.' : err.message;
  }
};
$('logout').onclick = () => { forget(); toast('Token forgotten', 'info'); $('login').focus(); };
$('control').addEventListener('toggle', () => { if ($('control').open) loadPanel(); });

get('/api/v1/summary').then((d) => { version = d.version; }).catch(() => {});
// A token kept from earlier in this tab may be an old one: check it once.
if (token) api('/api/v1/auth').catch(() => {});
buildRanges();
signedIn();
loadStacks();
tick().then(loadHistory);
// Nothing is asked for while the page is hidden; coming back refreshes at once.
const every = (fn, ms) => setInterval(() => { if (!document.hidden) fn(); }, ms);
every(tick, 2000);
every(loadStacks, 5000);
every(loadHistory, 30000);
document.addEventListener('visibilitychange', () => { if (!document.hidden) { tick(); loadStacks(); loadHistory(); } });
