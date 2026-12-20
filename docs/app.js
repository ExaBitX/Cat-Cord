(() => {
  const grid = document.getElementById('plugin-grid');
  const search = document.getElementById('plugin-search');
  const countEl = document.getElementById('plugin-count');
  const filters = Array.from(document.querySelectorAll('.filter'));
  const statEls = {
    total: document.getElementById('stat-total'),
    available: document.getElementById('stat-available'),
    partial: document.getElementById('stat-partial'),
    planned: document.getElementById('stat-planned'),
    na: document.getElementById('stat-na'),
  };
  const STATUSES = ['available', 'partial', 'planned', 'not-applicable'];
  let plugins = [];
  let activeFilter = 'usable';

  function esc(s) {
    return String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  }

  // Unknown or missing statuses are treated as planned everywhere.
  function statusOf(p) {
    return STATUSES.includes(p.status) ? p.status : 'planned';
  }

  // Only https/http links are rendered as anchors.
  function safeUrl(u) {
    try {
      const x = new URL(u, location.href);
      return (x.protocol === 'https:' || x.protocol === 'http:') ? x.href : null;
    } catch (_) {
      return null;
    }
  }

  function haystack(p) {
    return [p.name, p.description, p.category, p.status, p.source, p.portedFrom, ...(p.tags || [])]
      .join(' ').toLowerCase().replace(/[-_/]+/g, ' ');
  }

  function matches(p) {
    const terms = search.value.toLowerCase().replace(/[-_/]+/g, ' ').split(/\s+/).filter(Boolean);
    const hay = haystack(p);
    const qok = terms.every(t => hay.includes(t));
    // "Usable" hides the web-client-only entries by default; "All"
    // shows everything and "N/A" shows only them.
    const fok = activeFilter === 'all' ? true
      : activeFilter === 'usable' ? statusOf(p) !== 'not-applicable'
      : activeFilter === 'equicord' ? !!p.portedFrom
      : statusOf(p) === activeFilter;
    return qok && fok;
  }

  function render() {
    const list = plugins.filter(matches);
    if (countEl) countEl.textContent = `${list.length} of ${plugins.length} plugins shown`;
    if (!list.length) {
      grid.innerHTML = '<div class="empty">No plugins match that filter.</div>';
      return;
    }
    grid.innerHTML = list.map(p => {
      const status = statusOf(p);
      const tags = (p.tags || []).slice(0, 3).map(t => `<span class="tag">${esc(t)}</span>`).join('');
      const src = p.portedFrom ? `<span class="tag">from ${esc(p.portedFrom)}</span>` : '';
      const cat = p.category ? `<span class="tag">${esc(p.category)}</span>` : '';
      const url = p.sourceUrl ? safeUrl(p.sourceUrl) : null;
      const name = url
        ? `<a href="${esc(url)}" target="_blank" rel="noreferrer">${esc(p.name)}</a>`
        : esc(p.name);
      const title = p.notes ? ` title="${esc(p.notes)}"` : '';
      const cmd = p.mechanism === 'prefs'
        ? `<button class="copy-cmd" data-copy="catcord-patch --apply-pref-plugin ${esc(p.id)}" title="Copy command">$ catcord-patch --apply-pref-plugin ${esc(p.id)}</button>`
        : '';
      return `
        <article class="plugin-card"${title}>
          <div class="plugin-top">
            <h3 class="plugin-name">${name}</h3>
            <span class="badge ${esc(status)}">${esc(status)}</span>
          </div>
          <p class="plugin-desc">${esc(p.description || '')}</p>
          <div class="plugin-meta">${cat}${src}${tags}</div>
          ${cmd}
        </article>`;
    }).join('');
  }

  function setStats() {
    const n = s => plugins.filter(p => statusOf(p) === s).length;
    if (statEls.total) statEls.total.textContent = plugins.length;
    if (statEls.available) statEls.available.textContent = n('available');
    if (statEls.partial) statEls.partial.textContent = n('partial');
    if (statEls.planned) statEls.planned.textContent = n('planned');
    if (statEls.na) statEls.na.textContent = n('not-applicable');
  }

  async function load() {
    try {
      const res = await fetch('plugins.json', { cache: 'no-cache' });
      if (!res.ok) throw new Error('HTTP ' + res.status);
      const data = await res.json();
      if (!Array.isArray(data)) throw new Error('catalog is not an array');
      plugins = data;
      setStats();
      render();
    } catch (e) {
      grid.innerHTML = '<div class="empty">Could not load plugins.json.</div>';
      console.error(e);
    }
  }

  search.addEventListener('input', render);
  filters.forEach(btn => btn.addEventListener('click', () => {
    filters.forEach(b => {
      b.classList.remove('active');
      b.setAttribute('aria-pressed', 'false');
    });
    btn.classList.add('active');
    btn.setAttribute('aria-pressed', 'true');
    activeFilter = btn.dataset.filter;
    render();
  }));

  // Cards are re-rendered, so their copy buttons are handled by delegation.
  grid.addEventListener('click', async e => {
    const btn = e.target.closest('.copy-cmd');
    if (!btn) return;
    try {
      await navigator.clipboard.writeText(btn.dataset.copy);
      const old = btn.textContent;
      btn.textContent = 'copied!';
      setTimeout(() => { btn.textContent = old; }, 1200);
    } catch (_) {}
  });

  document.querySelectorAll('[data-copy]').forEach(btn => {
    btn.addEventListener('click', async () => {
      btn.dataset.label = btn.dataset.label || btn.textContent;
      clearTimeout(btn._copyTimer);
      try {
        await navigator.clipboard.writeText(btn.dataset.copy);
        btn.textContent = 'Copied!';
      } catch (_) {
        btn.textContent = 'Copy failed';
      }
      btn._copyTimer = setTimeout(() => { btn.textContent = btn.dataset.label; }, 1200);
    });
  });

  load();
})();
