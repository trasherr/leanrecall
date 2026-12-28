/* LeanRecall UI controller — vanilla JS, no build step. */
(function () {
  'use strict';

  var $ = function (id) { return document.getElementById(id); };

  var els = {
    searchForm: $('search-form'),
    searchInput: $('search-input'),
    searchClear: $('search-clear'),
    modeBtns: Array.prototype.slice.call(document.querySelectorAll('.mode')),
    statusPill: $('status-pill'),
    statusText: $('status-text'),
    pauseBtn: $('pause-btn'),
    pauseLabel: $('pause-label'),
    dayList: $('day-list'),
    dayListEmpty: $('day-list-empty'),
    privacyNote: $('privacy-note'),
    statFrames: $('stat-frames'),
    statImages: $('stat-images'),
    statStorage: $('stat-storage'),
    statCaptions: $('stat-captions'),
    workerLine: $('worker-line'),
    dataLine: $('data-line'),
    timelineView: $('timeline-view'),
    dayTitle: $('day-title'),
    dayMeta: $('day-meta'),
    appFilter: $('app-filter'),
    timelineGrid: $('timeline-grid'),
    timelineEmpty: $('timeline-empty'),
    timelineEmptyTitle: $('timeline-empty-title'),
    timelineEmptyText: $('timeline-empty-text'),
    searchView: $('search-view'),
    searchTitle: $('search-title'),
    searchMeta: $('search-meta'),
    searchChips: $('search-chips'),
    searchResults: $('search-results'),
    searchEmpty: $('search-empty'),
    searchEmptyTitle: $('search-empty-title'),
    searchEmptyText: $('search-empty-text'),
    searchAllBtn: $('search-all-btn'),
    lightbox: $('lightbox'),
    lbImage: $('lb-image'),
    lbNoImage: $('lb-noimage'),
    lbNoImageText: $('lb-noimage-text'),
    lbClose: $('lb-close'),
    lbPrev: $('lb-prev'),
    lbNext: $('lb-next'),
    lbApp: $('lb-app'),
    lbTime: $('lb-time'),
    lbTitle: $('lb-title'),
    lbBadges: $('lb-badges'),
    lbCopy: $('lb-copy'),
    lbOcr: $('lb-ocr'),
    lbOcrEmpty: $('lb-ocr-empty'),
    lbCaptionSection: $('lb-caption-section'),
    lbCaptions: $('lb-captions'),
    toast: $('toast')
  };

  var state = {
    mode: 'all',
    view: 'timeline',
    day: null,            // 'YYYY-MM-DD' or null = today
    app: '',
    status: null,
    timeline: [],         // frames in the grid, newest first
    timelineTotal: 0,
    timelineSig: null,
    timelineReq: 0,
    searchResults: [],
    searchReq: 0,
    searchTimer: 0,
    lastSearchQ: '',
    lastSearchMode: '',
    pollCount: 0,
    pollTimer: 0,
    lightbox: { open: false, list: [], index: -1, req: 0, detail: null, returnFocus: null }
  };

  var ICON_IMAGE_OFF =
    '<svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
    '<rect x="3" y="5" width="18" height="14" rx="2.5"></rect><path d="M4 7l16 10M20 7L4 17"></path></svg>';

  // ------------------------------------------------------------------
  // Tiny API client (same-origin cookie or explicit token header)
  // ------------------------------------------------------------------

  function api(path, opts) {
    var init = {
      method: (opts && opts.method) || 'GET',
      credentials: 'same-origin',
      cache: 'no-store',
      headers: { Accept: 'application/json' }
    };
    return fetch(path, init).then(function (res) {
      var ct = res.headers.get('content-type') || '';
      var parse = ct.indexOf('json') !== -1
        ? res.json().catch(function () { return null; })
        : Promise.resolve(null);
      return parse.then(function (data) {
        if (!res.ok) {
          var err = new Error((data && data.error) || ('Request failed (HTTP ' + res.status + ')'));
          err.status = res.status;
          throw err;
        }
        return data;
      });
    });
  }

  // ------------------------------------------------------------------
  // Formatting helpers
  // ------------------------------------------------------------------

  function pad2(n) { return (n < 10 ? '0' : '') + n; }

  function localKey(d) {
    return d.getFullYear() + '-' + pad2(d.getMonth() + 1) + '-' + pad2(d.getDate());
  }

  function todayKey() { return localKey(new Date()); }

  function parseDay(day) {
    var m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(day || '');
    if (!m) return null;
    var d = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
    if (isNaN(d.getTime())) return null;
    return d;
  }

  function formatTime(ts) {
    try {
      return new Date(ts).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    } catch (e) { return ''; }
  }

  function formatDateTime(ts) {
    try {
      return new Date(ts).toLocaleDateString([], {
        weekday: 'short', month: 'short', day: 'numeric', year: 'numeric'
      }) + ' · ' + new Date(ts).toLocaleTimeString([], {
        hour: '2-digit', minute: '2-digit', second: '2-digit'
      });
    } catch (e) { return ''; }
  }

  function dayLabel(day) {
    var today = todayKey();
    if (day === today) return 'Today';
    var y = new Date();
    y.setDate(y.getDate() - 1);
    if (day === localKey(y)) return 'Yesterday';
    var d = parseDay(day);
    if (!d) return day;
    var sameYear = d.getFullYear() === new Date().getFullYear();
    try {
      return d.toLocaleDateString([], sameYear
        ? { weekday: 'short', month: 'short', day: 'numeric' }
        : { weekday: 'short', month: 'short', day: 'numeric', year: 'numeric' });
    } catch (e) { return day; }
  }

  function dayHeading(day) {
    if (day === todayKey()) return 'Today';
    var d = parseDay(day);
    if (!d) return day;
    try {
      return d.toLocaleDateString([], { weekday: 'long', month: 'long', day: 'numeric', year: 'numeric' });
    } catch (e) { return day; }
  }

  function formatBytes(n) {
    n = Number(n) || 0;
    if (n < 1024) return n + ' B';
    var units = ['KB', 'MB', 'GB', 'TB'];
    var v = n / 1024;
    var i = 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i += 1; }
    return (v >= 100 ? v.toFixed(0) : v.toFixed(1)) + ' ' + units[i];
  }

  function formatInt(n) {
    try { return (Number(n) || 0).toLocaleString(); } catch (e) { return String(Number(n) || 0); }
  }

  function plural(n, one, many) { return n === 1 ? one : (many || one + 's'); }

  // ------------------------------------------------------------------
  // Toast
  // ------------------------------------------------------------------

  var toastTimer = 0;
  function showToast(message, isError) {
    els.toast.textContent = message;
    els.toast.classList.toggle('is-error', !!isError);
    els.toast.hidden = false;
    clearTimeout(toastTimer);
    toastTimer = setTimeout(function () { els.toast.hidden = true; }, 2600);
  }

  // ------------------------------------------------------------------
  // Status
  // ------------------------------------------------------------------

  var WORKER_LABELS = {
    disabled: 'off',
    manual: 'manual start',
    starting: 'starting',
    running: 'running',
    cooldown: 'idle',
    backoff: 'retrying',
    waiting: 'idle',
    busy: 'system busy',
    capped: 'hourly cap reached',
    stopped: 'stopped'
  };

  function workerLabel(status) {
    return WORKER_LABELS[status] || status || 'idle';
  }

  function applyStatus(st) {
    state.status = st;
    var cap = st.capture || {};
    var cls = 'pill-neutral';
    var label = 'Starting…';
    var title = '';

    if (st.paused) {
      cls = 'pill-warn';
      label = 'Paused';
      title = 'Capture is paused. Click Resume to start capturing again.';
    } else {
      switch (cap.state) {
        case 'capturing':
          cls = 'pill-live';
          label = 'Capturing';
          title = 'Watching the screen and saving frames whenever it changes.';
          break;
        case 'paused':
          cls = 'pill-warn';
          label = 'Paused';
          title = 'Capture is paused. Click Resume to start capturing again.';
          break;
        case 'idle':
          cls = 'pill-info';
          label = 'Idle — not capturing';
          title = 'No keyboard or mouse activity recently. Capture pauses while you are away and resumes when you return.';
          break;
        case 'locked':
          cls = 'pill-info';
          label = 'Locked';
          title = 'The Windows session is locked, so nothing is being captured.';
          break;
        case 'denied':
          cls = 'pill-info';
          label = 'Privacy filter';
          title = (cap.denied_reason || 'The foreground app matches the privacy filter.') + ' Nothing from it is captured or stored.';
          break;
        case 'error':
          cls = 'pill-err';
          label = 'Capture error';
          title = cap.last_error || 'Screen capture is failing. See the daemon log for details.';
          break;
        case 'starting':
          cls = 'pill-neutral';
          label = 'Starting…';
          title = 'Preparing screen capture and OCR.';
          break;
        default:
          cls = 'pill-neutral';
          label = cap.state ? String(cap.state) : 'Connecting…';
          break;
      }
      if (cls === 'pill-live' && cap.last_error) {
        cls = 'pill-warn';
        label = 'Capturing (warning)';
        title = 'Capture is running, but the last attempt reported: ' + cap.last_error;
      }
    }

    els.statusPill.className = 'pill ' + cls;
    els.statusText.textContent = label;
    els.statusPill.title = title;
    els.pauseBtn.disabled = false;
    els.pauseLabel.textContent = st.paused ? 'Resume' : 'Pause';
    els.pauseBtn.title = st.paused ? 'Resume capturing' : 'Pause capturing';

    var storage = st.storage || {};
    els.statFrames.textContent = formatInt(st.frames);
    els.statImages.textContent = formatInt(storage.images_files);
    els.statStorage.textContent = formatBytes((Number(storage.images_bytes) || 0) + (Number(storage.db_bytes) || 0));
    els.statCaptions.textContent = formatInt(st.caption && st.caption.captions);
    els.dataLine.textContent = st.data_dir ? ('Data: ' + st.data_dir) : '';

    var privacy = st.privacy || {};
    var nApps = (privacy.deny_apps || []).length;
    var nTitles = Number(privacy.deny_title_patterns) || 0;
    var note = 'Screens stay on this computer.';
    if (nApps || nTitles) {
      note += ' ' + nApps + ' ' + plural(nApps, 'app') + ' and ' + nTitles + ' title ' + plural(nTitles, 'filter') + ' are never captured.';
    }
    els.privacyNote.textContent = note;

    var workers = st.workers || {};
    var parts = [];
    var workerTitles = [];
    var lg = st.load_gate;
    if (lg && lg.enabled && lg.reason) {
      var loadTip = 'Load gate: ' + lg.reason;
      if (lg.cpu_pct != null || lg.gpu_pct != null) {
        loadTip += ' (effective CPU ' + (lg.cpu_pct != null ? Number(lg.cpu_pct).toFixed(1) + '%' : 'n/a') +
          ', GPU ' + (lg.gpu_pct != null ? Number(lg.gpu_pct).toFixed(1) + '%' : 'n/a') + ')';
      }
      workerTitles.push(loadTip);
    }
    if (st.caption && st.caption.enabled) {
      var cs = (workers.caption && workers.caption.status) || 'idle';
      var cText = 'AI captions: ' + workerLabel(cs);
      if (cs === 'capped' && st.caption.max_per_hour) cText += ' (' + st.caption.max_per_hour + '/h)';
      if (st.caption.queue_pending) cText += ' · ' + st.caption.queue_pending + ' queued';
      parts.push(cText);
      if (workers.caption && workers.caption.last_error) workerTitles.push(workers.caption.last_error);
    }
    if (st.enrich && st.enrich.enabled) {
      var es = (workers.enrich && workers.enrich.status) || 'idle';
      var eText = 'Semantic index: ' + workerLabel(es);
      if (st.enrich.queue_pending) eText += ' · ' + st.enrich.queue_pending + ' queued';
      parts.push(eText);
      if (workers.enrich && workers.enrich.last_error) workerTitles.push(workers.enrich.last_error);
    }
    els.workerLine.textContent = parts.join(' · ');
    els.workerLine.title = workerTitles.join('\n');
  }

  function refreshStatus() {
    return api('/api/status').then(function (st) {
      applyStatus(st);
      return st;
    }).catch(function () {
      els.statusPill.className = 'pill pill-err';
      els.statusText.textContent = 'Daemon offline';
      els.statusPill.title = 'Cannot reach the LeanRecall daemon. Is it still running?';
      els.pauseBtn.disabled = true;
      return null;
    });
  }

  // ------------------------------------------------------------------
  // Sidebar: days, apps, footprint
  // ------------------------------------------------------------------

  function syncDaySelection() {
    var active = state.day || todayKey();
    var btns = els.dayList.querySelectorAll('.day-btn');
    for (var i = 0; i < btns.length; i += 1) {
      var on = state.view === 'timeline' && btns[i].dataset.day === active;
      btns[i].classList.toggle('is-active', on);
      btns[i].setAttribute('aria-current', on ? 'date' : 'false');
    }
  }

  function loadDays() {
    return api('/api/days').then(function (data) {
      var days = (data && data.days) || [];
      var today = todayKey();
      var hasToday = false;
      for (var i = 0; i < days.length; i += 1) if (days[i].day === today) hasToday = true;
      if (!hasToday) days.unshift({ day: today, frames: 0, images: 0 });

      var frag = document.createDocumentFragment();
      days.forEach(function (d) {
        var li = document.createElement('li');
        var btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'day-btn';
        btn.dataset.day = d.day;
        var lab = document.createElement('span');
        lab.className = 'day-label';
        lab.textContent = dayLabel(d.day);
        var cnt = document.createElement('span');
        cnt.className = 'day-count';
        cnt.textContent = formatInt(d.frames);
        btn.appendChild(lab);
        btn.appendChild(cnt);
        btn.title = d.day + ' — ' + d.frames + ' ' + plural(d.frames, 'frame') + ', ' + d.images + ' ' + plural(d.images, 'screenshot');
        btn.addEventListener('click', function () { selectDay(d.day); });
        li.appendChild(btn);
        frag.appendChild(li);
      });
      els.dayList.textContent = '';
      els.dayList.appendChild(frag);
      els.dayListEmpty.hidden = true;
      syncDaySelection();
    }).catch(function () { /* keep the previous day list */ });
  }

  function loadApps() {
    return api('/api/apps').then(function (data) {
      var apps = (data && data.apps) || [];
      var current = state.app;
      var seen = {};
      var frag = document.createDocumentFragment();
      var all = document.createElement('option');
      all.value = '';
      all.textContent = 'All apps';
      frag.appendChild(all);
      var found = current === '';
      apps.forEach(function (a) {
        if (!a.app || seen[a.app]) return;
        seen[a.app] = true;
        var opt = document.createElement('option');
        opt.value = a.app;
        opt.textContent = a.app + ' (' + a.frames + ')';
        if (a.app === current) found = true;
        frag.appendChild(opt);
      });
      if (current && !found) {
        var opt2 = document.createElement('option');
        opt2.value = current;
        opt2.textContent = current + ' (0)';
        frag.appendChild(opt2);
      }
      els.appFilter.textContent = '';
      els.appFilter.appendChild(frag);
      els.appFilter.value = current;
    }).catch(function () { /* keep the previous app list */ });
  }

  function selectDay(day) {
    state.day = day;
    state.app = '';
    els.appFilter.value = '';
    els.searchInput.value = '';
    els.searchClear.hidden = true;
    clearTimeout(state.searchTimer);
    showTimeline();
  }

  // ------------------------------------------------------------------
  // Timeline
  // ------------------------------------------------------------------

  function placeholderNode(text) {
    var ph = document.createElement('div');
    ph.className = 'thumb-placeholder';
    var icon = document.createElement('span');
    icon.innerHTML = ICON_IMAGE_OFF; // static markup, no user data
    var lab = document.createElement('span');
    lab.textContent = text;
    ph.appendChild(icon);
    ph.appendChild(lab);
    return ph;
  }

  function buildThumb(id, hasImage, wrapClass, placeholderText) {
    var wrap = document.createElement('div');
    wrap.className = wrapClass;
    if (!hasImage) {
      wrap.appendChild(placeholderNode(placeholderText || 'No screenshot'));
      return wrap;
    }
    var img = document.createElement('img');
    img.loading = 'lazy';
    img.decoding = 'async';
    img.alt = '';
    img.addEventListener('error', function () {
      if (img.parentNode !== wrap) return;
      img.remove();
      wrap.appendChild(placeholderNode('Image removed'));
    });
    img.src = '/api/frame/' + encodeURIComponent(id) + '/image';
    wrap.appendChild(img);
    return wrap;
  }

  function buildCard(frame) {
    var card = document.createElement('article');
    card.className = 'card';
    card.tabIndex = 0;
    card.setAttribute('role', 'button');
    card.dataset.id = String(frame.id);
    card.setAttribute('aria-label',
      (frame.app || 'Window') + ' at ' + formatTime(frame.ts) + ': ' + (frame.title || 'untitled'));

    var thumb = buildThumb(frame.id, frame.has_image, 'thumb', 'Image removed');
    var time = document.createElement('span');
    time.className = 'thumb-time';
    time.textContent = formatTime(frame.ts);
    thumb.appendChild(time);
    if (frame.has_caption) {
      var flag = document.createElement('span');
      flag.className = 'thumb-flag';
      flag.textContent = 'AI';
      flag.title = 'Has an AI description';
      thumb.appendChild(flag);
    }

    var body = document.createElement('div');
    body.className = 'card-body';

    var app = document.createElement('div');
    app.className = 'card-app';
    var dot = document.createElement('span');
    dot.className = 'app-dot';
    app.appendChild(dot);
    app.appendChild(document.createTextNode(frame.app || 'Unknown app'));

    var title = document.createElement('div');
    title.className = 'card-title' + (frame.title ? '' : ' is-empty');
    title.textContent = frame.title || 'Untitled window';
    if (frame.title) title.title = frame.title;

    var meta = document.createElement('div');
    meta.className = 'card-meta';
    var bits = [];
    bits.push(frame.text_len > 0 ? formatInt(frame.text_len) + ' chars OCR' : 'No text detected');
    if (frame.has_caption) bits.push('AI described');
    bits.forEach(function (b, i) {
      if (i > 0) {
        var sep = document.createElement('span');
        sep.className = 'sep';
        sep.textContent = '·';
        meta.appendChild(sep);
      }
      var sp = document.createElement('span');
      sp.textContent = b;
      meta.appendChild(sp);
    });

    body.appendChild(app);
    body.appendChild(title);
    body.appendChild(meta);
    card.appendChild(thumb);
    card.appendChild(body);
    return card;
  }

  function showTimelineEmpty(title, text) {
    els.timelineGrid.textContent = '';
    els.timelineGrid.hidden = true;
    els.timelineEmptyTitle.textContent = title;
    els.timelineEmptyText.textContent = text;
    els.timelineEmpty.hidden = false;
  }

  function renderTimelineSkeleton() {
    els.timelineEmpty.hidden = true;
    els.timelineGrid.hidden = false;
    var frag = document.createDocumentFragment();
    for (var i = 0; i < 8; i += 1) {
      var sk = document.createElement('div');
      sk.className = 'card skeleton-card';
      sk.setAttribute('aria-hidden', 'true');
      sk.style.cursor = 'default';
      sk.style.opacity = '0.55';
      sk.style.minHeight = '210px';
      sk.style.background = 'var(--surface-2)';
      sk.style.border = '1px solid var(--border)';
      frag.appendChild(sk);
    }
    els.timelineGrid.textContent = '';
    els.timelineGrid.appendChild(frag);
  }

  function renderTimeline(frames, data) {
    var day = data.day || state.day || todayKey();
    els.dayTitle.textContent = dayHeading(day);

    var total = Number(data.total) || frames.length;
    var metaBits = [formatInt(total) + ' ' + plural(total, 'frame') + ' captured'];
    if (state.app) metaBits.push('app: ' + state.app);
    if (frames.length > 1) {
      var newest = frames[0];
      var oldest = frames[frames.length - 1];
      var range = formatTime(oldest.ts) + ' – ' + formatTime(newest.ts);
      metaBits.push(range);
    }
    els.dayMeta.textContent = metaBits.join(' · ');

    if (!frames.length) {
      var title = state.app ? 'No frames from ' + state.app : (day === todayKey() ? 'Nothing captured yet' : 'No frames on this day');
      var text = state.app
        ? 'Try “All apps”, or pick another day from the sidebar.'
        : (day === todayKey()
          ? 'Leave LeanRecall running while you work. New screens appear here whenever what’s on screen changes.'
          : 'Pick another day from the sidebar, or search across everything you have captured.');
      showTimelineEmpty(title, text);
      return;
    }

    els.timelineEmpty.hidden = true;
    els.timelineGrid.hidden = false;
    var frag = document.createDocumentFragment();
    frames.forEach(function (f) { frag.appendChild(buildCard(f)); });
    els.timelineGrid.textContent = '';
    els.timelineGrid.appendChild(frag);
  }

  function loadTimeline(opts) {
    var silent = !!(opts && opts.silent);
    var reqId = ++state.timelineReq;
    var day = state.day || todayKey();
    var params = new URLSearchParams();
    params.set('day', day);
    params.set('limit', '300');
    if (state.app) params.set('app', state.app);
    if (!silent) renderTimelineSkeleton();

    return api('/api/timeline?' + params.toString()).then(function (data) {
      if (reqId !== state.timelineReq || state.view !== 'timeline') return;
      var asc = (data && data.frames) || [];
      var frames = asc.slice().reverse(); // newest first
      var sig = JSON.stringify([
        day, state.app, data.total,
        frames.map(function (f) { return [f.id, f.has_caption ? 1 : 0]; })
      ]);
      if (silent && sig === state.timelineSig) return;
      state.timelineSig = sig;
      state.timeline = frames;
      state.timelineTotal = Number(data.total) || frames.length;
      renderTimeline(frames, data);
    }).catch(function (e) {
      if (reqId !== state.timelineReq) return;
      if (!silent) {
        els.dayTitle.textContent = dayHeading(day);
        els.dayMeta.textContent = '';
        showTimelineEmpty('Could not load frames', (e && e.message) || 'The daemon did not respond.');
      }
    });
  }

  // ------------------------------------------------------------------
  // Search
  // ------------------------------------------------------------------

  function setMode(mode) {
    state.mode = mode;
    els.modeBtns.forEach(function (b) {
      var on = b.dataset.mode === mode;
      b.classList.toggle('is-active', on);
      b.setAttribute('aria-pressed', on ? 'true' : 'false');
    });
  }

  function renderSearchLoading() {
    els.searchResults.textContent = '';
    var wrap = document.createElement('div');
    wrap.className = 'search-loading';
    var spin = document.createElement('span');
    spin.className = 'spinner';
    spin.setAttribute('aria-hidden', 'true');
    var txt = document.createElement('span');
    txt.textContent = 'Searching your screen history…';
    wrap.appendChild(spin);
    wrap.appendChild(txt);
    els.searchResults.appendChild(wrap);
    els.searchEmpty.hidden = true;
  }

  function showSearchEmpty(title, text, showAll) {
    els.searchResults.textContent = '';
    els.searchEmptyTitle.textContent = title;
    els.searchEmptyText.textContent = text;
    els.searchAllBtn.hidden = !showAll;
    els.searchEmpty.hidden = false;
  }

  function sourceBadge(src) {
    var b = document.createElement('span');
    if (src === 'ocr') {
      b.className = 'badge badge-ocr';
      b.textContent = 'OCR text';
      b.title = 'Matched text recognised on the screen';
    } else if (src === 'caption') {
      b.className = 'badge badge-ai';
      b.textContent = 'AI description';
      b.title = 'Matched an AI-generated description of the screenshot';
    } else if (src === 'semantic') {
      b.className = 'badge badge-vec';
      b.textContent = 'Semantic match';
      b.title = 'Matched by meaning using the local embedding index';
    } else {
      b.className = 'badge badge-ocr';
      b.textContent = String(src);
    }
    return b;
  }

  function buildResult(r) {
    var el = document.createElement('article');
    el.className = 'result';
    el.tabIndex = 0;
    el.setAttribute('role', 'button');
    el.dataset.id = String(r.id);
    el.setAttribute('aria-label',
      (r.app || 'Window') + ' at ' + formatDateTime(r.ts) + ': ' + (r.title || 'untitled'));

    var thumb = buildThumb(r.id, r.has_image, 'result-thumb', 'No image');

    var main = document.createElement('div');
    main.className = 'result-main';

    var top = document.createElement('div');
    top.className = 'result-top';
    var app = document.createElement('span');
    app.className = 'result-app';
    var dot = document.createElement('span');
    dot.className = 'app-dot';
    app.appendChild(dot);
    app.appendChild(document.createTextNode(r.app || 'Unknown app'));
    var time = document.createElement('span');
    time.className = 'result-time';
    time.textContent = formatDateTime(r.ts);
    top.appendChild(app);
    top.appendChild(time);

    var title = document.createElement('h3');
    title.className = 'result-title' + (r.title ? '' : ' is-empty');
    title.textContent = r.title || 'Untitled window';
    if (r.title) title.title = r.title;

    main.appendChild(top);
    main.appendChild(title);

    if (r.snippet) {
      var snip = document.createElement('p');
      snip.className = 'result-snippet';
      // r.snippet is HTML-escaped by the server; only <b> highlight tags are markup.
      snip.innerHTML = r.snippet;
      main.appendChild(snip);
    }
    if (r.caption) {
      var cap = document.createElement('blockquote');
      cap.className = 'result-caption';
      cap.textContent = '“' + r.caption + '”';
      cap.title = 'AI description: ' + r.caption;
      main.appendChild(cap);
    }
    var sources = r.sources || [];
    if (sources.length) {
      var chips = document.createElement('div');
      chips.className = 'chips';
      sources.forEach(function (s) { chips.appendChild(sourceBadge(s)); });
      main.appendChild(chips);
    }

    el.appendChild(thumb);
    el.appendChild(main);
    return el;
  }

  function renderSearch(data) {
    var results = (data && data.results) || [];
    var modeLabel = state.mode === 'text' ? 'on-screen text only' : (state.mode === 'visual' ? 'visual only' : 'text and visual');
    els.searchMeta.textContent = results.length
      ? formatInt(results.length) + ' ' + plural(results.length, 'result') + ' for “' + (data.q || '') + '” · ' + modeLabel
      : 'No results for “' + (data.q || '') + '”';

    var chips = [];
    if (data.expanded) {
      chips.push({ text: 'Broadened to match any word', title: 'Few frames matched every word, so matches containing any word were added.' });
    }
    if (data.vector_used) {
      chips.push({ text: 'Semantic matches included', title: 'Results also include frames whose stored meaning vector is close to your query.' });
    }
    if (state.mode !== 'all') {
      chips.push({ text: 'Search all modes', title: 'Include both on-screen text and AI descriptions', action: function () { setMode('all'); runSearch(); } });
    }
    els.searchChips.textContent = '';
    chips.forEach(function (c) {
      var node = document.createElement(c.action ? 'button' : 'span');
      node.className = 'chip';
      node.textContent = c.text;
      node.title = c.title;
      if (c.action) {
        node.type = 'button';
        node.addEventListener('click', c.action);
      }
      els.searchChips.appendChild(node);
    });

    if (!results.length) {
      var text;
      if (state.mode === 'text') {
        text = 'Nothing in the recognised on-screen text matched. AI descriptions may mention it — search all modes or switch to Visual.';
      } else if (state.mode === 'visual') {
        text = 'No AI descriptions or semantic matches found. The words may appear in the on-screen text — search all modes or switch to Text.';
      } else {
        text = 'Try fewer or more general words, check the spelling, or search for what was on screen or what a picture looked like.';
      }
      showSearchEmpty('No matches found', text, state.mode !== 'all');
      return;
    }

    els.searchEmpty.hidden = true;
    els.searchAllBtn.hidden = true;
    var frag = document.createDocumentFragment();
    results.forEach(function (r) { frag.appendChild(buildResult(r)); });
    els.searchResults.textContent = '';
    els.searchResults.appendChild(frag);
  }

  function runSearch() {
    var q = els.searchInput.value.trim();
    if (!q) { showTimeline(); return; }
    state.view = 'search';
    els.timelineView.hidden = true;
    els.searchView.hidden = false;
    syncDaySelection();
    renderSearchLoading();
    els.searchTitle.textContent = 'Search';
    els.searchMeta.textContent = 'Searching for “' + q + '”…';
    els.searchChips.textContent = '';

    var reqId = ++state.searchReq;
    var params = new URLSearchParams();
    params.set('q', q);
    params.set('mode', state.mode);
    params.set('limit', '60');

    api('/api/search?' + params.toString()).then(function (data) {
      if (reqId !== state.searchReq || state.view !== 'search') return;
      state.lastSearchQ = q;
      state.lastSearchMode = state.mode;
      state.searchResults = (data && data.results) || [];
      renderSearch(data || {});
    }).catch(function (e) {
      if (reqId !== state.searchReq || state.view !== 'search') return;
      state.searchResults = [];
      els.searchMeta.textContent = '';
      els.searchChips.textContent = '';
      showSearchEmpty('Search failed', (e && e.message) || 'The daemon did not respond.', false);
    });
  }

  function clearSearchInput() {
    els.searchInput.value = '';
    els.searchClear.hidden = true;
    state.searchTimer && clearTimeout(state.searchTimer);
  }

  function showTimeline() {
    state.searchReq += 1; // cancel any in-flight search
    state.view = 'timeline';
    els.searchView.hidden = true;
    els.timelineView.hidden = false;
    syncDaySelection();
    state.timelineSig = null;
    loadTimeline();
  }

  // ------------------------------------------------------------------
  // Lightbox
  // ------------------------------------------------------------------

  function setNoImage(show, text) {
    els.lbNoImage.hidden = !show;
    if (show) els.lbNoImageText.textContent = text || 'Screenshot not available.';
  }

  function renderLightboxCaptions(detail) {
    els.lbCaptions.textContent = '';
    var caps = (detail && detail.captions) || [];
    if (!caps.length) {
      var p = document.createElement('p');
      p.className = 'muted small';
      if (state.status && state.status.caption && !state.status.caption.enabled) {
        p.textContent = 'AI descriptions are turned off in this configuration.';
      } else {
        p.textContent = 'No AI description for this frame yet. Descriptions are generated automatically while you’re idle.';
      }
      els.lbCaptions.appendChild(p);
      return;
    }
    var active = (detail && detail.active_caption_model) || (state.status && state.status.caption && state.status.caption.model_name) || '';
    for (var i = 0; i < caps.length; i += 1) {
      var c = caps[i];
      var q = document.createElement('blockquote');
      q.className = 'caption';
      if (c.ts) q.title = 'Generated ' + formatDateTime(c.ts);
      var model = document.createElement('span');
      model.className = 'caption-model';
      model.textContent = c.model + (c.model === active ? ' · active' : '');
      q.appendChild(model);
      q.appendChild(document.createTextNode(c.caption || ''));
      els.lbCaptions.appendChild(q);
    }
  }

  function renderLightboxDetail(det) {
    var lb = state.lightbox;
    lb.detail = det;
    var text = (det && det.text) || '';
    if (text.trim()) {
      els.lbOcr.textContent = text;
      els.lbOcr.hidden = false;
      els.lbOcrEmpty.hidden = true;
      els.lbCopy.disabled = false;
    } else {
      els.lbOcr.textContent = '';
      els.lbOcr.hidden = true;
      els.lbOcrEmpty.textContent = det && det.text_indexed
        ? 'No text was recognised on this screen.'
        : 'No on-screen text was indexed for this frame.';
      els.lbOcrEmpty.hidden = false;
      els.lbCopy.disabled = true;
    }

    els.lbBadges.textContent = '';
    var badgeDefs = [];
    if (det && det.text_len > 0) {
      badgeDefs.push({ cls: 'badge badge-ocr', text: formatInt(det.text_len) + ' chars of text' });
    }
    if (det && det.captions && det.captions.length) {
      badgeDefs.push({ cls: 'badge badge-ai', text: 'AI described' });
    }
    if (det && !det.has_image) {
      badgeDefs.push({ cls: 'badge badge-vec', text: 'Screenshot removed' });
    }
    badgeDefs.forEach(function (b) {
      var s = document.createElement('span');
      s.className = b.cls;
      s.textContent = b.text;
      els.lbBadges.appendChild(s);
    });

    renderLightboxCaptions(det);

    if (det && det.has_image === false) {
      els.lbImage.hidden = true;
      els.lbImage.classList.add('is-broken');
      setNoImage(true, 'The screenshot is no longer available (removed by retention).');
    }
  }

  function renderLightbox() {
    var lb = state.lightbox;
    var item = lb.list[lb.index];
    if (!item) { closeLightbox(); return; }
    lb.detail = null;
    var reqId = ++lb.req;

    els.lbApp.textContent = item.app || 'Unknown app';
    els.lbTime.textContent = formatDateTime(item.ts);
    try { els.lbTime.dateTime = new Date(item.ts).toISOString(); } catch (e) { /* ignore */ }
    els.lbTitle.textContent = item.title || 'Untitled window';
    els.lbPrev.disabled = lb.index <= 0;
    els.lbNext.disabled = lb.index >= lb.list.length - 1;

    els.lbImage.classList.remove('is-broken');
    els.lbImage.hidden = true;
    els.lbImage.removeAttribute('src');
    if (item.has_image) {
      setNoImage(false, '');
      els.lbImage.onload = function () {
        if (!lb.open || lb.req !== reqId) return;
        els.lbImage.hidden = false;
        els.lbImage.classList.remove('is-broken');
        setNoImage(false, '');
      };
      els.lbImage.onerror = function () {
        if (!lb.open || lb.req !== reqId) return;
        els.lbImage.hidden = true;
        els.lbImage.classList.add('is-broken');
        setNoImage(true, 'The screenshot file is missing or was removed by retention.');
      };
      els.lbImage.src = '/api/frame/' + encodeURIComponent(item.id) + '/image';
    } else {
      els.lbImage.onload = null;
      els.lbImage.onerror = null;
      setNoImage(true, 'No screenshot is stored for this frame (it may have been removed by retention).');
    }

    els.lbBadges.textContent = '';
    els.lbOcr.textContent = '';
    els.lbOcr.hidden = true;
    els.lbCopy.disabled = true;
    els.lbOcrEmpty.textContent = 'Loading captured text…';
    els.lbOcrEmpty.hidden = false;
    els.lbCaptions.textContent = '';
    var loading = document.createElement('p');
    loading.className = 'muted small';
    loading.textContent = 'Loading…';
    els.lbCaptions.appendChild(loading);

    api('/api/frame/' + encodeURIComponent(item.id)).then(function (det) {
      if (!lb.open || lb.req !== reqId) return;
      renderLightboxDetail(det);
    }).catch(function (e) {
      if (!lb.open || lb.req !== reqId) return;
      els.lbOcrEmpty.textContent = 'Could not load frame details: ' + ((e && e.message) || 'unknown error');
      els.lbOcrEmpty.hidden = false;
      els.lbCaptions.textContent = '';
      setNoImage(true, (e && e.message) || 'Frame not found.');
      els.lbImage.hidden = true;
    });
  }

  function openLightbox(list, index) {
    if (!list || !list.length || index < 0 || index >= list.length) return;
    var lb = state.lightbox;
    if (!lb.open) lb.returnFocus = document.activeElement;
    lb.list = list;
    lb.index = index;
    lb.open = true;
    els.lightbox.hidden = false;
    document.body.classList.add('lb-open');
    renderLightbox();
    try { els.lbClose.focus({ preventScroll: true }); } catch (e) { els.lbClose.focus(); }
  }

  function closeLightbox() {
    var lb = state.lightbox;
    if (!lb.open) return;
    lb.open = false;
    lb.req += 1;
    lb.detail = null;
    els.lightbox.hidden = true;
    document.body.classList.remove('lb-open');
    els.lbImage.onload = null;
    els.lbImage.onerror = null;
    els.lbImage.removeAttribute('src');
    var back = lb.returnFocus;
    lb.returnFocus = null;
    if (back && typeof back.focus === 'function' && document.contains(back)) {
      try { back.focus({ preventScroll: true }); } catch (e) { /* ignore */ }
    }
  }

  function stepLightbox(delta) {
    var lb = state.lightbox;
    if (!lb.open) return;
    var next = lb.index + delta;
    if (next < 0 || next >= lb.list.length) return;
    lb.index = next;
    renderLightbox();
  }

  function trapLightboxFocus(e) {
    var focusables = els.lightbox.querySelectorAll('button:not([disabled])');
    if (!focusables.length) return;
    var first = focusables[0];
    var last = focusables[focusables.length - 1];
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  }

  function copyOcrText() {
    var text = els.lbOcr.textContent || '';
    if (!text) return;
    var fallback = function () {
      try {
        var ta = document.createElement('textarea');
        ta.value = text;
        ta.setAttribute('readonly', '');
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        var ok = document.execCommand('copy');
        ta.remove();
        showToast(ok ? 'Copied on-screen text' : 'Copy failed', !ok);
      } catch (e) {
        showToast('Copy is not available in this browser', true);
      }
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(function () {
        showToast('Copied on-screen text');
      }, fallback);
    } else {
      fallback();
    }
  }

  // ------------------------------------------------------------------
  // Event wiring
  // ------------------------------------------------------------------

  els.searchForm.addEventListener('submit', function (e) {
    e.preventDefault();
    clearTimeout(state.searchTimer);
    runSearch();
  });

  els.searchInput.addEventListener('input', function () {
    var val = els.searchInput.value;
    els.searchClear.hidden = val.length === 0;
    clearTimeout(state.searchTimer);
    if (!val.trim()) {
      if (state.view === 'search') showTimeline();
      return;
    }
    state.searchTimer = setTimeout(runSearch, 280);
  });

  els.searchInput.addEventListener('keydown', function (e) {
    if (e.key === 'Escape' && els.searchInput.value) {
      e.preventDefault();
      clearSearchInput();
      showTimeline();
    }
  });

  els.searchClear.addEventListener('click', function () {
    clearSearchInput();
    showTimeline();
    els.searchInput.focus();
  });

  els.modeBtns.forEach(function (b) {
    b.addEventListener('click', function () {
      var mode = b.dataset.mode || 'all';
      if (mode === state.mode) return;
      setMode(mode);
      if (state.view === 'search' && els.searchInput.value.trim()) {
        clearTimeout(state.searchTimer);
        runSearch();
      }
    });
  });

  els.searchAllBtn.addEventListener('click', function () {
    setMode('all');
    clearTimeout(state.searchTimer);
    runSearch();
  });

  els.pauseBtn.addEventListener('click', function () {
    if (!state.status) return;
    var target = state.status.paused ? '/api/resume' : '/api/pause';
    els.pauseBtn.disabled = true;
    api(target, { method: 'POST' }).then(function (st) {
      applyStatus(st);
      showToast(state.status && state.status.paused ? 'Capture paused — nothing is being recorded' : 'Capture resumed');
      if (state.view === 'timeline') loadTimeline({ silent: true });
    }).catch(function (e) {
      showToast('Could not update capture: ' + ((e && e.message) || 'error'), true);
    }).then(function () {
      els.pauseBtn.disabled = false;
    });
  });

  els.appFilter.addEventListener('change', function () {
    state.app = els.appFilter.value || '';
    state.timelineSig = null;
    if (state.view !== 'timeline') showTimeline(); else loadTimeline();
  });

  els.timelineGrid.addEventListener('click', function (e) {
    var el = e.target.closest ? e.target.closest('.card') : null;
    if (!el || !els.timelineGrid.contains(el)) return;
    var id = el.dataset.id;
    for (var i = 0; i < state.timeline.length; i += 1) {
      if (String(state.timeline[i].id) === id) { openLightbox(state.timeline, i); return; }
    }
  });

  els.timelineGrid.addEventListener('keydown', function (e) {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    var el = e.target.closest ? e.target.closest('.card') : null;
    if (!el) return;
    e.preventDefault();
    el.click();
  });

  els.searchResults.addEventListener('click', function (e) {
    var el = e.target.closest ? e.target.closest('.result') : null;
    if (!el || !els.searchResults.contains(el)) return;
    var id = el.dataset.id;
    for (var i = 0; i < state.searchResults.length; i += 1) {
      if (String(state.searchResults[i].id) === id) { openLightbox(state.searchResults, i); return; }
    }
  });

  els.searchResults.addEventListener('keydown', function (e) {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    var el = e.target.closest ? e.target.closest('.result') : null;
    if (!el) return;
    e.preventDefault();
    el.click();
  });

  els.lbClose.addEventListener('click', closeLightbox);
  els.lbPrev.addEventListener('click', function () { stepLightbox(-1); });
  els.lbNext.addEventListener('click', function () { stepLightbox(1); });
  els.lbCopy.addEventListener('click', copyOcrText);

  var backdrop = els.lightbox.querySelector('.lb-backdrop');
  if (backdrop) backdrop.addEventListener('click', closeLightbox);

  document.addEventListener('keydown', function (e) {
    var lb = state.lightbox;
    if (!lb.open) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      closeLightbox();
    } else if (e.key === 'ArrowLeft') {
      e.preventDefault();
      stepLightbox(-1);
    } else if (e.key === 'ArrowRight') {
      e.preventDefault();
      stepLightbox(1);
    } else if (e.key === 'Tab') {
      trapLightboxFocus(e);
    }
  });

  // ------------------------------------------------------------------
  // Polling & boot
  // ------------------------------------------------------------------

  function poll() {
    state.pollCount += 1;
    refreshStatus().then(function (st) {
      if (!st) return;
      if (state.pollCount % 3 === 0) {
        loadDays();
        if (state.view === 'timeline' && !state.lightbox.open) loadTimeline({ silent: true });
      }
      if (state.pollCount % 6 === 0) loadApps();
    });
  }

  document.addEventListener('visibilitychange', function () {
    if (!document.hidden) poll();
  });

  // Initial boot
  loadDays();
  loadApps();
  refreshStatus();
  loadTimeline();
  state.pollTimer = setInterval(poll, 5000);

  // Expose a tiny debug surface for troubleshooting in the console.
  window.__leanrecall = { state: state };
})();
