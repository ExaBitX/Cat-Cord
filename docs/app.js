(() => {
  const grid = document.getElementById('plugin-grid');
  const search = document.getElementById('plugin-search');
  const filters = Array.from(document.querySelectorAll('.filter'));
  const statTotal = document.getElementById('stat-total');
  const statAvailable = document.getElementById('stat-available');
  const statPlanned = document.getElementById('stat-planned');
  let plugins = [];
  let activeFilter = 'all';

  function esc(s) {
    return String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
  }

  function matches(p) {
    const q = search.value.trim().toLowerCase();
    const hay = [p.name, p.description, ...(p.tags||[]), p.source || '', p.status || ''].join(' ').toLowerCase();
    const qok = !q || hay.includes(q);
    const fok = activeFilter === 'all'
      || (activeFilter === 'ported' ? !!p.portedFrom : p.status === activeFilter);
    return qok && fok;
  }

  function render() {
    const list = plugins.filter(matches);
    if (!list.length) {
      grid.innerHTML = '<div class="empty">No plugins match that filter.</div>';
      return;
    }
    grid.innerHTML = list.map(p => {
      const status = p.status || 'planned';
      const tags = (p.tags || []).slice(0, 3).map(t => `<span class="tag">${esc(t)}</span>`).join('');
      const src = p.portedFrom ? `<span class="tag">from ${esc(p.portedFrom)}</span>` : '';
      const cat = p.category ? `<span class="tag">${esc(p.category)}</span>` : '';
      const name = p.sourceUrl
        ? `<a class="plugin-name" href="${esc(p.sourceUrl)}" target="_blank" rel="noreferrer">${esc(p.name)}</a>`
        : `<h3 class="plugin-name">${esc(p.name)}</h3>`;
      return `
        <article class="plugin-card">
          <div class="plugin-top">
            ${name}
            <span class="badge ${esc(status)}">${esc(status)}</span>
          </div>
          <p class="plugin-desc">${esc(p.description || '')}</p>
          <div class="plugin-meta">${cat}${src}${tags}</div>
        </article>`;
    }).join('');
  }

  function setStats() {
    statTotal.textContent = plugins.length;
    statAvailable.textContent = plugins.filter(p => p.status === 'available').length;
    statPlanned.textContent = plugins.filter(p => p.status === 'planned').length;
  }

  async function load() {
    try {
      const res = await fetch('plugins.json', { cache: 'no-store' });
      if (!res.ok) throw new Error('HTTP ' + res.status);
      plugins = await res.json();
    } catch (e) {
      grid.innerHTML = '<div class="empty">Could not load plugins.json.</div>';
      console.error(e);
      return;
    }
    setStats();
    render();
  }

  search.addEventListener('input', render);
  filters.forEach(btn => btn.addEventListener('click', () => {
    filters.forEach(b => b.classList.remove('active'));
    btn.classList.add('active');
    activeFilter = btn.dataset.filter;
    render();
  }));

  document.querySelectorAll('[data-copy]').forEach(btn => {
    btn.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(btn.dataset.copy);
        const old = btn.textContent;
        btn.textContent = 'Copied!';
        setTimeout(() => btn.textContent = old, 1200);
      } catch (_) {}
    });
  });

  load();
})();
