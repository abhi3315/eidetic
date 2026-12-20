// The reel page's script: the in-point player and the save on a pick page,
// and the preview render on the reel page. Everything it needs arrives in
// data-* attributes; every reply is shown as text, never as markup.
(function () {
  'use strict';

  function clock(secs) {
    var tenths = Math.round(Math.max(0, secs) * 10);
    var m = Math.floor(tenths / 600);
    var s = Math.floor((tenths % 600) / 10);
    return m + ':' + (s < 10 ? '0' : '') + s + '.' + (tenths % 10);
  }

  function hundredths(t) {
    return Math.floor(Math.max(0, t) * 100 + 1e-6) / 100;
  }

  // -- a pick page: choose the in-point, then save ---------------------------
  var form = document.getElementById('pick');
  if (form) {
    var video = document.getElementById('player');
    var input = document.getElementById('start');
    var save = document.getElementById('save');
    var result = document.getElementById('result');
    var bar = document.getElementById('window');
    var readout = document.getElementById('readout');
    var over = document.getElementById('over');
    var playWindow = document.getElementById('play-window');
    var length = parseFloat(form.dataset.length);
    var stored = parseFloat(form.dataset.duration);
    var windowEnd = null;

    // The library's stored length decides, as the save does; the player's
    // only when none is stored.
    var clipLength = function () {
      if (isFinite(stored)) return stored;
      if (video && isFinite(video.duration)) return video.duration;
      return NaN;
    };

    var update = function () {
      if (!input) return;
      var start = parseFloat(input.value);
      var d = clipLength();
      var bad = !isFinite(start) || start < 0;
      var past = isFinite(d) && start + length > d + 1e-6;
      var text = 'window ' + clock(start) + ' – ' + clock(start + length) +
        ' (slot length ' + length.toFixed(1) + ' s';
      if (isFinite(d)) text += '; clip ' + d.toFixed(1) + ' s';
      readout.textContent = text + ')';
      if (over) {
        over.hidden = !past;
        if (past) {
          var latest = Math.floor((d - length) * 100 + 1e-6) / 100;
          over.textContent = 'The window runs past the end of the clip (' + d.toFixed(1) +
            ' s); the latest in-point is ' + Math.max(0, latest).toFixed(2) + ' s.';
        }
      }
      save.disabled = bad || past;
      if (bar && isFinite(d) && d > 0) {
        bar.style.left = Math.min(100, (start / d) * 100) + '%';
        bar.style.width = Math.min(100, (length / d) * 100) + '%';
        bar.classList.toggle('over', past);
      }
    };

    if (video && input) {
      // The in-point follows the player wherever the owner scrubs it to,
      // except while the window is playing.
      var follow = function () {
        if (windowEnd !== null) return;
        input.value = hundredths(video.currentTime).toFixed(2);
        update();
      };
      video.addEventListener('seeked', follow);
      video.addEventListener('pause', follow);
      video.addEventListener('loadedmetadata', update);
      video.addEventListener('timeupdate', function () {
        if (windowEnd !== null && video.currentTime >= windowEnd) {
          windowEnd = null;
          video.pause();
          video.currentTime = parseFloat(input.value);
        }
      });
      input.addEventListener('input', function () {
        var t = parseFloat(input.value);
        if (isFinite(t) && t >= 0) video.currentTime = t;
        update();
      });
      if (playWindow) {
        playWindow.addEventListener('click', function () {
          var t = parseFloat(input.value);
          if (!isFinite(t)) return;
          video.currentTime = t;
          windowEnd = t + length;
          video.play();
        });
      }
    } else if (input) {
      input.addEventListener('input', update);
      if (playWindow) playWindow.hidden = true;
    }
    update();

    form.addEventListener('submit', function (event) {
      event.preventDefault();
      var body = new URLSearchParams();
      body.set('version', form.dataset.version);
      if (form.dataset.asset) body.set('asset', form.dataset.asset);
      if (input) body.set('start', hundredths(parseFloat(input.value)).toFixed(2));
      save.disabled = true;
      result.textContent = 'Saving…';
      fetch(form.dataset.action, { method: 'POST', body: body })
        .then(function (res) {
          return res.text().then(function (text) {
            result.textContent = text;
            var version = res.headers.get('x-project-version');
            if (version) form.dataset.version = version;
            if (res.ok) {
              result.appendChild(document.createTextNode('\n'));
              var back = document.createElement('a');
              back.href = '/reel';
              back.textContent = 'Back to the reel';
              result.appendChild(back);
            }
          });
        })
        .catch(function (err) {
          result.textContent = 'The save did not reach the server: ' + err;
        })
        .then(update);
    });
  }

  // -- the reel page: render a preview and play it ---------------------------
  var box = document.getElementById('preview-box');
  if (box) {
    var button = document.getElementById('render');
    var state = document.getElementById('render-state');
    var out = document.getElementById('render-result');
    var player = document.getElementById('preview');
    var shown = null;
    var timer = null;

    var show = function (s) {
      if (s.state === 'rendering') {
        button.disabled = true;
        state.textContent = 'Rendering… ' + Math.round(s.elapsed_secs) + ' s';
        out.textContent = '';
        return true;
      }
      button.disabled = false;
      if (s.state === 'done') {
        state.textContent = 'Rendered in ' + Math.round(s.elapsed_secs) + ' s.';
        out.textContent = (s.notes || []).join('\n');
        if (shown !== s.url) {
          shown = s.url;
          player.src = s.url;
          player.hidden = false;
        }
      } else if (s.state === 'failed') {
        state.textContent = 'The render failed:';
        out.textContent = s.error;
      } else {
        state.textContent = '';
      }
      return false;
    };

    var poll = function () {
      fetch(box.dataset.status, { cache: 'no-store' })
        .then(function (res) { return res.json(); })
        .then(function (s) {
          timer = show(s) ? setTimeout(poll, 1000) : null;
        })
        .catch(function (err) {
          state.textContent = 'Lost the server: ' + err;
          timer = null;
        });
    };

    button.addEventListener('click', function () {
      button.disabled = true;
      fetch(box.dataset.start, { method: 'POST' })
        .then(function (res) {
          return res.text().then(function (text) {
            if (res.status !== 202 && res.status !== 409) {
              button.disabled = false;
              state.textContent = '';
              out.textContent = text;
              return;
            }
            if (res.status === 409) out.textContent = text;
            if (timer === null) poll();
          });
        })
        .catch(function (err) {
          button.disabled = false;
          out.textContent = 'The request did not reach the server: ' + err;
        });
    });
    poll();
  }
})();
