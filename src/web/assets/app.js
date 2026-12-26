// AutoOps Sentinel dashboard. No framework: views build DOM with h(), and patch() updates the page
// in place so focus, scroll, typed input and open details survive every refresh.
// All server text goes through text nodes or attributes, never HTML.

/* ---------- DOM ---------- */

const SVG = 'http://www.w3.org/2000/svg';
const HANDLERS = ['onclick', 'onsubmit', 'oninput', 'onchange'];
/** Attributes that belong to the user once the element exists. */
const OWNED = { INPUT: ['value', 'checked'], DETAILS: ['open'], OPTION: ['selected'] };
const $ = (sel, root = document) => root.querySelector(sel);

function build(el, props, children) {
  for (const [k, v] of Object.entries(props ?? {})) {
    if (v == null || v === false) continue;
    if (k === 'key') el._key = String(v);
    else if (k === 'own') el._own = true;
    else if (k.startsWith('on')) el[k] = v;
    else el.setAttribute(k, v === true ? '' : v);
  }
  el.append(...children.flat(9).filter(c => c != null && c !== false && c !== ''));
  return el;
}
const h = (tag, props, ...children) => build(document.createElement(tag), props, children);
const s = (tag, props, ...children) => build(document.createElementNS(SVG, tag), props, children);

function patch(old, next) {
  if (old.nodeType === 3) {
    if (old.data !== next.data) old.data = next.data;
    return;
  }
  const owned = OWNED[old.tagName] ?? [];
  for (const { name } of [...old.attributes]) {
    if (!next.hasAttribute(name) && !owned.includes(name)) old.removeAttribute(name);
  }
  for (const { name, value } of next.attributes) {
    if (!owned.includes(name) && old.getAttribute(name) !== value) old.setAttribute(name, value);
  }
  for (const k of HANDLERS) old[k] = next[k];
  if (!next._own) patchChildren(old, [...next.childNodes]);
}

function patchChildren(parent, nodes) {
  const wanted = new Set(nodes.map(n => n._key).filter(Boolean));
  const keyed = new Map();
  for (const c of [...parent.childNodes]) {
    if (!c._key) continue;
    if (wanted.has(c._key)) keyed.set(c._key, c);
    else c.remove();
  }
  let cur = parent.firstChild;
  for (const n of nodes) {
    let match = null;
    if (n._key) match = keyed.get(n._key);
    else if (cur && !cur._key && cur.nodeName === n.nodeName) match = cur;
    if (match && match.nodeName === n.nodeName) {
      if (match === cur) cur = cur.nextSibling;
      else parent.insertBefore(match, cur);
      patch(match, n);
    } else {
      parent.insertBefore(n, cur);
    }
  }
  while (cur) {
    const after = cur.nextSibling;
    cur.remove();
    cur = after;
  }
}

/* ---------- Time and numbers ---------- */

/** Server clock minus browser clock, in seconds. */
let skew = 0;
const now = () => Date.now() / 1000 + skew;
const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`;
const absolute = t => new Date(t * 1000).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'medium' });

function span(sec) {
  sec = Math.max(0, Math.round(sec));
  if (sec < 60) return `${sec} s`;
  if (sec < 3600) return `${Math.floor(sec / 60)} min`;
  if (sec < 172800) return `${Math.floor(sec / 3600)} h`;
  return `${Math.floor(sec / 86400)} days`;
}
/** For countdowns: shows seconds under an hour. */
function countdown(sec) {
  sec = Math.max(0, Math.round(sec));
  if (sec < 60) return `${sec} s`;
  if (sec < 3600) return `${Math.floor(sec / 60)} min ${sec % 60} s`;
  return `${Math.floor(sec / 3600)} h ${Math.floor(sec / 60) % 60} min`;
}
const FORMATS = {
  ago: t => (now() - t < 5 ? 'just now' : `${span(now() - t)} ago`),
  for: t => span(now() - t),
  in: t => (t - now() <= 1 ? 'any moment' : `in ${countdown(t - now())}`),
  left: t => countdown(t - now()),
};
/** A time that keeps itself current; hover shows the exact moment. */
function time(t, format = 'ago') {
  if (!t) return 'never';
  const date = new Date(t * 1000);
  // Reports from other servers can hold any number, and toISOString throws on impossible dates.
  if (isNaN(date)) return 'an unknown time';
  return h('time', { datetime: date.toISOString(), title: absolute(t), 'data-t': t, 'data-f': format }, FORMATS[format](t));
}
function tickTimes() {
  for (const el of document.querySelectorAll('time[data-t]')) {
    const text = FORMATS[el.dataset.f](+el.dataset.t);
    if (el.textContent !== text) el.textContent = text;
  }
}
/** Go duration text ("1h0m0s") to seconds. */
function goSeconds(text) {
  let total = 0;
  for (const [, n, unit] of String(text ?? '').matchAll(/([\d.]+)(ms|h|m|s)/g)) total += n * { ms: 0.001, s: 1, m: 60, h: 3600 }[unit];
  return total;
}
const goWords = text => {
  const words = [...String(text).matchAll(/([\d.]+)(ms|h|m|s)/g)].filter(m => +m[1]).map(([, n, u]) => `${n} ${{ ms: 'ms', s: 's', m: 'min', h: 'h' }[u]}`);
  return words.length ? words.join(' ') : String(text);
};
const num = v => (Math.abs(v) >= 100 ? Math.round(v) : +v.toFixed(Math.abs(v) >= 10 ? 1 : 2)).toLocaleString();
const duration = ms => (ms < 1000 ? `${ms} ms` : ms < 60000 ? `${(ms / 1000).toFixed(1)} s` : span(ms / 1000));

/* ---------- Words and symbols ---------- */

const KINDS = {
  disk: 'Disk space', memory: 'Memory', load: 'System load', systemd: 'Service', http: 'Web address', tcp: 'Network port',
  tls: 'Certificate', process: 'Process', container: 'Container', smart: 'Disk health', heartbeat: 'Scheduled job', command: 'Custom command',
  cpu: 'Processor', swap: 'Swap space', inode: 'File count (inodes)', network: 'Network traffic', temperature: 'Temperature', gpu: 'Graphics card',
  ping: 'Ping', dns: 'Domain name lookup', database: 'Database', log: 'Log messages', login: 'Failed sign-ins', file: 'File changes',
};
/** Kinds in reports from other servers can be any text, even "constructor". */
const kindName = kind => (Object.hasOwn(KINDS, kind) ? KINDS[kind] : kind);
/** What each kind measures, its unit, and which config key limits it, with a word for it. A kind can have several limits. */
const METRICS = {
  disk: ['Disk space used', '%', 'max_used_percent', 'Limit'],
  memory: ['Memory available', 'MB', 'min_available_mb', 'Minimum'],
  load: ['System load', '', 'max_load_1', 'Limit'],
  http: ['Response time', 'ms'],
  tcp: ['Connection time', 'ms'],
  tls: ['Days until the certificate expires', 'days', 'min_days_left', 'Minimum'],
  process: ['Processes running', '', 'min_count', 'Minimum'],
  smart: ['Disk temperature', '°C'],
  cpu: ['Processor used', '%', 'max_used_percent', 'Limit'],
  swap: ['Swap used', '%', 'max_used_percent', 'Limit'],
  inode: ['Inodes used', '%', 'max_used_percent', 'Limit'],
  network: ['Traffic, busier direction', 'Mbit/s', 'max_rx_mbps', 'Receive limit', 'max_tx_mbps', 'Send limit'],
  temperature: ['Temperature', '°C', 'max_celsius', 'Limit'],
  gpu: ['Graphics card temperature', '°C', 'max_celsius', 'Limit'],
  ping: ['Reply time', 'ms', 'max_ms', 'Limit'],
  dns: ['Lookup time', 'ms'],
  database: ['Response time', 'ms'],
  log: ['Matching lines', '', 'max_matches', 'Limit'],
  login: ['Failed sign-ins', '', 'max_failures', 'Limit'],
};
/** Kinds that count things, so their axis has no fractions. */
const COUNTED = ['process', 'log', 'login'];
const PHASES = {
  healthy: ['Healthy', 'ok'],
  failing: ['Failing', 'warn'],
  unhealthy: ['Unhealthy', 'bad'],
  awaiting_approval: ['Needs approval', 'ask'],
  gave_up: ['Gave up', 'stop'],
  pending: ['Not checked yet', 'wait'],
};
const ATTENTION = ['gave_up', 'unhealthy', 'awaiting_approval', 'failing'];
const SEVERITY = { info: 'low', warning: 'medium', critical: 'high' };
const RESULTS = {
  succeeded: ['Succeeded', 'ok'],
  ineffective: ['Ran, but did not help', 'warn'],
  failed: ['Failed', 'bad'],
  dry_run: ['Dry run, nothing executed', 'wait'],
  denied: ['Denied', 'stop'],
  expired: ['Approval expired', 'wait'],
};
const ALERTS = {
  unhealthy: ['Problem found', 'bad'],
  remediation_failed: ['Fix failed', 'bad'],
  remediation_ineffective: ['Fix did not help', 'warn'],
  remediated: ['Fixed', 'ok'],
  approval_needed: ['Approval needed', 'ask'],
  gave_up: ['Gave up', 'stop'],
  recovered: ['Recovered', 'ok'],
  forecast: ['Filling up', 'warn'],
  anomaly: ['Unusual value', 'warn'],
  server_silent: ['Server silent', 'bad'],
  summary: ['Daily summary', 'wait'],
  group: ['Several alerts', 'wait'],
  test: ['Test', 'wait'],
};
/** One distinct shape per state, so colour is never the only signal. */
const SHAPES = {
  ok: ['M8 1.5a6.5 6.5 0 1 0 0 13a6.5 6.5 0 0 0 0-13z', 'M5 8.2l2.1 2.1L11 6.2'],
  warn: ['M8 1.6L15 14H1z', 'M8 6v4M8 12v.2'],
  bad: ['M2 2h12v12H2z', 'M5.3 5.3l5.4 5.4M10.7 5.3l-5.4 5.4'],
  ask: ['M8 .8L15.2 8L8 15.2L.8 8z', 'M8 4.7v4M8 11v.2'],
  stop: ['M5 1.5h6L14.5 5v6L11 14.5H5L1.5 11V5z', 'M4.8 8h6.4'],
  wait: ['M8 2a6 6 0 1 0 0 12a6 6 0 0 0 0-12z', 'M8 5v3.2l2 1.3'],
  pause: ['M2 2h12v12H2z', 'M6 5v6M10 5v6'],
  seen: ['M.8 8C2.8 4.7 5.2 3 8 3s5.2 1.7 7.2 5c-2 3.3-4.4 5-7.2 5S2.8 11.3.8 8z', 'M8 6.4a1.6 1.6 0 1 0 0 3.2a1.6 1.6 0 0 0 0-3.2z'],
  unseen: ['M.8 8C2.8 4.7 5.2 3 8 3s5.2 1.7 7.2 5c-2 3.3-4.4 5-7.2 5S2.8 11.3.8 8z', 'M2.5 13.8L13.5 2.2'],
};
const icon = tone => s('svg', { class: `icon ${tone}`, viewBox: '0 0 16 16', width: 16, height: 16, 'aria-hidden': 'true' },
  s('path', { class: 'shape', d: SHAPES[tone][0] }), s('path', { class: 'mark', d: SHAPES[tone][1] }));
const badge = ([text, tone]) => h('span', { class: `state ${tone}` }, icon(tone), h('span', null, text));
const phaseBadge = c => badge(PHASES[c.phase] ?? [c.phase, 'wait']);

/** The state of a check in plain words. `levels` and `config` are only known on the check page. */
function explain(c, levels, config) {
  const dry = state.overview?.dry_run;
  const place = levels?.length > 1 ? ` (level ${Math.min(c.level + 1, levels.length)} of ${levels.length})` : '';
  switch (c.phase) {
    case 'pending':
      return ['Waiting for the first result.'];
    case 'healthy':
      return ['Healthy for ', time(c.since, 'for'), '.'];
    case 'failing': {
      const limit = config?.fail_threshold;
      // The count stays at 0 while a check it depends on is failing.
      if (!c.consecutive_failures) return ['Fixes and alerts wait for the other check.'];
      return [`Failed ${plural(c.consecutive_failures, 'time')} in a row. `,
        limit ? `Nothing is done until it fails ${plural(limit, 'time')} in a row.` : 'It must keep failing before anything is done.'];
    }
    case 'awaiting_approval':
      return [`The next fix${place} waits for ${isAdmin() ? 'your' : 'an admin’s'} approval.`];
    case 'gave_up':
      // The first try count is only the whole story when there was no second level.
      return [c.level > 0 ? 'Gave up. No fixes are left to try.' : c.attempts ? `Gave up after ${c.attempts === 1 ? '1 try' : `${c.attempts} tries`}.` : 'Gave up, because the fix was not approved.', c.kind === 'file' ? ' If the change was expected, accept the new content.' : ' Fix it by hand, then reset.'];
    default: {
      const since = ['Failing for ', time(c.since, 'for'), '. '];
      if (c.maintenance) return [...since, 'Fixes are paused.'];
      if (c.kind === 'file' && !c.has_fix) return [...since, 'If the change was expected, accept the new content. If not, find out who made it.'];
      if (!c.has_fix) return [...since, 'No automatic fix is set up, so fix this one by hand.'];
      if (dry) return [...since, 'Dry run is on, so the fix is not really run.'];
      const tried = c.attempts ? `Tried a fix ${plural(c.attempts, 'time')}${place}. ` : c.level ? `Moved on to a stronger fix${place}. ` : '';
      return [...since, tried, 'Next try ', c.next_attempt_at > now() ? time(c.next_attempt_at, 'in') : 'any moment', '.'];
    }
  }
}

/* ---------- State ---------- */

/** Browsers can refuse storage, and nothing here depends on it. */
function recall(key) {
  try { return localStorage.getItem(key); } catch { return null; }
}
function remember(key, value) {
  try { localStorage.setItem(key, value); } catch { /* only a convenience */ }
}

const state = {
  signedIn: null, // null until the first answer
  loginNote: '',
  loginWith: recall('sign-in-with') === 'account' ? 'account' : 'token',
  demoted: false, // the role changed to viewer while this page was open
  me: null, // { name, role }; the token has an empty name
  overview: null,
  settings: null,
  fetchedAt: 0, // browser time of the last good overview
  error: '',
  retryAt: 0,
  hours: 24,
  filter: '',
  serverFilter: '', // both filters of the page about this server
  onlyUnwatched: false,
  acts: {}, // action key -> { status: 'pending'|'ok'|'err', text, since }
  confirm: 0, // approval id, or key of a confirmable(), awaiting its second click
  confirmAt: 0,
  decided: {}, // approval id -> approval decided here, kept on screen until you leave
  form: { duration: '60', scope: 'all' },
  page: {}, // data of the current page
};
let route = { name: 'overview' };

/** The server decides; this only keeps buttons that would be refused off the page. */
const isAdmin = () => state.me?.role === 'admin';
const viewOnly = text => !isAdmin() && h('p', { class: 'muted', key: 'view-only' }, text);

const enc = encodeURIComponent;
const checkHref = name => `#/check/${enc(name)}`;
// The audit log uses an empty name for actions on every check.
const checkLink = name => name === '' ? h('strong', null, 'All checks') : h('a', { href: checkHref(name), class: 'name' }, name);

