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
let token = sessionStorage.getItem('casebmc-server-token') || '';
let status = null;
let stacks = [];
let host = 'casebmc-server';
let version = '';
// Stacks with an operation going (name -> op): their buttons stay off across redraws.
const busy = new Map();
let unit = 'C';
const toUnit = (c) => (unit === 'F' ? c * 9 / 5 + 32 : c);
const tText = (c) => (c == null ? '--' : toUnit(c).toFixed(unit === 'F' ? 0 : 1) + '°' + unit);

// --- Icons (drawn here, no icon font or emoji) ------------------------------
const ICONS = {
  ok: ['c', 'M5 8.3l2 2 4-4.5'],
  bad: ['c', 'M5.7 5.7l4.6 4.6M10.3 5.7l-4.6 4.6'],
  info: ['c', 'M8 4.8V8l2.2 1.5'],
  idle: ['c', 'M5.5 8h5'],
  warn: ['', 'M8 2.2l6.3 11.3H1.7zM8 6.6v3.2M8 11.6v.1'],
};
function icon(kind, size) {
  const [circle, d] = ICONS[kind] || ICONS.idle;
  const s = svgEl('svg', { viewBox: '0 0 16 16', width: size || 14, height: size || 14, fill: 'none', stroke: 'currentColor', 'stroke-width': '1.6', 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true' });
  if (circle) s.append(svgEl('circle', { cx: 8, cy: 8, r: 6.4 }));
  s.append(svgEl('path', { d }));
  return s;
}
const badge = (level, text) => el('span', { className: 'badge k-' + level }, icon(level), text);

// --- Feedback: toasts, the confirm dialog, the live indicator ---------------
function toast(text, kind) {
  kind = kind || 'ok';
  const close = el('button', { type: 'button', textContent: '×', title: 'Dismiss' });
  close.setAttribute('aria-label', 'Dismiss');
  const t = el('div', { className: 'toast lv-' + kind }, icon(kind === 'bad' ? 'bad' : kind === 'info' ? 'info' : 'ok', 16), el('p', { textContent: text }), close);
  close.onclick = () => t.remove();
  const box = $('toasts');
  box.append(t);
  while (box.children.length > 4) box.firstChild.remove();
  // Errors stay until dismissed; the rest go by themselves.
  if (kind !== 'bad') setTimeout(() => t.remove(), 5000);
}

function ask(title, text, ok, danger) {
  return new Promise((done) => {
    const d = $('ask');
    $('asktitle').textContent = title;
    $('asktext').textContent = text;
    $('askok').textContent = ok;
    $('askok').className = danger ? 'danger-fill' : 'primary';
    d.returnValue = '';
    d.onclose = () => done(d.returnValue === 'ok');
    d.showModal();
  });
}

let lastOk = 0;
function live(ok, text) {
  $('live').className = 'live ' + (ok ? 'on' : 'off');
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

// --- Attention: what is wrong, at the top of the page ------------------------
let stackAlerts = [];
let sysAlerts = [];
let shownAlerts = '';
function drawAlerts() {
  const all = stackAlerts.concat(sysAlerts);
  document.title = (all.length ? '(' + all.length + ') ' : '') + (host === 'casebmc-server' ? host : host + ' · casebmc-server');
  const key = JSON.stringify(all);
  if (key === shownAlerts) return;
  shownAlerts = key;
  const box = $('alerts');
  box.hidden = !all.length;
  box.setAttribute('role', 'status');
  if (!all.length) { box.replaceChildren(); return; }
  box.replaceChildren(icon('warn', 18), el('div', {},
    el('strong', { textContent: all.length === 1 ? 'Needs attention' : all.length + ' things need attention' }),
    el('ul', {}, ...all.map((t) => el('li', { textContent: t })))));
}

// --- Stacks ------------------------------------------------------------------
const ACTIVE = ['active', 'activating', 'reloading'];
const LEVEL = { up: 'ok', down: 'bad', starting: 'info', stopping: 'info', stopped: 'idle' };
const DOING = { start: 'Starting', stop: 'Stopping', restart: 'Restarting', reload: 'Reloading', run: 'Running' };

async function loadStacks() {
  try {
    stacks = await get('/api/v1/stacks');
    drawStacks();
  } catch (e) {
    if (e.network) live(false, 'Offline · retrying');
    $('stacks').replaceChildren(el('p', { className: 'k-bad', textContent: 'Stacks unavailable: ' + e.message }));
  }
}

function drawStacks() {
  const focused = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.key : '';
  const counts = {};
  stackAlerts = [];
  if (!stacks.length) {
    $('stacks').replaceChildren(el('p', { className: 's', textContent: 'No stacks installed yet. Add one with `casebmc-server install`.' }));
    $('stacksum').textContent = '';
    drawAlerts();
    return;
  }
  $('stacks').replaceChildren(...stacks.map((s) => {
    const word = s.error ? 'error' : (s.monitor && s.monitor.state) || 'no report';
    counts[word] = (counts[word] || 0) + 1;
    return stackCard(s, word);
  }));
  const order = ['up', 'starting', 'stopping', 'stopped', 'down', 'error'];
  const parts = Object.keys(counts).sort((a, b) => order.indexOf(a) - order.indexOf(b)).map((k) => counts[k] + ' ' + k);
  $('stacksum').textContent = counts.up === stacks.length ? 'all ' + stacks.length + ' up' : parts.join(' · ');
  if (focused) {
    const b = $('stacks').querySelector('[data-key="' + CSS.escape(focused) + '"]');
    if (b && !b.disabled) b.focus();
  }
  drawAlerts();
}

function stackCard(s, word) {
  const head = (level, text) => el('div', { className: 'stack-head' },
    el('div', { className: 'stack-name' }, el('h3', { textContent: s.name }), s.description ? el('div', { className: 's', textContent: s.description }) : ''),
    badge(level, text));
  if (s.error) {
    stackAlerts.push(s.name + ': ' + s.error);
    return el('article', { className: 'stack lv-bad' }, head('bad', 'error'), el('p', { className: 'detail', textContent: s.error }));
  }
  const m = s.monitor || {};
  const level = m.state ? LEVEL[m.state] || 'warn' : 'idle';
  if (m.state === 'down') stackAlerts.push(s.name + ' is down' + (m.detail ? ': ' + m.detail : ''));
  else if (level === 'warn') stackAlerts.push(s.name + ': ' + m.state + (m.detail ? ' (' + m.detail + ')' : ''));

  const meta = el('div', { className: 'meta' }, el('span', { className: 'chip', textContent: s.mode }),
    el('span', { className: 'chip', textContent: 'service ' + (s.running || 'unknown') }));
  if (s.critical) meta.append(el('span', { className: 'chip', textContent: 'critical', title: 'Stopped with the command only' }));
  if (s.schedule) meta.append(el('span', { className: 'chip', textContent: 'at ' + s.schedule }));

  const kv = el('dl', { className: 'kv' });
  const pair = (k, v, title) => kv.append(el('dt', { textContent: k }), el('dd', { textContent: v, title: title || '' }));
  for (const [k, v] of Object.entries(m.values || {})) pair(k, typeof v === 'string' ? v : JSON.stringify(v));
  if (s.last_run) pair('last run', ago(s.last_run.time) + ': ' + (s.last_run.ok ? 'done' : 'failed (' + (s.last_run.result || '?') + ')'), when(s.last_run.time));
  if (m.since) pair('since', ago(m.since), when(m.since));

  return el('article', { className: 'stack lv-' + level }, head(level, word), meta,
    m.detail ? el('p', { className: 'detail', textContent: m.detail }) : '',
    kv.childElementCount ? kv : '', buttons(s));
}

function buttons(s) {
  const box = el('div', { className: 'acts' });
  const doing = busy.get(s.name);
  const add = (what, label, fn, danger) => {
    const b = el('button', { type: 'button', className: danger ? 'danger' : '', disabled: !!doing });
    b.dataset.key = s.name + ':' + what;
    if (doing === what) { b.append(el('span', { className: 'spin' }), DOING[what] + '…'); b.setAttribute('aria-busy', 'true'); } else b.append(label);
    b.onclick = fn;
    box.append(b);
  };
  if (!token) {
    box.append(el('span', { className: 's', textContent: 'Use the token to start, stop or read logs.' }));
    return box;
  }
  // `running` is unknown ('') for a unit of a user's manager: offer both.
  const active = ACTIVE.includes(s.running), known = s.running !== '';
  if (s.mode === 'schedule') add('run', 'Run now', () => op(s, 'run'));
  if (!active || !known) add('start', 'Start', () => op(s, 'start'));
  if (s.mode !== 'schedule' && (active || !known)) add('restart', 'Restart', () => op(s, 'restart', ['Restart ' + s.name + '?', 'Its service stops and starts again.', 'Restart']));
  if (s.reload && (active || !known)) add('reload', 'Reload', () => op(s, 'reload'));
  add('logs', 'Logs', () => openLogs(s.name));
  if ((active || !known) && !s.critical) add('stop', 'Stop', () => op(s, 'stop', ['Stop ' + s.name + '?', 'Its monitor runs on_down first, and it no longer starts at boot.', 'Stop', true]), true);
  return box;
}

async function op(s, what, confirmWith) {
  if (busy.has(s.name)) return;
  if (confirmWith && !(await ask(...confirmWith))) return;
  busy.set(s.name, what);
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
  $('logname').textContent = 'Logs: ' + logOf;
  $('log').textContent = 'loading…';
  try {
    const q = '?lines=' + $('loglines').value + ($('logmon').checked ? '&monitor=1' : '');
    $('log').textContent = (await api('/api/v1/stacks/' + logOf + '/logs' + q)) || 'no lines';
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

// --- casebmc readings --------------------------------------------------------
// The "more" parts of the cards that are open, so a redraw keeps them open.
const openMore = new Set();
function card(o) {
  const c = el('section', { className: 'card' + (o.level ? ' lv-' + o.level : '') });
  c.append(el('div', { className: 'card-top' }, el('h3', { textContent: o.title }), o.tag ? el('span', { className: 'tag badge k-' + o.level, textContent: o.tag }) : ''));
  c.append(el('div', { className: 'v' }, o.value, o.unit ? el('small', { textContent: o.unit }) : ''));
  if (o.meter != null) {
    const m = el('div', { className: 'meter' }, el('span'));
    m.setAttribute('aria-hidden', 'true');
    m.firstChild.style.transform = 'scaleX(' + Math.max(0, Math.min(1, o.meter)) + ')';
    c.append(m);
  }
  if (o.sub) c.append(el('div', { className: 's', textContent: o.sub }));
  if (o.more) {
    const d = el('details', { open: openMore.has(o.title) }, el('summary', { textContent: o.moreName || 'More' }), el('div', { textContent: o.more }));
    d.ontoggle = () => { if (d.open) openMore.add(o.title); else openMore.delete(o.title); };
    c.append(d);
  }
  return c;
}
const pct = (x) => x.toFixed(0);
const level = (x, warn, bad) => (x >= bad ? 'bad' : x >= warn ? 'warn' : '');

async function tick() {
  try {
    const d = (status = await get('/api/v1/status')), s = d.system, f = d.fan;
    unit = d.temperature_unit;
    host = d.hostname;
    $('host').textContent = d.hostname;
    $('model').textContent = d.model.name + ' · casebmc ' + d.version + (version ? ' · casebmc-server ' + version : '');
    sysAlerts = [];
    const cores = s.cpu_per_core.map((x) => x.toFixed(0) + '%').join(' ');
    const freq = s.cpu_freq_mhz != null ? (s.cpu_freq_mhz / 1000).toFixed(2) + ' GHz · ' : '';
    const t = s.cpu_temperature;
    const tLevel = t == null ? '' : level(t, 70, 80);
    if (tLevel === 'bad') sysAlerts.push('CPU temperature is ' + tText(t));
    const fanBad = f.stalled || f.failsafe;
    if (f.stalled) sysAlerts.push('The fan has stalled');
    if (f.failsafe) sysAlerts.push('The fan is in failsafe (the temperature cannot be read)');
    const cards = [
      card({ title: 'CPU', value: pct(s.cpu_percent), unit: '%', meter: s.cpu_percent / 100, level: level(s.cpu_percent, 85, 95), sub: freq + s.cpu_count + ' cores · load ' + s.load.map((x) => x.toFixed(2)).join(' '), more: cores, moreName: 'Per core' }),
      card({ title: 'Temperature', value: tText(t), meter: t == null ? null : t / 90, level: tLevel, tag: tLevel === 'bad' ? 'hot' : tLevel ? 'warm' : '', sub: s.nvme_temperature != null ? 'NVMe ' + tText(s.nvme_temperature) : '' }),
      card({ title: 'Memory', value: pct(s.memory_percent), unit: '%', meter: s.memory_percent / 100, level: level(s.memory_percent, 85, 95), sub: fmtBytes(s.memory_used) + ' / ' + fmtBytes(s.memory_total) + (s.swap_total ? ' · swap ' + fmtBytes(s.swap_used) : '') }),
      card({ title: 'Fan', value: f.level_name, level: fanBad ? 'bad' : '', tag: f.stalled ? 'stalled' : f.failsafe ? 'failsafe' : '', sub: [f.rpm != null ? f.rpm + ' RPM' : '', f.gpio_fan_on != null ? 'case fans ' + (f.gpio_fan_on ? 'on' : 'off') : '', f.controller].filter(Boolean).join(' · ') }),
    ];
    for (const k of s.disks) {
      if (!k.mounted) continue;
      const lv = level(k.percent, 85, 95);
      if (lv === 'bad') sysAlerts.push('Disk ' + k.name + ' is ' + pct(k.percent) + '% full');
      cards.push(card({ title: 'Disk ' + k.name, value: pct(k.percent), unit: '%', meter: k.percent / 100, level: lv, tag: lv ? 'almost full' : '', sub: fmtBytes(k.fs_used) + ' / ' + fmtBytes(k.fs_total) + (k.temperature != null ? ' · ' + tText(k.temperature) : '') }));
    }
    if (d.ups) {
      const u = d.ups;
      const v = (mv) => (mv / 1000).toFixed(2) + ' V';
      if (u.on_battery) sysAlerts.push('Running on battery (' + u.percent + '%)');
      cards.push(card({ title: 'Battery', value: String(u.percent), unit: '%', meter: u.percent / 100, level: u.on_battery ? (u.percent <= 20 ? 'bad' : 'warn') : '', tag: u.on_battery ? 'on battery' : '', sub: (u.charging ? 'charging' : u.on_battery ? 'discharging' : 'idle') + ' · ' + v(u.battery_mv) + (u.runtime_secs ? ' · ' + Math.round(u.runtime_secs / 60) + ' min left' : '') }));
      cards.push(card({ title: 'Input', value: u.input_present ? v(u.input_mv) : 'unplugged', level: u.input_present ? '' : 'bad', sub: u.input_present ? (u.input_ma / 1000).toFixed(2) + ' A · ' + ((u.input_mv * u.input_ma) / 1e6).toFixed(1) + ' W' : '' }));
      cards.push(card({ title: 'Pi power', value: ((u.output_mv * u.output_ma) / 1e6).toFixed(1), unit: 'W', sub: v(u.output_mv) + ' · ' + (u.output_ma / 1000).toFixed(2) + ' A' }));
    }
    for (const n of s.net.filter((x) => x.up)) {
      const addr = n.ipv4.concat(n.ipv6);
      cards.push(card({ title: n.name, value: n.ipv4[0] || n.ipv6[0] || 'no address', sub: '↓ ' + fmtBytes(n.rx_bps) + '/s  ↑ ' + fmtBytes(n.tx_bps) + '/s', more: (n.mac ? 'MAC ' + n.mac + '\n' : '') + addr.join('\n'), moreName: 'Addresses' }));
    }
    const th = s.throttle;
    if (th && (th.undervoltage || th.throttled)) {
      sysAlerts.push(th.undervoltage ? 'Undervoltage: the power supply is too weak' : 'The CPU is throttled');
      cards.push(card({ title: 'Power', value: 'throttled', level: 'bad', tag: th.undervoltage ? 'undervoltage' : '', sub: th.undervoltage ? 'Use a stronger power supply' : '' }));
    }
    $('cards').replaceChildren(...cards);
    lastOk = Date.now();
    live(true, 'Live · ' + clock(lastOk / 1000, true));
  } catch (e) {
    status = null;
    if (e.network) { live(false, 'Offline · retrying'); return; }
    live(true, 'Live · casebmc not answering');
    sysAlerts = ['casebmc is not answering: ' + e.message];
    $('cards').replaceChildren(card({ title: 'casebmc', value: 'unavailable', level: 'bad', sub: e.message }));
  }
  drawAlerts();
}

// --- History -----------------------------------------------------------------
const RANGES = [['5 min', 300], ['30 min', 1800], ['1 h', 3600], ['6 h', 21600], ['24 h', 86400]];
const SERIES = [
  { k: 'cpu_temperature', name: 'Temperature', c: 1, fmt: (x) => toUnit(x).toFixed(1) + '°' + unit, map: (x) => toUnit(x), on: true },
  { k: 'cpu_percent', name: 'CPU', c: 2, fmt: (x) => x.toFixed(0) + '%', on: true },
  { k: 'memory_percent', name: 'Memory', c: 3, fmt: (x) => x.toFixed(0) + '%', on: true },
  { k: 'fan_rpm', name: 'Fan', c: 4, fmt: (x) => x.toFixed(0) + ' RPM', on: true },
  { k: 'fan_level', name: 'Fan level', c: 5, fmt: (x) => x.toFixed(0) },
  { k: 'net_rx_bps', name: 'Download', c: 6, fmt: (x) => fmtBytes(x) + '/s' },
  { k: 'net_tx_bps', name: 'Upload', c: 7, fmt: (x) => fmtBytes(x) + '/s' },
  { k: 'battery_percent', name: 'Battery', c: 8, fmt: (x) => x.toFixed(0) + '%', on: true },
];
let range = 3600;
let samples = [];
const rangeName = () => RANGES.find((r) => r[1] === range)[0];

function chart(s) {
  const data = samples.filter((p) => p[s.k] != null);
  const fig = el('figure', { className: 'chart c' + s.c });
  const now = data.length ? s.fmt(data[data.length - 1][s.k]) : '--';
  const cv = el('span', { className: 'cv', textContent: now });
  fig.append(el('figcaption', {}, el('span', { className: 'cn' }, el('span', { className: 'sw' }), s.name), cv));
  if (data.length < 2) {
    fig.append(el('div', { className: 'empty', textContent: 'Collecting data: the line appears after a few readings.' }));
    return fig;
  }
  const W = 300, H = 100, t0 = Date.now() / 1000 - range;
  const val = (p) => (s.map ? s.map(p[s.k]) : p[s.k]);
  let low = data[0], high = data[0];
  for (const p of data) { if (val(p) < val(low)) low = p; if (val(p) > val(high)) high = p; }
  let lo = val(low), hi = val(high);
  if (hi - lo < 1e-9) { lo -= 1; hi += 1; }
  const pad = (hi - lo) * 0.1; lo -= pad; hi += pad;
  const x = (t) => (((t - t0) / range) * W).toFixed(1);
  const y = (v) => (H - ((v - lo) / (hi - lo)) * H).toFixed(1);
  const pts = data.map((p) => x(p.t) + ',' + y(val(p))).join(' ');
  const lowText = s.fmt(low[s.k]), highText = s.fmt(high[s.k]);
  const svg = svgEl('svg', { viewBox: '0 0 ' + W + ' ' + H, preserveAspectRatio: 'none', role: 'img', 'aria-label': s.name + ', last ' + rangeName() + ': now ' + now + ', lowest ' + lowText + ', highest ' + highText });
  for (const gy of [25, 50, 75]) svg.append(svgEl('line', { class: 'grid-line', x1: 0, x2: W, y1: gy, y2: gy, 'vector-effect': 'non-scaling-stroke' }));
  svg.append(svgEl('polygon', { class: 'area', points: x(data[0].t) + ',' + H + ' ' + pts + ' ' + x(data[data.length - 1].t) + ',' + H }));
  svg.append(svgEl('polyline', { class: 'line', points: pts, 'vector-effect': 'non-scaling-stroke' }));
  const cur = svgEl('line', { class: 'cursor', x1: -10, x2: -10, y1: 0, y2: H, 'vector-effect': 'non-scaling-stroke' });
  svg.append(cur);
  // Pointing at the chart shows the reading at that time.
  svg.onpointermove = (e) => {
    const r = svg.getBoundingClientRect();
    const t = t0 + ((e.clientX - r.left) / r.width) * range;
    let best = data[0];
    for (const p of data) if (Math.abs(p.t - t) < Math.abs(best.t - t)) best = p;
    cur.setAttribute('x1', x(best.t));
    cur.setAttribute('x2', x(best.t));
    cv.textContent = s.fmt(best[s.k]) + ' at ' + clock(best.t);
  };
  svg.onpointerleave = () => { cur.setAttribute('x1', -10); cur.setAttribute('x2', -10); cv.textContent = now; };
  fig.append(svg, el('div', { className: 'axis' }, el('span', { textContent: lowText === highText ? 'steady at ' + lowText : 'low ' + lowText + ' · high ' + highText }), el('span', { textContent: 'last ' + rangeName() })));
  return fig;
}

function drawCharts() {
  const shown = SERIES.filter((s) => s.on && samples.some((p) => p[s.k] != null));
  $('charts').replaceChildren(...(shown.length ? shown.map(chart) : [el('div', { className: 'empty', textContent: samples.length ? 'Pick a series above.' : 'No history yet: casebmcd keeps it in memory from its start.' })]));
  $('hinfo').textContent = samples.length ? samples.length + ' points, kept in memory by casebmcd' : '';
}

async function loadHistory() {
  try {
    samples = await get('/api/v1/history?seconds=' + range + '&points=300');
  } catch (e) {
    samples = [];
    $('hinfo').textContent = 'History unavailable: ' + e.message;
  }
  drawCharts();
}

function buildHistoryBar() {
  $('ranges').replaceChildren(...RANGES.map(([name, secs]) => {
    const b = el('button', { type: 'button', textContent: name });
    b.setAttribute('aria-pressed', String(secs === range));
    b.onclick = () => { range = secs; buildHistoryBar(); loadHistory(); $('ranges').querySelector('[aria-pressed=true]').focus(); };
    return b;
  }));
  $('series').replaceChildren(...SERIES.filter((s) => s.k !== 'battery_percent' || !status || status.ups).map((s) => {
    const c = el('input', { type: 'checkbox', checked: !!s.on });
    c.onchange = () => { s.on = c.checked; drawCharts(); };
    return el('label', { className: 'c' + s.c }, c, el('span', { className: 'sw' }), s.name);
  }));
}

$('csv').onclick = async () => {
  let data;
  try { data = await get('/api/v1/history?seconds=' + range); } catch (e) { toast('CSV: ' + e.message, 'bad'); return; }
  const keys = SERIES.map((s) => s.k);
  const rows = [['time'].concat(keys).join(',')];
  for (const p of data) rows.push([new Date(p.t * 1000).toISOString()].concat(keys.map((k) => (p[k] == null ? '' : p[k]))).join(','));
  const a = el('a', { href: URL.createObjectURL(new Blob([rows.join('\n') + '\n'], { type: 'text/csv' })), download: 'casebmc-history.csv' });
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
};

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
  ['OLED next page', { cmd: 'action', action: 'oled_next' }],
  ['LEDs on/off', { cmd: 'action', action: 'rgb_toggle' }],
  ['Test notification', { cmd: 'notify_test' }],
  ['Clear history', { cmd: 'history_clear' }, ['Clear the history?', 'casebmcd forgets the readings it keeps in memory.', 'Clear', true]],
];
const POWER = [
  ['Reboot', { cmd: 'action', action: 'reboot' }, ['Reboot the Raspberry Pi?', 'Every stack stops and the dashboard is gone until it is back.', 'Reboot', true]],
  ['Shut down', { cmd: 'action', action: 'shutdown' }, ['Shut down the Raspberry Pi?', 'It stays off until its power is cycled or its button is pressed.', 'Shut down', true]],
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
  const reset = el('button', { type: 'button', className: 'def', textContent: 'Default', title: 'Back to the file or model default' });
  reset.setAttribute('aria-label', label + ': back to the default');
  reset.onclick = async () => {
    try { await casebmc({ cmd: 'config_unset', key }); toast(label + ': back to the default'); loadPanel(); tick(); } catch (e) { said(e.message, true); }
  };
  return el('div', { className: 'field' }, el('label', { htmlFor: id, textContent: label }), el('div', { className: 'ctl' }, input, reset), note);
}

function actionButton([name, body, confirmWith], danger) {
  const b = el('button', { type: 'button', textContent: name, className: danger ? 'danger' : '' });
  b.onclick = async () => {
    if (confirmWith && !(await ask(...confirmWith))) return;
    b.disabled = true;
    try { await casebmc(body); toast(name + ': done'); if (body.cmd === 'history_clear') loadHistory(); } catch (e) { toast(name + ': ' + e.message, 'bad'); }
    b.disabled = false;
  };
  return b;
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
    $('events').textContent = ev.map((e) => when(e.time) + '  ' + e.name + (e.detail ? '  ' + e.detail : '')).join('\n') || 'no events yet';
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
    $('autherr').textContent = err.message === 'wrong token' ? 'That token is not the dashboard\'s. Check it, or make a new one with `sudo casebmc-server web-token`.' : err.message;
  }
};
$('logout').onclick = () => { forget(); toast('Token forgotten', 'info'); $('login').focus(); };
$('control').addEventListener('toggle', () => { if ($('control').open) loadPanel(); });

get('/api/v1/summary').then((d) => { version = d.version; }).catch(() => {});
buildHistoryBar();
signedIn();
loadStacks();
tick().then(() => { buildHistoryBar(); loadHistory(); });
// Nothing is asked for while the page is hidden; coming back refreshes at once.
const every = (fn, ms) => setInterval(() => { if (!document.hidden) fn(); }, ms);
every(tick, 2000);
every(loadStacks, 5000);
every(loadHistory, 30000);
document.addEventListener('visibilitychange', () => { if (!document.hidden) { tick(); loadStacks(); loadHistory(); } });
