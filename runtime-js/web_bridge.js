// potto static Web runtime bridge — graceful browser fallback for "potto:sys".
// Injects zero CSS and zero DOM into user content.
(() => {
  if (window.__pottoInternal) return;

  const MAX_ERRORS = 50;
  const errors = [];
  const dropListeners = new Set();
  const dragEventListeners = new Set();
  const eventListeners = new Set();
  const windowMessageListeners = new Set();
  const activeWebStreams = new Map();
  let nextWebStreamId = 1;
  const winChannel = typeof BroadcastChannel === "function" ? new BroadcastChannel("potto:win") : null;
  if (winChannel) {
    winChannel.onmessage = (ev) => {
      for (const cb of windowMessageListeners) {
        try { cb(ev.data); } catch (e) { console.error(e); }
      }
    };
  }
  const pickedFiles = new Map();
  let nextPickId = 1;
  const LS_PREFIX = "potto:web:fs:";
  // The site can be hosted below any path. What starts with a slash is meant from here.
  const siteRoot = new URL("../", document.currentScript?.src || document.baseURI);

  function recordError(entry) {
    if (errors.length >= MAX_ERRORS) errors.shift();
    errors.push({ ts: Date.now(), ...entry });
  }

  window.addEventListener("error", (ev) => {
    const msg = String(ev.message || ev.error?.message || "Unknown error");
    if (msg.startsWith("ResizeObserver loop")) return;
    recordError({
      stage: "runtime",
      kind: ev.error?.name || "Error",
      message: msg,
    });
  }, true);

  window.addEventListener("unhandledrejection", (ev) => {
    recordError({
      stage: "runtime",
      kind: ev.reason?.name || "UnhandledRejection",
      message: String(ev.reason?.message || ev.reason || "Unhandled rejection"),
    });
  });

  function webErr(code, message) {
    const err = new Error(message);
    err.code = code;
    return err;
  }

  function bytesToBase64(u8) {
    let bin = "";
    const chunk = 0x8000;
    for (let i = 0; i < u8.length; i += chunk) {
      bin += String.fromCharCode(...u8.subarray(i, i + chunk));
    }
    return btoa(bin);
  }

  function base64ToBytes(b64) {
    const bin = atob(b64);
    const u8 = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) u8[i] = bin.charCodeAt(i);
    return u8;
  }

  function triggerDownload(filename, blob) {
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename || "download";
    a.style.display = "none";
    document.body.appendChild(a);
    a.click();
    setTimeout(() => {
      a.remove();
      URL.revokeObjectURL(url);
    }, 1000);
  }

  function pickBrowserFile(opts = {}) {
    return new Promise((resolve) => {
      const input = document.createElement("input");
      input.type = "file";
      if (opts.multiple) input.multiple = true;
      input.style.display = "none";
      const exts = (opts.filters || [])
        .flatMap((f) => f.extensions || [])
        .map((e) => (e.startsWith(".") ? e : `.${e}`));
      if (exts.length > 0) input.accept = exts.join(",");
      let settled = false;
      const done = (val) => {
        if (settled) return;
        settled = true;
        input.remove();
        resolve(val);
      };
      input.addEventListener("change", () => {
        const list = Array.from(input.files || []);
        if (list.length === 0) return done({ path: null, paths: [] });
        const keys = list.map((file) => {
          const key = `$WEB_PICKED/${nextPickId++}/${file.name}`;
          pickedFiles.set(key, file);
          return key;
        });
        done({ path: keys[0], paths: keys });
      });
      input.addEventListener("cancel", () => done({ path: null, paths: [] }));
      document.body.appendChild(input);
      input.click();
    });
  }

  // A response body as it arrives, to iterate over or to follow with callbacks. Callbacks added to
  // the handle first get what they have missed. (Same in bridge.js.)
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

  window.addEventListener("dragover", (e) => {
    if (dropListeners.size > 0 || dragEventListeners.size > 0) e.preventDefault();
  });
  window.addEventListener("drop", (e) => {
    if (dropListeners.size === 0 && dragEventListeners.size === 0) return;
    e.preventDefault();
    const files = Array.from(e.dataTransfer?.files || []);
    const paths = files.map((file) => {
      const key = `$WEB_DROPPED/${nextPickId++}/${file.name}`;
      pickedFiles.set(key, file);
      return key;
    });
    for (const cb of dropListeners) {
      try { cb(paths, [e.clientX, e.clientY]); } catch (err) { console.error(err); }
    }
    for (const cb of dragEventListeners) {
      try { cb({ type: "drop", paths, position: { x: e.clientX, y: e.clientY } }); } catch (err) { console.error(err); }
    }
  });

  const sysApi = Object.freeze({
    env: "web",
    fs: Object.freeze({
      readText: async (path) => {
        if (pickedFiles.has(path)) return await pickedFiles.get(path).text();
        const stored = localStorage.getItem(LS_PREFIX + path);
        if (stored !== null) return stored;
        throw webErr("NOT_FOUND", `File not found in browser storage: ${path}`);
      },
      readBytes: async (path) => {
        if (pickedFiles.has(path)) {
          const buf = await pickedFiles.get(path).arrayBuffer();
          const u8 = new Uint8Array(buf);
          return { base64: bytesToBase64(u8), bytes: u8.length };
        }
        const stored = localStorage.getItem(LS_PREFIX + "b64:" + path);
        if (stored !== null) {
          return { base64: stored, bytes: base64ToBytes(stored).length };
        }
        throw webErr("NOT_FOUND", `Binary file not found in browser storage: ${path}`);
      },
      writeText: async (path, content) => {
        const text = String(content ?? "");
        if (String(path).startsWith("$WEB_SAVE/")) {
          const name = String(path).slice("$WEB_SAVE/".length) || "export.txt";
          triggerDownload(name, new Blob([text], { type: "text/plain;charset=utf-8" }));
          return { bytes: text.length, path };
        }
        localStorage.setItem(LS_PREFIX + path, text);
        return { bytes: text.length, path };
      },
      writeBytes: async (path, base64) => {
        const u8 = base64ToBytes(base64);
        if (String(path).startsWith("$WEB_SAVE/")) {
          const name = String(path).slice("$WEB_SAVE/".length) || "export.bin";
          triggerDownload(name, new Blob([u8], { type: "application/octet-stream" }));
          return { bytes: u8.length, path };
        }
        localStorage.setItem(LS_PREFIX + "b64:" + path, base64);
        return { bytes: u8.length, path };
      },
      list: async (prefix = "") => {
        const out = [];
        const norm = prefix === "." ? "" : String(prefix);
        for (let i = 0; i < localStorage.length; i++) {
          const k = localStorage.key(i) || "";
          if (k.startsWith(LS_PREFIX)) {
            const rel = k.slice(LS_PREFIX.length).replace(/^b64:/, "");
            if (!norm || rel.startsWith(norm)) {
              out.push({ name: rel.split("/").pop() || rel, path: rel, is_dir: false, size: (localStorage.getItem(k) || "").length });
            }
          }
        }
        return out;
      },
      glob: async () => [],
      stat: async (path) => {
        if (pickedFiles.has(path)) {
          const f = pickedFiles.get(path);
          return { path: String(path), is_dir: false, is_file: true, size: f.size };
        }
        const textVal = localStorage.getItem(LS_PREFIX + path);
        if (textVal !== null) {
          return { path: String(path), is_dir: false, is_file: true, size: textVal.length };
        }
        const b64Val = localStorage.getItem(LS_PREFIX + "b64:" + path);
        if (b64Val !== null) {
          return { path: String(path), is_dir: false, is_file: true, size: base64ToBytes(b64Val).length };
        }
        throw webErr("NOT_FOUND", `File not found in browser storage: ${path}`);
      },
      mkdir: async () => ({ ok: true }),
      homeDir: async () => "/web-home",
      dataDir: async () => "$DATA",
      exists: async (path) => {
        const has = pickedFiles.has(path)
          || localStorage.getItem(LS_PREFIX + path) !== null
          || localStorage.getItem(LS_PREFIX + "b64:" + path) !== null;
        return { exists: has, is_dir: false, is_file: has, path: String(path) };
      },
      rename: async (from, to) => {
        const textVal = localStorage.getItem(LS_PREFIX + from);
        if (textVal !== null) {
          localStorage.setItem(LS_PREFIX + to, textVal);
          localStorage.removeItem(LS_PREFIX + from);
          return { ok: true, path: String(to) };
        }
        const b64Val = localStorage.getItem(LS_PREFIX + "b64:" + from);
        if (b64Val !== null) {
          localStorage.setItem(LS_PREFIX + "b64:" + to, b64Val);
          localStorage.removeItem(LS_PREFIX + "b64:" + from);
          return { ok: true, path: String(to) };
        }
        throw webErr("NOT_FOUND", `File not found in browser storage: ${from}`);
      },
      trash: async (path) => {
        pickedFiles.delete(path);
        localStorage.removeItem(LS_PREFIX + path);
        localStorage.removeItem(LS_PREFIX + "b64:" + path);
        return { ok: true, trashed: false };
      },
      remove: async (path) => {
        pickedFiles.delete(path);
        localStorage.removeItem(LS_PREFIX + path);
        localStorage.removeItem(LS_PREFIX + "b64:" + path);
        return { ok: true };
      },
      url: async (path) => {
        if (pickedFiles.has(path)) return URL.createObjectURL(pickedFiles.get(path));
        return String(path);
      },
      watch: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys fs.watch is only available on desktop (macOS/Windows)."); },
      unwatch: async () => ({ ok: true, removed: false }),
      onWatch: () => () => {},
    }),
    app: Object.freeze({
      paths: async () => ({
        appId: "web",
        name: document.title || "Potto Web App",
        version: "0.0.0",
        dataDir: "$DATA",
        cacheDir: "$CACHE",
        appDir: ".",
      }),
      checkUpdate: async (url) => {
        const resp = await window.fetch(url, { headers: { Accept: "application/json" } });
        if (!resp.ok) throw webErr("NET_ERROR", `update manifest failed with HTTP ${resp.status}`);
        const m = await resp.json();
        return {
          updateAvailable: false,
          currentVersion: "0.0.0",
          latestVersion: String(m.version || "0.0.0"),
          platform: "web",
          url: m.url || null,
          sha256: m.sha256 || null,
          notes: m.notes || null,
          pubDate: m.pub_date || m.pubDate || null,
        };
      },
    }),
    win: Object.freeze({
      label: "main",
      open: async (opts = {}) => {
        const url = String(opts.url || "/");
        const target = /^\/(?!\/)/.test(url) ? new URL(url.slice(1), siteRoot).href : url;
        const w = window.open(target, opts.label || "_blank");
        return { ok: Boolean(w), label: opts.label || "popup", alreadyOpen: false };
      },
      list: async () => ["main"],
      focus: async () => { window.focus(); return { ok: true, focused: true }; },
      emit: async (target, event, payload = null) => {
        const msg = { from: "main", target, event, payload };
        if (winChannel) winChannel.postMessage(msg);
        return { ok: true };
      },
      onMessage: (cb) => {
        windowMessageListeners.add(cb);
        return () => windowMessageListeners.delete(cb);
      },
      setTitle: async (title) => {
        document.title = String(title ?? "");
        return { ok: true };
      },
      resize: async () => ({ ok: true }),
      setZoom: async (scale) => {
        document.documentElement.style.zoom = scale === 1 ? "" : String(scale);
        return { ok: true };
      },
      setCloseGuard: async () => ({ ok: true }),
      startDragging: async () => ({ ok: true }),
      toggleMaximize: async () => ({ ok: true }),
      close: async () => ({ ok: true }),
      isFullscreen: async () => Boolean(document.fullscreenElement),
      onCloseRequested: () => () => {},
      onFullscreenChanged: (cb) => {
        const handler = () => cb(Boolean(document.fullscreenElement));
        document.addEventListener("fullscreenchange", handler);
        return () => document.removeEventListener("fullscreenchange", handler);
      },
    }),
    menu: Object.freeze({
      set: async () => ({ ok: false, applied: false }),
      onClick: () => () => {},
    }),
    tray: Object.freeze({
      set: async () => ({ ok: false, applied: false }),
      remove: async () => ({ ok: true, removed: false }),
      onClick: () => () => {},
    }),
    shortcut: Object.freeze({
      register: async () => ({ ok: false, accelerator: "" }),
      unregister: async () => ({ ok: true, removed: false }),
      list: async () => [],
      onTrigger: () => () => {},
    }),
    notify: Object.freeze({
      send: async (opts = {}) => {
        if (typeof Notification === "undefined") return { ok: false, delivered: false };
        if (Notification.permission === "default") {
          try { await Notification.requestPermission(); } catch (_) {}
        }
        if (Notification.permission === "granted") {
          new Notification(String(opts.title || ""), { body: String(opts.body || "") });
          return { ok: true, delivered: true };
        }
        return { ok: false, delivered: false };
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
      emit: async (action, payload = null) => {
        const evt = { seq: Date.now(), ts_ms: Date.now(), action, payload };
        for (const cb of eventListeners) {
          try { cb(evt); } catch (e) { console.error(e); }
        }
        return { ok: true, seq: evt.seq };
      },
      on: (cb) => {
        eventListeners.add(cb);
        return () => eventListeners.delete(cb);
      },
    }),
    dialog: Object.freeze({
      openFile: (opts = {}) => pickBrowserFile(opts),
      openDir: async () => ({ path: null }),
      saveFile: async (opts = {}) => ({ path: `$WEB_SAVE/${opts.defaultName || "export.dat"}` }),
    }),
    clipboard: Object.freeze({
      readText: async () => navigator.clipboard.readText(),
      writeText: async (text) => {
        await navigator.clipboard.writeText(String(text ?? ""));
        return { ok: true };
      },
    }),
    net: Object.freeze({
      fetch: async (url, opts = {}) => {
        const resp = await window.fetch(url, {
          method: opts.method || "GET",
          headers: opts.headers || undefined,
          body: opts.body,
        });
        const headers = {};
        resp.headers.forEach((v, k) => { headers[k] = v; });
        const body = await resp.text();
        return { status: resp.status, ok: resp.ok, url: resp.url, headers, body };
      },
      abortStream: async (id) => {
        const ctrl = activeWebStreams.get(id);
        if (ctrl) {
          ctrl.abort();
          activeWebStreams.delete(id);
          return { ok: true, aborted: true };
        }
        return { ok: true, aborted: false };
      },
      fetchStream: async (url, opts = {}) => {
        const id = `ws_${nextWebStreamId++}`;
        const ctrl = new AbortController();
        activeWebStreams.set(id, ctrl);
        let resp;
        try {
          resp = await window.fetch(url, {
            method: opts.method || "GET",
            headers: opts.headers || undefined,
            body: opts.body,
            signal: ctrl.signal,
          });
        } catch (err) {
          activeWebStreams.delete(id);
          throw err;
        }
        const headers = {};
        resp.headers.forEach((v, k) => { headers[k] = v; });
        const stream = createTextStream(opts);

        (async () => {
          const reader = resp.body ? resp.body.getReader() : null;
          const decoder = new TextDecoder();
          let totalBytes = 0;
          try {
            while (reader) {
              const { value, done } = await reader.read();
              if (done) break;
              totalBytes += value.byteLength;
              const text = decoder.decode(value, { stream: true });
              if (text) stream.push(text);
            }
            const tail = decoder.decode();
            if (tail) stream.push(tail);
            stream.end(totalBytes);
          } catch (err) {
            stream.fail(err);
          } finally {
            activeWebStreams.delete(id);
          }
        })();

        return Object.assign(stream.handle, {
          id,
          status: resp.status,
          ok: resp.ok,
          url: resp.url,
          headers,
          abort: async () => { ctrl.abort(); activeWebStreams.delete(id); return { ok: true, aborted: true }; },
        });
      },
    }),
    db: Object.freeze({
      exec: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows); use localStorage or IndexedDB when env === 'web'."); },
      query: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
      queryOne: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
      queryExternal: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
    }),
    exec: Object.freeze({
      run: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys exec is not available in browser web builds."); },
      which: async () => ({ found: false, path: null }),
      spawn: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys exec.spawn is not available in browser web builds."); },
      write: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys exec.write is not available in browser web builds."); },
      closeStdin: async () => ({ ok: true }),
      kill: async () => ({ ok: true, killed: false }),
      onOutput: () => () => {},
      onExit: () => () => {},
    }),
    pty: Object.freeze({
      spawn: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys pty is only available on desktop (macOS/Windows)."); },
      write: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys pty is only available on desktop (macOS/Windows)."); },
      resize: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys pty is only available on desktop (macOS/Windows)."); },
      kill: async () => ({ ok: true, killed: false }),
      list: async () => [],
      onData: () => () => {},
      onExit: () => () => {},
    }),
    sidecar: Object.freeze({
      start: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys sidecar is only available on desktop (macOS/Windows)."); },
      stop: async () => ({ ok: true, stopped: false, name: "" }),
      status: async (name = "") => ({ name, running: false, pid: null, protocol: "jsonl", port: null, url: null, restarts: 0 }),
      list: async () => [],
      call: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys sidecar.call is only available on desktop (macOS/Windows)."); },
      send: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys sidecar.send is only available on desktop (macOS/Windows)."); },
      fetch: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys sidecar.fetch is only available on desktop (macOS/Windows)."); },
      onMessage: () => () => {},
      onStderr: () => () => {},
      onExit: () => () => {},
      onError: () => () => {},
    }),
  });

  window.__pottoInternal = {
    getErrors: () => errors.slice(),
    clearErrors: () => { errors.length = 0; },
    sysApi,
  };

  Object.defineProperty(window, "potto", {
    value: sysApi,
    writable: false,
    configurable: false,
  });
})();
