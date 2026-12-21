// potto minimal runtime bridge — injects zero CSS and zero DOM into user content.
(() => {
  if (window.__pottoInternal) return;

  // In headless eval mode ONLY (never in visible dev or packaged apps), bridge occluded
  // WKWebView limitations so 60 FPS requestAnimationFrame loops and WebGL snapshots work
  // identically to a visible window without stealing desktop focus.
  if (window.__pottoHeadless === true) {
    try {
      const hiddenDesc = Object.getOwnPropertyDescriptor(Document.prototype, "hidden");
      const nativeHidden = () => (hiddenDesc?.get ? hiddenDesc.get.call(document) : false);
      Object.defineProperty(Document.prototype, "hidden", {
        configurable: true,
        get: () => false,
      });
      Object.defineProperty(Document.prototype, "visibilityState", {
        configurable: true,
        get: () => "visible",
      });

      const nativeRaf = window.requestAnimationFrame.bind(window);
      const nativeCancel = window.cancelAnimationFrame.bind(window);
      const rafQueue = new Map();
      let nextId = 100000;
      let rafScheduled = false;
      window.__pottoFlushRaf = () => {
        rafScheduled = false;
        const batch = Array.from(rafQueue.entries());
        rafQueue.clear();
        const ts = performance.now();
        for (const [, cb] of batch) {
          try {
            cb(ts);
          } catch (e) {
            console.error(e);
          }
        }
      };
      window.requestAnimationFrame = (cb) => {
        if (!nativeHidden()) return nativeRaf(cb);
        const id = nextId++;
        rafQueue.set(id, cb);
        if (!rafScheduled) {
          rafScheduled = true;
          if (window.ipc && typeof window.ipc.postMessage === "function") {
            window.ipc.postMessage(JSON.stringify({ type: "headless_raf" }));
          } else {
            setTimeout(window.__pottoFlushRaf, 16);
          }
        }
        return id;
      };
      window.cancelAnimationFrame = (id) => {
        if (rafQueue.has(id)) {
          rafQueue.delete(id);
        } else {
          nativeCancel(id);
        }
      };

      const origGetContext = HTMLCanvasElement.prototype.getContext;
      HTMLCanvasElement.prototype.getContext = function (type, attrs) {
        if (type === "webgl" || type === "webgl2" || type === "experimental-webgl") {
          return origGetContext.call(this, type, { ...(attrs || {}), preserveDrawingBuffer: true });
        }
        return origGetContext.call(this, type, attrs);
      };

      // Occluded alpha=0 WKWebView pauses CoreAnimation CSS transitions & @keyframes AND freezes
      // `document.timeline.currentTime` while `performance.now()` advances, stalling motion/react
      // and Mantine WAAPI fade-ins at `opacity: 0`. Settle finite WAAPI animations cleanly in
      // headless mode ONLY (skipping infinite loops).
      if (typeof Element !== "undefined" && typeof Element.prototype.animate === "function") {
        const origAnimate = Element.prototype.animate;
        Element.prototype.animate = function (keyframes, options) {
          const anim = origAnimate.call(this, keyframes, options);
          try {
            const iters =
              options && typeof options === "object" && "iterations" in options
                ? options.iterations
                : 1;
            const finite = iters !== Infinity && Number.isFinite(Number(iters ?? 1));
            if (finite) {
              anim.finish();
            }
          } catch (_) {}
          return anim;
        };
      }

      // Neutralize CSS motion AND synthesize animationend/transitionend via the 60fps Rust rAF
      // clock in headless mode ONLY so state machines waiting for motion events settle immediately.
      const disableHeadlessCssMotion = () => {
        if (document.getElementById("__potto_headless_motion__")) return;
        const st = document.createElement("style");
        st.id = "__potto_headless_motion__";
        st.textContent =
          "*,*::before,*::after{transition-duration:0s !important;transition-delay:0s !important;animation-duration:0s !important;animation-delay:0s !important;animation-name:none !important;}";
        (document.head || document.documentElement)?.appendChild(st);
      };
      if (document.head || document.documentElement) {
        disableHeadlessCssMotion();
      } else {
        document.addEventListener("DOMContentLoaded", disableHeadlessCssMotion, { once: true });
      }

      const MOTION_EVENTS = new Set([
        "animationend",
        "transitionend",
        "webkitAnimationEnd",
        "webkitTransitionEnd",
      ]);
      const motionTypes = new WeakMap();
      const motionPending = new WeakSet();
      const scheduleMotionEnd = (el) => {
        if (!el || motionPending.has(el)) return;
        motionPending.add(el);
        window.requestAnimationFrame(() => {
          window.requestAnimationFrame(() => {
            motionPending.delete(el);
            if (!el.isConnected) return;
            const types = motionTypes.get(el);
            if (!types || types.size === 0) return;
            for (const t of Array.from(types)) {
              try {
                el.dispatchEvent(new Event(t, { bubbles: true, cancelable: false }));
              } catch (_) {}
            }
          });
        });
      };
      const motionObserver = new MutationObserver((records) => {
        for (const rec of records) {
          if (rec.target instanceof Element && motionTypes.has(rec.target)) {
            scheduleMotionEnd(rec.target);
          }
        }
      });
      const origAdd = EventTarget.prototype.addEventListener;
      const origRem = EventTarget.prototype.removeEventListener;
      EventTarget.prototype.addEventListener = function (type, listener, opts) {
        origAdd.call(this, type, listener, opts);
        if (this instanceof Element && MOTION_EVENTS.has(type)) {
          let set = motionTypes.get(this);
          if (!set) {
            set = new Set();
            motionTypes.set(this, set);
            motionObserver.observe(this, { attributes: true, attributeFilter: ["class", "style"] });
          }
          set.add(type);
          scheduleMotionEnd(this);
        }
      };
      EventTarget.prototype.removeEventListener = function (type, listener, opts) {
        origRem.call(this, type, listener, opts);
        if (this instanceof Element && MOTION_EVENTS.has(type)) {
          const set = motionTypes.get(this);
          if (set) {
            set.delete(type);
            if (set.size === 0) motionTypes.delete(this);
          }
        }
      };
    } catch (_) {}
  }

  const MAX_ERRORS = 50;
  const errors = [];
  const pendingRpc = new Map();
  const dropListeners = new Set();
  const dragEventListeners = new Set();
  const eventListeners = new Set();
  const procOutputListeners = new Set();
  const procExitListeners = new Set();
  const closeRequestListeners = new Set();
  const fullscreenListeners = new Set();
  let nextRpcId = 1;
  let bootNotified = false;

  function post(msg) {
    if (window.ipc && typeof window.ipc.postMessage === "function") {
      window.ipc.postMessage(JSON.stringify(msg));
    }
  }

  function recordError(entry) {
    if (errors.length >= MAX_ERRORS) errors.shift();
    errors.push({ ts: Date.now(), ...entry });
  }

  window.addEventListener("error", (ev) => {
    if (ev.error || ev.message) {
      recordError({
        stage: "runtime",
        kind: ev.error?.name || "Error",
        message: String(ev.message || ev.error?.message || "Unknown error"),
        file: ev.filename || "",
        line: ev.lineno || 0,
        col: ev.colno || 0,
      });
    } else if (ev.target && ev.target !== window) {
      const el = ev.target;
      const src = el.src || el.href || "";
      recordError({
        stage: "resource",
        kind: "ResourceLoadError",
        message: `Failed to load <${String(el.tagName || "resource").toLowerCase()}>: ${src}`,
        file: src,
        line: 0,
        col: 0,
      });
    }
  }, true);

  function formatEventOrError(val) {
    if (val instanceof Error) {
      return val.stack
        ? `${val.name}: ${val.message} (${val.stack.split("\n")[0]})`
        : `${val.name}: ${val.message}`;
    }
    if (typeof Event !== "undefined" && val instanceof Event) {
      const tgt = val.target;
      const src = tgt?.src || tgt?.href || tgt?.currentSrc || "";
      const tag = tgt?.tagName
        ? `<${String(tgt.tagName).toLowerCase()}>`
        : (tgt?.constructor?.name || "target");
      return src ? `${val.type} event on ${tag} (${src})` : `${val.type} event on ${tag}`;
    }
    return null;
  }

  window.addEventListener("unhandledrejection", (ev) => {
    const reason = ev.reason;
    const formatted = formatEventOrError(reason);
    const kind =
      reason?.name ||
      (typeof Event !== "undefined" && reason instanceof Event ? "UnhandledEventRejection" : "UnhandledRejection");
    recordError({
      stage: "runtime",
      kind,
      message: formatted || String(reason?.message || reason || "Unhandled promise rejection"),
      file: "",
      line: 0,
      col: 0,
    });
  });

  const origConsoleError = console.error.bind(console);
  console.error = (...args) => {
    recordError({
      stage: "console",
      kind: "ConsoleError",
      message: args.map((a) => {
        if (typeof a === "string") return a;
        const formatted = formatEventOrError(a);
        if (formatted) return formatted;
        try { return JSON.stringify(a); } catch { return String(a); }
      }).join(" "),
      file: "",
      line: 0,
      col: 0,
    });
    origConsoleError(...args);
  };

  function rpc(method, params = {}) {
    return new Promise((resolve, reject) => {
      const id = `r_${nextRpcId++}`;
      pendingRpc.set(id, { resolve, reject });
      post({ type: "sys_rpc", id, method, params });
    });
  }

  function resolveRpc(id, ok, payload) {
    const entry = pendingRpc.get(id);
    if (!entry) return;
    pendingRpc.delete(id);
    if (ok) {
      entry.resolve(payload);
    } else {
      const err = new Error(payload?.message || String(payload || "RPC failed"));
      if (payload?.code) err.code = payload.code;
      entry.reject(err);
    }
  }

  // Native overlay titlebar drag-region support (macOS & Windows):
  // Supports [data-potto-drag-region], [data-tauri-drag-region], and CSS -webkit-app-region: drag
  // without blocking interactive controls inside the titlebar.
  const INTERACTIVE_DRAG_EXCLUDE =
    "button, a, input, textarea, select, option, label, summary, [role='button'], [role='link'], [role='menuitem'], [role='tab'], [contenteditable='true'], [data-potto-no-drag]";

  function isInDragRegion(target) {
    const el = target instanceof Element ? target : target?.parentElement;
    if (!el) return false;
    if (el.closest(INTERACTIVE_DRAG_EXCLUDE)) return false;
    if (el.closest("[data-potto-drag-region], [data-tauri-drag-region]")) return true;
    let cur = el;
    for (let depth = 0; cur && depth < 8; depth++) {
      try {
        const reg = window.getComputedStyle(cur).getPropertyValue("-webkit-app-region").trim();
        if (reg === "no-drag") return false;
        if (reg === "drag") return true;
      } catch (_) {}
      cur = cur.parentElement;
    }
    return false;
  }

  window.addEventListener("mousedown", (e) => {
    if (e.button !== 0 || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
    if (!isInDragRegion(e.target)) return;
    if (e.detail === 2) {
      e.preventDefault();
      post({ type: "window_toggle_maximize" });
    } else if (e.detail === 1) {
      e.preventDefault();
      post({ type: "window_drag" });
    }
  }, true);

  function notifyBoot() {
    if (bootNotified) return;
    bootNotified = true;
    // Use setTimeout instead of requestAnimationFrame because occluded/alpha=0 WKWebView pauses rAF.
    setTimeout(() => {
      post({ type: "boot_ready", errorCount: errors.length });
    }, 32);
  }

  if (document.readyState === "complete") {
    notifyBoot();
  } else {
    window.addEventListener("load", notifyBoot, { once: true });
    document.addEventListener("DOMContentLoaded", () => {
      setTimeout(notifyBoot, 120);
    }, { once: true });
    setTimeout(notifyBoot, 1500);
  }

  const sysApi = Object.freeze({
    env: "desktop",
    fs: Object.freeze({
      readText: (path) => rpc("fs.readText", { path }),
      readBytes: (path) => rpc("fs.readBytes", { path }),
      writeText: (path, content) => rpc("fs.writeText", { path, content }),
      writeBytes: (path, base64) => rpc("fs.writeBytes", { path, base64 }),
      list: (path = ".") => rpc("fs.list", { path }),
      glob: (pattern) => rpc("fs.glob", { pattern }),
      stat: (path) => rpc("fs.stat", { path }),
      exists: (path) => rpc("fs.exists", { path }),
      homeDir: () => rpc("fs.homeDir", {}),
      rename: (from, to) => rpc("fs.rename", { from, to }),
      mkdir: (path) => rpc("fs.mkdir", { path }),
      trash: (path) => rpc("fs.trash", { path }),
      remove: (path) => rpc("fs.remove", { path }),
      url: (path) => rpc("fs.url", { path }),
    }),
    win: Object.freeze({
      setTitle: (title) => rpc("win.setTitle", { title }),
      resize: (width, height) => rpc("win.resize", { width, height }),
      setZoom: (scale) => rpc("win.setZoom", { scale }),
      setCloseGuard: (enabled) => rpc("win.setCloseGuard", { enabled: Boolean(enabled) }),
      startDragging: () => rpc("win.startDragging", {}),
      toggleMaximize: () => rpc("win.toggleMaximize", {}),
      close: () => rpc("win.close", {}),
      isFullscreen: () => rpc("win.isFullscreen", {}),
      onCloseRequested: (cb) => {
        closeRequestListeners.add(cb);
        return () => closeRequestListeners.delete(cb);
      },
      onFullscreenChanged: (cb) => {
        fullscreenListeners.add(cb);
        return () => fullscreenListeners.delete(cb);
      },
    }),
    drop: Object.freeze({
      onFileDrop: (cb) => {
        dropListeners.add(cb);
        return () => dropListeners.delete(cb);
      },
      onDragEvent: (cb) => {
        dragEventListeners.add(cb);
        return () => dragEventListeners.delete(cb);
      },
    }),
    events: Object.freeze({
      emit: (action, payload = null) => rpc("events.emit", { action, payload }),
      on: (cb) => {
        eventListeners.add(cb);
        return () => eventListeners.delete(cb);
      },
    }),
    exec: Object.freeze({
      run: (program, args = [], opts = {}) => rpc("exec.run", { program, args, ...opts }),
      which: (program) => rpc("exec.which", { program }),
      spawn: (program, args = [], opts = {}) => rpc("exec.spawn", { program, args, ...opts }),
      write: (id, data) => rpc("exec.write", { id, data }),
      closeStdin: (id) => rpc("exec.closeStdin", { id }),
      kill: (id) => rpc("exec.kill", { id }),
      onOutput: (cb) => {
        procOutputListeners.add(cb);
        return () => procOutputListeners.delete(cb);
      },
      onExit: (cb) => {
        procExitListeners.add(cb);
        return () => procExitListeners.delete(cb);
      },
    }),
    db: Object.freeze({
      exec: (sql, params = []) => rpc("db.exec", { sql, params }),
      query: (sql, params = []) => rpc("db.query", { sql, params }),
      queryOne: (sql, params = []) => rpc("db.queryOne", { sql, params }),
      queryExternal: (path, sql, params = []) => rpc("db.queryExternal", { path, sql, params }),
    }),
    dialog: Object.freeze({
      openFile: (opts = {}) => rpc("dialog.openFile", opts),
      openDir: (opts = {}) => rpc("dialog.openDir", opts),
      saveFile: (opts = {}) => rpc("dialog.saveFile", opts),
    }),
    clipboard: Object.freeze({
      readText: () => rpc("clipboard.readText", {}),
      writeText: (text) => rpc("clipboard.writeText", { text }),
    }),
    net: Object.freeze({
      fetch: (url, opts = {}) => rpc("net.fetch", { url, ...opts }),
    }),
  });

  window.__pottoInternal = {
    post,
    rpc,
    resolveRpc,
    getErrors: () => errors.slice(),
    clearErrors: () => { errors.length = 0; },
    dispatchDrop: (paths, pos) => {
      for (const cb of dropListeners) {
        try { cb(paths, pos); } catch (e) { console.error(e); }
      }
    },
    dispatchDragEvent: (evt) => {
      for (const cb of dragEventListeners) {
        try { cb(evt); } catch (e) { console.error(e); }
      }
    },
    dispatchWindowEvent: (evt) => {
      if (!evt) return;
      if (evt.type === "close_requested") {
        for (const cb of closeRequestListeners) {
          try { cb(); } catch (e) { console.error(e); }
        }
      } else if (evt.type === "fullscreen") {
        for (const cb of fullscreenListeners) {
          try { cb(Boolean(evt.fullscreen)); } catch (e) { console.error(e); }
        }
      }
    },
    dispatchEvent: (evt) => {
      for (const cb of eventListeners) {
        try { cb(evt); } catch (e) { console.error(e); }
      }
    },
    dispatchProc: (evt) => {
      if (!evt) return;
      if (evt.stream === "exit") {
        for (const cb of procExitListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      } else {
        for (const cb of procOutputListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      }
    },
    sysApi,
  };

  Object.defineProperty(window, "potto", {
    value: sysApi,
    writable: false,
    configurable: false,
  });
})();