/* ---------- API ---------- */

class ApiError extends Error {
  constructor(status, message) { super(message); this.status = status; }
}

async function api(method, path, body, timeout = 20000) {
  const headers = {};
  if (method !== 'GET') headers['X-AutoOps'] = '1';
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  let res, text;
  try {
    res = await fetch(`/api${path}`, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(timeout), cache: 'no-store' });
    text = await res.text();
  } catch (e) {
    throw new ApiError(0, e.name === 'TimeoutError' ? 'The server took too long to answer.' : 'Could not reach the server.');
  }
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { /* not JSON: handled below */ }
  if (res.status === 401 && path !== '/login') signedOut(state.signedIn ? 'Your session ended. Sign in again.' : '');
  if (res.status === 403) {
    // The role may have changed since the page loaded.
    api('GET', '/me').then(me => {
      if (isAdmin() && me.role !== 'admin') state.demoted = true;
      state.me = me;
      render();
    }, () => {});
    throw new ApiError(403, isAdmin() ? `The server did not allow this${data?.error ? `: ${data.error}` : '.'}` : 'Your account can only look, not change anything. Ask an admin to do this.');
  }
  if (!res.ok) throw new ApiError(res.status, data?.error || `The server answered with error ${res.status}.`);
  if (method === 'GET' && data === null) throw new ApiError(res.status, 'The server sent an answer this page does not understand.');
  return data;
}

function signedOut(note) {
  clearTimeout(pollTimer);
  Object.assign(state, { signedIn: false, loginNote: note, me: null, demoted: false, overview: null, settings: null, error: '', acts: {}, confirm: 0, decided: {}, page: {}, filter: '', serverFilter: '', onlyUnwatched: false });
  render();
  $('.sign-in input')?.focus();
}

const announce = text => {
  const live = $('#live');
  live.textContent = '';
  setTimeout(() => { live.textContent = text; }, 50);
};

/** Runs one action, tracking pending, success and failure under `key`. */
async function act(key, pendingText, run, done) {
  if (state.acts[key]?.status === 'pending') return false;
  state.acts[key] = { status: 'pending', text: pendingText, since: now() };
  render();
  announce(pendingText);
  let ok = true, text;
  try {
    const result = await run();
    text = typeof done === 'function' ? done(result) : done;
  } catch (e) {
    ok = false;
    text = e.message;
  }
  if (state.signedIn === false) return false;
  state.acts[key] = { status: ok ? 'ok' : 'err', text, since: now() };
  render();
  announce(text);
  return ok;
}
const busy = key => state.acts[key]?.status === 'pending';
function result(key) {
  const a = state.acts[key];
  if (!a) return null;
  return h('p', { class: `result ${a.status}`, key: `result-${key}` }, a.status === 'err' && h('strong', null, 'Failed: '), a.text,
    a.status === 'pending' && a.timer && [' ', time(a.since, 'for')]);
}
/** aria-disabled instead of disabled, so the button keeps keyboard focus while it works. */
const button = (label, onclick, { key, cls = '', id, off = false } = {}) => {
  const waiting = key && busy(key);
  return h('button', { type: 'button', class: cls, id, key: id, 'aria-disabled': waiting || off ? 'true' : null, 'aria-busy': waiting ? 'true' : null, onclick: () => { if (!waiting && !off) onclick(); } }, label);
};

/** A button that asks before it acts. `run` starts only on the second click. */
function confirmable(label, { key, question, yes, working, run }) {
  const focus = id => document.getElementById(id)?.focus();
  const waiting = busy(key);
  if (state.confirm !== key && !waiting) {
    return button(label, () => { state.confirm = key; state.confirmAt = Date.now(); render(); focus(`yes-${key}`); }, { id: `ask-${key}` });
  }
  return h('div', { class: 'confirm', key: `confirm-${key}` },
    h('p', null, question),
    h('div', { class: 'row' },
      // The pause stops a double-click on the first button from landing on this one.
      button(waiting ? working : yes, () => { if (Date.now() - state.confirmAt > 600) run(); }, { key, cls: 'primary', id: `yes-${key}` }),
      button('Cancel', () => { state.confirm = 0; render(); focus(`ask-${key}`); }, { id: `no-${key}`, off: waiting })));
}
/** Runs a confirmed action; on failure the first button comes back, with the reason below it. */
async function confirmed(key, working, run, done) {
  const ok = await act(key, working, run, done);
  if (state.confirm === key) state.confirm = 0;
  if (state.signedIn === false) return false;
  render();
  if (!ok) document.getElementById(`ask-${key}`)?.focus();
  return ok;
}

/* ---------- Polling ---------- */

const POLL = 5000;
let pollTimer, failures = 0, polling = false;

function schedule(ms) {
  clearTimeout(pollTimer);
  if (state.signedIn === false || document.hidden) return;
  pollTimer = setTimeout(poll, ms);
}

async function poll() {
  if (polling || state.signedIn === false) return;
  polling = true;
  let wait = POLL;
  try {
    if (!state.me) state.me = await api('GET', '/me');
    const data = await api('GET', '/overview');
    skew = data.now - Date.now() / 1000;
    if (state.signedIn === null) state.signedIn = true;
    state.overview = data;
    state.fetchedAt = Date.now();
    state.error = '';
    failures = 0;
    if (!state.settings) api('GET', '/settings').then(v => { state.settings = v; render(); }, () => {});
    refreshPage();
  } catch (e) {
    if (e.status !== 401) {
      wait = Math.min(POLL * 2 ** failures++, 60000);
      if (!state.error) announce('Connection lost.');
      state.error = e.message;
      state.retryAt = now() + wait / 1000;
    }
  }
  polling = false;
  if (state.signedIn !== false) render();
  schedule(wait);
}
/** After an action: look again soon, when the engine has had time to act. */
function pollSoon() {
  schedule(300);
  setTimeout(() => { if (!document.hidden) poll(); }, 2000);
}
document.addEventListener('visibilitychange', () => { if (document.hidden) clearTimeout(pollTimer); else schedule(0); });

/* ---------- Routing ---------- */

