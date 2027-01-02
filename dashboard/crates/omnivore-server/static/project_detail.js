(function () {
  'use strict';

  // -- Export modal (accessible open/close/Escape + focus restore) --
  var lastModalTrigger = null;

  function openModal(modal, trigger) {
    if (!modal) return;
    lastModalTrigger = trigger || document.activeElement;
    modal.style.display = 'flex';
    var focusTarget = modal.querySelector('select, input, button:not(.modal-close)');
    if (focusTarget && focusTarget.focus) {
      focusTarget.focus();
    }
  }

  function closeModal(modal) {
    if (!modal || modal.style.display === 'none') return;
    modal.style.display = 'none';
    if (lastModalTrigger && lastModalTrigger.focus) {
      lastModalTrigger.focus();
      lastModalTrigger = null;
    }
  }

  document.addEventListener('click', function (e) {
    var openBtn = e.target && e.target.closest ? e.target.closest('[data-modal-open]') : null;
    if (openBtn) {
      var modalId = openBtn.getAttribute('data-modal-open');
      openModal(document.getElementById(modalId), openBtn);
      return;
    }
    var closeBtn = e.target && e.target.closest ? e.target.closest('[data-modal-close]') : null;
    if (closeBtn) {
      closeModal(closeBtn.closest('.modal-overlay'));
      return;
    }
    if (e.target && e.target.classList && e.target.classList.contains('modal-overlay')) {
      closeModal(e.target);
    }
  });

  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') {
      document.querySelectorAll('.modal-overlay').forEach(function (m) {
        if (m.style.display !== 'none') closeModal(m);
      });
      return;
    }
    if (e.key === 'Tab') {
      var openModalEl = null;
      var overlays = document.querySelectorAll('.modal-overlay');
      for (var i = 0; i < overlays.length; i++) {
        if (overlays[i].style.display !== 'none') {
          openModalEl = overlays[i];
          break;
        }
      }
      if (!openModalEl) return;
      var focusables = Array.from(
        openModalEl.querySelectorAll(
          'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'
        )
      ).filter(function (el) {
        return el.offsetParent !== null;
      });
      if (focusables.length === 0) return;
      var first = focusables[0];
      var last = focusables[focusables.length - 1];
      if (e.shiftKey) {
        if (document.activeElement === first || !openModalEl.contains(document.activeElement)) {
          e.preventDefault();
          last.focus();
        }
      } else if (document.activeElement === last || !openModalEl.contains(document.activeElement)) {
        e.preventDefault();
        first.focus();
      }
    }
  });

  function updateBaseline() {
    var currentSel = document.getElementById('current');
    var baselineSel = document.getElementById('baseline');
    if (!currentSel || !baselineSel) return;
    var currentIdx = currentSel.selectedIndex;
    var currentDataIdx =
      currentIdx === 0
        ? 0
        : parseInt(currentSel.options[currentIdx].getAttribute('data-idx'), 10);
    var prevValue = baselineSel.value;
    baselineSel.value = '';
    for (var i = 1; i < baselineSel.options.length; i++) {
      var opt = baselineSel.options[i];
      var idx = parseInt(opt.getAttribute('data-idx'), 10);
      if (idx > currentDataIdx) {
        opt.style.display = '';
        opt.disabled = false;
      } else {
        opt.style.display = 'none';
        opt.disabled = true;
      }
    }
    if (prevValue) {
      for (var j = 1; j < baselineSel.options.length; j++) {
        var o = baselineSel.options[j];
        if (!o.disabled && o.value === prevValue) {
          baselineSel.value = prevValue;
          break;
        }
      }
    }
  }

  var currentSel = document.getElementById('current');
  if (currentSel) {
    currentSel.addEventListener('change', updateBaseline);
    updateBaseline();
  }

  // -- File tree expand/collapse, search, and sorting --
  function childRows(scope, dirId) {
    var rows = scope.querySelectorAll('tbody tr[data-parent]');
    var out = [];
    for (var i = 0; i < rows.length; i++) {
      if (rows[i].getAttribute('data-parent') === dirId) out.push(rows[i]);
    }
    return out;
  }

  function setDirExpanded(row, expanded) {
    var arrow = row.querySelector('.tree-arrow');
    if (arrow) arrow.classList.toggle('open', expanded);
    var btn = row.querySelector('.tree-dir-btn');
    if (btn) btn.setAttribute('aria-expanded', expanded ? 'true' : 'false');
  }

  function isFilterActive(scope) {
    if (!scope || !scope.closest) return false;
    var breakdown = scope.closest('.file-breakdown');
    var input = breakdown ? breakdown.querySelector('.file-search') : null;
    return !!(input && input.value.trim());
  }

  function expandDir(dirId, scope) {
    var container = scope || document;
    var filtering = isFilterActive(container);
    var rows = childRows(container, dirId);
    for (var i = 0; i < rows.length; i++) {
      if (filtering && rows[i].getAttribute('data-filter-matched') !== '1') {
        rows[i].style.display = 'none';
      } else {
        rows[i].style.display = '';
      }
    }
  }

  function collapseDir(dirId, scope) {
    var container = scope || document;
    var rows = childRows(container, dirId);
    for (var i = 0; i < rows.length; i++) {
      rows[i].style.display = 'none';
      var subDirId = rows[i].getAttribute('data-dir');
      if (subDirId) {
        setDirExpanded(rows[i], false);
        collapseDir(subDirId, container);
      }
    }
  }

  function toggleDir(row) {
    var dirId = row.getAttribute('data-dir');
    if (dirId === null) return;
    var scope = row.closest('table') || document;
    var arrow = row.querySelector('.tree-arrow');
    var isOpen = arrow && arrow.classList.contains('open');
    if (isOpen) {
      setDirExpanded(row, false);
      collapseDir(dirId, scope);
    } else {
      setDirExpanded(row, true);
      expandDir(dirId, scope);
    }
  }

  // Stamp original DOM order and auto-expand top-level directories
  (function initFileTrees() {
    var tables = document.querySelectorAll('.file-tree-table');
    for (var t = 0; t < tables.length; t++) {
      var rows = tables[t].querySelectorAll('tbody tr');
      for (var r = 0; r < rows.length; r++) {
        rows[r].setAttribute('data-orig-idx', String(r));
      }
    }
    var topDirs = document.querySelectorAll('tr.tree-dir[data-depth="0"]');
    for (var i = 0; i < topDirs.length; i++) {
      var dirId = topDirs[i].getAttribute('data-dir');
      setDirExpanded(topDirs[i], true);
      expandDir(dirId, topDirs[i].closest('table') || document);
    }
  })();

  function collectParents(row, byDir, parentSet) {
    var parentId = row.getAttribute('data-parent');
    while (parentId) {
      if (parentSet[parentId]) break;
      parentSet[parentId] = true;
      var parentRow = byDir[parentId];
      if (!parentRow) break;
      parentId = parentRow.getAttribute('data-parent');
    }
  }

  function clearSortIndicators(table) {
    var allTh = table.querySelectorAll('.sortable-th');
    for (var i = 0; i < allTh.length; i++) {
      allTh[i].removeAttribute('data-sort');
      allTh[i].setAttribute('aria-sort', 'none');
      var ind = allTh[i].querySelector('.sort-indicator');
      if (ind) ind.textContent = '';
    }
  }

  function restoreTree(table) {
    var tbody = table.querySelector('tbody');
    var rows = Array.from(tbody.querySelectorAll('tr'));
    rows.sort(function (a, b) {
      var ia = parseInt(a.getAttribute('data-orig-idx'), 10) || 0;
      var ib = parseInt(b.getAttribute('data-orig-idx'), 10) || 0;
      return ia - ib;
    });

    for (var i = 0; i < rows.length; i++) {
      var row = rows[i];
      row.removeAttribute('data-filter-matched');
      var depth = parseInt(row.getAttribute('data-depth'), 10) || 0;
      if (row.classList.contains('tree-dir')) {
        row.style.display = depth === 0 ? '' : 'none';
        setDirExpanded(row, depth === 0);
      } else {
        var td = row.querySelector('td');
        if (td) td.style.paddingLeft = depth * 20 + 12 + 'px';
        row.style.display = depth === 0 ? '' : 'none';
      }
      tbody.appendChild(row);
    }

    var topDirs = table.querySelectorAll('tr.tree-dir[data-depth="0"]');
    for (var j = 0; j < topDirs.length; j++) {
      expandDir(topDirs[j].getAttribute('data-dir'), table);
    }
  }

  function filterTree(input) {
    var query = input.value.toLowerCase().trim();
    var clearBtn = input.parentElement && input.parentElement.querySelector('.file-search-clear');
    if (clearBtn) {
      clearBtn.style.display = input.value ? 'block' : 'none';
    }
    var breakdown = input.closest('.file-breakdown');
    if (!breakdown) return;
    var table = breakdown.querySelector('.file-tree-table');
    if (!table) return;

    if (table.querySelector('.sortable-th[data-sort]')) {
      clearSortIndicators(table);
      restoreTree(table);
    }

    var rows = table.querySelectorAll('tbody tr');
    if (!query) {
      for (var i = 0; i < rows.length; i++) {
        var depth = parseInt(rows[i].getAttribute('data-depth'), 10) || 0;
        rows[i].style.display = depth === 0 ? '' : 'none';
        rows[i].classList.remove('filter-match');
        rows[i].removeAttribute('data-filter-matched');
        if (rows[i].classList.contains('tree-dir')) {
          setDirExpanded(rows[i], false);
        }
      }
      var topDirs = table.querySelectorAll('tr.tree-dir[data-depth="0"]');
      for (var j = 0; j < topDirs.length; j++) {
        topDirs[j].style.display = '';
        setDirExpanded(topDirs[j], true);
        expandDir(topDirs[j].getAttribute('data-dir'), table);
      }
      return;
    }

    var byDir = Object.create(null);
    for (var k = 0; k < rows.length; k++) {
      var d = rows[k].getAttribute('data-dir');
      if (d !== null) byDir[d] = rows[k];
    }

    var matchedParents = Object.create(null);
    for (var m = 0; m < rows.length; m++) {
      var row = rows[m];
      var path = row.getAttribute('data-path');
      if (path && path.toLowerCase().indexOf(query) !== -1) {
        row.style.display = '';
        row.classList.add('filter-match');
        row.setAttribute('data-filter-matched', '1');
        collectParents(row, byDir, matchedParents);
      } else if (row.classList.contains('tree-file')) {
        row.style.display = 'none';
        row.classList.remove('filter-match');
        row.removeAttribute('data-filter-matched');
      }
    }

    for (var n = 0; n < rows.length; n++) {
      var drow = rows[n];
      if (drow.classList.contains('tree-dir')) {
        var dirId = drow.getAttribute('data-dir');
        if (matchedParents[dirId]) {
          drow.style.display = '';
          drow.setAttribute('data-filter-matched', '1');
          setDirExpanded(drow, true);
        } else {
          drow.style.display = 'none';
          drow.removeAttribute('data-filter-matched');
          setDirExpanded(drow, false);
        }
      }
    }
  }

  function sortTreeCol(th, col) {
    var table = th.closest('table');
    if (!table) return;
    var breakdown = table.closest('.file-breakdown');
    var searchInput = breakdown ? breakdown.querySelector('.file-search') : null;
    var query = searchInput ? searchInput.value.toLowerCase().trim() : '';

    var tbody = table.querySelector('tbody');
    var rows = Array.from(tbody.querySelectorAll('tr'));
    var fileRows = rows.filter(function (r) {
      return r.classList.contains('tree-file');
    });
    var dirRows = rows.filter(function (r) {
      return r.classList.contains('tree-dir');
    });

    var current = th.getAttribute('data-sort');
    clearSortIndicators(table);

    if (current === 'asc') {
      th.setAttribute('data-sort', 'desc');
      th.setAttribute('aria-sort', 'descending');
      var indDesc = th.querySelector('.sort-indicator');
      if (indDesc) indDesc.textContent = ' \u25BC';
    } else if (current === 'desc') {
      restoreTree(table);
      if (query && searchInput) {
        filterTree(searchInput);
      }
      return;
    } else {
      th.setAttribute('data-sort', 'asc');
      th.setAttribute('aria-sort', 'ascending');
      var indAsc = th.querySelector('.sort-indicator');
      if (indAsc) indAsc.textContent = ' \u25B2';
    }

    var attr = col === 'line' ? 'data-line-rate' : 'data-branch-rate';
    var dir = th.getAttribute('data-sort') === 'asc' ? 1 : -1;

    fileRows.sort(function (a, b) {
      var va = parseFloat(a.getAttribute(attr)) || 0;
      var vb = parseFloat(b.getAttribute(attr)) || 0;
      return (va - vb) * dir;
    });

    for (var i = 0; i < dirRows.length; i++) {
      dirRows[i].style.display = 'none';
    }
    for (var j = 0; j < fileRows.length; j++) {
      var path = (fileRows[j].getAttribute('data-path') || '').toLowerCase();
      var matchesQuery = !query || path.indexOf(query) !== -1;
      fileRows[j].style.display = matchesQuery ? '' : 'none';
      var td = fileRows[j].querySelector('td');
      if (td) td.style.paddingLeft = '12px';
      tbody.appendChild(fileRows[j]);
    }
  }

  document.addEventListener('click', function (e) {
    var dirBtn = e.target && e.target.closest ? e.target.closest('.tree-dir-btn') : null;
    if (dirBtn) {
      var row = dirBtn.closest('tr.tree-dir');
      if (row) toggleDir(row);
      return;
    }
    var sortBtn = e.target && e.target.closest ? e.target.closest('.sort-btn') : null;
    if (sortBtn) {
      var th = sortBtn.closest('th.sortable-th');
      var col = sortBtn.getAttribute('data-sort-col');
      if (th && col) sortTreeCol(th, col);
      return;
    }
    var clearBtn = e.target && e.target.closest ? e.target.closest('.file-search-clear') : null;
    if (clearBtn) {
      var input = clearBtn.parentElement && clearBtn.parentElement.querySelector('.file-search');
      if (input) {
        input.value = '';
        filterTree(input);
        input.focus();
      }
    }
  });

  document.addEventListener('input', function (e) {
    if (e.target && e.target.classList && e.target.classList.contains('file-search')) {
      filterTree(e.target);
    }
  });

  // -- Multi-target Chart.js trend chart with unified sorted timestamp timeline --
  (function initTrendChart() {
    var dataEl = document.getElementById('trend-data');
    var canvas = document.getElementById('trendChart');
    if (!dataEl || !canvas || typeof Chart === 'undefined') return;

    var allTrends;
    try {
      allTrends = JSON.parse(dataEl.textContent || '[]');
    } catch (e) {
      return;
    }
    if (!Array.isArray(allTrends) || allTrends.length === 0) return;

    function chartPalette() {
      var t = document.documentElement.getAttribute('data-theme');
      var dark =
        t === 'dark' ||
        (t !== 'light' && window.matchMedia('(prefers-color-scheme: dark)').matches);
      return {
        grid: dark ? 'rgba(255,255,255,0.08)' : 'rgba(0,0,0,0.06)',
        text: dark ? '#9ca3b8' : '#59636e',
        series: dark
          ? [
              { line: '#637bf7', bg: 'rgba(99,123,247,0.14)' },
              { line: '#f87171', bg: 'rgba(248,113,113,0.14)' },
              { line: '#4ade80', bg: 'rgba(74,222,128,0.14)' },
              { line: '#fbbf24', bg: 'rgba(251,191,36,0.14)' },
            ]
          : [
              { line: '#3b5bdb', bg: 'rgba(59,91,219,0.1)' },
              { line: '#dc2626', bg: 'rgba(220,38,38,0.1)' },
              { line: '#16803c', bg: 'rgba(22,128,60,0.1)' },
              { line: '#b45309', bg: 'rgba(180,83,9,0.1)' },
            ],
      };
    }

    var palette = chartPalette();

    // Collect unified chronologically sorted timestamps across all series so
    // series with different upload cadences align accurately on the X-axis.
    var tsSet = Object.create(null);
    allTrends.forEach(function (t) {
      if (!Array.isArray(t.data)) return;
      t.data.forEach(function (p) {
        if (p && typeof p.created_at === 'string' && p.created_at && Number.isFinite(p.line_rate)) {
          tsSet[p.created_at] = true;
        }
      });
    });
    var timeline = Object.keys(tsSet).sort(function (a, b) {
      var ta = Date.parse(a);
      var tb = Date.parse(b);
      if (Number.isFinite(ta) && Number.isFinite(tb) && ta !== tb) {
        return ta - tb;
      }
      return a < b ? -1 : a > b ? 1 : 0;
    });
    if (timeline.length === 0) return;

    var dayCounts = Object.create(null);
    var parsedDates = timeline.map(function (iso) {
      var d = new Date(iso);
      if (Number.isNaN(d.getTime())) return null;
      var dayKey = d.getFullYear() + '-' + d.getMonth() + '-' + d.getDate();
      dayCounts[dayKey] = (dayCounts[dayKey] || 0) + 1;
      return { date: d, dayKey: dayKey };
    });
    var labels = timeline.map(function (iso, idx) {
      var entry = parsedDates[idx];
      if (!entry) return iso;
      if (dayCounts[entry.dayKey] > 1) {
        return entry.date.toLocaleString('en-US', {
          month: 'short',
          day: 'numeric',
          hour: '2-digit',
          minute: '2-digit',
        });
      }
      return entry.date.toLocaleDateString('en-US', { month: 'short', day: 'numeric' });
    });

    var datasets = allTrends.map(function (t, i) {
      var color = palette.series[i % palette.series.length];
      var byTs = Object.create(null);
      if (Array.isArray(t.data)) {
        t.data.forEach(function (p) {
          if (p && typeof p.created_at === 'string' && Number.isFinite(p.line_rate)) {
            byTs[p.created_at] = Math.round(Math.max(0, Math.min(1, p.line_rate)) * 1000) / 10;
          }
        });
      }
      return {
        label: (t.label || t.target || 'Series') + ' (Line %)',
        data: timeline.map(function (iso) {
          return Object.prototype.hasOwnProperty.call(byTs, iso) ? byTs[iso] : null;
        }),
        borderColor: color.line,
        backgroundColor: color.bg,
        fill: true,
        spanGaps: true,
        tension: 0.3,
        pointRadius: 3,
        pointHoverRadius: 5,
      };
    });

    var chart = new Chart(canvas, {
      type: 'line',
      data: { labels: labels, datasets: datasets },
      options: {
        responsive: true,
        maintainAspectRatio: false,
        interaction: { intersect: false, mode: 'index' },
        plugins: {
          legend: {
            labels: { color: palette.text, usePointStyle: true, pointStyle: 'circle' },
          },
        },
        scales: {
          y: {
            min: 0,
            max: 100,
            grid: { color: palette.grid },
            ticks: {
              color: palette.text,
              callback: function (v) {
                return v + '%';
              },
            },
          },
          x: {
            grid: { display: false },
            ticks: { color: palette.text },
          },
        },
      },
    });

    document.addEventListener('omnivore-theme-change', function () {
      var next = chartPalette();
      chart.options.plugins.legend.labels.color = next.text;
      chart.options.scales.y.grid.color = next.grid;
      chart.options.scales.y.ticks.color = next.text;
      chart.options.scales.x.ticks.color = next.text;
      chart.data.datasets.forEach(function (ds, idx) {
        var c = next.series[idx % next.series.length];
        ds.borderColor = c.line;
        ds.backgroundColor = c.bg;
      });
      chart.update('none');
    });
  })();
})();
