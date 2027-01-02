(function () {
  'use strict';

  // Global keyboard shortcuts
  document.addEventListener('keydown', function (e) {
    var active = document.activeElement;
    var tag = active ? active.tagName : '';
    if (
      tag === 'INPUT' ||
      tag === 'TEXTAREA' ||
      tag === 'SELECT' ||
      (active && active.isContentEditable)
    ) {
      if (e.key === 'Escape' && active && active.blur) {
        active.blur();
      }
      return;
    }
    if (e.key === '/' && !e.ctrlKey && !e.metaKey && !e.altKey) {
      var modals = document.querySelectorAll('.modal-overlay');
      for (var i = 0; i < modals.length; i++) {
        if (modals[i].style.display !== 'none') return;
      }
      var search =
        document.querySelector('.project-search') ||
        document.querySelector('.file-search');
      if (search) {
        e.preventDefault();
        search.focus();
      }
    }
  });

  // Delegated confirmation handler for destructive forms
  document.addEventListener('submit', function (e) {
    var form = e.target;
    if (form && form.hasAttribute && form.hasAttribute('data-confirm')) {
      if (!window.confirm(form.getAttribute('data-confirm'))) {
        e.preventDefault();
      }
    }
  });

  // Delegated auto-submit for filter <select data-auto-submit> elements
  document.addEventListener('change', function (e) {
    var el = e.target;
    if (el && el.hasAttribute && el.hasAttribute('data-auto-submit') && el.form) {
      el.form.submit();
    }
  });

  // Safe clipboard copy with fallback for non-HTTPS LAN origins.
  // Stores original label in dataset.copyOrig and clears any pending timer so
  // rapid double-clicks never lock the button permanently on the checkmark.
  window.omnivoreCopyText = function (text, btn) {
    function markCopied() {
      if (!btn) return;
      if (typeof btn.dataset.copyOrig === 'undefined') {
        btn.dataset.copyOrig = btn.textContent;
      }
      if (btn._copyTimer) {
        clearTimeout(btn._copyTimer);
      }
      btn.textContent = '\u2713';
      btn._copyTimer = setTimeout(function () {
        btn.textContent = btn.dataset.copyOrig;
        btn._copyTimer = null;
      }, 1500);
    }
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(markCopied).catch(fallbackCopy);
    } else {
      fallbackCopy();
    }
    function fallbackCopy() {
      var ta = document.createElement('textarea');
      ta.value = text;
      ta.setAttribute('readonly', '');
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      try {
        if (document.execCommand('copy')) markCopied();
      } catch (e) {}
      document.body.removeChild(ta);
    }
  };

  // Delegated copy-button handler: <button data-copy-target="elementId">
  document.addEventListener('click', function (e) {
    var btn = e.target && e.target.closest ? e.target.closest('[data-copy-target]') : null;
    if (!btn) return;
    var targetId = btn.getAttribute('data-copy-target');
    if (!targetId) return;
    var el = document.getElementById(targetId);
    if (!el) return;
    window.omnivoreCopyText(el.textContent, btn);
  });

  // Expand relative badge URLs (/badge/...) with window.location.origin when
  // OMNIVORE_DASHBOARD_URL is unset so copied Markdown/HTML snippets work in READMEs.
  (function expandRelativeOriginSnippets() {
    var origin = window.location && window.location.origin;
    if (!origin || origin === 'null') return;
    document.querySelectorAll('[data-origin-prefix]').forEach(function (el) {
      var mode = el.getAttribute('data-origin-prefix');
      var text = el.textContent || '';
      if (mode === 'url' && text.indexOf('/') === 0) {
        el.textContent = origin + text;
      } else if (mode === 'markdown' && text.indexOf('](/') !== -1) {
        el.textContent = text.replace('](/', '](' + origin + '/');
      } else if (mode === 'html' && text.indexOf('src="/') !== -1) {
        el.textContent = text.replace('src="/', 'src="' + origin + '/');
      }
    });
  })();

  // Auth: user menu (built via DOM APIs rather than innerHTML)
  (function loadUserMenu() {
    var menu = document.getElementById('user-menu');
    if (!menu) return;
    fetch('/auth/me')
      .then(function (r) {
        if (!r.ok) throw new Error('status ' + r.status);
        return r.json();
      })
      .then(function (s) {
        if (!s || !s.oauth_enabled) return;
        menu.textContent = '';
        if (s.logged_in) {
          if (typeof s.avatar_url === 'string' && s.avatar_url.indexOf('https://') === 0) {
            var img = document.createElement('img');
            img.src = s.avatar_url + (s.avatar_url.indexOf('?') === -1 ? '?s=28' : '&s=28');
            img.referrerPolicy = 'no-referrer';
            img.className = 'avatar';
            img.width = 28;
            img.height = 28;
            img.alt = '';
            menu.appendChild(img);
          }
          var nameSpan = document.createElement('span');
          nameSpan.className = 'username';
          nameSpan.textContent = s.username || '';
          menu.appendChild(nameSpan);

          var form = document.createElement('form');
          form.method = 'post';
          form.action = '/auth/logout';
          form.style.display = 'inline';
          if (s.csrf_token) {
            var csrfInput = document.createElement('input');
            csrfInput.type = 'hidden';
            csrfInput.name = 'csrf_token';
            csrfInput.value = s.csrf_token;
            form.appendChild(csrfInput);
          }
          var btn = document.createElement('button');
          btn.type = 'submit';
          btn.className = 'btn-link';
          btn.textContent = 'Logout';
          form.appendChild(btn);
          menu.appendChild(form);
        } else {
          var a = document.createElement('a');
          a.href = '/auth/login';
          a.className = 'login-link';
          a.textContent = 'Login';
          menu.appendChild(a);
        }
      })
      .catch(function () {});
  })();

  // Theme toggle
  (function initThemeToggle() {
    var btn = document.getElementById('theme-toggle');
    if (!btn) return;
    function isDark() {
      var t = document.documentElement.getAttribute('data-theme');
      if (t === 'dark') return true;
      if (t === 'light') return false;
      return window.matchMedia('(prefers-color-scheme: dark)').matches;
    }
    function update() {
      var dark = isDark();
      btn.textContent = dark ? '\u2600\uFE0F' : '\uD83C\uDF19';
      btn.setAttribute('aria-pressed', dark ? 'true' : 'false');
    }
    btn.addEventListener('click', function () {
      var next = isDark() ? 'light' : 'dark';
      document.documentElement.setAttribute('data-theme', next);
      try {
        localStorage.setItem('omnivore-theme', next);
      } catch (e) {}
      update();
      document.dispatchEvent(
        new CustomEvent('omnivore-theme-change', { detail: { dark: next === 'dark' } })
      );
    });
    update();
  })();
})();