function parseRoute() {
  const [path, query] = location.hash.replace(/^#\/?/, '').split('?');
  const [name = '', ...rest] = path.split('/');
  try {
    if (!name) return { name: 'overview' };
    if (name === 'check' && rest[0]) return { name, check: decodeURIComponent(rest.join('/')) };
    if (name === 'activity') return { name, tab: rest[0] === 'fixes' ? 'fixes' : 'alerts', check: new URLSearchParams(query).get('check') ?? '' };
    if (name === 'maintenance' || name === 'settings' || name === 'server' || name === 'servers') return { name };
  } catch { /* badly encoded address */ }
  return { name: 'missing' };
}

const scrolls = {};
let entry = 0;
history.scrollRestoration = 'manual';
function navigate(first) {
  if (!first) scrolls[entry] = scrollY;
  const back = history.state?.entry;
  if (back == null) history.replaceState({ entry: Date.now() }, '');
  entry = history.state.entry;
  route = parseRoute();
  state.page = {};
  state.confirm = 0;
  state.demoted = false;
  state.form = { duration: '60', scope: 'all' };
  state.decided = {};
  for (const k of Object.keys(state.acts)) if (state.acts[k].status !== 'pending') delete state.acts[k];
  render();
  if (state.signedIn === false) return;
  loadPage().then(() => { if (scrolls[entry]) scrollTo(0, scrolls[entry]); });
  if (!first) {
    scrollTo(0, scrolls[entry] ?? 0);
    $('#main').focus({ preventScroll: true });
  }
}
addEventListener('hashchange', () => navigate(false));

/* ---------- Page data ---------- */

const PAGE = 50;
/** Loads or refreshes the data of the current page. Answers for a page you already left are dropped. */
async function loadPage() {
  const page = state.page;
  const { hours } = state;
  const current = () => state.page === page && state.signedIn !== false;
  page.loadedAt = Date.now();
  try {
    if (route.name === 'check') {
      page.seen = signature(route.check);
      const data = await api('GET', `/checks/${enc(route.check)}?hours=${hours}`);
      if (!current() || hours !== state.hours) return;
      data.samples.sort((a, b) => a.time - b.time);
      if (data.check.kind === 'heartbeat') {
        const [, size] = heartbeatScale(data.config);
        for (const p of data.samples) if (p.metric != null) p.metric /= size;
      }
      data.audit.sort((a, b) => b.id - a.id);
      data.diagnoses.sort((a, b) => b.time - a.time);
      Object.assign(page, { data, hours });
    } else if (route.name === 'activity') {
      const rows = await api('GET', activityUrl());
      if (!current()) return;
      const fresh = new Set(rows.map(r => r.id));
      page.end ??= rows.length < PAGE;
      page.rows = [...rows, ...(page.rows ?? []).filter(r => !fresh.has(r.id))];
    } else if (route.name === 'maintenance') {
      const data = await api('GET', '/maintenance');
      if (!current()) return;
      page.data = data;
    } else if (route.name === 'server') {
      if (Date.now() - (page.historyAt ?? 0) > (hours > 1 ? 120000 : 30000)) loadHistory(page);
      // Collecting can take seconds, so one request at a time.
      if (page.collecting) return;
      page.collecting = true;
      try {
        const data = await api('GET', '/server', undefined, 60000);
        if (!current()) return;
        page.data = data;
      } finally {
        page.collecting = false;
      }
    } else if (route.name === 'servers') {
      const data = await api('GET', '/servers');
      if (!current()) return;
      page.data = data.sort((a, b) => a.name.localeCompare(b.name));
    } else if (route.name === 'settings') {
      const data = await api('GET', '/settings');
      if (!current()) return;
      state.settings = data;
      // On the first load the role is not known yet; refreshPage() asks again once it is.
      if (isAdmin()) {
        page.users = await api('GET', '/users');
        if (!current()) return;
      }
    }
    page.error = '';
    page.missing = false;
  } catch (e) {
    if (!current()) return;
    page.error = e.message;
    page.missing = e.status === 404;
    // The page was turned off after the settings were read: read them again, so the menu follows.
    if (page.missing && route.name === 'server' && serverPageOn()) api('GET', '/settings').then(v => { state.settings = v; render(); }, () => {});
  }
  render();
}
const activityUrl = before => (route.tab === 'fixes' ? `/audit?limit=${PAGE}${route.check ? `&check=${enc(route.check)}` : ''}` : `/alerts?limit=${PAGE}`) + (before ? `&before=${before}` : '');

const findCheck = name => state.overview?.checks.find(c => c.name === name);
/** Changes that make the check page worth reloading at once. */
function signature(name) {
  const c = findCheck(name);
  return c ? [c.phase, c.level, c.attempts, c.maintenance].join() : '';
}
/** Called after each good poll. */
function refreshPage() {
  const age = Date.now() - (state.page.loadedAt ?? 0);
  if (route.name === 'check') {
    if (signature(route.check) !== state.page.seen || age > (state.hours > 24 ? 60000 : 15000)) loadPage();
  } else if (route.name === 'server') {
    // Collecting costs the server something, so nothing is asked while nobody can see the answer.
    if (!document.hidden && !state.page.collecting && age > (state.page.missing ? 60000 : POLL - 1000)) loadPage();
  } else if (['activity', 'maintenance', 'servers'].includes(route.name)) {
    if (age > 14000) loadPage();
  } else if (route.name === 'settings' && (state.page.error || (isAdmin() && !state.page.users))) loadPage();
}

/* ---------- Shell ---------- */

const NAV = [['#/', 'Overview', ['overview', 'check']], ['#/server', 'This server', ['server']], ['#/servers', 'Other servers', ['servers']], ['#/activity/alerts', 'Activity', ['activity']], ['#/maintenance', 'Maintenance', ['maintenance']], ['#/settings', 'Settings', ['settings']]];

function viewHeader() {
  const o = state.overview;
  const waiting = o?.pending_approvals.length;
  return [
    h('div', { class: 'brand' }, h('strong', null, o?.host || 'AutoOps Sentinel'),
      h('span', { class: 'muted' }, state.error ? 'Not connected' : o ? (o.last_run ? ['Last check ', time(o.last_run)] : 'No checks have run yet') : 'Connecting…'),
      state.me && h('span', { class: 'muted' }, state.me.name ? `Signed in as ${state.me.name}${isAdmin() ? '' : ' (view only)'}` : 'Signed in with the access token')),
    h('nav', { 'aria-label': 'Main' }, NAV.filter(([href]) => (href !== '#/servers' || o?.hub) && (href !== '#/server' || serverPageOn())).map(([href, label, names]) =>
      h('a', { href, 'aria-current': names.includes(route.name) ? 'page' : null }, label,
        label === 'Overview' && waiting ? h('span', { class: 'count', title: 'Fixes waiting for approval' }, String(waiting), h('span', { class: 'sr' }, ' waiting for approval')) : null))),
  ];
}

const banner = (tone, key, ...children) => h('div', { class: `banner ${tone}`, key }, icon(tone), h('div', null, children));

function viewBanners() {
  const o = state.overview, out = [];
  if (state.error) {
    out.push(banner('bad', 'lost', h('strong', null, 'Connection lost. '), state.error, ' ',
      state.fetchedAt && o ? ['This page shows data from ', time(state.fetchedAt / 1000 + skew), '. '] : null,
      'Trying again ', time(state.retryAt, 'in'), '. ', h('button', { type: 'button', class: 'link', onclick: () => poll() }, 'Try now')));
  } else if (o?.last_run && o.checks.length) {
    const limit = Math.max(120, 3 * goSeconds(state.settings?.config?.interval));
    if (now() - o.last_run > limit) {
      out.push(banner('warn', 'stale', h('strong', null, 'These results are old. '), 'The last check ran ', time(o.last_run),
        '. The agent may be stuck or stopped. On the server, run ', h('code', null, 'sudo systemctl status autoops-sentinel'), '.'));
    }
  }
  if (state.demoted) out.push(banner('warn', 'demoted', h('strong', null, 'Your account can now only look. '), 'An admin changed its role, so your last action was not done.'));
  if (o?.dry_run) out.push(banner('wait', 'dry', h('strong', null, 'Dry run is on. '), 'Problems are found and logged, but no fix is really run.'));
  return out;
}

function render() {
  const signIn = state.signedIn === false;
  const main = $('#main'), focused = document.activeElement;
  $('#top').hidden = signIn || state.signedIn === null;
  $('#skip').hidden = signIn;
  patchChildren($('#top'), signIn ? [] : viewHeader());
  patchChildren($('#banners'), signIn ? [] : viewBanners());
  const view = signIn ? viewSignIn() : !state.overview ? viewLoading() : VIEWS[route.name]();
  // A keyed wrapper per page, so nodes are never reused across pages.
  const key = signIn ? 'sign-in' : !state.overview ? 'loading' : [route.name, route.tab, route.check].join('|');
  patchChildren(main, [h('div', { key, class: `page ${signIn ? 'sign-in' : ''}` }, view)]);
  if (focused?.isConnected && focused !== document.activeElement) focused.focus({ preventScroll: true });
  drawCharts();
  const o = state.overview;
  const title = signIn ? 'Sign in' : route.name === 'check' ? route.check : { overview: 'Overview', server: 'This server', servers: 'Other servers', activity: 'Activity', maintenance: 'Maintenance', settings: 'Settings' }[route.name] ?? 'Not found';
  document.title = `${o?.pending_approvals.length ? `(${o.pending_approvals.length}) ` : ''}${title} · ${o?.host || 'AutoOps Sentinel'}`;
}

const viewLoading = () => state.error
  ? [h('h1', null, 'Cannot reach the server'), h('p', null, 'Check that the agent is running, and that your SSH tunnel or proxy is still connected.')]
  : h('p', { class: 'muted' }, 'Loading…');

/** Loading and failure states shared by pages with their own data. Null when there is data to show. */
function pageStatus(ready) {
  if (state.page.error) return h('p', { class: 'result err', key: 'page-error' }, h('strong', null, 'Could not load this page: '), state.page.error, ' ', h('button', { type: 'button', class: 'link', onclick: () => loadPage() }, 'Try again'));
  return ready ? null : h('p', { class: 'muted', key: 'page-loading' }, 'Loading…');
}
const section = (title, key, ...children) => h('section', { key, 'aria-labelledby': `h-${key}` }, h('h2', { id: `h-${key}`, tabindex: '-1' }, title), children);

/* ---------- Sign in ---------- */

function viewSignIn() {
  const pending = busy('login'), account = state.loginWith === 'account';
  const choose = mode => {
    if (state.loginWith === mode || busy('login')) return;
    state.loginWith = mode;
    delete state.acts.login;
    render();
  };
  return h('form', {
    novalidate: true,
    onsubmit: async e => {
      e.preventDefault();
      if (busy('login')) return;
      const fields = [...e.target.querySelectorAll('input')];
      const empty = fields.find(f => !f.value.trim());
      if (empty) { empty.focus(); return; }
      state.loginNote = '';
      const ok = await signIn(account ? { username: fields[0].value.trim(), password: fields[1].value } : { token: fields[0].value.trim() });
      if (ok) $('#main').focus({ preventScroll: true });
      else {
        const last = [...document.querySelectorAll('.sign-in input')].at(-1);
        last?.focus();
        last?.select();
      }
    },
  },
  h('h1', null, 'Sign in to AutoOps Sentinel'),
  state.loginNote && h('p', { class: 'result', key: 'note' }, state.loginNote),
  h('div', { class: 'tabs', role: 'group', 'aria-label': 'Sign in with' }, [['token', 'Access token'], ['account', 'Account']].map(([mode, label]) =>
    h('button', { type: 'button', 'aria-pressed': String(state.loginWith === mode), onclick: () => choose(mode) }, label))),
  // Keyed, so what was typed as a password never ends up in the other form.
  account
    ? h('div', { class: 'fields', key: 'account' },
      h('label', { for: 'username' }, 'Name'),
      h('input', { id: 'username', autocomplete: 'username', spellcheck: 'false', autocapitalize: 'none', required: true }),
      h('label', { for: 'password' }, 'Password'),
      h('input', { id: 'password', type: 'password', autocomplete: 'current-password', required: true, 'aria-describedby': 'account-hint' }),
      h('p', { id: 'account-hint', class: 'muted' }, 'No account yet? An admin can add one under Settings, or you can sign in with the access token.'))
    : h('div', { class: 'fields', key: 'token' },
      h('label', { for: 'token' }, 'Access token'),
      h('input', { id: 'token', type: 'password', autocomplete: 'current-password', spellcheck: 'false', autocapitalize: 'none', required: true, 'aria-describedby': 'token-hint' }),
      h('p', { id: 'token-hint', class: 'muted' }, 'To see the token, run this on the server: ', h('code', null, 'sudo autoops-sentinel token'))),
  h('button', { class: 'primary', key: 'submit', 'aria-disabled': pending ? 'true' : null }, pending ? 'Signing in…' : 'Sign in'),
  !pending && result('login'));
}

/** Kept apart from act(), which ignores results while signed out. */
async function signIn(proof) {
  state.acts.login = { status: 'pending', text: 'Signing in…' };
  render();
  try {
    await api('POST', '/login', proof);
  } catch (e) {
    const text = e.status === 401 ? (proof.token ? 'That token is not right. Copy it again and check for missing characters.' : 'That name and password do not match.')
      : e.status === 429 ? 'Too many tries. Wait a few minutes, then try again.' : e.message;
    state.acts.login = { status: 'err', text };
    render();
    announce(text);
    return false;
  }
  remember('sign-in-with', state.loginWith);
  delete state.acts.login;
  state.signedIn = null;
  render();
  await poll();
  if (state.signedIn === false) {
    state.loginNote = 'That was right, but the browser did not keep the session. If you set web.secure_cookie, open this page over HTTPS.';
    render();
    return false;
  }
  loadPage();
  return true;
}

/* ---------- Approvals ---------- */

const commands = list => h('ol', { class: 'commands' }, list.map(c => h('li', null, h('code', null, c))));

async function decide(a, approve) {
  const key = `approval-${a.id}`;
  const ok = await act(key, approve ? 'Approving…' : 'Denying…', async () => {
    try {
      return await api('POST', `/approvals/${a.id}`, { approve });
    } catch (e) {
      if (e.status === 409) throw new ApiError(409, 'This request was already decided or has expired. Nothing was changed.');
      if (e.status === 0) throw new ApiError(0, `${e.message} Your answer may not have arrived. Check the Fixes list before trying again.`);
      throw e;
    }
  }, approve ? (state.overview?.dry_run ? 'Approved. Dry run is on, so the commands will not really run.' : 'Approved. The commands will run in a moment.') : 'Denied. The commands will not run.');
  state.confirm = 0;
  if (ok) state.decided[a.id] = a;
  render();
  $(`#approval-${a.id}`)?.focus({ preventScroll: true });
  pollSoon();
}

function approvalItem(a, onCheckPage) {
  const key = `approval-${a.id}`;
  const decided = state.decided[a.id];
  const expired = a.expires_at <= now();
  const confirming = state.confirm === a.id;
  const waiting = busy(key);
  const actions = decided || expired ? null : !isAdmin() ? viewOnly('Only an admin can approve or deny this.') : confirming
    ? h('div', { class: 'confirm', key: 'confirm' },
      h('p', null, h('strong', null, `Run ${a.actions.length === 1 ? 'this command' : `these ${a.actions.length} commands`} as root now?`), ' Root can change anything on the server, and this cannot be undone here.'),
      h('div', { class: 'row' },
        // The pause stops a double-click on Approve from landing on this button.
        button(waiting ? 'Approving…' : 'Yes, run as root', () => { if (Date.now() - state.confirmAt > 600) decide(a, true); }, { key, cls: 'primary', id: `yes-${a.id}` }),
        button('Cancel', () => { state.confirm = 0; render(); $(`#approve-${a.id}`)?.focus(); }, { id: `no-${a.id}`, off: waiting })))
    : h('div', { class: 'row', key: 'choose' },
      button('Approve…', () => { state.confirm = a.id; state.confirmAt = Date.now(); render(); $(`#yes-${a.id}`)?.focus(); }, { cls: 'primary', id: `approve-${a.id}`, off: waiting }),
      button(waiting ? 'Denying…' : 'Deny', () => decide(a, false), { key, id: `deny-${a.id}` }));
  return h('article', { class: `approval ${decided || expired ? 'closed' : ''}`, key, id: key, tabindex: '-1', 'aria-label': `Approval for ${a.check}` },
    h('h3', null, onCheckPage ? (isAdmin() ? 'This fix needs your approval' : 'This fix is waiting for approval') : checkLink(a.check)),
    h('p', null, a.detail),
    h('p', { class: 'muted' }, `Level ${a.level + 1} fix. Asked `, time(a.requested_at), '. ',
      decided ? null : expired ? 'This request has expired. A new one is made if the check still fails.' : ['Expires ', time(a.expires_at, 'in'), '.']),
    commands(a.actions), actions, result(key));
}
function approvalsFor(name) {
  const list = [...(state.overview?.pending_approvals ?? [])];
  for (const a of Object.values(state.decided)) if (!list.some(x => x.id === a.id)) list.push(a);
  // Oldest first, so a new request never pushes the one you are reading.
  return list.filter(a => !name || a.check === name).sort((a, b) => a.id - b.id);
}

/* ---------- Overview ---------- */

const uptime = c => (c.uptime_24h == null ? 'No history yet' : `${(Math.floor(c.uptime_24h * 10) / 10).toLocaleString()}% healthy`);
const paused = c => c.maintenance != null && h('span', { class: 'state pause' }, icon('pause'), h('span', null, `Paused: ${c.maintenance}`));

function headline(checks, attention, approvals) {
  if (approvals && !isAdmin()) return approvals === 1 ? 'One fix is waiting for approval' : `${approvals} fixes are waiting for approval`;
  if (approvals) return approvals === 1 ? 'One fix needs your approval' : `${approvals} fixes need your approval`;
  if (attention) return attention === 1 ? '1 check needs attention' : `${attention} checks need attention`;
  if (checks.some(c => c.phase === 'pending')) return checks.every(c => c.phase === 'pending') ? 'Waiting for the first results' : 'No problems so far';
  return checks.length === 1 ? 'Your check is healthy' : `All ${checks.length} checks are healthy`;
}

function viewOverview() {
  const { checks } = state.overview;
  if (!checks.length) {
    return [h('h1', null, 'No checks yet'),
      h('p', null, 'The agent is running, but it has nothing to watch. On the server:'),
      h('ol', { class: 'steps' },
        h('li', null, 'Run ', h('code', null, 'sudo autoops-sentinel discover'), ' to see what could be watched.'),
        h('li', null, 'Add all of it with ', h('code', null, 'sudo autoops-sentinel discover add all'), ', or pick from the list.'),
        h('li', null, 'Come back here. New checks show up on their own.'))];
  }
  const rank = c => ATTENTION.indexOf(c.phase) * 3 + ['critical', 'warning', 'info'].indexOf(c.severity);
  const attention = checks.filter(c => ATTENTION.includes(c.phase)).sort((a, b) => rank(a) - rank(b));
  const approvals = approvalsFor();
  const open = approvals.filter(a => !state.decided[a.id]).length;
  const asked = new Set(approvals.map(a => a.check));
  const listed = attention.filter(c => !(c.phase === 'awaiting_approval' && asked.has(c.name)));
  const counts = Object.entries(PHASES).map(([k, [label, tone]]) => [checks.filter(c => c.phase === k).length, label, tone]).filter(([n]) => n);
  const words = state.filter.toLowerCase().split(/\s+/).filter(Boolean);
  const shown = checks.filter(c => {
    const text = [c.name, kindName(c.kind), c.kind, c.detail, PHASES[c.phase]?.[0], c.maintenance != null && `paused ${c.maintenance}`].join(' ').toLowerCase();
    return words.every(w => text.includes(w));
  });
  return [
    h('h1', null, headline(checks, attention.length, open)),
    h('ul', { class: 'counts', 'aria-label': 'Checks by state' }, counts.map(([n, label, tone]) => h('li', { key: label }, badge([`${n} ${label.toLowerCase()}`, tone])))),
    approvals.length > 0 && section(open ? (isAdmin() ? 'Waiting for your approval' : 'Waiting for approval') : 'Just decided', 'approvals', approvals.map(a => approvalItem(a))),
    listed.length > 0 && section('Needs attention', 'attention', h('ul', { class: 'attention' }, listed.map(c =>
      h('li', { key: c.name }, h('div', { class: 'line' }, h('h3', null, checkLink(c.name)), phaseBadge(c), paused(c)),
        h('p', null, c.detail), h('p', { class: 'muted' }, explain(c)))))),
    section('All checks', 'all',
      h('div', { class: 'filter' }, h('label', { for: 'filter' }, 'Filter'),
        h('input', { id: 'filter', type: 'search', value: state.filter, autocomplete: 'off', oninput: e => { state.filter = e.target.value; render(); } }),
        h('span', { class: 'muted', role: 'status' }, words.length ? `${shown.length} of ${checks.length}` : plural(checks.length, 'check'))),
      shown.length ? h('ul', { class: 'checks' }, shown.map(c => h('li', { key: c.name },
        h('div', { class: 'who' }, checkLink(c.name), h('span', { class: 'muted' }, kindName(c.kind))),
        h('div', null, phaseBadge(c), paused(c)),
        h('div', { class: 'detail' }, c.detail || 'No result yet'),
        h('div', { class: 'up muted', title: 'Share of checks that were healthy in the last 24 hours' }, uptime(c)))))
        : h('p', { class: 'muted' }, 'No check matches that text.')),
  ];
}

/* ---------- Check page ---------- */

const HOURS = [[1, '1 hour'], [24, '24 hours'], [168, '7 days']];
const rangeTabs = load => h('div', { class: 'tabs', role: 'group', 'aria-label': 'Time range' }, HOURS.map(([n, label]) =>
  h('button', { type: 'button', 'aria-pressed': String(state.hours === n), onclick: () => { if (state.hours !== n) { state.hours = n; render(); load(); } } }, label)));
const CONFIG_WORDS = {
  path: 'Folder', max_used_percent: 'Unhealthy above (% used)', min_available_mb: 'Unhealthy below (MB available)', max_load_1: 'Unhealthy above (load)', service: 'Service',
  url: 'Address', expect_status: 'Accepted status codes', contains: 'Page must contain', timeout: 'Timeout', host: 'Host', port: 'Port', min_days_left: 'Unhealthy below (days left)',
  process: 'Process name', cmdline: 'Command line', min_count: 'Processes needed', container: 'Container', device: 'Device', period: 'Expected every', grace: 'Extra time allowed', command: 'Command',
  interface: 'Network interface', max_rx_mbps: 'Unhealthy above (Mbit/s received)', max_tx_mbps: 'Unhealthy above (Mbit/s sent)',
  sensor: 'Sensor', max_celsius: 'Unhealthy above (°C)', max_memory_percent: 'Unhealthy above (% of its memory)', max_ms: 'Unhealthy above (ms)',
  expect: 'Must answer with', engine: 'Database type', file: 'Log file', pattern: 'Text to look for', max_matches: 'Unhealthy above (matches)', max_failures: 'Unhealthy above (failed sign-ins)', within: 'Counted over the last',
  forecast_days: 'Early warning', anomaly: 'Unusual values', depends_on: 'Depends on',
  severity: 'Importance', fail_threshold: 'Failures in a row before acting', backoff: 'Wait between tries',
};
/** Where a key means something else for one kind. */
const KIND_WORDS = {
  file: { path: 'File' },
  dns: { host: 'Name to look up' },
  log: { service: 'Log of service' },
  gpu: { max_used_percent: 'Unhealthy above (% busy)' },
};
const ENGINES = { postgres: 'PostgreSQL', mysql: 'MySQL or MariaDB', redis: 'Redis' };
const DURATIONS = new Set(['timeout', 'period', 'grace', 'backoff', 'within']);
function configValue(k, v) {
  switch (k) {
    case 'severity': return SEVERITY[v] ?? v;
    case 'backoff': return `${goWords(v)}, doubling after each failed try`;
    case 'engine': return ENGINES[v] ?? v;
    case 'forecast_days': return `Alerts when the disk will be full within ${plural(v, 'day')} at its recent growth`;
    case 'anomaly': return 'Also alerts when the value is far from its usual range';
    case 'depends_on': return [v.map((name, i) => [i > 0 && ', ', checkLink(name)]), '. While one of these is failing, this check neither runs fixes nor alerts.'];
    default: return DURATIONS.has(k) ? goWords(v) : [v].flat().join(', ');
  }
}
function configRows(config, kind) {
  const flat = { ...config, ...config?.common, ...config?.spec };
  // These are off, or the usual, when 0 or false.
  const unset = k => flat[k] == null || flat[k] === '' || flat[k] === false || (['port', 'forecast_days'].includes(k) && !flat[k]) || (Array.isArray(flat[k]) && !flat[k].length);
  return Object.entries(CONFIG_WORDS).filter(([k]) => !unset(k)).map(([k, label]) => [KIND_WORDS[kind]?.[k] ?? label, configValue(k, flat[k])]);
}
const facts = rows => h('dl', { class: 'facts' }, rows.map(([k, v]) => [h('dt', null, k), h('dd', null, v)]));

function request(c, action, pendingText, done) {
  act(`${action}-${c.name}`, pendingText, () => api('POST', `/checks/${enc(c.name)}/${action}`), done).then(ok => ok && pollSoon());
}

function viewCheck() {
  const { data, missing } = state.page;
  const c = findCheck(route.check) ?? data?.check;
  const crumb = h('p', { class: 'crumb' }, h('a', { href: '#/' }, 'All checks'));
  if (missing || (!c && data)) return [crumb, h('h1', null, 'Check not found'), h('p', null, `There is no check called “${route.check}”. It may have been renamed or removed from the config file.`)];
  if (!c) return [crumb, h('h1', null, route.check), pageStatus(false)];
  const levels = data?.levels, broken = c.phase !== 'healthy' && c.phase !== 'pending';
  const used = c.level > 0 || c.attempts > 0 || c.phase === 'gave_up';
  const formKey = `pause-${c.name}`;
  // For a file check, reset also accepts the new content, so it is never offered under another name.
  const isFile = c.kind === 'file';
  const blockers = broken ? (data?.config?.depends_on ?? []).filter(n => ATTENTION.includes(findCheck(n)?.phase)) : [];
  return [
    crumb,
    h('h1', null, c.name),
    h('p', { class: 'line' }, phaseBadge(c), h('span', { class: 'muted' }, kindName(c.kind))),
    h('div', { class: 'summary' },
      c.detail && h('p', { class: 'lead' }, c.detail),
      blockers.length === 0 ? h('p', null, explain(c, levels, data?.config)) : h('p', { key: 'blocked' }, 'Failing. Fixes and alerts wait, because this check depends on ', blockers.map((n, i) => [i > 0 && ', ', checkLink(n)]), ', which is failing too.'),
      c.maintenance != null && h('p', { class: 'line' }, paused(c), h('span', null, 'It is still checked, but fixes and alerts are off. ', h('a', { href: '#/maintenance' }, 'See maintenance'))),
      c.last_run > 0 && h('p', { class: 'muted' }, 'Last checked ', time(c.last_run), '. ', c.uptime_24h != null && `${uptime(c)} over 24 hours.`)),
    viewOnly('You can look, but only an admin can run, reset or pause this check.'),
    isAdmin() && [
      h('div', { class: 'row', key: 'actions' },
        button('Run now', () => request(c, 'run', 'Asking the agent to run this check…', 'Asked. The new result shows here in a moment.'), { key: `run-${c.name}`, id: 'run' }),
        c.has_fix && !isFile && button('Reset fixes', () => request(c, 'reset', 'Resetting…', 'Reset. If the check still fails, fixing starts again from the first level.'), { key: `reset-${c.name}`, id: 'reset' }),
        isFile && broken && confirmable('Accept the new content…', {
          key: `reset-${c.name}`, yes: 'Yes, accept it', working: 'Accepting…',
          question: [h('strong', null, 'Accept the file as it is now? '), 'From then on, this content counts as the right one. Look at the file first if you did not expect the change.'],
          run: () => confirmed(`reset-${c.name}`, 'Accepting the new content…', () => api('POST', `/checks/${enc(c.name)}/reset`), 'Accepted. The check turns healthy after its next run.').then(ok => { if (ok) { $('#run')?.focus(); pollSoon(); } }),
        })),
      c.has_fix && !isFile && used && h('p', { class: 'muted', key: 'reset-hint' }, 'Reset fixes forgets past tries, so the agent starts again with the first fix.'),
    ],
    result(`run-${c.name}`), result(`reset-${c.name}`),
    isAdmin() && h('details', { key: 'pause', class: 'plain' }, h('summary', null, 'Pause this check'), pauseForm(formKey, c.name)),
    pageStatus(data),
    approvalsFor(c.name).map(a => approvalItem(a, true)),
    data && [
      section('History', 'history',
        rangeTabs(loadPage),
        data.samples.length ? [h('div', { key: 'chart', id: 'chart', class: 'chart', own: true }), sampleTable(data.samples, c)] : h('p', { class: 'muted', key: 'none' }, 'No results in this time range yet.')),
      section('What the agent does when this fails', 'levels', viewLevels(c, levels)),
      ((state.overview.ai_enabled && isAdmin()) || data.diagnoses.length > 0) && section('AI diagnosis', 'ai', viewDiagnoses(c, data.diagnoses, broken)),
      section('Recent fixes', 'fixes',
        data.audit.length ? [auditList(data.audit, false), h('p', null, h('a', { href: `#/activity/fixes?check=${enc(c.name)}` }, 'See all fixes for this check'))] : h('p', { class: 'muted' }, 'No fix has been needed.')),
      section('Settings of this check', 'config', facts(configRows(data.config, c.kind)), h('p', { class: 'muted' }, 'To change these, edit the config file on the server. The agent picks up the change by itself.')),
    ],
  ];
}

function viewLevels(c, levels) {
  if (!levels.length) return h('p', null, 'It only sends an alert. No fix commands are set up in the config file.');
  const active = ['unhealthy', 'awaiting_approval'].includes(c.phase);
  return h('ol', { class: 'levels' }, levels.map((l, i) => {
    const current = active && c.level === i;
    return h('li', { 'aria-current': current ? 'step' : null },
      h('p', null, h('strong', null, `Level ${i + 1}`), ': ', l.attempts ? `up to ${l.attempts === 1 ? '1 try' : `${l.attempts} tries`}` : 'no limit on tries', l.approval && `, needs ${isAdmin() ? 'your' : 'an admin’s'} approval`,
        current && h('span', { class: 'here' }, c.attempts ? `Now here, ${l.attempts ? `${c.attempts} of ${l.attempts}` : c.attempts} tried` : 'Now here')),
      commands(l.steps));
  }));
}

function viewDiagnoses(c, list, broken) {
  const key = `diagnose-${c.name}`;
  const on = state.overview.ai_enabled && isAdmin();
  return [
    h('p', { class: 'muted' }, !isAdmin() ? 'Only an admin can ask for a new answer.' : on ? 'Sends this check’s details and recent logs to the Claude API and shows what it suggests. This can take a minute.' : 'AI diagnosis is off now. These are older answers.'),
    on && button(busy(key) ? 'Working…' : list.length ? 'Ask again' : broken ? 'Find the likely cause' : 'Ask for an analysis', () => {
      const page = state.page;
      act(key, 'Asking Claude…', () => api('POST', `/checks/${enc(c.name)}/diagnose`, undefined, 240000), d => {
        if (page.data && d) page.data.diagnoses = [d, ...page.data.diagnoses.filter(x => x.id !== d.id)];
        return 'Done. The answer is below.';
      });
      state.acts[key].timer = true;
      render();
    }, { key, id: 'diagnose' }),
    result(key),
    list.map((d, i) => {
      const body = [h('p', { class: 'advice' }, 'Advice only. The agent never runs any of this. Read each command before you use it.'), h('div', { class: 'prose' }, d.text)];
      const when = ['Answer from ', time(d.time), h('span', { class: 'muted' }, ` (${d.model})`)];
      return h('details', { key: `d${d.id}`, open: i === 0 }, h('summary', null, when), body);
    }),
  ];
}

/* ---------- Chart ---------- */

const metricOf = (c, config) => {
  if (c.kind === 'heartbeat') {
    const [unit, size] = heartbeatScale(config);
    return { title: 'Time since the last ping', unit, limits: [{ value: (goSeconds(config.period) + goSeconds(config.grace)) / size, word: 'Limit' }] };
  }
  const [title, unit = '', ...keys] = METRICS[c.kind] ?? ['Value', ''];
  const flat = { ...config, ...config?.spec }, limits = [];
  for (let i = 0; i < keys.length; i += 2) if (flat[keys[i]] != null) limits.push({ value: +flat[keys[i]], word: keys[i + 1] });
  if (limits.length === 2 && limits[0].value === limits[1].value) limits.splice(0, 2, { value: limits[0].value, word: 'Limit' });
  return { title: flat.within ? `${title} in ${goWords(flat.within)}` : title, unit, limits, whole: COUNTED.includes(c.kind) };
};
/** The server reports seconds; hours read better for daily jobs. */
const heartbeatScale = config => (goSeconds(config?.period) >= 10800 ? ['h', 3600] : ['min', 60]);
const withUnit = (v, unit) => `${num(v)}${unit === '%' ? '%' : unit ? ` ${unit}` : ''}`;
const median = list => [...list].sort((a, b) => a - b)[list.length >> 1];

/** Round axis values covering low (0 or less) to high. */
function niceTicks(low, high, whole) {
  const raw = (high - low) / 4, power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map(m => m * power).find(x => x >= raw * 0.999 && (!whole || Number.isInteger(x))) ?? 1;
  const first = Math.floor(low / step), last = Math.ceil(high / step - 1e-9);
  return Array.from({ length: last - first + 1 }, (_, i) => +((first + i) * step).toPrecision(6));
}
function timeTicks(from, to, hours, width) {
  const narrow = width < 520, out = [];
  if (hours > 24) {
    const d = new Date(from * 1000);
    d.setHours(24, 0, 0, 0);
    for (let i = 0; d / 1000 < to; d.setDate(d.getDate() + 1), i++) if (!narrow || i % 2 === 0) out.push([d / 1000, d.toLocaleDateString(undefined, { weekday: 'short', day: 'numeric' })]);
    return out;
  }
  const step = hours === 1 ? (narrow ? 20 : 10) * 60 : (narrow ? 6 : 3) * 3600;
  const zone = new Date(to * 1000).getTimezoneOffset() * 60;
  for (let t = Math.ceil((from - zone) / step) * step + zone; t < to; t += step) out.push([t, new Date(t * 1000).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })]);
  return out;
}
/** Keeps the lowest and highest point of each pixel column, so short spikes stay visible. */
function thin(points, columns, from, to) {
  if (points.length <= columns * 2) return points;
  const out = [];
  let bucket = null, low, high;
  const flush = () => { if (low) out.push(...(low === high ? [low] : low.time < high.time ? [low, high] : [high, low])); };
  for (const p of points) {
    const b = Math.floor((p.time - from) / (to - from) * columns);
    if (b !== bucket) { flush(); bucket = b; low = high = p; }
    if (p.metric < low.metric) low = p;
    if (p.metric > high.metric) high = p;
  }
  flush();
  return out;
}

