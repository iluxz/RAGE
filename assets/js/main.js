// RAGE — landing page interactions
// intentionally tiny: copy button + sticky nav shadow

(function () {
  'use strict';
  // always open at the top — restored scroll positions hide the hero reveal
  if ('scrollRestoration' in history) history.scrollRestoration = 'manual';
  window.scrollTo(0, 0);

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

/* ═══════════ scroll reveal ═══════════
   adds .reveal to major blocks as they enter view.
   classes are added by JS only, so no-JS users see everything. */
(function () {
  'use strict';
  var targets = [];
  document.querySelectorAll('.section-inner, .hero-inner, .footer-inner').forEach(function (parent) {
    var i = 0;
    Array.prototype.forEach.call(parent.children, function (el) {
      if (el.tagName === 'CANVAS') return;
      el.classList.add('reveal');
      if (i > 0 && i < 6) el.classList.add('d' + i);
      i++;
      targets.push(el);
    });
  });

  if (!('IntersectionObserver' in window)) {
    targets.forEach(function (el) { el.classList.add('in'); });
    return;
  }
  var io = new IntersectionObserver(function (entries) {
    entries.forEach(function (e) {
      if (e.isIntersecting) {
        e.target.classList.add('in');
        io.unobserve(e.target);
      }
    });
  }, { threshold: 0.12, rootMargin: '0px 0px -8% 0px' });
  targets.forEach(function (el) {
    // elements already scrolled past above the viewport never intersect —
    // reveal them immediately so a restored scroll position can't hide content
    if (el.getBoundingClientRect().bottom < 0) {
      el.classList.add('in');
      return;
    }
    io.observe(el);
  });
})();

/* ═══════════ hero particles ═══════════
   the word RAGE assembles from scattered dots, then disperses
   as you scroll — plus gentle mouse repulsion.
   not libernt's star logo: different shape, different motion, red/white. */
(function () {
  'use strict';
  var canvas = document.getElementById('hero-particles');
  if (!canvas || !canvas.getContext) return;
  if (window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches) return;

  var ctx = canvas.getContext('2d');
  var hero = canvas.parentElement;
  var dpr = Math.min(window.devicePixelRatio || 1, 2);
  var W = 0, H = 0;
  var reds = [], whites = [];
  var cx = 0, cy = 0;            // word center, used as dispersal origin
  var scrollP = 0;               // 0 = assembled, 1 = fully scattered
  var mouse = { x: -9999, y: -9999 };
  var t0 = performance.now();
  var visible = true;
  var raf = 0;

  function build() {
    var rect = hero.getBoundingClientRect();
    W = Math.max(1, Math.floor(rect.width));
    H = Math.max(1, Math.floor(rect.height));
    canvas.width = Math.floor(W * dpr);
    canvas.height = Math.floor(H * dpr);
    canvas.style.width = W + 'px';
    canvas.style.height = H + 'px';
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    // render the word offscreen, then sample its pixels as particle targets
    var off = document.createElement('canvas');
    off.width = W; off.height = H;
    var octx = off.getContext('2d');
    var wide = W > 900;
    var fontSize = wide ? Math.min(W * 0.15, H * 0.62) : Math.min(W * 0.34, H * 0.28);
    octx.font = '800 ' + fontSize + 'px -apple-system, "Segoe UI", Roboto, sans-serif';
    octx.textAlign = 'center';
    octx.textBaseline = 'middle';
    octx.fillStyle = '#fff';
    cx = wide ? W * 0.73 : W * 0.5;
    cy = wide ? H * 0.52 : H * 0.78;
    octx.fillText('RAGE', cx, cy);

    var data;
    try { data = octx.getImageData(0, 0, W, H).data; } catch (e) { return; }

    var step = W > 900 ? 5 : 6;
    reds = []; whites = [];
    for (var y = 0; y < H; y += step) {
      for (var x = 0; x < W; x += step) {
        if (data[(y * W + x) * 4 + 3] > 128) {
          var p = {
            x: Math.random() * W,            // start scattered → they fly in
            y: Math.random() * H,
            tx: x + (Math.random() - 0.5) * step * 0.8,
            ty: y + (Math.random() - 0.5) * step * 0.8,
            vx: 0, vy: 0,
            s: Math.random() * 1.3 + 0.7,
            ph: Math.random() * Math.PI * 2
          };
          (Math.random() < 0.6 ? reds : whites).push(p);
        }
      }
    }
    // hard cap so low-end GPUs don't choke
    var cap = 2600;
    while (reds.length + whites.length > cap) {
      if (reds.length >= whites.length) reds.pop(); else whites.pop();
    }
  }

  function onScroll() {
    var h = hero.offsetHeight || 1;
    scrollP = Math.min(1, Math.max(0, window.scrollY / (h * 0.85)));
  }

  function step(now) {
    raf = requestAnimationFrame(step);
    if (!visible) return;
    var t = (now - t0) / 1000;
    ctx.clearRect(0, 0, W, H);

    var ease = 0.055;
    var scatter = Math.pow(scrollP, 1.4) * Math.max(W, H) * 0.55;
    var baseAlpha = 1 - scrollP * 0.92;

    function draw(list, color) {
      if (!list.length || baseAlpha <= 0.01) return;
      ctx.fillStyle = color;
      for (var i = 0; i < list.length; i++) {
        var p = list[i];

        // spring toward the word
        p.vx += (p.tx - p.x) * ease;
        p.vy += (p.ty - p.y) * ease;
        p.vx *= 0.82; p.vy *= 0.82;

        // mouse repulsion (only while assembled)
        if (scrollP < 0.4) {
          var dx = p.x - mouse.x, dy = p.y - mouse.y;
          var d2 = dx * dx + dy * dy;
          if (d2 < 12000 && d2 > 0.01) {
            var d = Math.sqrt(d2);
            var f = (1 - d / 110) * 2.4;
            p.vx += (dx / d) * f;
            p.vy += (dy / d) * f;
          }
        }

        p.x += p.vx;
        p.y += p.vy;

        // dispersal: push away from the word center as you scroll
        var ox = p.tx - cx, oy = p.ty - cy;
        var len = Math.sqrt(ox * ox + oy * oy) || 1;
        var wob = Math.sin(t * 0.9 + p.ph) * 6;
        var dx2 = p.x + (ox / len) * scatter + wob;
        var dy2 = p.y + (oy / len) * scatter + Math.cos(t * 0.7 + p.ph) * 6;

        var tw = 0.55 + 0.45 * Math.sin(t * 1.6 + p.ph);
        ctx.globalAlpha = baseAlpha * tw;
        ctx.fillRect(dx2, dy2, p.s, p.s);
      }
      ctx.globalAlpha = 1;
    }

    draw(reds, '#e5192b');
    draw(whites, 'rgba(255,255,255,0.9)');
  }

  // pause when the hero scrolls away — nothing to animate
  if ('IntersectionObserver' in window) {
    new IntersectionObserver(function (e) {
      visible = e[0].isIntersecting;
    }, { threshold: 0 }).observe(hero);
  }

  var rt;
  window.addEventListener('resize', function () {
    clearTimeout(rt);
    rt = setTimeout(function () { build(); onScroll(); }, 180);
  });
  window.addEventListener('scroll', onScroll, { passive: true });
  hero.addEventListener('mousemove', function (e) {
    var r = canvas.getBoundingClientRect();
    mouse.x = e.clientX - r.left;
    mouse.y = e.clientY - r.top;
  });
  hero.addEventListener('mouseleave', function () { mouse.x = -9999; mouse.y = -9999; });

  build();
  onScroll();
  canvas.classList.add('on');
  raf = requestAnimationFrame(step);
})();
