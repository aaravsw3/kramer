// In-page probes for kramer. Installed into an isolated JavaScript world of the
// TikTok tab (TikTok's own scripts cannot see it), it shares only the DOM.
//
// Division of labour: every question the Rust driver asks ("which video is
// first in the grid?", "is this video reposted?", "did the click register?")
// is answered here in a single Runtime.evaluate round trip, waiting on DOM
// mutations instead of polling from outside. Every click is performed by the
// driver as a trusted CDP input event at the coordinates returned here:
// TikTok ignores synthetic (untrusted) clicks on its next button and keys.
//
// What TikTok's page actually shows (measured on the live site):
//   - the repost control is a[data-e2e="video-share-repost"]; its icon is
//     yellow whether or not the video is reposted, so colour says nothing
//   - "You reposted" is [data-e2e="repost-tag"]: present while reposted
//   - a click sends POST /tiktok/v1/upvote/delete?...&item_id=<id> (removed)
//     or /upvote/publish (reposted); that response is the ground truth
//   - the history comes from GET /api/repost/item_list/?cursor=<n>, paging
//     through fixed slots: a removed repost leaves its slot empty, so after
//     many removals whole pages come back empty (with hasMore: true), and
//     when the first one does TikTok hides the Reposts tab (display:none)
//   - while a page loads, a spinner <svg> sits right after the grid
(() => {
  if (globalThis.__kramer) return;

  const ID_RE = /\/(?:video|photo)\/(\d+)/;
  const PROFILE_RE = /^\/@([^/]+)\/?$/;
  const ROW = 'data-cinema-mode-snap-row';
  const REPOST_BUTTON = '[data-e2e="video-share-repost"],[data-e2e="repost-action-tag"]';
  const REPOST_TAG = '[data-e2e="repost-tag"]';
  // Elements of the side panel that carry the shown video's URL.
  const PANEL_LINKS = '[data-e2e="browse-video-link"],a[data-e2e^="video-share-"][href]';
  // Fallback locator only: the repost icon's yellow fill, in every spelling.
  const YELLOW = '[fill="#ffc300" i],[fill="rgb(255,195,0)"],[fill="rgb(255, 195, 0)"]';
  const CLICKABLE = 'button,[role="button"],a,[data-e2e="repost-action-tag"]';
  // TikTok's chevron glyph; the "next video" button shows it rotated to point down.
  const CHEVRON = 'svg path[d^="M34.4142 22.5858"]';
  // Localised tab labels, used only when the data-e2e hook is missing.
  const REPOST_TAB_TEXT = /repost|compartid|republica/i;
  const UPVOTE_RE = /\/upvote\/(delete|publish)\b.*[?&]item_id=(\d+)/;
  const TICK_MS = 25;
  // Once the panel is up, how long the "You reposted" tag may lag behind it.
  const TAG_GRACE_MS = 400;
  // TikTok's repost history requests (see the header).
  const LIST_RE = /\/api\/repost\/item_list\//;
  // Videos posted before the cutoff in a row that mark where the history
  // passes it (newest repost first, so the rest is older still).
  const BOUNDARY_RUN = 10;
  // TikTok's loader fires when the grid's bottom comes into view, reliably
  // only on a fresh approach: loadMore() scrolls up first, waits this long.
  const APPROACH_MS = 250;
  // Largest box still treated as a button (wide enough for a text pill).
  const BUTTON_MAX_W = 320;
  const BUTTON_MAX_H = 160;

  const idOf = (s) => {
    const m = ID_RE.exec(s || '');
    return m ? m[1] : null;
  };
  const currentId = () => idOf(location.pathname);
  const shown = (el) => {
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  };

  // Resolves with the first non-undefined value of check(), re-evaluated on
  // every DOM mutation (instant reaction) plus a short tick (URL changes that
  // touch no DOM), or with undefined after ms.
  function until(check, ms) {
    return new Promise((resolve) => {
      let settled = false;
      const finish = (v) => {
        if (settled) return;
        settled = true;
        mo.disconnect();
        clearInterval(iv);
        clearTimeout(to);
        resolve(v);
      };
      const run = () => {
        if (settled) return;
        const v = check();
        if (v !== undefined) finish(v);
      };
      const mo = new MutationObserver(run);
      mo.observe(document, { subtree: true, childList: true, attributes: true });
      const iv = setInterval(run, TICK_MS);
      const to = setTimeout(() => finish(undefined), ms);
      run();
    });
  }

  // Viewport centre of el if a real click there lands on el; scrolls it into
  // view first when needed. null when something else covers it.
  function point(el) {
    let r = el.getBoundingClientRect();
    if (r.top < 0 || r.left < 0 || r.bottom > innerHeight || r.right > innerWidth) {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      r = el.getBoundingClientRect();
    }
    const x = r.left + r.width / 2;
    const y = r.top + r.height / 2;
    const hit = document.elementFromPoint(x, y);
    return hit && (el.contains(hit) || hit.contains(el)) ? { x, y } : null;
  }

  const buttonSized = (el) => {
    const r = el.getBoundingClientRect();
    return r.width <= BUTTON_MAX_W && r.height <= BUTTON_MAX_H;
  };

  // The element a click on el should target, or null when el is decoration
  // (e.g. the yellow icon inside the non-clickable "You reposted" label).
  // Targets must be button-sized: a whole video row or card is clickable
  // too, and must never pass for the repost control.
  function actionable(el) {
    const tagged = el.closest(CLICKABLE);
    if (tagged) return buttonSized(tagged) ? tagged : null;
    let n = el;
    for (let depth = 0; n && n !== document.body && depth < 5; depth++, n = n.parentElement) {
      if (!buttonSized(n)) return null;
      if (getComputedStyle(n).cursor === 'pointer') return n;
    }
    return null;
  }

  // ---- profile / reposts tab -------------------------------------------------

  function repostTab() {
    const tagged = document.querySelector('[data-e2e="repost-tab"]');
    if (tagged) return tagged;
    for (const el of document.querySelectorAll('[role="tab"]')) {
      const t = el.textContent.trim();
      if (t.length < 30 && REPOST_TAB_TEXT.test(t)) return el;
    }
    return null;
  }

  function gridLinks() {
    const list = document.querySelector('[data-e2e="user-repost-item-list"]');
    if (!list) return null;
    const seen = new Set();
    const links = [];
    for (const a of list.querySelectorAll('a[href]')) {
      const id = idOf(a.getAttribute('href'));
      if (id && !seen.has(id)) {
        seen.add(id);
        links.push(a);
      }
    }
    return links;
  }

  // The logged-in user's own profile URL, from the sidebar's Profile link.
  function myProfile() {
    const href = sideEntry('profile')?.getAttribute('href');
    if (!href) return null;
    const url = new URL(href, location.href);
    return PROFILE_RE.test(url.pathname) ? url.origin + url.pathname : null;
  }

  // Where the user is, for the driver: me = own profile URL when logged in;
  // tab = missing | unselected | selected; ready = Reposts grid with videos.
  function state() {
    // Chrome's own error page (offline, or TikTok refusing the request, e.g.
    // "Access denied / HTTP 403" from its bot protection).
    if (location.protocol === 'chrome-error:') {
      return { ready: false, error: true, say: 'TikTok did not load (blocked or offline): wait a few minutes, then reload' };
    }
    const me = myProfile();
    const m = PROFILE_RE.exec(location.pathname);
    if (!m) {
      return { ready: false, me, say: currentId() ? 'Close this video and open your profile' : 'Log in, then open your profile' };
    }
    const handle = decodeURIComponent(m[1]).toLowerCase();
    const mine = me && decodeURIComponent(PROFILE_RE.exec(new URL(me).pathname)[1]).toLowerCase();
    if (mine && mine !== handle) {
      return { ready: false, me, say: 'This is not your profile: open your own' };
    }
    const tab = repostTab();
    if (!tab) return { ready: false, me, tab: 'missing', say: 'Open the Reposts tab' };
    // In the page but display:none: TikTok's first page came back empty.
    if (!shown(tab)) return { ready: false, me, tab: 'hidden', say: 'Opening the Reposts tab' };
    if ((tab.closest('[aria-selected]') || tab).getAttribute('aria-selected') !== 'true') {
      return { ready: false, me, tab: 'unselected', say: 'Click the Reposts tab' };
    }
    const links = gridLinks();
    if (!links || !links.length) return { ready: false, me, tab: 'selected', say: 'Loading your reposts…' };
    return { ready: true, me, tab: 'selected', profile: location.origin + location.pathname, count: links.length };
  }

  function tabPoint() {
    const tab = repostTab();
    return tab && shown(tab) ? point(tab.closest('[role="tab"]') || tab) : null;
  }

  function videosTabPoint() {
    const tab = document.querySelector('[data-e2e="videos-tab"]');
    return tab && shown(tab) ? point(tab) : null;
  }

  // TikTok hides the Reposts tab whenever the first page of the history
  // comes back empty, which it does once the newest reposts are removed
  // (see the header), however many older ones remain. The tab still works,
  // so kramer un-hides it to click it. true when it is now on screen.
  function revealTab() {
    const tab = repostTab();
    if (!tab) return false;
    for (const el of new Set([tab, tab.closest('[role="tab"]') || tab])) {
      if (el.style.display === 'none') el.style.display = '';
    }
    return shown(tab);
  }

  // ---- loading the history ------------------------------------------------------

  // When the video was posted (unix seconds): TikTok ids carry it in their top 32 bits.
  const postedAt = (id) => Number(BigInt(id) >> 32n);

  // Repost history pages TikTok has fetched since kramer was installed, empty
  // or not; counted by the resource observer below.
  let listPages = 0;

  // TikTok's loading spinner (two dots, cyan #3AF2FF and red): an <svg> that
  // sits right after the grid while a page of reposts loads.
  function feedLoading() {
    const list = document.querySelector('[data-e2e="user-repost-item-list"]');
    const box = list && list.parentElement;
    return !!box && [...box.children].some((n) => n !== list && n.tagName.toLowerCase() === 'svg' && shown(n));
  }

  // The loaded history: videos in the grid, pages fetched, whether one is
  // loading now, and, given `until` (unix seconds), where the history passes
  // it: the first of BOUNDARY_RUN videos in a row posted before it. Reposts
  // are listed newest first, so from there on everything is kept (`keep`).
  function feed(until) {
    const ids = (gridLinks() || []).map((a) => idOf(a.getAttribute('href')));
    let boundary = -1;
    if (until != null) {
      for (let i = 0, run = 0; i < ids.length; i++) {
        run = postedAt(ids[i]) < until ? run + 1 : 0;
        if (run === BOUNDARY_RUN) {
          boundary = i - BOUNDARY_RUN + 1;
          break;
        }
      }
    }
    return {
      tiles: ids.length,
      pages: listPages,
      loading: feedLoading(),
      boundary,
      keep: boundary < 0 ? [] : ids.slice(boundary),
    };
  }

  // Makes TikTok load the next page of the history: scroll up two screens,
  // then all the way down, so its loader sees the grid's bottom arrive.
  async function loadMore() {
    const links = gridLinks();
    if (!links || !links.length) return false;
    const page = document.scrollingElement || document.documentElement;
    page.scrollTop = Math.max(0, page.scrollHeight - innerHeight * 2);
    await new Promise((r) => setTimeout(r, APPROACH_MS));
    scrollToBottom(links[links.length - 1]);
    return true;
  }

  // The sidebar's For You or Profile entry: hopping For You -> Profile gives
  // a fresh history from the top, all in-page (no reload). Found by data-e2e
  // hook (live: <a data-e2e="nav-foryou"
  // href="/">, <a data-e2e="nav-profile" href="/@me">), else by the TUX label
  // text, else (For You) by its house icon. TikTok can render an entry more
  // than once (collapsed and expanded sidebar): the first visible one wins.
  const HOME_ICON = 'svg path[d^="M23.05 7.84a1.5 1.5"]';
  function sideEntry(kind) {
    const labelled = (text) =>
      [...document.querySelectorAll('.TUXButton-label')].filter((l) => l.textContent.trim() === text);
    const found =
      kind === 'foryou'
        ? [
            ...document.querySelectorAll('[data-e2e="nav-foryou"]'),
            ...labelled('For You'),
            ...document.querySelectorAll(HOME_ICON),
          ]
        : [...document.querySelectorAll('[data-e2e="nav-profile"]'), ...labelled('Profile')];
    const entries = found.map((el) => el.closest('a') || el.closest('button,[role="button"]') || el);
    return entries.find(shown) || null;
  }
  function navPoint(kind) {
    const el = sideEntry(kind);
    return el ? point(el) : null;
  }

  // Resolves true once the page has left the profile (For You is showing).
  const awaitOffProfile = (ms) =>
    until(() => (PROFILE_RE.test(location.pathname) ? undefined : true), ms).then((v) => v === true);

  // First grid video (newest repost first) whose id is not in done. The
  // driver loads the history first (feed, loadMore), so nothing scrolls here.
  function firstPending(done) {
    const skip = new Set(done);
    const links = gridLinks();
    if (!links) return { state: 'nogrid' };
    const a = links.find((l) => !skip.has(idOf(l.getAttribute('href'))));
    if (!a) return { state: 'empty' };
    const p = point(shown(a) ? a : a.firstElementChild || a);
    return p ? { state: 'found', id: idOf(a.getAttribute('href')), ...p } : { state: 'covered' };
  }

  // Scrolls the page, and any scrollable box holding the grid, all the way down.
  function scrollToBottom(last) {
    last.scrollIntoView({ block: 'end', behavior: 'instant' });
    for (let n = last.parentElement; n && n !== document.documentElement; n = n.parentElement) {
      if (n.scrollHeight > n.clientHeight && /auto|scroll/.test(getComputedStyle(n).overflowY)) {
        n.scrollTop = n.scrollHeight;
      }
    }
    const page = document.scrollingElement || document.documentElement;
    page.scrollTop = page.scrollHeight;
  }

  // ---- video viewer ----------------------------------------------------------

  function viewerRoot() {
    const modals = document.querySelectorAll('[aria-modal="true"]');
    for (const m of modals) if (m.querySelector(`[${ROW}],[data-e2e="cinema-mode-exit"]`)) return m;
    return modals.length === 1 ? modals[0] : null;
  }

  // Everything known about video `id` right now:
  //   moved:     the viewer shows another video
  //   ready:     its row (if the viewer uses rows) is mounted and the side
  //              panel shows this video (not the previous one still fading out)
  //   btn:       the single repost control, if any
  //   reposted:  the "You reposted" tag is shown
  //   ambiguous: more than one candidate control; never guess which to click
  // Neighbouring rows are mounted too and may carry their own tags, so
  // anything inside a row that is not ours is excluded.
  function probe(id) {
    if (currentId() !== id) return { moved: true };
    let mine = null;
    let mineCount = 0;
    const rows = document.querySelectorAll(`[${ROW}]`);
    for (const r of rows) {
      if (r.getAttribute(ROW) === id) {
        mine = r;
        mineCount++;
      }
    }
    if (rows.length && !mine) return { ready: false };
    if (mineCount > 1) return { ready: true, ambiguous: true };
    const root = viewerRoot() || document.body;
    const ours = (el) => {
      const row = el.closest(`[${ROW}]`);
      return !row || row === mine;
    };

    const links = [...root.querySelectorAll(PANEL_LINKS)].filter(ours);
    const text = (el) => el.getAttribute('href') || el.textContent || '';
    if (links.length && !links.some((el) => text(el).includes(id))) return { ready: false };

    const found = new Set();
    for (const el of root.querySelectorAll(REPOST_BUTTON)) {
      if (ours(el) && shown(el)) found.add(el);
    }
    if (!found.size) {
      for (const el of root.querySelectorAll(YELLOW)) {
        const target = ours(el) && actionable(el.closest('svg') || el);
        if (target && shown(target)) found.add(target);
      }
    }
    // A control nested in another candidate is the same control.
    const btns = [...found].filter((b) => ![...found].some((o) => o !== b && o.contains(b)));
    const reposted = [...root.querySelectorAll(REPOST_TAG)].some(ours);
    return { ready: true, btn: btns.length === 1 ? btns[0] : null, ambiguous: btns.length > 1, reposted };
  }

  const awaitItem = (id, ms) =>
    until(() => (currentId() === id && probe(id).ready ? true : undefined), ms).then((v) => v === true);

  // Waits until video id's panel is up and says whether it is reposted.
  // state: reposted (+x,y: where to click) | none (not reposted) |
  //        nobutton | ambiguous | covered | moved | notready
  async function awaitRepost(id, ms) {
    let readySince = 0;
    const p = await until(() => {
      const p = probe(id);
      if (p.moved || (p.btn && p.reposted)) return p;
      if (p.ready && p.btn) {
        readySince ||= performance.now();
        if (performance.now() - readySince >= TAG_GRACE_MS) return p;
      } else {
        readySince = 0;
      }
      return undefined;
    }, ms);
    if (p && p.moved) return { state: 'moved' };
    if (p && !p.reposted) return { state: 'none' };
    if (p) {
      const at = point(p.btn);
      return at ? { state: 'reposted', ...at } : { state: 'covered' };
    }
    const last = probe(id);
    if (last.moved) return { state: 'moved' };
    if (last.ambiguous) return { state: 'ambiguous' };
    return { state: last.ready ? 'nobutton' : 'notready' };
  }

  // After the click on video id's repost control:
  //   'sent'      TikTok answered the delete for this video
  //   'published' TikTok answered a publish: the video was NOT the user's
  //               repost (another account's label) and the click reposted it
  //   'ack'       the page dropped the "reposted" tag (optimistic UI)
  //   'moved'     the viewer left the video
  //   'timeout'   nothing happened: the click was swallowed, clicking again
  //               is safe
  // A flipped label alone is not an acknowledgement: it flips both ways.
  const awaitAck = (id, ms) =>
    until(() => {
      const v = verdicts.get(id);
      if (v) return v.kind === 'publish' ? 'published' : 'sent';
      const p = probe(id);
      if (p.moved) return 'moved';
      return p.ready && !p.reposted ? 'ack' : undefined;
    }, ms).then((v) => v || 'timeout');

  // TikTok's own repost requests, as the browser saw them: item_id ->
  // { kind: 'delete' | 'publish', status }. A PerformanceObserver still sees
  // requests after TikTok fills the 250-entry resource timing buffer. Only
  // requests completed after install count: older ones are not kramer's.
  // (Chrome reports a fetch here once its reply has been read, which
  // TikTok's app always does.)
  const verdicts = new Map();
  new PerformanceObserver((list) => {
    for (const e of list.getEntries()) {
      if (LIST_RE.test(e.name)) listPages++;
      const m = UPVOTE_RE.exec(e.name);
      if (m) verdicts.set(m[2], { kind: m[1], status: e.responseStatus || 0 });
    }
  }).observe({ type: 'resource' });

  // Completed repost requests since the last call: [{ id, kind, status }].
  function drain() {
    const out = [...verdicts].map(([id, v]) => ({ id, ...v }));
    verdicts.clear();
    return out;
  }

  // Drops video id's recorded answer (before clicking it a second time).
  function forget(id) {
    verdicts.delete(id);
  }

  // Net rotation (degrees, 0..360) applied to el by its own and its
  // ancestors' transforms, up to and including `stop`.
  function rotation(el, stop) {
    let deg = 0;
    const end = stop.parentElement;
    for (let n = el; n && n !== end; n = n.parentElement) {
      const cs = getComputedStyle(n);
      const m = /matrix(?:3d)?\(([^,]+),\s*([^,]+)/.exec(cs.transform);
      if (m) deg += (Math.atan2(+m[2], +m[1]) * 180) / Math.PI;
      const r = /(-?[\d.]+)deg/.exec(cs.rotate);
      if (r) deg += +r[1];
    }
    return ((deg % 360) + 360) % 360;
  }

  // The "next video" button: the chevron rotated to point down. Photo
  // carousels use the same glyph pointing left/right; those never qualify.
  // state: next (+x,y) | end (only a disabled down chevron: last video) | unknown
  function nextPoint() {
    const root = viewerRoot() || document;
    const enabled = new Set();
    let disabled = false;
    for (const path of root.querySelectorAll(CHEVRON)) {
      const svg = path.closest('svg');
      const btn = svg.closest('button,[role="button"]') || svg;
      if (!shown(btn)) continue;
      const deg = rotation(svg, btn);
      if (deg < 45 || deg > 135) continue;
      if (btn.disabled || btn.getAttribute('aria-disabled') === 'true') disabled = true;
      else enabled.add(btn);
    }
    if (enabled.size === 1) {
      const at = point([...enabled][0]);
      if (at) return { state: 'next', ...at };
    }
    return { state: !enabled.size && disabled ? 'end' : 'unknown' };
  }

  const awaitIdChange = (from, ms) =>
    until(() => {
      const id = currentId();
      return id && id !== from ? id : undefined;
    }, ms).then((v) => v || null);

  // The viewer's close control (the X), if one is recognisable.
  function closePoint() {
    const root = viewerRoot() || document;
    const el =
      root.querySelector('[data-e2e="browse-close"],[data-e2e="cinema-mode-exit"]') ||
      [...root.querySelectorAll('button,[role="button"]')].find((b) =>
        /close|cerrar|fermer|schlie|chiudi|fechar/i.test(b.getAttribute('aria-label') || '')
      );
    return el && shown(el) ? point(el) : null;
  }

  // Resolves true once the viewer is closed and the profile is showing. The
  // grid itself may be empty by then (everything removed); whether more
  // reposts exist is firstPending's call.
  const awaitProfile = (ms) =>
    until(() => (PROFILE_RE.test(location.pathname) ? true : undefined), ms).then((v) => v === true);

  // ---- status button -----------------------------------------------------------

  let host = null;
  let label = null;
  let button = null;
  let clicks = 0;

  // Renders the floating status button and returns how many times it was
  // clicked since the previous call.
  // Built with createElement/textContent only: TikTok may enforce Trusted
  // Types, under which innerHTML assignments throw.
  function ui(kind, text) {
    if (!host || !host.isConnected) {
      host = document.createElement('kramer-status');
      host.style.cssText = 'all:initial;position:fixed;left:16px;bottom:16px;z-index:2147483647';
      const root = host.attachShadow({ mode: 'closed' });
      const style = document.createElement('style');
      style.textContent = `
        button{all:initial;display:flex;align-items:center;gap:8px;padding:10px 16px;border-radius:999px;
          font:600 13px/1.2 system-ui,-apple-system,'Segoe UI',sans-serif;color:#fff;cursor:pointer;
          box-shadow:0 4px 18px rgba(0,0,0,.45);background:#3f3f46}
        button:focus-visible{outline:2px solid #fff;outline-offset:2px}
        i{width:9px;height:9px;border-radius:50%;background:currentColor}
        .active{background:#16a34a}.active i{animation:p 1s infinite}
        .paused{background:#d97706}.done{background:#2563eb}.error{background:#dc2626}
        @keyframes p{50%{opacity:.3}}`;
      button = document.createElement('button');
      button.type = 'button';
      button.setAttribute('aria-live', 'polite');
      label = document.createElement('span');
      button.append(document.createElement('i'), label);
      root.append(style, button);
      button.addEventListener('click', (e) => {
        e.stopPropagation();
        clicks++;
      });
      document.documentElement.appendChild(host);
    }
    button.className = kind;
    label.textContent = text;
    const n = clicks;
    clicks = 0;
    return n;
  }

  globalThis.__kramer = {
    state,
    tabPoint,
    videosTabPoint,
    revealTab,
    feed,
    loadMore,
    navPoint,
    awaitOffProfile,
    firstPending,
    awaitItem,
    awaitRepost,
    awaitAck,
    drain,
    forget,
    nextPoint,
    awaitIdChange,
    closePoint,
    awaitProfile,
    ui,
  };
})();