function drawCharts() {
  const { data, hours, history: past } = state.page;
  if (route.name === 'check' && data) drawChart($('#chart'), data.samples, hours, metricOf(data.check, data.config), true);
  if (route.name === 'server' && past) {
    for (const [key, title, unit] of LINES) {
      const host = $(`#chart-${key}`);
      if (host) drawChart(host, linePoints(past.rows, key), past.hours, { title, unit, limits: [] }, false);
    }
  }
}
/** Draws samples as a line, with a strip below that shows when they were healthy if `health` is set. */
function drawChart(host, samples, hours, m, health) {
  if (!host) return;
  host.classList.toggle('loading', hours !== state.hours);
  const width = host.clientWidth, last = samples.at(-1);
  const drawn = [width, samples.length, last.time, hours].join();
  if (!width || host._drawn === drawn) return;
  host._drawn = drawn;

  const to = Math.max(now(), last.time), from = to - hours * 3600;
  const points = samples.filter(p => p.metric != null);
  const hasLine = points.length > 0;
  const gaps = samples.slice(1).map((p, i) => p.time - samples[i].time);
  const beat = gaps.length ? median(gaps) : 60, gap = Math.max(beat * 3, 120);
  let low = 0, high = Math.max(0, ...m.limits.map(l => l.value));
  for (const p of points) { low = Math.min(low, p.metric); high = Math.max(high, p.metric); }
  const ticks = m.unit === '%' ? [0, 25, 50, 75, 100] : niceTicks(low, high === low ? low + 1 : high + (high - low) * 0.04, m.whole);
  const left = hasLine ? 12 + 7.5 * Math.max(...ticks.map(t => num(t).length)) : 0;
  const right = width - 6, top = 12, bottom = !hasLine ? top : health ? 190 : 130, strip = !health ? bottom - 16 : hasLine ? bottom + 16 : 8, height = strip + 42;
  const x = t => left + (Math.max(from, Math.min(to, t)) - from) / (to - from) * (right - left);
  const y = v => bottom - Math.max(0, Math.min(1, (v - ticks[0]) / (ticks.at(-1) - ticks[0]))) * (bottom - top);

  const svg = s('svg', { width, height, 'aria-hidden': 'true' });
  if (hasLine) {
    for (const t of ticks) svg.append(s('line', { class: t ? 'grid' : 'base', x1: left, x2: right, y1: y(t), y2: y(t) }), s('text', { class: 'tick', x: left - 8, y: y(t) + 4, 'text-anchor': 'end' }, num(t)));
  }
  for (const [t, label] of timeTicks(from, to, hours, width)) {
    const px = x(t);
    if (px - left > 18 && right - px > 18) svg.append(s('text', { class: 'tick', x: px, y: height - 6, 'text-anchor': 'middle' }, label));
  }
  // Health strip: tall blocks for failures, a thin bar for healthy, nothing where no check ran.
  let run = null;
  const flush = () => {
    if (!run) return;
    const w = Math.max(x(run.end) - x(run.start), run.healthy ? 1 : 3), tall = run.healthy ? 6 : 16;
    svg.append(s('rect', { class: run.healthy ? 'up' : 'down', x: Math.min(x(run.start), right - w), y: strip + 8 - tall / 2, width: w, height: tall }));
  };
  if (health) samples.forEach((p, i) => {
    const next = samples[i + 1]?.time, end = next && next - p.time <= gap ? next : p.time + beat;
    if (run && run.healthy === p.healthy && run.end >= p.time) run.end = end;
    else { flush(); run = { healthy: p.healthy, start: p.time, end }; }
  });
  flush();
  if (hasLine) {
    for (const { value } of m.limits) svg.append(s('line', { class: 'limit', x1: left, x2: right, y1: y(value), y2: y(value) }));
    let d = '', before = null;
    const drawnPoints = thin(points, Math.round(right - left), from, to), lineGap = Math.max(gap, 3 * (to - from) / (right - left));
    for (const p of drawnPoints) {
      const joins = before && before.part === p.part && p.time - before.time <= lineGap;
      // The empty step makes a point without neighbours show as a dot.
      d += `${joins ? 'L' : 'M'}${x(p.time).toFixed(1)} ${y(p.metric).toFixed(1)}${joins ? '' : 'h0'}`;
      before = p;
    }
    const end = points.at(-1);
    svg.append(s('path', { class: 'series', d }), s('circle', { class: 'dot', cx: x(end.time), cy: y(end.metric), r: 4 }));
    // Labels at opposite ends, so two close limits stay readable.
    m.limits.forEach(({ value, word }, i) => svg.append(s('text', { class: 'limit-label', x: i ? right - 6 : left + 6, 'text-anchor': i ? 'end' : 'start', y: y(value) + (y(value) < top + 16 ? 15 : -6) }, `${word} ${withUnit(value, m.unit)}`)));
  }
  const cross = s('line', { class: 'cross', y1: top, y2: health ? strip + 18 : bottom, visibility: 'hidden' });
  const spot = s('circle', { class: 'dot', r: 4, visibility: 'hidden' });
  svg.append(cross, spot);

  const tip = h('div', { class: 'tip', hidden: true });
  const show = (index, speak) => {
    const p = samples[index];
    host._hover = index;
    const px = x(p.time);
    cross.setAttribute('x1', px);
    cross.setAttribute('x2', px);
    cross.setAttribute('visibility', 'visible');
    if (p.metric != null) { spot.setAttribute('cx', px); spot.setAttribute('cy', y(p.metric)); }
    spot.setAttribute('visibility', p.metric != null ? 'visible' : 'hidden');
    tip.replaceChildren(...[p.metric != null && h('strong', null, withUnit(p.metric, m.unit)), health && badge(p.healthy ? ['Healthy', 'ok'] : ['Unhealthy', 'bad']), health && !p.healthy && h('span', { class: 'why' }, p.detail), h('span', { class: 'muted' }, absolute(p.time))].filter(Boolean));
    tip.hidden = false;
    const w = tip.offsetWidth;
    tip.style.left = `${px + 12 + w > width ? Math.max(0, px - 12 - w) : px + 12}px`;
    if (speak) announce(`${absolute(p.time)}: ${[p.metric != null && withUnit(p.metric, m.unit), health && (p.healthy ? 'healthy' : `unhealthy, ${p.detail}`)].filter(Boolean).join(', ')}`);
  };
  const hide = () => {
    host._hover = null;
    tip.hidden = true;
    cross.setAttribute('visibility', 'hidden');
    spot.setAttribute('visibility', 'hidden');
  };
  const nearest = t => {
    let lo = 0, hi = samples.length - 1;
    while (lo < hi) { const mid = (lo + hi) >> 1; if (samples[mid].time < t) lo = mid + 1; else hi = mid; }
    return lo && t - samples[lo - 1].time < samples[lo].time - t ? lo - 1 : lo;
  };
  const label = `${hasLine ? `${m.title}, ${health ? 'now' : 'latest'} ${withUnit(points.at(-1).metric, m.unit)}. ` : ''}${!health ? '' : samples.some(p => !p.healthy) ? 'Some results were unhealthy. ' : 'Every result was healthy. '}Use the left and right arrow keys to read values.`;
  const onSamePlot = document.activeElement === $('.plot', host);
  const plot = h('div', { class: 'plot', tabindex: '0', role: 'group', 'aria-label': label }, svg, tip);
  plot.onpointermove = e => { const box = svg.getBoundingClientRect(); show(nearest(from + (e.clientX - box.left - left) / (right - left) * (to - from))); };
  plot.onpointerdown = plot.onpointermove;
  plot.onpointerleave = e => { if (e.pointerType === 'mouse') hide(); };
  plot.onblur = hide;
  plot.onkeydown = e => {
    // A step is about 1/60 of the range, so 7 days stays walkable.
    const step = Math.max(1, Math.round(samples.length / 60)), at = host._hover ?? samples.length - 1;
    const to = { ArrowLeft: at - step, ArrowRight: at + step, Home: 0, End: samples.length - 1 }[e.key];
    if (to != null) { e.preventDefault(); show(Math.max(0, Math.min(samples.length - 1, to)), true); }
    else if (e.key === 'Escape') hide();
  };
  const hovered = host._hover;
  host.replaceChildren(
    hasLine ? h('p', { class: 'chart-title' }, m.title, m.unit && m.unit !== 'days' ? ` (${m.unit})` : '') : h('p', { class: 'chart-title' }, 'Healthy or not'),
    plot,
    health && h('ul', { class: 'legend' }, h('li', null, h('span', { class: 'key up' }), 'Healthy'), h('li', null, h('span', { class: 'key down' }), 'Unhealthy'), h('li', { class: 'muted' }, 'Blank: not checked')) || '');
  if (onSamePlot) plot.focus({ preventScroll: true });
  if (hovered != null && hovered < samples.length && (onSamePlot || host.matches(':hover'))) show(hovered);
  else host._hover = null;
}
new ResizeObserver(() => drawCharts()).observe($('#main'));

