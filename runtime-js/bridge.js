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
    } catch (_) {}
  }

  const MAX_ERRORS = 50;
  const errors = [];
  const pendingRpc = new Map();
  const dropListeners = new Set();
  const eventListeners = new Set();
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

  window.addEventListener("unhandledrejection", (ev) => {
    const reason = ev.reason;
    recordError({
      stage: "runtime",
      kind: reason?.name || "UnhandledRejection",
      message: String(reason?.message || reason || "Unhandled promise rejection"),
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
      mkdir: (path) => rpc("fs.mkdir", { path }),
      remove: (path) => rpc("fs.remove", { path }),
      url: (path) => rpc("fs.url", { path }),
    }),
    win: Object.freeze({
      setTitle: (title) => rpc("win.setTitle", { title }),
      resize: (width, height) => rpc("win.resize", { width, height }),
    }),
    drop: Object.freeze({
      onFileDrop: (cb) => {
        dropListeners.add(cb);
        return () => dropListeners.delete(cb);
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
    dispatchEvent: (evt) => {
      for (const cb of eventListeners) {
        try { cb(evt); } catch (e) { console.error(e); }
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
