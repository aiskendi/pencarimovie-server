(function () {
  'use strict';
  var TAG = '[jellyfin-desktop-bridge]';
  var STYLE_ID = 'pm-jf-native-video-style';
  var controls = null;
  var hostInputBound = false;
  if (typeof Document === 'undefined' || !Document.prototype) return;
  var nativeCreate = Document.prototype.createElement;
  if (nativeCreate.__pmJfDesktopBridge) return;

  function hasNativeMpv() {
    try {
      if (!window.api || !window.api.player) return false;
      var ns = window.NativeShell;
      return !!ns && typeof ns.getPlugins === 'function' &&
        ns.getPlugins().indexOf('mpvVideoPlayer') !== -1;
    } catch (e) {
      return false;
    }
  }

  function fire(video, name) {
    try { video.dispatchEvent(new Event(name)); } catch (e) {}
  }

  function connect(api, name, fn) {
    try {
      var signal = api[name];
      if (signal && typeof signal.connect === 'function') signal.connect(fn);
    } catch (e) {
      console.warn(TAG, 'cannot connect', name, e);
    }
  }

  function showNativeVideo(active) {
    var root = document.documentElement;
    if (!root) return;
    try {
      if (window.api && window.api.player && window.api.player.setVideoOnlyMode) {
        window.api.player.setVideoOnlyMode(!!active);
      }
    } catch (e) {
      console.warn(TAG, 'setVideoOnlyMode failed', e);
    }
    if (active) {
      if (!document.getElementById(STYLE_ID)) {
        var style = document.createElement('style');
        style.id = STYLE_ID;
        style.textContent =
          'html.pm-jf-native-video, html.pm-jf-native-video body, ' +
          'html.pm-jf-native-video #app, html.pm-jf-native-video #app * ' +
          '{ background: transparent !important; background-image: none !important; } ' +
          'html.pm-jf-native-video #app { opacity: 0 !important; } ' +
          'html.pm-jf-native-video #status { display: none !important; }';
        (document.head || root).appendChild(style);
      }
      root.classList.add('pm-jf-native-video');
      var app = document.getElementById('app');
      if (app) {
        app.style.setProperty('opacity', '0', 'important');
        app.style.setProperty('pointer-events', 'none', 'important');
      }
      var status = document.getElementById('status');
      if (status) status.style.setProperty('display', 'none', 'important');
      console.info(TAG, 'native layer', app && getComputedStyle(app).opacity,
        status && getComputedStyle(status).display,
        document.querySelectorAll('.spinner').length);
    } else {
      root.classList.remove('pm-jf-native-video');
      var appOff = document.getElementById('app');
      if (appOff) {
        appOff.style.removeProperty('opacity');
        appOff.style.removeProperty('pointer-events');
      }
      var statusOff = document.getElementById('status');
      if (statusOff) statusOff.style.removeProperty('display');
    }
  }

  function hook(video) {
    if (video.__pmJfDesktopBridge || !hasNativeMpv()) return;
    var api = window.api.player;
    var src = '';
    var loaded = false;
    var paused = true;
    var ended = false;
    var cur = 0;
    var dur = 0;
    var ready = 0;
    var err = null;
    var vol = 1;
    var muted = false;
    var rate = 1;
    var loadSeq = 0;
    var ua = (window.jmpInfo && window.jmpInfo.userAgent) || navigator.userAgent;

    function setError(message) {
      err = { code: 2, message: String(message || 'Playback failed') };
      ready = 0;
      showNativeVideo(false);
      fire(video, 'error');
    }

    function stop() {
      loadSeq++;
      loaded = false;
      paused = true;
      ended = false;
      ready = 0;
      cur = 0;
      dur = 0;
      src = '';
      showNativeVideo(false);
      try { api.stop(); } catch (e) {}
    }

    function setSource(raw) {
      if (!raw) return;
      try { api.stop(); } catch (e) {}
      var seq = ++loadSeq;
      var input = String(raw);
      var start = 0;
      var hash = input.indexOf('#t=');
      if (hash !== -1) {
        var parsed = parseFloat(input.slice(hash + 3));
        if (isFinite(parsed)) start = parsed;
        input = input.slice(0, hash);
      }
      src = String(raw);
      loaded = false;
      paused = false;
      ended = false;
      ready = 1;
      cur = start;
      dur = 0;
      err = null;
      showNativeVideo(true);
      try {
        api.load(
          input,
          { startMilliseconds: Math.max(0, start * 1000), autoplay: true },
          { type: 'video', headers: { 'User-Agent': ua }, metadata: {}, media: {} },
          1,
          -1,
          function () {
            if (seq !== loadSeq) return;
            loaded = true;
            ready = 3;
            fire(video, 'loadedmetadata');
            fire(video, 'canplay');
          }
        );
      } catch (e) {
        setError(e && e.message ? e.message : e);
      }
    }

    function setVolume(value) {
      var n = Number(value);
      if (!isFinite(n)) return;
      vol = Math.max(0, Math.min(1, n));
      try { api.setVolume(Math.round(vol * 100)); } catch (e) {}
    }

    function setMuted(value) {
      muted = !!value;
      try { api.setMuted(muted); } catch (e) {}
    }

    function setRate(value) {
      var n = Number(value);
      if (!isFinite(n)) return;
      rate = n;
      try { api.setPlaybackRate(rate * 1000); } catch (e) {}
      try { if (api.notifyRateChange) api.notifyRateChange(rate); } catch (e) {}
    }

    connect(api, 'playing', function () {
      paused = false;
      ended = false;
      ready = 3;
      showNativeVideo(true);
      fire(video, 'playing');
      fire(video, 'canplay');
      try { api.setVideoRectangle(0, 0, 0, 0); } catch (e) {}
    });
    connect(api, 'paused', function () {
      paused = true;
      showNativeVideo(false);
      fire(video, 'pause');
    });
    connect(api, 'positionUpdate', function (time) {
      var n = Number(time);
      if (isFinite(n)) cur = n / 1000;
      fire(video, 'timeupdate');
    });
    connect(api, 'updateDuration', function (duration) {
      var n = Number(duration);
      if (isFinite(n)) dur = n / 1000;
      fire(video, 'durationchange');
    });
    connect(api, 'finished', function () {
      ended = true;
      paused = true;
      ready = 0;
      showNativeVideo(false);
      fire(video, 'ended');
    });
    connect(api, 'error', function (message) { setError(message); });
    connect(api, 'buffering', function (percent) {
      var p = Number(percent);
      if (isFinite(p) && p > 0) {
        ready = 2;
        fire(video, 'waiting');
      } else {
        ready = 3;
        fire(video, 'canplay');
      }
    });

    Object.defineProperty(video, 'src', {
      configurable: true,
      get: function () { return src; },
      set: function (value) { setSource(value); }
    });
    Object.defineProperty(video, 'currentTime', {
      configurable: true,
      get: function () { return cur; },
      set: function (value) {
        var n = Number(value);
        if (!isFinite(n)) return;
        cur = Math.max(0, n);
        try { api.seekTo(Math.round(cur * 1000)); } catch (e) {}
        fire(video, 'seeking');
      }
    });
    Object.defineProperty(video, 'duration', { configurable: true, get: function () { return dur; } });
    Object.defineProperty(video, 'paused', { configurable: true, get: function () { return paused; } });
    Object.defineProperty(video, 'ended', { configurable: true, get: function () { return ended; } });
    Object.defineProperty(video, 'readyState', { configurable: true, get: function () { return ready; } });
    Object.defineProperty(video, 'error', { configurable: true, get: function () { return err; } });
    Object.defineProperty(video, 'volume', {
      configurable: true,
      get: function () { return vol; },
      set: setVolume
    });
    Object.defineProperty(video, 'muted', {
      configurable: true,
      get: function () { return muted; },
      set: setMuted
    });
    Object.defineProperty(video, 'playbackRate', {
      configurable: true,
      get: function () { return rate; },
      set: setRate
    });

    video.play = function () {
      paused = false;
      showNativeVideo(true);
      try { api.play(); } catch (e) {}
      fire(video, 'play');
      return Promise.resolve();
    };
    video.pause = function () {
      paused = true;
      try { api.pause(); } catch (e) {}
      fire(video, 'pause');
    };
    video.load = function () { if (!src) stop(); };
    var setAttr = video.setAttribute.bind(video);
    video.setAttribute = function (name, value) {
      if (String(name).toLowerCase() === 'src') setSource(String(value));
      else setAttr(name, value);
    };
    var removeAttr = video.removeAttribute.bind(video);
    video.removeAttribute = function (name) {
      if (String(name).toLowerCase() === 'src') stop();
      else removeAttr(name);
    };
    video.canPlayType = function () { return ''; };
    controls = {
      isPaused: function () { return paused; },
      play: function () { video.play(); },
      pause: function () { video.pause(); },
      seekBy: function (deltaMs) {
        var next = Math.max(0, cur + deltaMs / 1000);
        if (isFinite(dur) && dur > 0) next = Math.min(next, dur);
        cur = next;
        try { api.seekTo(Math.round(next * 1000)); } catch (e) {}
        fire(video, 'timeupdate');
      },
      volumeBy: function (delta) { setVolume(vol + delta); }
    };
    if (!hostInputBound && window.api.input && window.api.input.hostInput) {
      hostInputBound = true;
      try {
        window.api.input.hostInput.connect(function (actions) {
          if (!controls) return;
          for (var i = 0; i < actions.length; i++) {
            var action = actions[i];
            if (action === 'play_pause') {
              if (controls.isPaused()) controls.play(); else controls.pause();
            } else if (action === 'play') {
              controls.play();
            } else if (action === 'pause' || action === 'stop' || action === 'back') {
              controls.pause();
            } else if (action === 'seek_forward') {
              controls.seekBy(15000);
            } else if (action === 'seek_backward') {
              controls.seekBy(-15000);
            } else if (action === 'step_forward') {
              controls.seekBy(30000);
            } else if (action === 'step_backward') {
              controls.seekBy(-30000);
            } else if (action === 'increase_volume') {
              controls.volumeBy(0.05);
            } else if (action === 'decrease_volume') {
              controls.volumeBy(-0.05);
            }
          }
        });
      } catch (e) {
        console.warn(TAG, 'cannot connect host input', e);
      }
    }
    video.__pmJfDesktopBridge = true;
    console.info(TAG, 'mpv bridge attached');
  }

  Document.prototype.createElement = function (name) {
    var element = nativeCreate.apply(this, arguments);
    try {
      if (String(name).toLowerCase() === 'video') hook(element);
    } catch (e) {
      console.warn(TAG, 'video hook failed', e);
    }
    return element;
  };
  Document.prototype.createElement.__pmJfDesktopBridge = true;
})();