/** The same data as text: at most 48 rows, each covering an equal slice of the range. */
function sampleTable(samples, c) {
  const m = metricOf(c, state.page.data.config), hours = state.page.hours, slice = hours * 3600 / 48, rows = new Map();
  for (const p of samples) {
    const k = Math.floor(p.time / slice) * slice;
    const r = rows.get(k) ?? { bad: false, low: Infinity, high: -Infinity };
    // The server thins long ranges, keeping failures, so counts would mislead: say yes or no.
    if (!p.healthy) r.bad = true;
    if (p.metric != null) { r.low = Math.min(r.low, p.metric); r.high = Math.max(r.high, p.metric); }
    rows.set(k, r);
  }
  const line = [...rows].reverse(), value = line.some(([, r]) => r.high >= r.low);
  return h('details', { key: 'table', class: 'plain' }, h('summary', null, 'Show as a table'),
    h('div', { class: 'scroll', tabindex: '0', role: 'region', 'aria-label': 'History table' }, h('table', null,
      h('thead', null, h('tr', null, h('th', { scope: 'col' }, 'From'), value && h('th', { scope: 'col' }, `${m.title}, low to high`), h('th', { scope: 'col' }, 'State'))),
      h('tbody', null, line.map(([t, r]) => h('tr', { key: t }, h('td', null, new Date(t * 1000).toLocaleString(undefined, { weekday: 'short', hour: '2-digit', minute: '2-digit' })),
        value && h('td', null, r.high < r.low ? 'None' : r.high === r.low ? withUnit(r.low, m.unit) : `${num(r.low)} to ${withUnit(r.high, m.unit)}`), h('td', null, r.bad ? 'Unhealthy at some point' : 'Healthy')))))));
}

/* ---------- This server ---------- */

/** Off by config: the menu entry goes, and the page itself says why. */
const serverPageOn = () => state.settings?.config?.web?.server_page !== false;

/** Refreshed on its own, slower rhythm: a new point only shows up now and then. */
async function loadHistory(page) {
  const { hours } = state, current = () => state.page === page && hours === state.hours && state.signedIn !== false;
  page.historyAt = Date.now();
  try {
    const rows = await api('GET', `/server/history?hours=${hours}`);
    if (!current()) return;
    page.history = { hours, rows: rows.sort((a, b) => a.time - b.time) };
    page.historyError = '';
  } catch (e) {
    if (!current()) return;
    page.historyError = e.message;
  }
  render();
}

const size = mb => (mb == null ? 'unknown' : mb >= 1048576 ? `${num(mb / 1048576)} TB` : mb >= 1024 ? `${num(mb / 1024)} GB` : `${num(mb)} MB`);
const share = (part, whole) => (whole > 0 && part != null ? Math.max(0, Math.min(100, part / whole * 100)) : null);
const percent = v => (v == null ? 'Unknown' : `${v >= 10 ? Math.round(v) : +v.toFixed(1)}%`);
/** Drawn as SVG, because the content policy forbids style attributes. The number beside it says the same. */
const bar = v => v != null && s('svg', { class: 'bar', viewBox: '0 0 100 1', preserveAspectRatio: 'none', 'aria-hidden': 'true' }, s('rect', { width: Math.max(0, Math.min(100, v)).toFixed(1), height: 1 }));

const isWatched = w => w?.watched?.length > 0;
const unwatched = w => !isWatched(w) && !!w?.add;

/** Whether checks cover this, and if not, the command that changes that. `id` must be unique on the page. */
function watchMark(w, id, name) {
  if (isWatched(w)) {
    const failing = w.watched.map(findCheck).find(c => c && ATTENTION.includes(c.phase));
    return h('div', { class: 'watch' }, badge(['Watched', 'seen']), h('span', null, 'by ', w.watched.map((n, i) => [i > 0 && ', ', checkLink(n)])), failing && phaseBadge(failing));
  }
  if (!w?.add) return h('div', { class: 'watch' }, h('span', { class: 'muted' }, 'No check to suggest'));
  const copied = state.page.copied === id;
  return h('div', { class: 'watch' }, badge(['Not watched', 'unseen']),
    h('span', { class: 'command' }, h('code', { id: `cmd-${id}` }, w.add),
      button(['Copy', h('span', { class: 'sr' }, ` the command that watches ${name}`)], () => {
        state.page.copied = id;
        act('copy-command', 'Copying…', () => copyText(document.getElementById(`cmd-${id}`)), 'Copied. Run it in a terminal on this server.');
      }, { cls: 'small' })),
    copied && result('copy-command'));
}

/** Pairs each item with a key that stays the same between refreshes, also when two items look alike. */
function withKeys(items, id) {
  const seen = new Map();
  return items.map(item => {
    const base = id(item), n = seen.get(base) ?? 0;
    seen.set(base, n + 1);
    return [n ? `${base}#${n}` : base, item];
  });
}

const SERVICE_STATES = { failed: ['Failed', 'bad'], running: ['Running', 'ok'], finished: ['Finished', 'ok'], stopped: ['Stopped', 'wait'] };
const CONTAINER_STATES = { running: ['Running', 'ok'], restarting: ['Restarting', 'warn'], dead: ['Dead', 'bad'], paused: ['Paused', 'pause'], exited: ['Stopped', 'wait'], created: ['Not started', 'wait'] };
const wordFor = (words, key) => (Object.hasOwn(words, key) ? words[key] : [key || 'Unknown', 'wait']);
const containerBroken = c => ['dead', 'restarting'].includes(c.state) || /\(unhealthy\)/i.test(c.status ?? '');

const filterWords = () => state.serverFilter.toLowerCase().split(/\s+/).filter(Boolean);
/** Applies both filters, then puts broken items first, then unwatched ones. */
function pick(items, text, broken = () => false) {
  const words = filterWords(), rank = i => (broken(i) ? 0 : unwatched(i) ? 1 : 2);
  return items.filter(i => {
    if (state.onlyUnwatched && !unwatched(i)) return false;
    const all = text(i).filter(Boolean).join(' ').toLowerCase();
    return words.every(w => all.includes(w));
  }).map((item, i) => [item, i]).sort(([a, i], [b, j]) => rank(a) - rank(b) || i - j).map(([item]) => item);
}
const filtering = () => state.onlyUnwatched || filterWords().length > 0;

const things = (rows, label) => h('ul', { class: 'things', 'aria-label': label }, rows);
const thing = (key, name, about, status, details, mark) => h('li', { key },
  h('div', { class: 'who' }, h('strong', null, name), about && h('span', { class: 'muted' }, about)),
  h('div', { class: 'status' }, status, details && h('span', { class: 'muted' }, details)),
  mark);
/** Joins the parts that exist with commas; parts may hold elements. */
const joined = parts => parts.filter(Boolean).map((p, i) => [i > 0 && ', ', p]);

/** One list of the page: what it is, what could not be read, and the rows or why there are none. */
function thingSection(title, key, { items, note, intro, none, shown, body }) {
  const coverable = items.filter(i => !i.system && (isWatched(i) || unwatched(i)));
  return section(title, key,
    h('p', { class: 'muted intro' }, intro),
    note && h('p', { class: 'advice', key: 'note' }, h('strong', null, 'Not complete: '), note),
    coverable.length > 0 && h('p', { key: 'sum' }, `${coverable.filter(isWatched).length} of ${coverable.length} watched.`),
    shown.length ? body
      : items.length && filtering() ? h('p', { class: 'muted', key: 'none' }, state.onlyUnwatched && !filterWords().length ? 'Nothing here is left unwatched.' : 'Nothing here matches the filter.')
        : !note && h('p', { class: 'muted', key: 'none' }, none));
}

function servicesSection({ services, notes }) {
  const failed = v => v.state === 'failed';
  const shown = pick(services, v => [v.name, v.description, wordFor(SERVICE_STATES, v.state)[0], v.system && 'system'], failed);
  // A text filter looks everywhere, so a match is never hidden in the folded part.
  const folded = filterWords().length ? [] : shown.filter(v => v.system && !failed(v));
  const row = ([key, v]) => thing(key, v.name, v.description !== v.name && v.description,
    badge(wordFor(SERVICE_STATES, v.state)),
    joined([v.since > 0 && ['for ', time(v.since, 'for')], v.state === 'running' && v.memory_mb != null && `${size(v.memory_mb)} memory`, v.system && 'part of the system']),
    watchMark(v, `service-${key}`, v.name));
  const rows = list => withKeys(list, v => v.name).map(row);
  const open = shown.filter(v => !folded.includes(v));
  return thingSection('Services', 'services', {
    items: services, note: notes.services, shown, none: 'No services were found.',
    intro: 'A service is a program that Linux starts and keeps running in the background, such as a web server.',
    body: [
      open.length > 0 ? things(rows(open), 'Services') : h('p', { class: 'muted', key: 'none' }, 'Only services that are part of the system are left, below.'),
      folded.length > 0 && h('details', { key: 'system', class: 'plain' }, h('summary', null, `Show ${plural(folded.length, 'system service')}`),
        h('p', { class: 'muted' }, 'Parts of Linux itself. They rarely need watching, so they do not count above.'),
        things(rows(folded), 'System services')),
    ],
  });
}

