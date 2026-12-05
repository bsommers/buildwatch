// buildwatch web page. Plain JS, no build step; embedded in the binary.
// Untrusted text (host data, command lines, log output, error messages) is only ever set with
// textContent / text nodes / input.value, never parsed as HTML.
'use strict';
(function () {
  const CSRF = document.querySelector('meta[name="csrf-token"]').getAttribute('content') || '';
  const CLIENT_ID = randomId();
  const LOG_KEEP = 2 * 1024 * 1024; // characters of log kept in the page
  const POLL_MS = 5000;
  const LIVE_REFRESH_MS = 15000; // staleness is time based: re-read even without events

  const state = {
    mode: 'connecting', // live | polling | offline
    snapshot: null,
    freshness: {},
    tmux: {},
    tmuxAll: false,
    status: null,
    config: [],
    recipes: [],
    attach: null, // {label, command}
  };
  const ui = { jobForm: null, log: null };
  let pollTimer = null;
  let liveTimer = null;
  let refreshTimer = null;

  // ----- helpers ------------------------------------------------------------------------------

  function randomId() {
    const a = new Uint8Array(12);
    crypto.getRandomValues(a);
    return Array.from(a, (b) => b.toString(16).padStart(2, '0')).join('');
  }

  // Build an element. Strings become text nodes; props never accept HTML.
  function el(tag, props, ...kids) {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(props || {})) {
      if (v === null || v === undefined || v === false) continue;
      if (k === 'class') e.className = v;
      else if (k === 'text') e.textContent = String(v);
      else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
      else e.setAttribute(k, v === true ? '' : String(v));
    }
    for (const c of kids.flat()) {
      if (c === null || c === undefined || c === false) continue;
      e.append(c instanceof Node ? c : String(c));
    }
    return e;
  }

  const seg = encodeURIComponent;
  const badge = (label, cls) => el('span', { class: 'badge ' + cls, text: label });

  function fmtBytes(n) {
    if (n === null || n === undefined) return '-';
    const u = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let i = 0;
    while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
    return (i === 0 ? n : n.toFixed(1)) + ' ' + u[i];
  }
  function fmtTime(ms) { return ms ? new Date(ms).toLocaleString() : '-'; }
  function fmtDur(s) {
    if (s === null || s === undefined) return '-';
    s = Math.max(0, Math.round(s));
    const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), r = s % 60;
    return h ? `${h}h ${m}m` : m ? `${m}m ${r}s` : `${r}s`;
  }
  function ago(ms) {
    const now = state.status ? state.status.now : Date.now();
    return ms ? fmtDur((now - ms) / 1000) + ' ago' : 'never';
  }

  function message(text, kind) {
    const box = document.getElementById('messages');
    const m = el('div', { class: 'msg ' + (kind || 'info') }, el('span', { text }),
      el('button', { type: 'button', class: 'link', onclick: () => m.remove() }, 'dismiss'));
    box.append(m);
    while (box.children.length > 5) box.firstChild.remove();
    if (kind !== 'error') setTimeout(() => m.remove(), 8000);
  }

  async function api(method, path, body) {
    const headers = { Accept: 'application/json' };
    if (state.mode !== 'live') headers['X-BW-Client'] = CLIENT_ID;
    const opts = { method, headers, credentials: 'same-origin', cache: 'no-store' };
    if (method !== 'GET') {
      headers['X-CSRF-Token'] = CSRF;
      if (body !== undefined) {
        headers['Content-Type'] = 'application/json';
        opts.body = JSON.stringify(body);
      }
    }
    const r = await fetch(path, opts);
    let data = null;
    try { data = await r.json(); } catch (_) { /* not JSON */ }
    if (!r.ok) throw new Error((data && data.error) || 'HTTP ' + r.status);
    return data;
  }

  // Run an action from a button: disable it meanwhile, report the outcome.
  async function act(btn, fn, okText) {
    btn.disabled = true;
    try {
      const r = await fn();
      message(typeof okText === 'function' ? okText(r) : okText || 'done', 'ok');
      scheduleRefresh();
      return r;
    } catch (e) {
      message(e.message, 'error');
    } finally {
      btn.disabled = false;
    }
  }

  function button(label, onclick, cls) {
    const b = el('button', { type: 'button', class: cls || '' }, label);
    b.addEventListener('click', () => onclick(b));
    return b;
  }

  function table(headers, rows, empty) {
    if (!rows.length) return el('p', { class: 'empty', text: empty || 'none' });
    return el('table', null,
      el('thead', null, el('tr', null, headers.map((h) => el('th', { text: h })))),
      el('tbody', null, rows.map((r) => el('tr', null, r.map((c) => el('td', null, c))))));
  }

  // ----- status labels (text plus colour; readable without colour) -----------------------------

  function reachBadge(reach) {
    if (!reach || reach.state === 'unknown') return badge('UNKNOWN', 'st-unknown');
    if (reach.state === 'up') return badge('OK ' + reach.rtt_ms + ' ms', 'st-ok');
    return badge('DOWN', 'st-down');
  }
  function freshBadge(f) {
    if (f === 'fresh') return badge('OK', 'st-ok');
    if (f === 'stale') return badge('STALE', 'st-stale');
    return badge('UNKNOWN', 'st-unknown');
  }
  function hostFresh(id) {
    const f = state.freshness[id];
    if (!f) return badge('UNKNOWN', 'st-unknown');
    const v = Object.values(f);
    if (v.includes('stale')) return badge('STALE', 'st-stale');
    if (v.every((x) => x === 'fresh')) return badge('OK', 'st-ok');
    if (v.includes('fresh')) return badge('PARTIAL', 'st-stale');
    return badge('UNKNOWN', 'st-unknown');
  }
  const JOB_LABEL = {
    queued: ['QUEUED', 'st-unknown'], starting: ['STARTING', 'st-run'],
    running: ['RUNNING', 'st-run'], succeeded: ['OK', 'st-ok'], failed: ['FAILED', 'st-down'],
    cancelling: ['CANCELLING', 'st-stale'], cancelled: ['CANCELLED', 'st-unknown'],
    lost: ['LOST', 'st-down'],
  };
  function jobBadge(j) {
    const [l, c] = JOB_LABEL[j.state] || [String(j.state).toUpperCase(), 'st-unknown'];
    return j.waiting_for_lock ? badge(l + ' (WAITING FOR LOCK)', 'st-stale') : badge(l, c);
  }
  const VM_LABEL = {
    running: ['RUNNING', 'st-ok'], stopped: ['STOPPED', 'st-unknown'],
    starting: ['STARTING', 'st-run'], stopping: ['STOPPING', 'st-run'],
    paused: ['PAUSED', 'st-stale'], unknown: ['UNKNOWN', 'st-unknown'],
  };
  const vmBadge = (s) => badge(...(VM_LABEL[s] || [String(s).toUpperCase(), 'st-unknown']));
  const terminal = (s) => ['succeeded', 'failed', 'cancelled', 'lost'].includes(s);

  function sectionNote(sec) {
    return sec && sec.error ? el('div', { class: 'secerr', text: 'error: ' + sec.error }) : null;
  }

  // ----- data ---------------------------------------------------------------------------------

  const hosts = () => (state.snapshot ? Object.values(state.snapshot.hosts) : []);
  const jobs = () => (state.snapshot ? state.snapshot.jobs.slice().reverse() : []);
  const hostCfg = (id) => state.config.find((h) => h.id === id);
  const actionable = (id) => { const h = hostCfg(id); return h && h.enabled && !h.monitor_only; };

  async function loadConfig() {
    const [cfg, recipes] = await Promise.all([api('GET', '/api/config/hosts'),
      api('GET', '/api/recipes')]);
    state.config = cfg;
    state.recipes = recipes;
  }

  async function loadAll() {
    try {
      const [snap, fresh, tmux, status] = await Promise.all([
        api('GET', '/api/snapshot'), api('GET', '/api/freshness'),
        api('GET', '/api/tmux' + (state.tmuxAll ? '?all=1' : '')), api('GET', '/api/status')]);
      Object.assign(state, { snapshot: snap, freshness: fresh, tmux, status });
      if (state.mode === 'offline') setMode(pollTimer ? 'polling' : 'live');
      render();
    } catch (e) {
      setMode('offline');
    }
  }

  function scheduleRefresh() {
    if (refreshTimer) return;
    refreshTimer = setTimeout(() => { refreshTimer = null; loadAll(); }, 400);
  }

  function setMode(m) {
    state.mode = m;
    const c = document.getElementById('conn');
    const [l, cls] = { live: ['LIVE', 'st-ok'], polling: ['POLLING', 'st-stale'],
      offline: ['OFFLINE', 'st-down'], connecting: ['CONNECTING', 'st-unknown'] }[m];
    c.textContent = l;
    c.className = 'badge ' + cls;
  }

  function startPolling() {
    if (state.mode !== 'offline') setMode('polling');
    if (!pollTimer) pollTimer = setInterval(loadAll, POLL_MS);
    loadAll();
  }

  function connect() {
    if (!window.EventSource) { startPolling(); return; }
    const es = new EventSource('/api/events');
    es.addEventListener('hello', () => {
      setMode('live');
      if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
      scheduleRefresh();
    });
    es.onmessage = scheduleRefresh;
    es.addEventListener('lagged', scheduleRefresh);
    // EventSource reconnects by itself; poll until its next `hello`.
    es.onerror = () => { if (!pollTimer) startPolling(); };
    liveTimer = liveTimer || setInterval(() => { if (state.mode === 'live') loadAll(); },
      LIVE_REFRESH_MS);
  }

  // ----- pages --------------------------------------------------------------------------------

  function route() {
    const h = (location.hash || '#/overview').slice(2);
    const [path, qs] = h.split('?');
    const parts = path.split('/').map((p) => { try { return decodeURIComponent(p); } catch (_) { return ''; } });
    return { page: parts[0] || 'overview', arg: parts[1] || null, query: new URLSearchParams(qs || '') };
  }

  function render() {
    const r = route();
    for (const a of document.querySelectorAll('nav a')) {
      a.classList.toggle('active', a.dataset.page === (r.page === 'host' ? 'overview' : r.page));
    }
    if (!(r.page === 'jobs' && r.arg)) closeLog();
    const paused = document.getElementById('paused');
    paused.hidden = !(state.status && state.status.polling_paused);
    if (!state.snapshot) return;
    const page = {
      overview: pageOverview, host: () => pageHost(r.arg), vms: pageVms,
      sessions: pageSessions, jobs: () => (r.arg ? pageJob(r.arg) : pageJobs(r.query)),
    }[r.page] || pageOverview;
    document.getElementById('main').replaceChildren(page());
  }

  function hostLink(id) { return el('a', { href: '#/host/' + seg(id), text: id }); }

  function metricCells(m) {
    if (!m) return ['-', '-', '-'];
    const memUsed = m.mem_total - m.mem_avail;
    const worst = (m.disks || []).reduce((w, d) => {
      const pct = d.total ? (d.total - d.avail) / d.total : 0;
      return !w || pct > w.pct ? { d, pct } : w;
    }, null);
    return [
      m.load.map((x) => x.toFixed(2)).join(' ') + ' / ' + m.cpus + ' cpu',
      fmtBytes(memUsed) + ' / ' + fmtBytes(m.mem_total) +
        (m.mem_total ? ` (${Math.round((100 * memUsed) / m.mem_total)}%)` : ''),
      worst ? `${worst.d.mount} ${Math.round(worst.pct * 100)}% (${fmtBytes(worst.d.avail)} free)` : '-',
    ];
  }

  function pageOverview() {
    const rows = hosts().map((h) => {
      const vms = h.vms.value || [];
      const active = jobs().filter((j) => j.host === h.id && !terminal(j.state)).length;
      return [
        hostLink(h.id), reachBadge(h.reach), ...metricCells(h.metrics.value),
        `${vms.filter((v) => v.state === 'running').length} / ${vms.length}`,
        String((h.builds.value || []).length), String(active),
        String((h.claude.value || []).length), hostFresh(h.id),
        h.monitor_only ? badge('MONITOR ONLY', 'st-unknown') : '',
        button('Refresh', (b) => act(b, () => api('POST', '/api/refresh?host=' + seg(h.id)),
          'refreshed ' + h.id)),
      ];
    });
    return el('section', null, el('h1', { text: 'Overview' }),
      table(['Host', 'Reach', 'Load', 'Memory', 'Fullest disk', 'VMs up', 'Builds', 'Jobs',
        'Claude', 'Freshness', 'Mode', ''], rows, 'no hosts configured'));
  }

  function pageHost(id) {
    const h = state.snapshot.hosts[id];
    if (!h) return el('p', { text: 'Unknown host: ' + id });
    const f = state.freshness[id] || {};
    const m = h.metrics.value;
    const reachNote = h.reach.state === 'down'
      ? el('div', { class: 'secerr', text: `down since ${fmtTime(h.reach.since)}: ${h.reach.error}; next try ${fmtTime(h.reach.next_try)}` })
      : null;
    const disks = m ? m.disks.map((d) => [d.mount, fmtBytes(d.total), fmtBytes(d.avail),
      d.total ? Math.round((100 * (d.total - d.avail)) / d.total) + '%' : '-']) : [];
    const builds = (h.builds.value || []).map((b) => [b.kind, String(b.pid), fmtDur(b.elapsed_s),
      b.cwd || '-', el('code', { text: b.summary }), b.lock || '-']);
    return el('section', null,
      el('h1', null, 'Host ', id, ' ', reachBadge(h.reach),
        h.monitor_only ? badge('MONITOR ONLY', 'st-unknown') : ''),
      reachNote,
      el('p', null,
        button('Refresh', (b) => act(b, () => api('POST', '/api/refresh?host=' + seg(id)), 'refreshed')),
        ' ',
        button('Check reachability', (b) => act(b, () => api('POST', '/api/hosts/check?host=' + seg(id)),
          (r) => r.map((c) => c.reachable ? `${c.host}: reachable in ${c.rtt_ms} ms` : `${c.host}: unreachable ${c.error || ''}`).join('; '))),
        ' ', actionable(id) ? el('a', { href: '#/jobs?host=' + seg(id), text: 'Run a job here' }) : ''),
      el('h2', null, 'Freshness'),
      table(['Metrics', 'Builds', 'tmux', 'Claude', 'VMs'],
        [[f.metrics, f.builds, f.tmux, f.claude, f.vms].map(freshBadge)]),
      el('h2', null, 'Metrics ', el('small', { text: 'observed ' + ago(h.metrics.observed_at) })),
      sectionNote(h.metrics),
      m ? el('p', null, 'Load ', metricCells(m)[0], '; memory ', metricCells(m)[1]) : null,
      table(['Mount', 'Size', 'Free', 'Used'], disks, 'no disk readings'),
      el('h2', null, 'Builds and verifies'), sectionNote(h.builds),
      table(['Kind', 'PID', 'Elapsed', 'Directory', 'Command', 'Lock'], builds, 'none running'),
      el('h2', null, 'VMs'), sectionNote(h.vms), vmTable([h]),
      el('h2', null, 'tmux sessions'), sectionNote(h.tmux), tmuxTable([id]),
      el('h2', null, 'Claude sessions'), sectionNote(h.claude), claudeTable([h]),
      el('h2', null, 'Jobs'), jobsTable(jobs().filter((j) => j.host === id)));
  }

  // ----- jobs ---------------------------------------------------------------------------------

  function jobForm(preHost) {
    if (!ui.jobForm) {
      const host = el('select', { 'aria-label': 'host' });
      const recipe = el('select', { 'aria-label': 'recipe' });
      const repo = el('select', { 'aria-label': 'repo' });
      const fillRepos = () => {
        const h = hostCfg(host.value);
        repo.replaceChildren(el('option', { value: '' }, '(no repo)'),
          ...(h ? h.repos : []).map((r) => el('option', { value: r }, r)));
      };
      host.addEventListener('change', fillRepos);
      const submit = button('Run', (b) => act(b, () => api('POST', '/api/jobs',
        { host: host.value, recipe: recipe.value, repo: repo.value || null }),
      (j) => `queued job ${j.id}`));
      ui.jobForm = { node: el('div', { class: 'form' }, 'Host ', host, ' Recipe ', recipe, ' Repo ', repo, ' ', submit), host, recipe, repo, fillRepos, filled: false };
    }
    const f = ui.jobForm;
    if (!f.filled && state.config.length) {
      f.host.replaceChildren(...state.config.filter((h) => h.enabled && !h.monitor_only)
        .map((h) => el('option', { value: h.id }, h.id)));
      f.recipe.replaceChildren(...state.recipes.map((r) => el('option', { value: r.name }, `${r.name} (${r.class})`)));
      f.filled = true;
      f.fillRepos();
    }
    if (preHost && f.host.value !== preHost && hostCfg(preHost)) {
      f.host.value = preHost;
      f.fillRepos();
    }
    return f.node;
  }

  function jobsTable(list) {
    const rows = list.map((j) => {
      const end = j.ended_at || (state.status ? state.status.now : null);
      return [
        el('a', { href: '#/jobs/' + seg(j.id), text: j.id }), hostLink(j.host), j.recipe,
        j.repo || '-', j.class, jobBadge(j), fmtTime(j.queued_at),
        j.started_at ? fmtDur((end - j.started_at) / 1000) : '-',
        j.exit_code === null || j.exit_code === undefined ? '-' : String(j.exit_code),
        j.note || '',
        terminal(j.state) ? '' : button('Cancel', (b) => {
          if (confirm(`Cancel job ${j.id} (${j.recipe} on ${j.host})?`)) {
            act(b, () => api('POST', `/api/jobs/${seg(j.id)}/cancel`), `cancelling ${j.id}`);
          }
        }, 'danger'),
      ];
    });
    return table(['Job', 'Host', 'Recipe', 'Repo', 'Class', 'State', 'Queued', 'Ran', 'Exit',
      'Note', ''], rows, 'no jobs');
  }

  function pageJobs(query) {
    return el('section', null, el('h1', { text: 'Jobs' }),
      el('h2', { text: 'New job' }), jobForm(query.get('host')),
      el('h2', null, 'All jobs ', button('Prune old jobs', (b) => {
        if (confirm('Remove job directories older than 14 days?')) {
          act(b, () => api('POST', '/api/jobs/prune'),
            (r) => `pruned ${r.removed_remote} remote, ${r.removed_local} local` +
              (r.errors.length ? '; errors: ' + r.errors.join('; ') : ''));
        }
      })),
      jobsTable(jobs()));
  }

  function closeLog() {
    if (ui.log) { ui.log.stopped = true; clearTimeout(ui.log.timer); ui.log = null; }
  }

  function openLog(id) {
    if (ui.log && ui.log.id === id) return ui.log;
    closeLog();
    const L = { id, offset: 0, kept: 0, timer: null, stopped: false,
      pre: el('pre', { class: 'log' }), info: el('div', { class: 'loginfo', text: 'loading log...' }) };
    ui.log = L;
    pumpLog(L);
    return L;
  }

  async function pumpLog(L) {
    if (L.stopped) return;
    try {
      const c = await api('GET', `/api/jobs/${seg(L.id)}/log?offset=${L.offset}`);
      if (L.stopped) return;
      if (c.data) appendLog(L, c.data);
      L.offset = c.next_offset;
      L.info.textContent = c.eof ? 'end of log' : `following (byte ${L.offset})`;
      if (!c.eof) L.timer = setTimeout(() => pumpLog(L), c.data ? 100 : 1500);
    } catch (e) {
      if (L.stopped) return;
      L.info.textContent = 'log: ' + e.message + ' (retrying)';
      L.timer = setTimeout(() => pumpLog(L), 5000);
    }
  }

  function appendLog(L, text) {
    const pre = L.pre;
    const atBottom = pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 20;
    pre.append(document.createTextNode(text));
    L.kept += text.length;
    while (L.kept > LOG_KEEP && pre.firstChild) {
      L.kept -= pre.firstChild.textContent.length;
      pre.firstChild.remove();
    }
    if (atBottom) pre.scrollTop = pre.scrollHeight;
  }

  function pageJob(id) {
    const j = jobs().find((x) => x.id === id);
    const L = openLog(id);
    const info = j ? table(['Host', 'Recipe', 'Repo', 'Class', 'State', 'Queued', 'Started',
      'Ended', 'Exit', 'Note'], [[hostLink(j.host), j.recipe, j.repo || '-', j.class, jobBadge(j),
      fmtTime(j.queued_at), fmtTime(j.started_at), fmtTime(j.ended_at),
      j.exit_code === null || j.exit_code === undefined ? '-' : String(j.exit_code), j.note || '']])
      : el('p', { text: 'Job not in the current list.' });
    return el('section', null, el('h1', null, 'Job ', id), el('p', null,
      el('a', { href: '#/jobs', text: 'All jobs' })), info,
    el('h2', { text: 'Log' }), L.info, L.pre);
  }

  // ----- VMs ----------------------------------------------------------------------------------

  function vmTable(hostList) {
    const rows = [];
    for (const h of hostList) {
      for (const v of h.vms.value || []) {
        const ok = actionable(h.id);
        const path = `/api/vms/${seg(h.id)}/${seg(v.adapter)}/${seg(v.name)}/`;
        const label = `${v.name} (${v.adapter} on ${h.id})`;
        const acts = el('span', { class: 'actions' },
          v.caps.status ? button('Status', (b) => act(b, () => api('POST', path + 'status'), vmResult)) : '',
          ok && v.caps.start && v.state !== 'running'
            ? button('Start', (b) => act(b, () => api('POST', path + 'start'), vmResult)) : '',
          ok && v.caps.stop && v.state !== 'stopped' ? button('Stop', (b) => {
            if (confirm('Stop VM ' + label + '?')) act(b, () => api('POST', path + 'stop'), vmResult);
          }, 'danger') : '');
        rows.push([hostLink(h.id), v.adapter, v.name, vmBadge(v.state), v.detail || '',
          h.monitor_only ? badge('MONITOR ONLY', 'st-unknown') : acts]);
      }
    }
    return table(['Host', 'Adapter', 'VM', 'State', 'Detail', ''], rows, 'no VMs');
  }

  function vmResult(r) {
    return r.kind === 'job' ? `queued job ${r.id} (${r.recipe})` : (r.ok ? '' : 'failed: ') + r.message;
  }

  function pageVms() {
    const list = hosts();
    const notes = list.filter((h) => h.vms.error || state.freshness[h.id]?.vms === 'stale')
      .map((h) => el('div', { class: 'secerr' }, h.id, ': ', freshBadge(state.freshness[h.id]?.vms),
        h.vms.error ? ' ' + h.vms.error : ''));
    return el('section', null, el('h1', { text: 'VMs' }), notes, vmTable(list));
  }

  // ----- sessions -----------------------------------------------------------------------------

  async function showAttach(b, host, kind, ref, label) {
    const r = await act(b, () => api('GET', `/api/sessions/${seg(host)}/${kind}/${seg(ref)}/attach`),
      'attach command ready below');
    if (r) { state.attach = { label, command: r.command }; render(); }
  }

  function attachBox() {
    if (!state.attach) return null;
    const input = el('input', { type: 'text', readonly: true, class: 'cmd', 'aria-label': 'attach command' });
    input.value = state.attach.command;
    const copy = button('Copy', async () => {
      try { await navigator.clipboard.writeText(input.value); message('copied', 'ok'); }
      catch (_) { input.select(); document.execCommand('copy'); message('copied', 'ok'); }
    });
    return el('div', { class: 'attach' }, el('div', null, 'Run in a terminal to attach to ', state.attach.label, ':'),
      input, ' ', copy, ' ', button('Close', () => { state.attach = null; render(); }));
  }

  function tmuxTable(ids) {
    const rows = [];
    for (const id of ids) {
      for (const s of state.tmux[id] || []) {
        const ok = actionable(id);
        rows.push([hostLink(id), s.name, String(s.windows), s.attached ? 'YES' : 'NO', fmtTime(s.created),
          ok ? el('span', { class: 'actions' },
            button('Attach', (b) => showAttach(b, id, 'tmux', s.name, `tmux session ${s.name} on ${id}`)),
            button('Kill', (b) => {
              if (confirm(`Kill tmux session ${s.name} on ${id}?`)) {
                act(b, () => api('POST', `/api/sessions/${seg(id)}/tmux/${seg(s.name)}/kill`), (r) => r.message);
              }
            }, 'danger')) : badge('MONITOR ONLY', 'st-unknown')]);
      }
    }
    return table(['Host', 'Session', 'Windows', 'Attached', 'Created', ''], rows, 'no tmux sessions');
  }

  function claudeTable(hostList) {
    const rows = [];
    for (const h of hostList) {
      for (const s of h.claude.value || []) {
        const ok = actionable(h.id);
        rows.push([hostLink(h.id), String(s.pid), s.name || '-', s.status || '-', s.cwd,
          fmtTime(s.started), s.updated ? ago(s.updated) : '-', s.version || '-', s.tmux || '-',
          ok ? el('span', { class: 'actions' },
            s.tmux ? button('Attach', (b) => showAttach(b, h.id, 'claude', String(s.pid), `Claude session ${s.pid} on ${h.id}`)) : '',
            button('Kill', (b) => {
              if (confirm(`End Claude session ${s.pid} (${s.cwd}) on ${h.id}?`)) {
                act(b, () => api('POST', `/api/sessions/${seg(h.id)}/claude/${s.pid}/kill`), (r) => r.message);
              }
            }, 'danger')) : badge('MONITOR ONLY', 'st-unknown')]);
      }
    }
    return table(['Host', 'PID', 'Name', 'Status', 'Directory', 'Started', 'Updated', 'Version',
      'tmux', ''], rows, 'no Claude sessions');
  }

  function pageSessions() {
    const all = el('input', { type: 'checkbox', id: 'tmux-all' });
    all.checked = state.tmuxAll;
    all.addEventListener('change', () => { state.tmuxAll = all.checked; loadAll(); });
    const list = hosts();
    return el('section', null, el('h1', { text: 'Sessions' }), attachBox(),
      el('h2', { text: 'tmux' }),
      el('p', null, all, el('label', { for: 'tmux-all' }, " Show buildwatch's own job sessions (bw-...)")),
      tmuxTable(list.map((h) => h.id)),
      el('h2', { text: 'Claude Code' }), claudeTable(list));
  }

  // ----- start --------------------------------------------------------------------------------

  window.addEventListener('hashchange', render);
  document.getElementById('refresh-all').addEventListener('click', (e) =>
    act(e.target, () => api('POST', '/api/refresh'), 'refreshed all hosts'));
  loadConfig().catch((e) => message('config: ' + e.message, 'error')).finally(() => {
    loadAll();
    connect();
  });
})();
