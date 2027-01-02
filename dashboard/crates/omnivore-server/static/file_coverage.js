(function () {
  'use strict';

  var tbody = document.getElementById('source-tbody');
  var banner = document.getElementById('source-error-banner');
  if (!tbody || !banner) return;

  function showSourceError(msg, showLogin) {
    tbody.querySelectorAll('.source-placeholder').forEach(function (el) {
      el.classList.remove('source-placeholder');
    });
    banner.textContent = msg + ' ';
    if (showLogin) {
      var a = document.createElement('a');
      a.href = '/auth/login';
      a.textContent = 'Sign in with GitHub';
      banner.appendChild(a);
    }
    banner.style.display = '';
  }

  tbody.addEventListener('htmx:responseError', function (e) {
    var status = e.detail && e.detail.xhr ? e.detail.xhr.status : 0;
    if (status === 401) {
      showSourceError('Sign in to view repository source code.', true);
    } else if (status === 403) {
      showSourceError('Repository read permission is required to view source code.', false);
    } else {
      showSourceError('Source code could not be loaded (HTTP ' + status + ').', false);
    }
  });

  tbody.addEventListener('htmx:sendError', function () {
    showSourceError('Network error while loading source code.', false);
  });
})();