function jobsSection({ jobs, notes }) {
  const kind = j => (j.source === 'cron' ? 'Cron job' : j.source === 'timer' ? 'Timer' : j.source);
  const shown = pick(jobs, j => [j.name, j.runs, j.user, j.schedule, kind(j)]);
  return thingSection('Scheduled jobs', 'jobs', {
    items: jobs, note: notes.jobs, shown, none: 'No scheduled jobs were found.',
    intro: 'Commands that run by themselves at set times. Linux has two ways to do this: cron, and timers. Cron does not record when a job last ran. The command shown for an unwatched job also tells you the one line to add to that job.',
    body: things(withKeys(shown, j => `${j.source} ${j.user} ${j.name}`).map(([key, j]) => thing(key, j.name,
      joined([kind(j), j.runs && j.runs !== j.name && `runs ${j.runs}`, j.user && `as ${j.user}`]),
      h('span', null, j.next ? ['Next run ', time(j.next, 'in')] : 'Next run not known'),
      joined([j.last > 0 && ['last ran ', time(j.last)], j.schedule && h('code', null, j.schedule)]),
      watchMark(j, `job-${key}`, j.name))), 'Scheduled jobs'),
  });
}

const PROGRAMS = 10;
function programsSection({ programs, notes, usage }) {
  const shown = pick(programs, p => [p.name, p.user]), all = filterWords().length > 0;
  const table = (list, label) => h('div', { class: 'scroll all' }, h('table', { class: 'programs', 'aria-label': label },
    h('thead', null, h('tr', null, ['Program', 'User', 'CPU', 'Memory'].map(t => h('th', { scope: 'col' }, t)))),
    h('tbody', null, withKeys(list, p => `${p.user} ${p.name}`).map(([key, p]) => h('tr', { key },
      h('td', null, h('strong', null, p.name), p.count > 1 && h('span', { class: 'muted' }, ` ${p.count} running`)),
      h('td', null, p.user), h('td', null, percent(p.cpu)), h('td', null, size(p.memory_mb)))))));
  return thingSection('Programs', 'programs', {
    items: programs, note: notes.programs, shown, none: 'No programs were found.',
    intro: `What is running right now, busiest first. 100% CPU means one full processor core${usage.cores > 1 ? `, and this server has ${usage.cores}` : ''}. To watch a program, watch the service it belongs to.`,
    body: [
      table(all ? shown : shown.slice(0, PROGRAMS), 'Programs'),
      !all && shown.length > PROGRAMS && h('details', { key: 'more', class: 'plain' }, h('summary', null, `Show ${shown.length - PROGRAMS} more`), table(shown.slice(PROGRAMS), 'More programs')),
    ],
  });
}

function containersSection({ containers, notes }) {
  const shown = pick(containers, c => [c.name, c.image, wordFor(CONTAINER_STATES, c.state)[0], c.status], containerBroken);
  return thingSection('Containers', 'containers', {
    items: containers, note: notes.containers, shown, none: 'There are no containers on this server.',
    intro: 'A container is a program packed together with everything it needs, usually run by Docker.',
    body: things(withKeys(shown, c => c.name).map(([key, c]) => thing(key, c.name, c.image,
      badge(c.state === 'running' && containerBroken(c) ? ['Unhealthy', 'bad'] : wordFor(CONTAINER_STATES, c.state)), c.status,
      watchMark(c, `container-${key}`, c.name))), 'Containers'),
  });
}

function portsSection({ ports, notes }) {
  const shown = pick(ports, p => [String(p.port), p.protocol, p.program, p.address, p.public ? 'public reachable from other machines' : 'only from this server']);
  return thingSection('Open ports', 'ports', {
    items: ports, note: notes.ports, shown, none: 'No program is waiting for connections.',
    intro: 'A port is a numbered door where a program waits for connections. A public one also listens to other machines, not only to this server itself.',
    body: things(withKeys(shown, p => `${p.port} ${p.protocol} ${p.address} ${p.program}`).map(([key, p]) => thing(key, `Port ${p.port}${p.protocol === 'udp' ? ' (UDP)' : ''}`, p.program || 'Program not known',
      p.public ? h('span', null, h('strong', null, 'Public: '), 'reachable from other machines unless a firewall blocks it') : 'Only from this server',
      ['listens on ', h('code', null, p.address)],
      watchMark(p, `port-${key}`, `port ${p.port}`))), 'Open ports'),
  });
}

const gauge = (key, title, value, used, about, mark) => h('li', { key },
  h('h3', null, title), h('p', { class: 'figure' }, value, used >= 90 && badge(['Almost full', 'warn'])), bar(used), about && h('p', { class: 'muted' }, about), mark);

const LANES = 4;
function usageSection({ usage: u, notes }) {
  const memory = u.memory ?? {}, swap = u.swap ?? {}, inUse = memory.total_mb - memory.available_mb;
  const [one, five, fifteen] = u.load ?? [];
  const lane = ([key, n]) => h('p', { key }, h('strong', null, n.name), ' ', h('span', { class: 'lane' }, `${n.rx_mbps == null ? 'unknown' : num(n.rx_mbps)} in, ${n.tx_mbps == null ? 'unknown' : num(n.tx_mbps)} out`));
  const lanes = withKeys(u.network ?? [], n => n.name).map(lane);
  return section('How busy it is', 'usage',
    notes.usage && h('p', { class: 'advice', key: 'note' }, h('strong', null, 'Not complete: '), notes.usage),
    h('ul', { class: 'gauges' },
      h('li', { key: 'cpu' }, h('h3', null, 'Processor (CPU)'), h('p', { class: 'figure' }, percent(u.cpu)), bar(u.cpu),
        u.cores > 0 && h('p', { class: 'muted' }, u.cores === 1 ? 'Of its one core' : `Of all ${u.cores} cores together`), watchMark(u.cpu_watch, 'cpu', 'the processor')),
      gauge('memory', 'Memory (RAM)', percent(share(inUse, memory.total_mb)), share(inUse, memory.total_mb),
        memory.total_mb > 0 && `${size(inUse)} of ${size(memory.total_mb)} in use, ${size(memory.available_mb)} available`, watchMark(u.memory_watch, 'memory', 'the memory')),
      swap.total_mb > 0
        ? h('li', { key: 'swap' }, h('h3', null, 'Swap'), h('p', { class: 'figure' }, percent(share(swap.used_mb, swap.total_mb))), bar(share(swap.used_mb, swap.total_mb)),
          h('p', { class: 'muted' }, `${size(swap.used_mb)} of ${size(swap.total_mb)}. Disk space used when memory runs short.`), watchMark(u.swap_watch, 'swap', 'the swap space'))
        : h('li', { key: 'no-swap' }, h('h3', null, 'Swap'), h('p', { class: 'figure' }, swap.total_mb == null ? 'Unknown' : 'None'), swap.total_mb === 0 && h('p', { class: 'muted' }, 'No disk space is set aside for when memory runs short.')),
      withKeys(u.disks ?? [], d => d.path).map(([key, d]) => gauge(`disk-${key}`, `Disk ${d.path}`, percent(d.used_percent), d.used_percent,
        `${size(d.available_mb)} free of ${size(d.total_mb)}`, watchMark(d, `disk-${key}`, `disk ${d.path}`))),
      h('li', { key: 'load' }, h('h3', null, 'Load'), h('p', { class: 'figure' }, one == null ? 'Unknown' : num(one)), bar(share(one, u.cores)),
        one != null && h('p', { class: 'muted' }, `Tasks running or waiting, on average over 1 minute. 5 minutes: ${num(five)}, 15 minutes: ${num(fifteen)}. More than ${u.cores} for long means tasks have to wait.`)),
      h('li', { key: 'network' }, h('h3', null, 'Network'), lanes.length ? [h('p', { class: 'muted' }, 'In Mbit/s, received and sent'), lanes.slice(0, LANES),
        lanes.length > LANES && h('details', { key: 'more', class: 'plain' }, h('summary', null, `Show ${lanes.length - LANES} more`), lanes.slice(LANES))]
        : h('p', { class: 'muted' }, 'No network connections were found.'))),
    h('p', { class: 'muted intro' }, 'Memory “in use” is the total minus what is still available. Linux fills spare memory with copies of files to be faster, and gives it back when a program needs it, so that part counts as available.'));
}

/* Figures over time */

const LINES = [
  ['cpu', 'Processor used', '%'], ['memory', 'Memory in use', '%'], ['disk', 'Disk space used', '%'], ['swap', 'Swap used', '%'],
  ['rx', 'Network received', 'Mbit/s'], ['tx', 'Network sent', 'Mbit/s'],
];
/** One figure as chart points. The line breaks where a value is missing. */
function linePoints(rows, key) {
  let part = 0;
  return rows.flatMap(p => (p[key] == null ? (part++, []) : [{ time: p.time, metric: p[key], part }]));
}
function historySection() {
  const { history: past, historyError } = state.page;
  const lines = past ? LINES.filter(([key]) => past.rows.some(p => p[key] != null)) : [];
  return section('Over time', 'history', rangeTabs(() => loadHistory(state.page)),
    historyError && h('p', { class: 'result err', key: 'error' }, h('strong', null, 'Could not load the graphs: '), historyError, ' ', h('button', { type: 'button', class: 'link', onclick: () => loadHistory(state.page) }, 'Try again')),
    !past ? !historyError && h('p', { class: 'muted', key: 'wait' }, 'Loading…')
      : !lines.length ? h('p', { class: 'muted', key: 'none' }, 'No figures in this time range yet. They are recorded while the agent runs.')
        : [h('div', { class: 'charts', key: 'charts' }, lines.map(([key]) => h('div', { key, id: `chart-${key}`, class: 'chart', own: true }))),
          h('p', { class: 'muted', key: 'gaps' }, 'A gap in a line means nothing was recorded then, usually because the agent was not running.'),
          historyTable(past, lines)]);
}
function historyTable({ rows, hours }, lines) {
  const slice = hours * 3600 / 24, slots = new Map();
  for (const p of rows) {
    const k = Math.floor(p.time / slice) * slice, top = slots.get(k) ?? {};
    for (const [key] of lines) if (p[key] != null) top[key] = Math.max(top[key] ?? -Infinity, p[key]);
    slots.set(k, top);
  }
  return h('details', { key: 'table', class: 'plain' }, h('summary', null, 'Show as a table'),
    h('div', { class: 'scroll', tabindex: '0', role: 'region', 'aria-label': 'Table of figures over time' }, h('table', null,
      h('caption', { class: 'muted' }, 'The highest value in each period'),
      h('thead', null, h('tr', null, h('th', { scope: 'col' }, 'From'), lines.map(([, title]) => h('th', { scope: 'col' }, title)))),
      h('tbody', null, [...slots].reverse().map(([t, top]) => h('tr', { key: t }, h('td', null, new Date(t * 1000).toLocaleString(undefined, { weekday: 'short', hour: '2-digit', minute: '2-digit' })),
        lines.map(([key, , unit]) => h('td', null, top[key] == null ? 'None' : withUnit(top[key], unit)))))))));
}

/** One sentence on what is covered, leaving out parts of the system and what no check can watch. */
function coverage({ services, usage, notes }) {
  const countable = [...services.filter(v => !v.system), ...(usage.disks ?? [])].filter(i => isWatched(i) || unwatched(i));
  const seen = countable.filter(isWatched).length, partly = notes.services ? ' Not every service could be read, so there may be more.' : '';
  if (!countable.length) return `No services or disks worth watching were found here.${partly}`;
  return `Sentinel watches ${seen === countable.length ? (seen === 1 ? 'the only' : `all ${seen}`) : `${seen} of ${countable.length}`} ${countable.length === 1 ? 'service or disk' : 'services and disks'} here.${partly}`;
}

function serverFilterBar(data) {
  const left = [...data.services, ...data.jobs, ...data.containers, ...data.ports].filter(i => !i.system && unwatched(i)).length;
  return h('div', { class: 'filter', key: 'filter', role: 'search', 'aria-label': 'Filter the lists below' },
    h('label', { for: 'server-filter' }, 'Filter the lists'),
    h('input', { id: 'server-filter', type: 'search', value: state.serverFilter, autocomplete: 'off', oninput: e => { state.serverFilter = e.target.value; render(); } }),
    h('label', { class: 'choice' }, h('input', { type: 'checkbox', checked: state.onlyUnwatched, onchange: e => { state.onlyUnwatched = e.target.checked; render(); } }), h('span', null, `Only what is not watched (${left})`)));
}

function viewServer() {
  const { data: raw, missing } = state.page;
  if (missing) return [h('h1', null, 'This server'), h('p', null, 'This page is turned off. To see what runs on this server here, set ', h('code', null, 'web.server_page'), ' to ', h('code', null, 'true'), ' in the config file.')];
  if (!raw) return [h('h1', null, 'This server'), state.page.error ? pageStatus(false) : h('p', { class: 'muted', key: 'page-loading', role: 'status' }, 'Looking at what is on this server. The first time can take a few seconds…')];
  const data = { ...raw, notes: raw.notes ?? {} };
  for (const k of ['services', 'jobs', 'programs', 'containers', 'ports']) data[k] ??= [];
  data.usage ??= {};
  return [
    h('h1', null, 'This server'),
    h('p', { class: 'lead' }, h('strong', null, data.host)),
    h('p', null, joined([data.os, data.kernel && `Linux ${data.kernel}`, data.uptime != null && ['up for ', time(data.collected_at - data.uptime, 'for')]])),
    h('p', { class: 'lead' }, coverage(data)),
    h('p', { class: 'muted' }, 'You can only look here; nothing on this page changes the server. Updated ', time(data.collected_at), '.'),
    pageStatus(true),
    usageSection(data),
    historySection(),
    section('What is on it', 'lists', h('p', { class: 'muted' }, '“Not watched” means Sentinel does not tell you if it breaks. To change that, run the command next to it in a terminal on this server.'), serverFilterBar(data)),
    servicesSection(data), jobsSection(data), !state.onlyUnwatched && programsSection(data), containersSection(data), portsSection(data),
  ];
}

/* ---------- Activity ---------- */

const ACTORS = { agent: 'automatic', web: 'from this dashboard', cli: 'from the command line' };
const ACTOR_PREFIX = { 'web:': 'from this dashboard', 'telegram:': 'on Telegram' };
const actor = who => {
  const via = Object.keys(ACTOR_PREFIX).find(p => who.startsWith(p));
  return via ? `by ${who.slice(via.length)} ${ACTOR_PREFIX[via]}` : ACTORS[who] ?? `by ${who}`;
};
/** Alerts can be about a server, a day or several checks, so only checks that exist are links. */
const alertSubject = ({ check, status }) => !check ? null
  : findCheck(check) ? checkLink(check)
    : status === 'server_silent' ? h('a', { href: '#/servers', class: 'name' }, check) : h('strong', null, check);
