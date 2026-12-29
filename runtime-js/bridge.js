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

      // Headless CI runners and VMs often have tiny virtual displays (e.g. 800x600) while verifying
      // larger desktop viewports (e.g. 1400x860). Clamp screen.{width,height,availWidth,availHeight}
      // up to the live viewport dimensions in headless mode so responsive apps (e.g. draw.io) never
      // observe an impossible `screen.width < window.innerWidth` and collapse desktop panels.
      if (typeof Screen !== "undefined" && Screen.prototype) {
        const clampScreenProp = (prop, getViewportDim) => {
          const desc = Object.getOwnPropertyDescriptor(Screen.prototype, prop);
          if (!desc || !desc.get || !desc.configurable) return;
          const nativeGet = desc.get;
          Object.defineProperty(Screen.prototype, prop, {
            configurable: true,
            get() {
              const nat = Number(nativeGet.call(this)) || 0;
              const vp = Number(getViewportDim()) || 0;
              return vp > nat ? vp : nat;
            },
          });
        };
        clampScreenProp("width", () => Math.max(window.innerWidth || 0, window.__pottoDeclaredViewport?.width || 0));
        clampScreenProp("availWidth", () => Math.max(window.innerWidth || 0, window.__pottoDeclaredViewport?.width || 0));
        clampScreenProp("height", () => Math.max(window.innerHeight || 0, window.__pottoDeclaredViewport?.height || 0));
        clampScreenProp("availHeight", () => Math.max(window.innerHeight || 0, window.__pottoDeclaredViewport?.height || 0));
      }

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

      // Finish CSS motion at once AND synthesize animationend/transitionend via the 60fps Rust rAF
      // clock in headless mode ONLY so state machines waiting for motion events settle immediately.
      // The animations themselves have to stay: many elements are only visible where one ends.
      const disableHeadlessCssMotion = () => {
        if (document.getElementById("__potto_headless_motion__")) return;
        const st = document.createElement("style");
        st.id = "__potto_headless_motion__";
        st.textContent =
          "*,*::before,*::after{transition-duration:0s !important;transition-delay:0s !important;animation-duration:0s !important;animation-delay:0s !important;}";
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
      const motionSettled = new WeakSet();
      const scheduleMotionEnd = (el) => {
        if (!el || motionPending.has(el)) return;
        motionPending.add(el);
        window.requestAnimationFrame(() => {
          window.requestAnimationFrame(() => {
            if (!motionPending.delete(el) || !el.isConnected) return;
            const types = motionTypes.get(el);
            if (!types || types.size === 0) return;
            motionSettled.add(el);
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
      // Whenever the page does get to render, the browser reports the same ends itself. Whichever
      // comes first counts.
      for (const type of MOTION_EVENTS) {
        origAdd.call(window, type, (ev) => {
          if (!ev.isTrusted || motionPending.delete(ev.target)) return;
          if (motionSettled.delete(ev.target)) ev.stopImmediatePropagation();
        }, true);
      }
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

  // The host only listens to the page of a window. Frames of the same app share its API.
  const isFrame = window.parent !== window;
  if (isFrame) {
    try {
      if (window.parent.potto) {
        Object.defineProperty(window, "potto", { value: window.parent.potto });
        return;
      }
    } catch (_) {}
  }

  const MAX_ERRORS = 50;
  const errors = [];
  // Unique to this page: answers meant for the page before it, or for another window, can still
  // arrive here.
  const pageId = Array.from(crypto.getRandomValues(new Uint32Array(2)), (n) => n.toString(36)).join("");
  const pendingRpc = new Map();
  const dropListeners = new Set();
  const dragEventListeners = new Set();
  const eventListeners = new Set();
  const procOutputListeners = new Set();
  const procExitListeners = new Set();
  const fsWatchListeners = new Set();
  const ptyDataListeners = new Set();
  const ptyExitListeners = new Set();
  const sidecarMessageListeners = new Set();
  const sidecarStderrListeners = new Set();
  const sidecarExitListeners = new Set();
  const sidecarErrorListeners = new Set();
  const closeRequestListeners = new Set();
  const fullscreenListeners = new Set();
  const windowMessageListeners = new Set();
  const menuClickListeners = new Set();
  const trayClickListeners = new Set();
  const shortcutListeners = new Set();
  const activeNetStreams = new Map();
  let nextRpcId = 1;
  let totalRpcCount = 0;
  let lastRpcActivityAt = 0;
  let nextNetStreamId = 1;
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
      const msg = String(ev.message || ev.error?.message || "Unknown error");
      // W3C ResizeObserver spec mandates firing a benign notification when an observer callback
      // defers layout delivery to the next animation frame (common in Chromium/WebView2 with ECharts/grids).
      if (msg.startsWith("ResizeObserver loop")) return;
      recordError({
        stage: "runtime",
        kind: ev.error?.name || "Error",
        message: msg,
        file: ev.filename || "",
        line: ev.lineno || 0,
        col: ev.colno || 0,
      });
    } else if (ev.target && ev.target !== window) {
      const el = ev.target;
      const src = el.src || el.href || "";
      if (String(el.tagName || "").toUpperCase() === "LINK") {
        try {
          el.setAttribute("data-potto-load-failed", "1");
        } catch {}
      }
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

  // The page's own Content-Security-Policy applies on top of potto's. Report what only that one
  // blocks: it often is a leftover from another platform, and nothing else would show it.
  const pottoPolicy = document.querySelector('meta[http-equiv="Content-Security-Policy"]')?.content;
  const blockedByPotto = new Set();
  document.addEventListener("securitypolicyviolation", (ev) => {
    const blocked = `${ev.effectiveDirective} ${ev.blockedURI}`;
    if (!pottoPolicy) {
      // A page served by a sidecar, whose policy is its own business.
    } else if (ev.originalPolicy === pottoPolicy) {
      blockedByPotto.add(blocked);
    } else if (!blockedByPotto.has(blocked)) {
      recordError({
        stage: "resource",
        kind: "ContentSecurityPolicy",
        message: `The Content-Security-Policy in this page's HTML blocked ${ev.blockedURI || "inline code"} (${ev.effectiveDirective})`,
        file: ev.sourceFile || "",
        line: ev.lineNumber || 0,
        col: ev.columnNumber || 0,
      });
    }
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
    if (isFrame) {
      const err = new Error(`potto:sys ${method} is not available in a frame from another origin`);
      err.code = "UNSUPPORTED_IN_FRAME";
      return Promise.reject(err);
    }
    return new Promise((resolve, reject) => {
      const id = `r_${pageId}_${nextRpcId++}`;
      totalRpcCount++;
      lastRpcActivityAt = performance.now();
      pendingRpc.set(id, { resolve, reject });
      post({ type: "sys_rpc", id, method, params });
    });
  }

  function resolveRpc(id, ok, payload) {
    const entry = pendingRpc.get(id);
    if (!entry) return;
    pendingRpc.delete(id);
    lastRpcActivityAt = performance.now();
    if (ok) {
      entry.resolve(payload);
    } else {
      const err = new Error(payload?.message || String(payload || "RPC failed"));
      if (payload?.code) err.code = payload.code;
      entry.reject(err);
    }
  }

  // A response body as it arrives, to iterate over or to follow with callbacks. Callbacks added to
  // the handle first get what they have missed. (Same in web_bridge.js.)
  function createTextStream({ onChunk, onEnd, onDone, onError }) {
    const unread = [];
    const listeners = { chunk: [], end: [], error: [] };
    let waiting = null;
    let outcome = null;
    let settleDone;
    const done = new Promise((resolve, reject) => { settleDone = { end: resolve, error: reject }; });
    done.catch(() => {});

    const call = (cb, value) => {
      try { cb(value); } catch (e) { console.error(e); }
    };
    const listen = (kind, cb) => {
      if (typeof cb === "function") {
        listeners[kind].push(cb);
        if (kind === "chunk") unread.slice().forEach((chunk) => call(cb, chunk));
        else if (outcome?.kind === kind) call(cb, outcome.value);
      }
      return handle;
    };
    const settle = (kind, value) => {
      if (outcome) return;
      outcome = { kind, value };
      listeners[kind].forEach((cb) => call(cb, value));
      if (waiting) {
        if (kind === "end") waiting.resolve({ value: undefined, done: true });
        else waiting.reject(value);
        waiting = null;
      }
      settleDone[kind](value);
    };
    const handle = {
      done,
      onChunk: (cb) => listen("chunk", cb),
      onEnd: (cb) => listen("end", cb),
      onDone: (cb) => listen("end", cb),
      onError: (cb) => listen("error", cb),
      [Symbol.asyncIterator]: () => ({
        next: () => {
          if (unread.length > 0) return Promise.resolve({ value: unread.shift(), done: false });
          if (outcome?.kind === "error") return Promise.reject(outcome.value);
          if (outcome) return Promise.resolve({ value: undefined, done: true });
          return new Promise((resolve, reject) => { waiting = { resolve, reject }; });
        },
      }),
    };
    handle.onChunk(onChunk).onEnd(onEnd).onDone(onDone).onError(onError);
    return {
      handle,
      push: (chunk) => {
        listeners.chunk.forEach((cb) => call(cb, chunk));
        if (waiting) {
          waiting.resolve({ value: chunk, done: false });
          waiting = null;
        } else {
          unread.push(chunk);
        }
      },
      end: (totalBytes) => settle("end", { totalBytes }),
      fail: (err) => settle("error", err),
    };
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
      post({ type: "boot_ready", errors: errors.map((e) => e.message) });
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
      dataDir: () => rpc("fs.dataDir", {}),
      rename: (from, to) => rpc("fs.rename", { from, to }),
      mkdir: (path) => rpc("fs.mkdir", { path }),
      trash: (path) => rpc("fs.trash", { path }),
      remove: (path) => rpc("fs.remove", { path }),
      url: (path) => rpc("fs.url", { path }),
      watch: (path, opts = {}) => rpc("fs.watch", { path, ...opts }),
      unwatch: (id) => rpc("fs.unwatch", { id }),
      onWatch: (cb) => {
        fsWatchListeners.add(cb);
        return () => fsWatchListeners.delete(cb);
      },
    }),
    app: Object.freeze({
      paths: () => rpc("app.paths", {}),
      checkUpdate: (url, opts = {}) => rpc("app.checkUpdate", { url, ...opts }),
    }),
    win: Object.freeze({
      get label() { return window.__pottoWindowLabel || "main"; },
      open: (opts = {}) => rpc("win.open", opts),
      list: () => rpc("win.list", {}),
      focus: (label) => rpc("win.focus", label ? { label } : {}),
      emit: (target, event, payload = null) => rpc("win.emit", { target, event, payload }),
      onMessage: (cb) => {
        windowMessageListeners.add(cb);
        return () => windowMessageListeners.delete(cb);
      },
      setTitle: (title, label) => rpc("win.setTitle", label ? { title, label } : { title }),
      resize: (width, height, label) => rpc("win.resize", label ? { width, height, label } : { width, height }),
      setZoom: (scale, label) => rpc("win.setZoom", label ? { scale, label } : { scale }),
      setCloseGuard: (enabled, label) => rpc("win.setCloseGuard", label ? { enabled: Boolean(enabled), label } : { enabled: Boolean(enabled) }),
      startDragging: () => rpc("win.startDragging", {}),
      toggleMaximize: () => rpc("win.toggleMaximize", {}),
      close: (label) => rpc("win.close", label ? { label } : {}),
      isFullscreen: (label) => rpc("win.isFullscreen", label ? { label } : {}),
      onCloseRequested: (cb) => {
        closeRequestListeners.add(cb);
        return () => closeRequestListeners.delete(cb);
      },
      onFullscreenChanged: (cb) => {
        fullscreenListeners.add(cb);
        return () => fullscreenListeners.delete(cb);
      },
    }),
    menu: Object.freeze({
      set: (menus) => rpc("menu.set", { menus }),
      onClick: (cb) => {
        menuClickListeners.add(cb);
        return () => menuClickListeners.delete(cb);
      },
    }),
    tray: Object.freeze({
      set: (opts = {}) => rpc("tray.set", opts),
      remove: () => rpc("tray.remove", {}),
      onClick: (cb) => {
        trayClickListeners.add(cb);
        return () => trayClickListeners.delete(cb);
      },
    }),
    shortcut: Object.freeze({
      register: (accelerator) => rpc("shortcut.register", { accelerator }),
      unregister: (accelerator) => rpc("shortcut.unregister", { accelerator }),
      list: () => rpc("shortcut.list", {}),
      onTrigger: (cb) => {
        shortcutListeners.add(cb);
        return () => shortcutListeners.delete(cb);
      },
    }),
    notify: Object.freeze({
      send: (opts = {}) => rpc("notify.send", opts),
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
    pty: Object.freeze({
      spawn: (opts = {}) => rpc("pty.spawn", opts || {}),
      write: (id, data) => rpc("pty.write", { id, data }),
      resize: (id, cols, rows) => rpc("pty.resize", { id, cols, rows }),
      kill: (id) => rpc("pty.kill", { id }),
      list: () => rpc("pty.list", {}),
      onData: (cb) => {
        ptyDataListeners.add(cb);
        return () => ptyDataListeners.delete(cb);
      },
      onExit: (cb) => {
        ptyExitListeners.add(cb);
        return () => ptyExitListeners.delete(cb);
      },
    }),
    sidecar: Object.freeze({
      start: (name, opts = {}) => rpc("sidecar.start", { name, ...(opts || {}) }),
      stop: (name) => rpc("sidecar.stop", { name }),
      status: (name) => rpc("sidecar.status", { name }),
      list: () => rpc("sidecar.list", {}),
      call: (name, method, params = null, opts = {}) =>
        rpc("sidecar.call", { name, method, params, ...(opts || {}) }),
      send: (name, data) => rpc("sidecar.send", { name, data }),
      fetch: (name, path = "/", opts = {}) =>
        rpc("sidecar.fetch", { name, path, ...(opts || {}) }),
      onMessage: (cb) => {
        sidecarMessageListeners.add(cb);
        return () => sidecarMessageListeners.delete(cb);
      },
      onStderr: (cb) => {
        sidecarStderrListeners.add(cb);
        return () => sidecarStderrListeners.delete(cb);
      },
      onExit: (cb) => {
        sidecarExitListeners.add(cb);
        return () => sidecarExitListeners.delete(cb);
      },
      onError: (cb) => {
        sidecarErrorListeners.add(cb);
        return () => sidecarErrorListeners.delete(cb);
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
      abortStream: (id) => rpc("net.abortStream", { id }),
      fetchStream: async (url, opts = {}) => {
        const id = `ns_${pageId}_${nextNetStreamId++}`;
        const { onChunk, onEnd, onDone, onError, ...reqOpts } = opts || {};
        const stream = createTextStream({ onChunk, onEnd, onDone, onError });
        activeNetStreams.set(id, stream);
        let head;
        try {
          head = await rpc("net.fetchStream", { id, url, ...reqOpts });
        } catch (err) {
          activeNetStreams.delete(id);
          throw err;
        }
        return Object.assign(stream.handle, {
          id,
          status: head.status,
          ok: head.ok,
          url: head.url,
          headers: head.headers || {},
          abort: () => rpc("net.abortStream", { id }),
        });
      },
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
    dispatchFsWatch: (evt) => {
      if (!evt) return;
      for (const cb of fsWatchListeners) {
        try { cb(evt); } catch (e) { console.error(e); }
      }
    },
    dispatchPty: (evt) => {
      if (!evt) return;
      if (evt.type === "exit") {
        for (const cb of ptyExitListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      } else {
        for (const cb of ptyDataListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      }
    },
    dispatchSidecar: (evt) => {
      if (!evt) return;
      if (evt.type === "exit") {
        for (const cb of sidecarExitListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      } else if (evt.type === "stderr") {
        for (const cb of sidecarStderrListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      } else if (evt.type === "error") {
        for (const cb of sidecarErrorListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      } else {
        for (const cb of sidecarMessageListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
      }
    },
    dispatchNetStream: (evt) => {
      if (!evt || !evt.id) return;
      const stream = activeNetStreams.get(evt.id);
      if (!stream) return;
      if (evt.type === "chunk") {
        stream.push(String(evt.data ?? ""));
        return;
      }
      activeNetStreams.delete(evt.id);
      if (evt.type === "end") {
        stream.end(Number(evt.totalBytes || 0));
      } else {
        const err = new Error(evt.message || "HTTP stream error");
        if (evt.code) err.code = evt.code;
        stream.fail(err);
      }
    },
    dispatchWindowMessage: (msg) => {
      for (const cb of windowMessageListeners) {
        try { cb(msg); } catch (e) { console.error(e); }
      }
    },
    dispatchMenuClick: (id) => {
      for (const cb of menuClickListeners) {
        try { cb(id); } catch (e) { console.error(e); }
      }
    },
    dispatchTrayClick: (id) => {
      for (const cb of trayClickListeners) {
        try { cb(id); } catch (e) { console.error(e); }
      }
    },
    dispatchShortcut: (accelerator) => {
      for (const cb of shortcutListeners) {
        try { cb(accelerator); } catch (e) { console.error(e); }
      }
    },
    rpcStats: () => ({
      pending: pendingRpc.size,
      total: totalRpcCount,
      quietMs: totalRpcCount > 0 ? Math.max(0, Math.round(performance.now() - lastRpcActivityAt)) : 999999,
    }),
    sysApi,
  };

  Object.defineProperty(window, "potto", {
    value: sysApi,
    writable: false,
    configurable: false,
  });
})();
