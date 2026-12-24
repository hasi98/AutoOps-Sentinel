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
  return h('time', { datetime: new Date(t * 1000).toISOString(), title: absolute(t), 'data-t': t, 'data-f': format }, FORMATS[format](t));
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
};
/** What each kind measures, its unit, and which config key limits it. */
const METRICS = {
  disk: ['Disk space used', '%', 'max_used_percent', 'Limit'],
  memory: ['Memory available', 'MB', 'min_available_mb', 'Minimum'],
  load: ['System load', '', 'max_load_1', 'Limit'],
  http: ['Response time', 'ms'],
  tcp: ['Connection time', 'ms'],
  tls: ['Days until the certificate expires', 'days', 'min_days_left', 'Minimum'],
  process: ['Processes running', '', 'min_count', 'Minimum'],
  smart: ['Disk temperature', '°C'],
};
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
      return [`Failed ${plural(c.consecutive_failures, 'time')} in a row. `,
        limit ? `Nothing is done until it fails ${plural(limit, 'time')} in a row.` : 'It must keep failing before anything is done.'];
    }
    case 'awaiting_approval':
      return [`The next fix${place} waits for your approval.`];
    case 'gave_up':
      // The first try count is only the whole story when there was no second level.
      return [c.level > 0 ? 'Gave up. No fixes are left to try.' : c.attempts ? `Gave up after ${c.attempts === 1 ? '1 try' : `${c.attempts} tries`}.` : 'Gave up, because the fix was not approved.', ' Fix it by hand, then reset.'];
    default: {
      const since = ['Failing for ', time(c.since, 'for'), '. '];
      if (c.maintenance) return [...since, 'Fixes are paused.'];
      if (!c.has_fix) return [...since, 'No automatic fix is set up, so fix this one by hand.'];
      if (dry) return [...since, 'Dry run is on, so the fix is not really run.'];
      const tried = c.attempts ? `Tried a fix ${plural(c.attempts, 'time')}${place}. ` : c.level ? `Moved on to a stronger fix${place}. ` : '';
      return [...since, tried, 'Next try ', c.next_attempt_at > now() ? time(c.next_attempt_at, 'in') : 'any moment', '.'];
    }
  }
}

/* ---------- State ---------- */

const state = {
  signedIn: null, // null until the first answer
  loginNote: '',
  overview: null,
  settings: null,
  fetchedAt: 0, // browser time of the last good overview
  error: '',
  retryAt: 0,
  hours: 24,
  filter: '',
  acts: {}, // action key -> { status: 'pending'|'ok'|'err', text, since }
  confirm: 0, // approval id awaiting its second click
  confirmAt: 0,
  decided: {}, // approval id -> approval decided here, kept on screen until you leave
  form: { duration: '60', scope: 'all' },
  page: {}, // data of the current page
};
let route = { name: 'overview' };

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
  if (!res.ok) throw new ApiError(res.status, data?.error || `The server answered with error ${res.status}.`);
  if (method === 'GET' && data === null) throw new ApiError(res.status, 'The server sent an answer this page does not understand.');
  return data;
}

function signedOut(note) {
  clearTimeout(pollTimer);
  Object.assign(state, { signedIn: false, loginNote: note, overview: null, settings: null, error: '', acts: {}, confirm: 0, decided: {}, page: {}, filter: '' });
  render();
  $('#token')?.focus();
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
    if (name === 'maintenance' || name === 'settings') return { name };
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
    } else if (route.name === 'settings') {
      const data = await api('GET', '/settings');
      if (!current()) return;
      state.settings = data;
    }
    page.error = '';
    page.missing = false;
  } catch (e) {
    if (!current()) return;
    page.error = e.message;
    page.missing = e.status === 404;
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
  } else if (route.name === 'activity' || route.name === 'maintenance') {
    if (age > 14000) loadPage();
  } else if (route.name === 'settings' && state.page.error) loadPage();
}

/* ---------- Shell ---------- */