function auditList(rows, named) {
  return h('ul', { class: 'log' }, rows.map(a => h('li', { key: a.id },
    h('div', { class: 'line' }, badge(RESULTS[a.result] ?? [a.result, 'wait']), named && checkLink(a.check), h('span', { class: 'muted when' }, time(a.time))),
    h('p', null, h('code', { class: 'block' }, a.action)),
    h('p', { class: 'muted' }, [a.attempt > 0 && `Level ${a.level + 1}, try ${a.attempt}`, a.duration_ms > 0 && `took ${duration(a.duration_ms)}`, actor(a.actor)].filter(Boolean).join(', ')),
    a.output && h('details', { class: 'plain' }, h('summary', null, 'Show output'), h('pre', { tabindex: '0', 'aria-label': 'Output' }, a.output)))));
}

function viewActivity() {
  const { tab, check } = route, { rows, end } = state.page;
  const names = [...new Set([...state.overview.checks.map(c => c.name), check].filter(Boolean))];
  const tabLink = (id, label) => h('a', { href: `#/activity/${id}`, 'aria-current': tab === id ? 'page' : null }, label);
  const more = () => act('more', 'Loading more…', async () => {
    const page = state.page, older = await api('GET', activityUrl(rows.at(-1).id));
    const have = new Set(page.rows.map(r => r.id));
    page.rows = [...page.rows, ...older.filter(r => !have.has(r.id))];
    page.end = older.length < PAGE;
    return older.length;
  }, n => (n ? `Loaded ${n} more.` : 'There is nothing older.'));
  return [
    h('h1', null, 'Activity'),
    h('nav', { class: 'tabs', 'aria-label': 'Activity' }, tabLink('alerts', 'Alerts'), tabLink('fixes', 'Fixes')),
    h('p', { class: 'muted' }, tab === 'alerts' ? 'Every message the agent sent, or tried to send, newest first.' : 'Every command the agent ran and every action someone took, newest first.'),
    tab === 'fixes' && h('div', { class: 'filter' }, h('label', { for: 'by-check' }, 'Check'),
      h('select', { id: 'by-check', key: `by-${check}`, onchange: e => { location.hash = `#/activity/fixes${e.target.value ? `?check=${enc(e.target.value)}` : ''}`; } },
        h('option', { value: '' }, 'All checks'), names.map(n => h('option', { value: n, selected: n === check }, n)))),
    pageStatus(rows),
    rows && !rows.length && h('p', { key: 'empty' }, tab === 'alerts' ? 'No alerts yet. One shows here when a check fails.' : 'No fixes yet. They show here when a check fails and the agent acts.'),
    rows?.length > 0 && (tab === 'fixes' ? auditList(rows, true) : h('ul', { class: 'log' }, rows.map(({ id, time: t, event: e }) => h('li', { key: id },
      h('div', { class: 'line' }, badge(ALERTS[e.status] ?? [e.status, 'wait']), alertSubject(e), h('span', { class: 'muted when' }, time(t))),
      h('p', { class: 'message' }, e.message),
      e.detail && !e.message.includes(e.detail) && h('p', { class: 'muted message' }, e.detail))))),
    rows?.length > 0 && (end ? h('p', { class: 'muted', key: 'end' }, 'That is everything.') : button(busy('more') ? 'Loading…' : 'Load more', more, { key: 'more', id: 'more' })),
    result('more'),
  ];
}

/* ---------- Maintenance ---------- */

const DAYS = { mon: 'Monday', tue: 'Tuesday', wed: 'Wednesday', thu: 'Thursday', fri: 'Friday', sat: 'Saturday', sun: 'Sunday' };
const checkNames = list => (list?.length ? list.join(', ') : 'All checks');

/** Pauses one fixed check, or lets you choose when `only` is not given. */
function pauseForm(key, only) {
  const f = state.form;
  const radio = (name, value, label) => h('label', { class: 'choice' }, h('input', { type: 'radio', name: `${name}-${key}`, value, checked: f[name] === value, onchange: () => { f[name] = value; render(); } }), h('span', null, label));
  const error = state.page[`error-${key}`];
  const submit = e => {
    e.preventDefault();
    const form = e.target, fail = (text, el) => { state.page[`error-${key}`] = text; render(); announce(text); el?.focus(); };
    let minutes = +f.duration;
    if (f.duration === 'custom') {
      const field = form.querySelector('[name=amount]');
      minutes = Math.round(+field.value * +form.querySelector('[name=unit]').value);
      if (!(minutes >= 1)) return fail('Enter how long to pause, at least 1 minute.', field);
      if (minutes > 43200) return fail('Choose 30 days or less.', field);
    }
    let checks = only ? [only] : [];
    if (!only && f.scope === 'some') {
      checks = [...form.querySelectorAll('[name=check]:checked')].map(el => el.value);
      // An empty list would mean every check, which is not what was asked.
      if (!checks.length) return fail('Choose at least one check, or pause all of them.', form.querySelector('[name=check]'));
    }
    delete state.page[`error-${key}`];
    const reason = form.querySelector('[name=reason]').value.trim() || 'Paused from the dashboard';
    act(key, 'Pausing…', () => api('POST', '/maintenance', { reason, checks, minutes }), m => `Paused ${checks.length ? checkNames(checks) : 'all checks'} until ${absolute(m.ends_at)}.`)
      .then(ok => { if (ok) { form.reset(); Object.assign(f, { duration: '60', scope: 'all' }); render(); loadPage(); pollSoon(); } });
  };
  return h('form', { class: 'pause-form', key: `form-${key}`, onsubmit: submit, novalidate: true },
    h('p', { class: 'muted' }, 'While paused, checks still run, but no fix runs and no alert is sent.'),
    !only && h('fieldset', null, h('legend', null, 'What to pause'), h('div', { class: 'choices' }, radio('scope', 'all', 'All checks'), radio('scope', 'some', 'Only some')),
      f.scope === 'some' && h('div', { class: 'pick', key: 'pick' }, state.overview.checks.map(c => h('label', { class: 'choice', key: c.name }, h('input', { type: 'checkbox', name: 'check', value: c.name }), h('span', null, c.name))))),
    h('fieldset', null, h('legend', null, 'For how long'), h('div', { class: 'choices' }, radio('duration', '30', '30 minutes'), radio('duration', '60', '1 hour'), radio('duration', '240', '4 hours'), radio('duration', 'custom', 'Other')),
      f.duration === 'custom' && h('div', { class: 'row', key: 'custom' }, h('input', { name: 'amount', type: 'number', min: '1', step: 'any', inputmode: 'decimal', 'aria-label': 'How long' }),
        h('select', { name: 'unit', 'aria-label': 'Unit' }, h('option', { value: '60' }, 'hours'), h('option', { value: '1' }, 'minutes')))),
    h('label', { for: `reason-${key}` }, 'Reason (optional)'),
    h('input', { id: `reason-${key}`, name: 'reason', maxlength: '200', autocomplete: 'off' }),
    error && h('p', { class: 'result err', key: 'form-error' }, error),
    h('div', { class: 'row' }, h('button', { class: 'primary', 'aria-disabled': busy(key) ? 'true' : null }, busy(key) ? 'Pausing…' : only ? 'Pause this check' : f.scope === 'all' ? 'Pause all checks' : 'Pause chosen checks')),
    result(key));
}

function viewMaintenance() {
  const { data } = state.page;
  const temporary = (data?.temporary ?? []).filter(m => m.ends_at > now());
  return [
    h('h1', null, 'Maintenance'),
    h('p', { class: 'muted' }, 'Pause fixes and alerts while you work on the server.'),
    pageStatus(data),
    data && [
      section('Paused now or soon', 'temporary',
        temporary.length ? h('ul', { class: 'log' }, temporary.map(m => {
          const key = `end-${m.id}`, started = m.starts_at <= now();
          return h('li', { key: m.id, class: 'window' },
            h('div', null, h('p', null, h('strong', null, m.reason)), h('p', null, checkNames(m.checks)),
              h('p', { class: 'muted' }, started ? ['Ends ', time(m.ends_at, 'in')] : ['Starts ', time(m.starts_at, 'in'), ', ends ', time(m.ends_at, 'in')], `, added ${actor(m.created_by)}`)),
            isAdmin() && button(busy(key) ? 'Ending…' : started ? 'End now' : 'Cancel', () => act(key, 'Ending…', () => api('DELETE', `/maintenance/${m.id}`), 'Ended.').then(ok => {
              if (!ok) return;
              state.acts.ended = { status: 'ok', text: `Ended “${m.reason}”. Fixes and alerts are on again unless another window covers them.` };
              if (state.page.data) state.page.data.temporary = state.page.data.temporary.filter(x => x.id !== m.id);
              render();
              $('#main').focus({ preventScroll: true });
              loadPage();
              pollSoon();
            }), { key, id: `btn-${key}` }),
            result(key));
        })) : h('p', null, 'Nothing is paused by hand.'),
        result('ended')),
      section('Pause checks', 'pause', isAdmin() ? pauseForm('pause') : viewOnly('Only an admin can pause checks or end a pause.')),
      section('Scheduled windows', 'scheduled',
        data.scheduled.length ? h('ul', { class: 'log' }, data.scheduled.map(w => h('li', { key: w.name }, h('p', null, h('strong', null, w.name)),
          h('p', null, `${w.days?.length ? w.days.map(d => DAYS[d.toLowerCase()] ?? d).join(', ') : 'Every day'}, ${w.start} to ${w.end}${w.end <= w.start ? ' the next day' : ''}`),
          h('p', { class: 'muted' }, checkNames(w.checks))))) : h('p', null, 'None.'),
        h('p', { class: 'muted' }, 'Times are in the server’s own time zone. To change these, edit ', h('code', null, 'maintenance'), ' in the config file.')),
    ],
  ];
}

/* ---------- Servers ---------- */

/** Everything in a report comes from another machine, so nothing in it is a link or an action here. */
function serverItem(v) {
  const key = `server-${v.name}`;
  const problems = v.checks.filter(c => ATTENTION.includes(c.phase)).sort((a, b) => ATTENTION.indexOf(a.phase) - ATTENTION.indexOf(b.phase));
  const counts = Object.entries(PHASES).map(([k, [label, tone]]) => [v.checks.filter(c => c.phase === k).length, label, tone]).filter(([n]) => n);
  const remove = () => confirmed(key, 'Removing…', () => api('DELETE', `/servers/${enc(v.name)}`), 'Removed.').then(ok => {
    if (!ok) return;
    delete state.acts[key];
    state.acts.servers = { status: 'ok', text: `Removed “${v.name}”. To stop it from trying to report, take "hub" out of its config file.` };
    if (state.page.added?.name === v.name) delete state.page.added;
    if (state.page.data) state.page.data = state.page.data.filter(x => x.name !== v.name);
    render();
    $('#main').focus({ preventScroll: true });
    loadPage();
  });
  return h('li', { key, class: 'server' },
    h('div', { class: 'line' }, h('h3', null, v.name), badge(v.online ? ['Online', 'ok'] : v.last_seen ? ['Silent', 'bad'] : ['No report yet', 'wait']),
      h('span', { class: 'muted' }, [v.host && v.host !== v.name && v.host, v.version && `version ${v.version}`].filter(Boolean).join(', ')),
      v.last_seen > 0 && h('span', { class: 'muted when' }, 'Last report ', time(v.last_seen))),
    !v.last_seen && h('p', { class: 'muted' }, 'It shows up here after its config file has the hub address and token.'),
    v.last_seen > 0 && !v.online && h('p', null, 'It stopped reporting. The server, its network or its agent may be down. What you see below is its last report.'),
    counts.length > 0 && h('ul', { class: 'counts', 'aria-label': `Checks on ${v.name} by state` }, counts.map(([n, label, tone]) => h('li', { key: label }, badge([`${n} ${label.toLowerCase()}`, tone])))),
    problems.length > 0 && h('ul', { class: 'attention', 'aria-label': `Problems on ${v.name}` }, problems.map((c, i) => h('li', { key: `${i}-${c.name}` },
      h('div', { class: 'line' }, h('strong', null, c.name), phaseBadge(c), h('span', { class: 'muted when' }, 'For ', time(c.since, 'for'))),
      h('p', null, c.detail)))),
    v.pending_approvals.length > 0 && h('div', { class: 'asks', key: 'asks' },
      h('p', null, h('strong', null, `${v.pending_approvals.length === 1 ? 'One fix waits' : `${v.pending_approvals.length} fixes wait`} for approval. `), 'Decide on that server: in its own dashboard, or in its terminal, where ', h('code', null, 'sudo autoops-sentinel approvals'), ' lists them.'),
      h('ul', { class: 'log' }, v.pending_approvals.map((a, i) => h('li', { key: `${i}-${a.id}` },
        h('p', null, h('strong', null, a.check), a.detail && `: ${a.detail}`),
        commands(a.actions),
        h('p', { class: 'muted' }, 'Asked ', time(a.requested_at), a.expires_at > now() ? [', expires ', time(a.expires_at, 'in')] : ', expired', '.'))))),
    v.checks.length > 0 && h('details', { key: 'all', class: 'plain' }, h('summary', null, v.checks.length === 1 ? 'Show its check' : `Show all ${v.checks.length} checks`),
      h('ul', { class: 'checks' }, v.checks.map((c, i) => h('li', { key: `${i}-${c.name}` },
        h('div', { class: 'who' }, h('strong', null, c.name), h('span', { class: 'muted' }, kindName(c.kind))),
        h('div', null, phaseBadge(c)),
        h('div', { class: 'detail' }, c.detail || 'No result yet'),
        h('div', { class: 'up muted', title: 'When this check last ran' }, time(c.last_run)))))),
    isAdmin() && confirmable(`Remove ${v.name}…`, {
      key, yes: 'Yes, remove it', working: 'Removing…', run: remove,
      question: [h('strong', null, `Remove ${v.name} from this dashboard? `), 'Its token stops working at once. The agent on it keeps running, but nobody is told here when it goes silent.'],
    }),
    result(key));
}

/** The address the other server needs is only known when this page is not open through a tunnel. */
function hubSettings(token) {
  const local = /^(localhost|127\.|\[::1\]|.*\.localhost$)/.test(location.hostname);
  const url = local ? 'https://hub.example.com' : location.origin;
  return { local, url, text: `"hub": { "url": ${JSON.stringify(url)}, "token": ${JSON.stringify(token)} }` };
}
async function copyText(el) {
  // Selected first: without HTTPS the clipboard is closed to pages, and the person can still press the keys.
  getSelection().selectAllChildren(el);
  try {
    await navigator.clipboard.writeText(el.textContent);
  } catch {
    if (!document.execCommand('copy')) throw new ApiError(0, 'the browser did not allow it. The text is selected, so press Ctrl+C or Cmd+C.');
  }
}
function newToken({ name, token }) {
  const { local, url, text } = hubSettings(token);
  return h('div', { class: 'token', key: `added-${name}`, id: 'added', tabindex: '-1', role: 'group', 'aria-label': `Settings for ${name}` },
    h('h3', null, `Now connect ${name}`),
    h('p', null, h('strong', null, 'The token is shown only once. '), 'Copy it before you leave this page. If you lose it, remove the server and add it again.'),
    h('ol', { class: 'steps' },
      h('li', null, `On ${name}, open the config file: `, h('code', null, 'sudo nano /etc/autoops-sentinel/config.json')),
      h('li', null, 'Add this next to the other settings, with a comma between them:', h('pre', { id: 'hub-settings', tabindex: '0', 'aria-label': 'Settings to copy' }, text),
        local ? h('p', null, 'Replace ', h('code', null, url), ` with the address ${name} uses to reach this dashboard.`) : h('p', { class: 'muted' }, `Check that ${name} can reach this address.`)),
      h('li', null, 'Save the file. The agent there picks up the change by itself.')),
    h('div', { class: 'row' },
      button('Copy settings', () => act('copy', 'Copying…', () => copyText($('#hub-settings')), 'Copied.'), { key: 'copy', cls: 'primary', id: 'copy' }),
      button('Done, hide the token', () => { delete state.page.added; delete state.acts.copy; render(); $('#main').focus({ preventScroll: true }); }, { id: 'hide-token' })),
    result('copy'));
}

