// RAGE — landing page interactions
// intentionally tiny: copy button + sticky nav shadow

(function () {
  'use strict';

  // ── copy install command ──
  var copyBtn = document.getElementById('copy-cmd');
  if (copyBtn) {
    copyBtn.addEventListener('click', function () {
      var cmd = copyBtn.getAttribute('data-cmd') || '';
      var done = function () {
        copyBtn.classList.add('copied-state');
        setTimeout(function () {
          copyBtn.classList.remove('copied-state');
        }, 1600);
      };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(cmd).then(done).catch(fallback);
      } else {
        fallback();
      }
      function fallback() {
        var ta = document.createElement('textarea');
        ta.value = cmd;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        try { document.execCommand('copy'); done(); } catch (e) {}
        document.body.removeChild(ta);
      }
    });
  }

  // ── nav border appears after scrolling past hero ──
  var nav = document.querySelector('.nav');
  var onScroll = function () {
    if (!nav) return;
    if (window.scrollY > 8) {
      nav.style.borderBottomColor = '#1e1e26';
      nav.style.background = 'rgba(10,10,12,.92)';
    } else {
      nav.style.borderBottomColor = 'transparent';
      nav.style.background = 'rgba(10,10,12,.82)';
    }
  };
  window.addEventListener('scroll', onScroll, { passive: true });
  onScroll();
})();
