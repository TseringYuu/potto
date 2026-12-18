// potto static Web runtime bridge — graceful browser fallback for "potto:sys".
// Injects zero CSS and zero DOM into user content.
(() => {
  if (window.__pottoInternal) return;

  const MAX_ERRORS = 50;
  const errors = [];
  const dropListeners = new Set();
  const eventListeners = new Set();
  const pickedFiles = new Map();
  let nextPickId = 1;
  const LS_PREFIX = "potto:web:fs:";

  function recordError(entry) {
    if (errors.length >= MAX_ERRORS) errors.shift();
    errors.push({ ts: Date.now(), ...entry });
  }

  window.addEventListener("error", (ev) => {
    recordError({
      stage: "runtime",
      kind: ev.error?.name || "Error",
      message: String(ev.message || ev.error?.message || "Unknown error"),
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
        const file = input.files?.[0];
        if (!file) return done({ path: null });
        const key = `$WEB_PICKED/${nextPickId++}/${file.name}`;
        pickedFiles.set(key, file);
        done({ path: key });
      });
      input.addEventListener("cancel", () => done({ path: null }));
      document.body.appendChild(input);
      input.click();
    });
  }

  window.addEventListener("dragover", (e) => {
    if (dropListeners.size > 0) e.preventDefault();
  });
  window.addEventListener("drop", (e) => {
    if (dropListeners.size === 0) return;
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
    }),
    win: Object.freeze({
      setTitle: async (title) => {
        document.title = String(title ?? "");
        return { ok: true };
      },
      resize: async () => ({ ok: true }),
    }),
    drop: Object.freeze({
      onFileDrop: (cb) => {
        dropListeners.add(cb);
        return () => dropListeners.delete(cb);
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
    }),
    db: Object.freeze({
      exec: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows); use localStorage or IndexedDB when env === 'web'."); },
      query: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
      queryOne: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
      queryExternal: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys db (SQLite) is only available on desktop (macOS/Windows)."); },
    }),
    exec: Object.freeze({
      run: async () => { throw webErr("UNSUPPORTED_IN_WEB", "potto:sys exec is not available in browser web builds."); },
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