const NAV = [['#/', 'Overview', ['overview', 'check']], ['#/activity/alerts', 'Activity', ['activity']], ['#/maintenance', 'Maintenance', ['maintenance']], ['#/settings', 'Settings', ['settings']]];

function viewHeader() {
  const o = state.overview;
  const waiting = o?.pending_approvals.length;
  return [
    h('div', { class: 'brand' }, h('strong', null, o?.host || 'AutoOps Sentinel'),
      h('span', { class: 'muted' }, state.error ? 'Not connected' : o ? (o.last_run ? ['Last check ', time(o.last_run)] : 'No checks have run yet') : 'Connecting…')),
    h('nav', { 'aria-label': 'Main' }, NAV.map(([href, label, names]) =>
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
  drawChart();
  const o = state.overview;
  const title = signIn ? 'Sign in' : route.name === 'check' ? route.check : { overview: 'Overview', activity: 'Activity', maintenance: 'Maintenance', settings: 'Settings' }[route.name] ?? 'Not found';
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
const section = (title, key, ...children) => h('section', { key, 'aria-labelledby': `h-${key}` }, h('h2', { id: `h-${key}` }, title), children);

/* ---------- Sign in ---------- */

function viewSignIn() {
  const pending = busy('login');
  return h('form', {
    onsubmit: async e => {
      e.preventDefault();
      if (busy('login')) return;
      const token = $('#token').value.trim();
      if (!token) { $('#token').focus(); return; }
      state.loginNote = '';
      const ok = await signIn(token);
      if (ok) $('#main').focus({ preventScroll: true });
      else { $('#token')?.focus(); $('#token')?.select(); }
    },
  },
  h('h1', null, 'Sign in to AutoOps Sentinel'),
  state.loginNote && h('p', { class: 'result', key: 'note' }, state.loginNote),
  h('label', { for: 'token' }, 'Access token'),
  h('input', { id: 'token', type: 'password', autocomplete: 'current-password', spellcheck: 'false', autocapitalize: 'none', required: true, 'aria-describedby': 'token-hint' }),
  h('p', { id: 'token-hint', class: 'muted' }, 'To see the token, run this on the server: ', h('code', null, 'sudo autoops-sentinel token')),
  h('button', { class: 'primary', 'aria-disabled': pending ? 'true' : null }, pending ? 'Signing in…' : 'Sign in'),
  !pending && result('login'));
}

/** Kept apart from act(), which ignores results while signed out. */
async function signIn(token) {
  state.acts.login = { status: 'pending', text: 'Signing in…' };
  render();
  try {
    await api('POST', '/login', { token });
  } catch (e) {
    const text = e.status === 401 ? 'That token is not right. Copy it again and check for missing characters.'
      : e.status === 429 ? 'Too many tries. Wait a few minutes, then try again.' : e.message;
    state.acts.login = { status: 'err', text };
    render();
    announce(text);
    return false;
  }
  delete state.acts.login;
  state.signedIn = null;
  render();
  await poll();
  if (state.signedIn === false) {
    state.loginNote = 'The token was right, but the browser did not keep the session. If you set web.secure_cookie, open this page over HTTPS.';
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
  const actions = decided || expired ? null : confirming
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
    h('h3', null, onCheckPage ? 'This fix needs your approval' : checkLink(a.check)),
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
  if (approvals) return approvals === 1 ? 'One fix needs your approval' : `${approvals} fixes need your approval`;
  if (attention) return attention === 1 ? '1 check needs attention' : `${attention} checks need attention`;
  if (checks.some(c => c.phase === 'pending')) return checks.every(c => c.phase === 'pending') ? 'Waiting for the first results' : 'No problems so far';
  return checks.length === 1 ? 'Your check is healthy' : `All ${checks.length} checks are healthy`;
}

function viewOverview() {
  const { checks } = state.overview;
  if (!checks.length) {
    return [h('h1', null, 'No checks yet'),
      h('p', null, 'The agent is running, but it has nothing to watch. Checks are added in the config file on the server:'),
      h('ol', { class: 'steps' },
        h('li', null, 'Open ', h('code', null, 'sudo nano /etc/autoops-sentinel/config.json'), ' and add a check, for example for disk space.'),
        h('li', null, 'Restart the agent: ', h('code', null, 'sudo systemctl restart autoops-sentinel')),
        h('li', null, 'Come back here. New checks show up on their own.')),
      h('pre', { tabindex: '0', 'aria-label': 'Example check' }, '"disk_checks": [\n  { "name": "root-disk", "path": "/", "max_used_percent": 90 }\n]')];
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
    const text = [c.name, KINDS[c.kind] ?? c.kind, c.kind, c.detail, PHASES[c.phase]?.[0], c.maintenance != null && `paused ${c.maintenance}`].join(' ').toLowerCase();
    return words.every(w => text.includes(w));
  });
  return [
    h('h1', null, headline(checks, attention.length, open)),
    h('ul', { class: 'counts', 'aria-label': 'Checks by state' }, counts.map(([n, label, tone]) => h('li', { key: label }, badge([`${n} ${label.toLowerCase()}`, tone])))),
    approvals.length > 0 && section(open ? 'Waiting for your approval' : 'Just decided', 'approvals', approvals.map(a => approvalItem(a))),
    listed.length > 0 && section('Needs attention', 'attention', h('ul', { class: 'attention' }, listed.map(c =>
      h('li', { key: c.name }, h('div', { class: 'line' }, h('h3', null, checkLink(c.name)), phaseBadge(c), paused(c)),
        h('p', null, c.detail), h('p', { class: 'muted' }, explain(c)))))),
    section('All checks', 'all',
      h('div', { class: 'filter' }, h('label', { for: 'filter' }, 'Filter'),
        h('input', { id: 'filter', type: 'search', value: state.filter, autocomplete: 'off', oninput: e => { state.filter = e.target.value; render(); } }),
        h('span', { class: 'muted', role: 'status' }, words.length ? `${shown.length} of ${checks.length}` : plural(checks.length, 'check'))),
      shown.length ? h('ul', { class: 'checks' }, shown.map(c => h('li', { key: c.name },
        h('div', { class: 'who' }, checkLink(c.name), h('span', { class: 'muted' }, KINDS[c.kind] ?? c.kind)),
        h('div', null, phaseBadge(c), paused(c)),
        h('div', { class: 'detail' }, c.detail || 'No result yet'),
        h('div', { class: 'up muted', title: 'Share of checks that were healthy in the last 24 hours' }, uptime(c)))))
        : h('p', { class: 'muted' }, 'No check matches that text.')),
  ];
}

/* ---------- Check page ---------- */

const HOURS = [[1, '1 hour'], [24, '24 hours'], [168, '7 days']];
const CONFIG_WORDS = {
  path: 'Folder', max_used_percent: 'Unhealthy above (% used)', min_available_mb: 'Unhealthy below (MB available)', max_load_1: 'Unhealthy above (load)', service: 'Service',
  url: 'Address', expect_status: 'Accepted status codes', contains: 'Page must contain', timeout: 'Timeout', host: 'Host', port: 'Port', min_days_left: 'Unhealthy below (days left)',
  process: 'Process name', cmdline: 'Command line', min_count: 'Processes needed', container: 'Container', device: 'Device', period: 'Expected every', grace: 'Extra time allowed', command: 'Command',
  severity: 'Importance', fail_threshold: 'Failures in a row before acting', backoff: 'Wait between tries',
};
const DURATIONS = new Set(['timeout', 'period', 'grace', 'backoff', 'interval', 'command_timeout', 'alert_cooldown', 'approval_ttl']);
function configRows(config) {
  const flat = { ...config, ...config.common, ...config.spec };
  return Object.entries(CONFIG_WORDS).filter(([k]) => flat[k] != null && flat[k] !== '' && !(Array.isArray(flat[k]) && !flat[k].length))
    .map(([k, label]) => [label, k === 'severity' ? SEVERITY[flat[k]] ?? flat[k] : k === 'backoff' ? `${goWords(flat[k])}, doubling after each failed try` : DURATIONS.has(k) ? goWords(flat[k]) : [flat[k]].flat().join(', ')]);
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
  return [
    crumb,
    h('h1', null, c.name),
    h('p', { class: 'line' }, phaseBadge(c), h('span', { class: 'muted' }, KINDS[c.kind] ?? c.kind)),
    h('div', { class: 'summary' },
      c.detail && h('p', { class: 'lead' }, c.detail),
      h('p', null, explain(c, levels, data?.config)),
      c.maintenance != null && h('p', { class: 'line' }, paused(c), h('span', null, 'It is still checked, but fixes and alerts are off. ', h('a', { href: '#/maintenance' }, 'See maintenance'))),
      c.last_run > 0 && h('p', { class: 'muted' }, 'Last checked ', time(c.last_run), '. ', c.uptime_24h != null && `${uptime(c)} over 24 hours.`)),
    h('div', { class: 'row', key: 'actions' },
      button('Run now', () => request(c, 'run', 'Asking the agent to run this check…', 'Asked. The new result shows here in a moment.'), { key: `run-${c.name}`, id: 'run' }),
      c.has_fix && button('Reset fixes', () => request(c, 'reset', 'Resetting…', 'Reset. If the check still fails, fixing starts again from the first level.'), { key: `reset-${c.name}`, id: 'reset' })),
    c.has_fix && used && h('p', { class: 'muted', key: 'reset-hint' }, 'Reset fixes forgets past tries, so the agent starts again with the first fix.'),
    result(`run-${c.name}`), result(`reset-${c.name}`),
    h('details', { key: 'pause', class: 'plain' }, h('summary', null, 'Pause this check'), pauseForm(formKey, c.name)),
    pageStatus(data),
    approvalsFor(c.name).map(a => approvalItem(a, true)),
    data && [
      section('History', 'history',
        h('div', { class: 'tabs', role: 'group', 'aria-label': 'Time range' }, HOURS.map(([n, label]) =>
          h('button', { type: 'button', 'aria-pressed': String(state.hours === n), onclick: () => { if (state.hours !== n) { state.hours = n; render(); loadPage(); } } }, label))),
        data.samples.length ? [h('div', { key: 'chart', id: 'chart', own: true }), sampleTable(data.samples, c)] : h('p', { class: 'muted', key: 'none' }, 'No results in this time range yet.')),
      section('What the agent does when this fails', 'levels', viewLevels(c, levels)),
      (state.overview.ai_enabled || data.diagnoses.length > 0) && section('AI diagnosis', 'ai', viewDiagnoses(c, data.diagnoses, broken)),
      section('Recent fixes', 'fixes',
        data.audit.length ? [auditList(data.audit, false), h('p', null, h('a', { href: `#/activity/fixes?check=${enc(c.name)}` }, 'See all fixes for this check'))] : h('p', { class: 'muted' }, 'No fix has been needed.')),
      section('Settings of this check', 'config', facts(configRows(data.config)), h('p', { class: 'muted' }, 'To change these, edit the config file on the server and restart the agent.')),
    ],
  ];
}

function viewLevels(c, levels) {
  if (!levels.length) return h('p', null, 'It only sends an alert. No fix commands are set up in the config file.');
  const active = ['unhealthy', 'awaiting_approval'].includes(c.phase);
  return h('ol', { class: 'levels' }, levels.map((l, i) => {
    const current = active && c.level === i;
    return h('li', { 'aria-current': current ? 'step' : null },
      h('p', null, h('strong', null, `Level ${i + 1}`), ': ', l.attempts ? `up to ${l.attempts === 1 ? '1 try' : `${l.attempts} tries`}` : 'no limit on tries', l.approval && ', needs your approval',
        current && h('span', { class: 'here' }, c.attempts ? `Now here, ${l.attempts ? `${c.attempts} of ${l.attempts}` : c.attempts} tried` : 'Now here')),
      commands(l.steps));
  }));
}

function viewDiagnoses(c, list, broken) {
  const key = `diagnose-${c.name}`;
  const on = state.overview.ai_enabled;
  return [
    h('p', { class: 'muted' }, on ? 'Sends this check’s details and recent logs to the Claude API and shows what it suggests. This can take a minute.' : 'AI diagnosis is off now. These are older answers.'),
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
    return { title: 'Time since the last ping', unit, limit: (goSeconds(config.period) + goSeconds(config.grace)) / size, limitWord: 'Limit' };
  }
  const [title, unit = '', limitKey, limitWord] = METRICS[c.kind] ?? ['Value', ''];
  const flat = { ...config, ...config?.spec };
  return { title, unit, limit: limitKey && flat[limitKey] != null ? +flat[limitKey] : null, limitWord };
};
/** The server reports seconds; hours read better for daily jobs. */
const heartbeatScale = config => (goSeconds(config?.period) >= 10800 ? ['h', 3600] : ['min', 60]);
const withUnit = (v, unit) => `${num(v)}${unit === '%' ? '%' : unit ? ` ${unit}` : ''}`;
const median = list => [...list].sort((a, b) => a - b)[list.length >> 1];

/** Round axis values covering low (0 or less) to high. */
function niceTicks(low, high) {
  const raw = (high - low) / 4, power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map(m => m * power).find(x => x >= raw * 0.999);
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

const chart = { hover: null };
function drawChart() {
  const host = $('#chart'), data = state.page.data;
  if (!host || !data) return;
  host.classList.toggle('loading', state.page.hours !== state.hours);
  const width = host.clientWidth, last = data.samples.at(-1);
  const drawn = [width, data.samples.length, last.time, state.page.hours].join();
  if (!width || host._drawn === drawn) return;
  host._drawn = drawn;

  const { samples } = data, hours = state.page.hours, c = data.check, m = metricOf(c, data.config);
  const to = Math.max(now(), last.time), from = to - hours * 3600;
  const points = samples.filter(p => p.metric != null);
  const hasLine = points.length > 0;
  const gaps = samples.slice(1).map((p, i) => p.time - samples[i].time);
  const beat = gaps.length ? median(gaps) : 60, gap = Math.max(beat * 3, 120);
  let low = 0, high = m.limit ?? 0;
  for (const p of points) { low = Math.min(low, p.metric); high = Math.max(high, p.metric); }
  const ticks = m.unit === '%' ? [0, 25, 50, 75, 100] : niceTicks(low, high === low ? low + 1 : high + (high - low) * 0.04);
  const left = hasLine ? 12 + 7.5 * Math.max(...ticks.map(t => num(t).length)) : 0;
  const right = width - 6, top = 12, bottom = hasLine ? 190 : top, strip = hasLine ? bottom + 16 : 8, height = strip + 42;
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
  samples.forEach((p, i) => {
    const next = samples[i + 1]?.time, end = next && next - p.time <= gap ? next : p.time + beat;
    if (run && run.healthy === p.healthy && run.end >= p.time) run.end = end;
    else { flush(); run = { healthy: p.healthy, start: p.time, end }; }
  });
  flush();
  if (hasLine) {
    if (m.limit != null) svg.append(s('line', { class: 'limit', x1: left, x2: right, y1: y(m.limit), y2: y(m.limit) }));
    let d = '', before = null;
    const drawnPoints = thin(points, Math.round(right - left), from, to), lineGap = Math.max(gap, 3 * (to - from) / (right - left));
    for (const p of drawnPoints) {
      d += `${before && p.time - before.time <= lineGap ? 'L' : 'M'}${x(p.time).toFixed(1)} ${y(p.metric).toFixed(1)}`;
      before = p;
    }
    const end = points.at(-1);
    svg.append(s('path', { class: 'series', d }), s('circle', { class: 'dot', cx: x(end.time), cy: y(end.metric), r: 4 }));
    if (m.limit != null) svg.append(s('text', { class: 'limit-label', x: left + 6, y: y(m.limit) + (y(m.limit) < top + 16 ? 15 : -6) }, `${m.limitWord} ${withUnit(m.limit, m.unit)}`));
  }
  const cross = s('line', { class: 'cross', y1: top, y2: strip + 18, visibility: 'hidden' });
  const spot = s('circle', { class: 'dot', r: 4, visibility: 'hidden' });
  svg.append(cross, spot);

  const tip = h('div', { class: 'tip', hidden: true });
  const show = (index, speak) => {
    const p = samples[index];
    chart.hover = index;
    const px = x(p.time);
    cross.setAttribute('x1', px);
    cross.setAttribute('x2', px);
    cross.setAttribute('visibility', 'visible');
    if (p.metric != null) { spot.setAttribute('cx', px); spot.setAttribute('cy', y(p.metric)); }
    spot.setAttribute('visibility', p.metric != null ? 'visible' : 'hidden');
    tip.replaceChildren(...[p.metric != null && h('strong', null, withUnit(p.metric, m.unit)), badge(p.healthy ? ['Healthy', 'ok'] : ['Unhealthy', 'bad']), !p.healthy && h('span', { class: 'why' }, p.detail), h('span', { class: 'muted' }, absolute(p.time))].filter(Boolean));
    tip.hidden = false;
    const w = tip.offsetWidth;
    tip.style.left = `${px + 12 + w > width ? Math.max(0, px - 12 - w) : px + 12}px`;
    if (speak) announce(`${absolute(p.time)}: ${p.metric != null ? `${withUnit(p.metric, m.unit)}, ` : ''}${p.healthy ? 'healthy' : `unhealthy, ${p.detail}`}`);
  };
  const hide = () => {
    chart.hover = null;
    tip.hidden = true;
    cross.setAttribute('visibility', 'hidden');
    spot.setAttribute('visibility', 'hidden');
  };
  const nearest = t => {
    let lo = 0, hi = samples.length - 1;
    while (lo < hi) { const mid = (lo + hi) >> 1; if (samples[mid].time < t) lo = mid + 1; else hi = mid; }
    return lo && t - samples[lo - 1].time < samples[lo].time - t ? lo - 1 : lo;
  };
  const label = `${hasLine ? `${m.title}, now ${withUnit(points.at(-1).metric, m.unit)}. ` : ''}${samples.some(p => !p.healthy) ? 'Some results were unhealthy.' : 'Every result was healthy.'} Use the left and right arrow keys to read values.`;
  const onSamePlot = document.activeElement === $('.plot', host);
  const plot = h('div', { class: 'plot', tabindex: '0', role: 'group', 'aria-label': label }, svg, tip);
  plot.onpointermove = e => { const box = svg.getBoundingClientRect(); show(nearest(from + (e.clientX - box.left - left) / (right - left) * (to - from))); };
  plot.onpointerdown = plot.onpointermove;
  plot.onpointerleave = e => { if (e.pointerType === 'mouse') hide(); };
  plot.onblur = hide;
  plot.onkeydown = e => {
    // A step is about 1/60 of the range, so 7 days stays walkable.
    const step = Math.max(1, Math.round(samples.length / 60)), at = chart.hover ?? samples.length - 1;
    const to = { ArrowLeft: at - step, ArrowRight: at + step, Home: 0, End: samples.length - 1 }[e.key];
    if (to != null) { e.preventDefault(); show(Math.max(0, Math.min(samples.length - 1, to)), true); }
    else if (e.key === 'Escape') hide();
  };
  const hovered = chart.hover;
  host.replaceChildren(
    hasLine ? h('p', { class: 'chart-title' }, m.title, m.unit && m.unit !== 'days' ? ` (${m.unit})` : '') : h('p', { class: 'chart-title' }, 'Healthy or not'),
    plot,
    h('ul', { class: 'legend' }, h('li', null, h('span', { class: 'key up' }), 'Healthy'), h('li', null, h('span', { class: 'key down' }), 'Unhealthy'), h('li', { class: 'muted' }, 'Blank: not checked')));
  if (onSamePlot) plot.focus({ preventScroll: true });
  if (hovered != null && hovered < samples.length && (onSamePlot || host.matches(':hover'))) show(hovered);
  else chart.hover = null;
}
new ResizeObserver(() => drawChart()).observe($('#main'));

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

/* ---------- Activity ---------- */

const actor = who => ({ agent: 'automatic', web: 'from this dashboard', cli: 'from the command line' }[who] ?? `by ${who}`);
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
      h('div', { class: 'line' }, badge(ALERTS[e.status] ?? [e.status, 'wait']), checkLink(e.check), h('span', { class: 'muted when' }, time(t))),
      h('p', null, e.message),
      e.detail && !e.message.includes(e.detail) && h('p', { class: 'muted' }, e.detail))))),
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
            button(busy(key) ? 'Ending…' : started ? 'End now' : 'Cancel', () => act(key, 'Ending…', () => api('DELETE', `/maintenance/${m.id}`), 'Ended.').then(ok => {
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
      section('Pause checks', 'pause', pauseForm('pause')),
      section('Scheduled windows', 'scheduled',
        data.scheduled.length ? h('ul', { class: 'log' }, data.scheduled.map(w => h('li', { key: w.name }, h('p', null, h('strong', null, w.name)),
          h('p', null, `${w.days?.length ? w.days.map(d => DAYS[d.toLowerCase()] ?? d).join(', ') : 'Every day'}, ${w.start} to ${w.end}${w.end <= w.start ? ' the next day' : ''}`),
          h('p', { class: 'muted' }, checkNames(w.checks))))) : h('p', null, 'None.'),
        h('p', { class: 'muted' }, 'Times are in the server’s own time zone. To change these, edit ', h('code', null, 'maintenance'), ' in the config file.')),
    ],
  ];
}

/* ---------- Settings ---------- */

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
        button(busy('test') ? 'Sending…' : 'Send test alert', () => {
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
      ['Checks run every', goWords(config.interval)], ['Commands stop after', goWords(config.command_timeout)], ['Same alert at most every', goWords(config.alert_cooldown)],
      ['Approval requests last', goWords(config.approval_ttl)], ['History is kept for', plural(config.history_days, 'day')],
      ['AI diagnosis', config.ai?.enabled ? `On, using ${config.ai.model}${config.ai.auto ? ', also asked when every fix has failed' : ''}` : 'Off'],
      ['Dashboard address', config.web?.listen],
    ].filter(([, v]) => v))),
    section('Config file', 'raw',
      h('p', null, 'The dashboard cannot change these, because the agent runs as root. Edit the config file on the server and restart the agent. Passwords and tokens are left out here.'),
      h('details', { class: 'plain' }, h('summary', null, 'Show the full config'), h('pre', { tabindex: '0', 'aria-label': 'Config' }, JSON.stringify(config, null, 2)))),
    section('Session', 'session',
      button(busy('logout') ? 'Signing out…' : 'Sign out', async () => {
        if (await act('logout', 'Signing out…', () => api('POST', '/logout'), 'Signed out.')) signedOut('You are signed out.');
      }, { key: 'logout', id: 'logout' }),
      result('logout')),
  ];
}

const VIEWS = {
  overview: viewOverview, check: viewCheck, activity: viewActivity, maintenance: viewMaintenance, settings: viewSettings,
  missing: () => [h('h1', null, 'Page not found'), h('p', null, h('a', { href: '#/' }, 'Go to the overview'))],
};

/* ---------- Start ---------- */

$('#skip').onclick = e => { e.preventDefault(); $('#main').focus(); };
setInterval(() => { if (!document.hidden) tickTimes(); }, 1000);
navigate(true);
poll();