function addServerForm() {
  const page = state.page;
  const submit = e => {
    e.preventDefault();
    const form = e.target, field = form.elements.name, name = field.value.trim();
    if (!name) { field.focus(); return; }
    delete state.acts.servers;
    act('add-server', 'Adding…', () => api('POST', '/servers', { name }), added => { page.added = added; return `Added ${added.name}. Its token is shown on this page.`; }).then(ok => {
      if (!ok) { field.focus(); return; }
      delete state.acts['add-server'];
      delete state.acts.copy;
      form.reset();
      render();
      $('#added')?.focus();
      if (state.page === page) loadPage();
    });
  };
  return [
    h('form', { class: 'pause-form', key: 'add-server', onsubmit: submit, novalidate: true },
      h('label', { for: 'server-name' }, 'Name'),
      h('input', { id: 'server-name', name: 'name', maxlength: '100', autocomplete: 'off', autocapitalize: 'none', spellcheck: 'false', required: true, 'aria-describedby': 'server-hint' }),
      h('p', { id: 'server-hint', class: 'muted' }, 'Any name you like, for example web-1. You get a token to put on that server.'),
      h('button', { class: 'primary', 'aria-disabled': busy('add-server') ? 'true' : null }, busy('add-server') ? 'Adding…' : 'Add server')),
    result('add-server'),
  ];
}

function viewServers() {
  const { data, missing, added } = state.page;
  if (missing || !state.overview.hub) {
    return [h('h1', null, 'Other servers'), h('p', null, 'This dashboard shows only its own server. To show others here too, set ', h('code', null, 'web.hub'), ' to ', h('code', null, 'true'), ' in the config file.')];
  }
  const silent = data?.filter(v => v.last_seen && !v.online).length;
  const troubled = data?.filter(v => v.online && v.checks.some(c => ATTENTION.includes(c.phase))).length;
  const words = [silent && `${plural(silent, 'server')} went silent`, troubled && `${plural(troubled, 'server')} with problems`].filter(Boolean).join(', ');
  return [
    h('h1', null, 'Other servers'),
    data?.length > 0 && h('p', { key: 'sum' }, words ? `${words}, out of ${data.length}.` : data.every(v => v.online) ? 'All servers report, and none has a problem.' : 'No problems reported.'),
    h('p', { class: 'muted' }, 'Other servers that report to this one. You can look at them here; change them on their own dashboard.'),
    pageStatus(data),
    result('servers'),
    data && [
      added && newToken(added),
      data.length ? h('ul', { class: 'servers', key: 'list' }, data.map(serverItem)) : h('p', { key: 'none' }, 'No other servers yet.'),
      section('Add a server', 'add', isAdmin() ? addServerForm() : viewOnly('Only an admin can add or remove servers.')),
    ],
  ];
}

/* ---------- Accounts ---------- */

const ROLES = { admin: 'Admin, can do everything', viewer: 'Viewer, can only look' };

/** For your own account (`mine`), or for an admin setting someone else's. */
function passwordForm(name, mine) {
  const key = `password-${mine ? 'mine' : name}`, id = `new-${key}`;
  const submit = e => {
    e.preventDefault();
    const form = e.target, { password, again } = form.elements;
    const fail = (text, el) => { state.acts[key] = { status: 'err', text }; render(); announce(text); el.focus(); };
    if (busy(key)) return;
    if (!password.value) return fail('enter a new password.', password);
    if (password.value !== again.value) return fail('the two passwords are not the same.', again);
    act(key, 'Changing the password…', () => api('POST', `/users/${enc(name)}/password`, { password: password.value }),
      mine ? 'Changed. You were signed out everywhere else.' : `Changed. ${name} has to sign in again with the new password.`).then(ok => { if (ok) form.reset(); });
  };
  return h('form', { class: 'pause-form', key: `form-${key}`, onsubmit: submit, novalidate: true },
    // Tells password managers whose password this is.
    h('input', { type: 'text', autocomplete: 'username', value: name, readonly: true, hidden: true }),
    h('label', { for: id }, 'New password'),
    h('input', { id, name: 'password', type: 'password', autocomplete: 'new-password', required: true }),
    h('label', { for: `${id}-again` }, 'New password again'),
    h('input', { id: `${id}-again`, name: 'again', type: 'password', autocomplete: 'new-password', required: true }),
    h('button', { class: 'primary', 'aria-disabled': busy(key) ? 'true' : null }, busy(key) ? 'Changing…' : 'Change password'),
    result(key));
}

function userItem(u) {
  const key = `user-${u.name}`, mine = u.name === state.me.name;
  const remove = () => confirmed(key, 'Removing…', () => api('DELETE', `/users/${enc(u.name)}`), 'Removed.').then(ok => {
    if (!ok) return;
    delete state.acts[key];
    if (mine) { signedOut('Your account was removed, so you are signed out.'); return; }
    state.acts.users = { status: 'ok', text: `Removed ${u.name}.` };
    if (state.page.users) state.page.users = state.page.users.filter(x => x.name !== u.name);
    render();
    $('#h-accounts')?.focus();
  });
  return h('li', { key },
    h('div', { class: 'line' }, h('strong', null, u.name), mine && h('span', { class: 'muted' }, 'You'), h('span', null, ROLES[u.role] ?? u.role), h('span', { class: 'muted when' }, 'Added ', time(u.created_at))),
    !mine && h('details', { class: 'plain', key: 'password' }, h('summary', null, 'Change password'), passwordForm(u.name)),
    confirmable(mine ? 'Remove your account…' : `Remove ${u.name}…`, {
      key, yes: 'Yes, remove it', working: 'Removing…', run: remove,
      question: [h('strong', null, mine ? 'Remove your own account? ' : `Remove the account ${u.name}? `), mine ? 'You are signed out at once, and need the access token or another account to come back.' : 'They are signed out at once and cannot sign in again.'],
    }),
    result(key));
}

function viewAccounts() {
  const { users } = state.page, page = state.page;
  const submit = e => {
    e.preventDefault();
    const form = e.target, { name, password, role } = form.elements;
    const empty = [name, password].find(f => !f.value.trim());
    if (empty) { empty.focus(); return; }
    delete state.acts.users;
    act('add-user', 'Adding…', () => api('POST', '/users', { name: name.value.trim(), password: password.value, role: role.value }), u => `Added ${u.name}. Give them the password in a safe way; they can change it under Settings.`).then(ok => {
      if (!ok) { name.focus(); return; }
      form.reset();
      if (state.page === page) loadPage();
    });
  };
  return [
    h('p', { class: 'muted' }, 'Accounts let several people sign in without sharing the access token. The log shows who did what.'),
    !users ? h('p', { class: 'muted', key: 'wait' }, state.page.error ? 'The accounts could not be loaded.' : 'Loading…')
      : users.length ? h('ul', { class: 'log', key: 'list' }, users.map(userItem)) : h('p', { key: 'none' }, 'No accounts yet. Only the access token can sign in.'),
    result('users'),
    h('details', { class: 'plain', key: 'add' }, h('summary', null, 'Add an account'),
      h('form', { class: 'pause-form', onsubmit: submit, novalidate: true },
        h('label', { for: 'user-name' }, 'Name'),
        h('input', { id: 'user-name', name: 'name', autocomplete: 'off', autocapitalize: 'none', spellcheck: 'false', required: true }),
        h('label', { for: 'user-password' }, 'Password'),
        h('input', { id: 'user-password', name: 'password', type: 'password', autocomplete: 'new-password', required: true }),
        h('fieldset', null, h('legend', null, 'Role'), h('div', { class: 'choices' }, ['viewer', 'admin'].map(role =>
          h('label', { class: 'choice' }, h('input', { type: 'radio', name: 'role', value: role, checked: role === 'viewer' }), h('span', null, ROLES[role]))))),
        h('button', { class: 'primary', 'aria-disabled': busy('add-user') ? 'true' : null }, busy('add-user') ? 'Adding…' : 'Add account'),
        result('add-user'))),
  ];
}

/* ---------- Settings ---------- */

function alertRows(config) {
  const quiet = config.quiet_hours, group = goSeconds(config.group_alerts);
  const allowed = { info: 'Every alert is still sent at once.', warning: 'Alerts of medium or high importance are still sent at once.', critical: 'Alerts of high importance are still sent at once.' };
  return [
    ['Same alert at most every', goWords(config.alert_cooldown)],
    ['Quiet hours', quiet ? `${quiet.start} to ${quiet.end}${quiet.end <= quiet.start ? ' the next day' : ''}, server time. ${allowed[quiet.allow] ?? ''} The rest wait until the end.` : 'Off. Alerts are sent at any time.'],
    ['Grouping', group ? `Alerts within ${goWords(config.group_alerts)} of each other go out as one message` : 'Off. Each alert is its own message.'],
    ['Daily summary', config.summary ? `Every day at ${config.summary.time}, server time` : 'Off'],
  ];
}

function connectionRows(config) {
  const { watchdog, hub, web = {} } = config, page = web.status_page;
  const open = (href, label) => h('a', { href, target: '_blank', rel: 'noopener' }, label);
  return [
    ['Watchdog', watchdog ? `On. Calls an outside service every ${goWords(watchdog.interval)}, so it can warn you if this whole server goes down.` : 'Off. Nobody is told if this whole server goes down.'],
    ['Reports to', hub ? `${hub.url}, every ${goWords(hub.interval)}` : 'No other dashboard'],
    ['Page about this server', web.server_page === false ? ['Off. To turn it on, set ', h('code', null, 'web.server_page'), ' to ', h('code', null, 'true'), '.'] : ['On. ', h('a', { href: '#/server' }, 'See this server')]],
    ['Shows other servers', web.hub ? ['Yes. ', h('a', { href: '#/servers' }, 'See the servers')] : 'No'],
    ['Public status page', page?.enabled ? ['On, anyone who can reach this address can read it. ', page.checks?.length ? `Shows ${page.checks.join(', ')}. ` : 'No checks are chosen for it. ', open('/status', 'Open it')] : 'Off'],
    ['Prometheus metrics', web.metrics ? ['On, for signed-in clients. ', open('/metrics', 'Open them')] : 'Off'],
  ];
}

function viewSettings() {
  const { settings, overview: o } = state;
  if (!settings) return [h('h1', null, 'Settings'), pageStatus(false)];
  const { config, channels } = settings;
  const test = state.page.test;
  return [
    h('h1', null, 'Settings'),
    pageStatus(true),
    section('Alert channels', 'channels',
      channels.length ? [
        h('p', null, `Alerts go to: ${channels.join(', ')}.`),
        viewOnly('Only an admin can send a test alert.'),
        isAdmin() && button(busy('test') ? 'Sending…' : 'Send test alert', () => {
          const page = state.page;
          page.test = null;
          act('test', `Sending a test to ${plural(channels.length, 'channel')}…`, () => api('POST', '/alerts/test', undefined, 90000), list => {
            page.test = list;
            const bad = list.filter(r => r.error);
            return bad.length ? `${bad.length} of ${plural(list.length, 'channel')} failed: ${bad.map(r => r.channel).join(', ')}.` : 'Sent. Check that the message arrived.';
          });
        }, { key: 'test', id: 'test' }),
        test?.some(r => r.error) ? null : result('test'),
        test && h('ul', { class: 'log', key: 'test-results' }, test.map(r => h('li', { key: r.channel }, h('div', { class: 'line' }, badge(r.error ? ['Failed', 'bad'] : ['Sent', 'ok']), h('strong', null, r.channel)), r.error && h('p', null, r.error)))),
      ] : h('p', null, 'No channels are set up, so nobody is told when something breaks. Add one under ', h('code', null, 'channels'), ' in the config file.')),
    section('Agent', 'agent', facts([
      ['Server', o.host], ['Version', o.version], ['Mode', o.dry_run ? 'Dry run: fixes are not really run' : 'Live: fixes are run'],
      ['Checks run every', goWords(config.interval)], ['Commands stop after', goWords(config.command_timeout)],
      ['Approval requests last', goWords(config.approval_ttl)], ['History is kept for', plural(config.history_days, 'day')],
      ['AI diagnosis', config.ai?.enabled ? `On, using ${config.ai.model}${config.ai.auto ? ', also asked when every fix has failed' : ''}` : 'Off'],
      ['Dashboard address', config.web?.listen],
    ].filter(([, v]) => v))),
    section('When alerts are sent', 'timing', facts(alertRows(config))),
    section('Connections', 'connections', facts(connectionRows(config))),
    isAdmin() && section('Accounts', 'accounts', viewAccounts()),
    state.me.name && section('Your password', 'password', passwordForm(state.me.name, true)),
    section('Config file', 'raw',
      h('p', null, 'The dashboard cannot change these, because the agent runs as root. Edit the config file on the server, and the agent picks up the change by itself. Passwords and tokens are left out here.'),
      h('details', { class: 'plain' }, h('summary', null, 'Show the full config'), h('pre', { tabindex: '0', 'aria-label': 'Config' }, JSON.stringify(config, null, 2)))),
    section('Session', 'session',
      h('p', null, state.me.name ? `You are signed in as ${state.me.name}, ${isAdmin() ? 'an admin' : 'a viewer'}.` : 'You are signed in with the access token, which can do everything.'),
      button(busy('logout') ? 'Signing out…' : 'Sign out', async () => {
        if (await act('logout', 'Signing out…', () => api('POST', '/logout'), 'Signed out.')) signedOut('You are signed out.');
      }, { key: 'logout', id: 'logout' }),
      result('logout')),
  ];
}

const VIEWS = {
  overview: viewOverview, server: viewServer, servers: viewServers, check: viewCheck, activity: viewActivity, maintenance: viewMaintenance, settings: viewSettings,
  missing: () => [h('h1', null, 'Page not found'), h('p', null, h('a', { href: '#/' }, 'Go to the overview'))],
};

/* ---------- Start ---------- */

$('#skip').onclick = e => { e.preventDefault(); $('#main').focus(); };
setInterval(() => { if (!document.hidden) tickTimes(); }, 1000);
navigate(true);
poll();
