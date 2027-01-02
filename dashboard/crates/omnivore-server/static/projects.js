(function () {
  'use strict';

  var PINNED_KEY = 'omnivore-pinned';
  var activeTag = null;

  function getPinned() {
    try {
      var parsed = JSON.parse(localStorage.getItem(PINNED_KEY));
      if (!Array.isArray(parsed)) return [];
      return parsed.filter(function (v) {
        return typeof v === 'string' && v.length > 0;
      });
    } catch (e) {
      return [];
    }
  }

  function savePinned(pins) {
    try {
      localStorage.setItem(PINNED_KEY, JSON.stringify(pins));
    } catch (e) {}
  }

  function applyPins() {
    var pins = getPinned();
    var container = document.getElementById('project-list');
    if (!container) return;
    var entries = Array.from(container.querySelectorAll('.project-entry'));
    entries.forEach(function (el) {
      var btn = el.querySelector('.pin-btn');
      var id = btn ? btn.dataset.project : null;
      var pinned = Boolean(id && pins.indexOf(id) >= 0);
      if (btn) {
        btn.classList.toggle('pinned', pinned);
        btn.setAttribute('aria-pressed', pinned ? 'true' : 'false');
      }
    });
    var pinnedList = entries.filter(function (el) {
      var btn = el.querySelector('.pin-btn');
      return btn && pins.indexOf(btn.dataset.project) >= 0;
    });
    var unpinnedList = entries.filter(function (el) {
      var btn = el.querySelector('.pin-btn');
      return !btn || pins.indexOf(btn.dataset.project) < 0;
    });
    pinnedList.concat(unpinnedList).forEach(function (el) {
      container.appendChild(el);
    });
  }

  var projectList = document.getElementById('project-list');
  if (projectList) {
    projectList.addEventListener('click', function (e) {
      var btn = e.target && e.target.closest ? e.target.closest('.pin-btn') : null;
      if (!btn) return;
      e.preventDefault();
      e.stopPropagation();
      var id = btn.dataset.project;
      if (!id) return;
      var pins = getPinned();
      var idx = pins.indexOf(id);
      if (idx >= 0) {
        pins.splice(idx, 1);
      } else {
        pins.push(id);
      }
      savePinned(pins);
      applyPins();
    });
    applyPins();
  }

  // Sparkline rendering (flat lines centered vertically, non-finite values filtered)
  document.querySelectorAll('.sparkline').forEach(function (svg) {
    var raw = svg.dataset.values;
    if (!raw) return;
    var vals = raw
      .split(',')
      .map(Number)
      .filter(function (n) {
        return Number.isFinite(n);
      });
    if (vals.length < 2) return;
    var w = 240;
    var h = 48;
    var pad = 4;
    var min = Math.min.apply(null, vals);
    var max = Math.max.apply(null, vals);
    var range = max - min;
    var points = vals
      .map(function (v, i) {
        var x = pad + (i / (vals.length - 1)) * (w - pad * 2);
        var y =
          range === 0
            ? h / 2
            : pad + (1 - (v - min) / range) * (h - pad * 2);
        return x.toFixed(1) + ',' + y.toFixed(1);
      })
      .join(' ');
    var line = document.createElementNS('http://www.w3.org/2000/svg', 'polyline');
    line.setAttribute('points', points);
    line.setAttribute('fill', 'none');
    line.setAttribute('stroke', 'var(--accent)');
    line.setAttribute('stroke-width', '1.5');
    line.setAttribute('stroke-linecap', 'round');
    line.setAttribute('stroke-linejoin', 'round');
    svg.appendChild(line);
  });

  function updateTagBtns() {
    document.querySelectorAll('.tag-filter-btn').forEach(function (btn) {
      var isAll = !btn.dataset.tag;
      var active = isAll ? !activeTag : btn.dataset.tag === activeTag;
      btn.classList.toggle('active', active);
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    });
  }

  function applyFilters() {
    var searchInput = document.getElementById('project-search');
    var query = searchInput ? searchInput.value.toLowerCase().trim() : '';
    var entries = document.querySelectorAll('.project-entry');
    var clearBtn = document.querySelector('.project-search-clear');
    var visible = 0;
    if (clearBtn) clearBtn.style.display = query ? 'block' : 'none';
    entries.forEach(function (el) {
      var name = el.dataset.name || '';
      var id = el.dataset.id || '';
      var tags = el.dataset.tags || '';
      var textMatch = !query || name.indexOf(query) !== -1 || id.indexOf(query) !== -1;
      var tagMatch =
        !activeTag ||
        (tags &&
          tags.split(',').some(function (t) {
            return t.trim() === activeTag;
          }));
      var show = Boolean(textMatch && tagMatch);
      el.style.display = show ? '' : 'none';
      if (show) visible++;
    });
    var noMatch = document.getElementById('no-match-msg');
    if (noMatch) {
      noMatch.style.display = (query || activeTag) && visible === 0 ? '' : 'none';
    }
  }

  // Tag filter bar (uses null-prototype map to avoid prototype-key collisions)
  (function buildTagBar() {
    var entries = document.querySelectorAll('.project-entry');
    var tagSet = Object.create(null);
    entries.forEach(function (el) {
      var tags = el.dataset.tags;
      if (tags) {
        tags.split(',').forEach(function (t) {
          t = t.trim();
          if (t) tagSet[t] = true;
        });
      }
    });
    var tags = Object.keys(tagSet).sort();
    if (tags.length === 0) return;
    var bar = document.getElementById('tag-filter-bar');
    if (!bar) return;
    bar.style.display = '';

    var allBtn = document.createElement('button');
    allBtn.type = 'button';
    allBtn.className = 'tag-filter-btn active';
    allBtn.setAttribute('aria-pressed', 'true');
    allBtn.textContent = 'All';
    allBtn.addEventListener('click', function () {
      activeTag = null;
      applyFilters();
      updateTagBtns();
    });
    bar.appendChild(allBtn);

    tags.forEach(function (tag) {
      var btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'tag-filter-btn';
      btn.setAttribute('aria-pressed', 'false');
      btn.textContent = tag;
      btn.dataset.tag = tag;
      btn.addEventListener('click', function () {
        activeTag = activeTag === tag ? null : tag;
        applyFilters();
        updateTagBtns();
      });
      bar.appendChild(btn);
    });
  })();

  var searchInput = document.getElementById('project-search');
  if (searchInput) {
    searchInput.addEventListener('input', applyFilters);
  }
  var clearBtn = document.querySelector('.project-search-clear');
  if (clearBtn) {
    clearBtn.addEventListener('click', function () {
      if (searchInput) searchInput.value = '';
      activeTag = null;
      updateTagBtns();
      applyFilters();
      if (searchInput) searchInput.focus();
    });
  }
})();
