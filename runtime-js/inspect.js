// Content-agnostic Shadow-piercing DOM/ARIA/geometry inspector and interaction driver.
// Works on ANY HTML, CSS, SVG, Canvas, or custom Web Components without UI framework assumptions.
(() => {
  if (window.__pottoInspect) return;

  const INTERACTIVE_TAGS = new Set([
    "a", "button", "input", "select", "textarea", "summary", "details",
  ]);
  const INTERACTIVE_ROLES = new Set([
    "button", "link", "textbox", "checkbox", "radio", "switch", "tab",
    "menuitem", "option", "combobox", "slider", "spinbutton", "searchbox",
  ]);
  const MEDIA_OR_DATA_TAGS = new Set(["canvas", "svg", "table", "iframe", "video", "img"]);
  const SEMANTIC_TAGS = new Set([
    "main", "header", "footer", "nav", "aside", "section", "article", "form",
    "h1", "h2", "h3", "h4", "h5", "h6", "table", "canvas", "svg", "dialog",
    "a", "button", "input", "select", "textarea", "ul", "ol",
  ]);
  const SKIP_TAGS = new Set(["script", "style", "meta", "link", "noscript", "template"]);

  const refMap = new Map();

  function roundRect(r) {
    return [
      Math.round(r.left),
      Math.round(r.top),
      Math.round(r.width),
      Math.round(r.height),
    ];
  }

  function insideScrollableX(el) {
    let p = el.parentElement;
    while (p && p !== document.body && p !== document.documentElement) {
      const ox = window.getComputedStyle(p).overflowX;
      if (ox === "auto" || ox === "scroll") return true;
      p = p.parentElement;
    }
    return false;
  }

  function isVisibleStyle(style) {
    return style.display !== "none" && style.visibility !== "hidden" && parseFloat(style.opacity || "1") > 0;
  }

  function ownText(el) {
    let text = "";
    for (const node of el.childNodes) {
      if (node.nodeType === Node.TEXT_NODE) {
        text += node.textContent || "";
      }
    }
    return text.replace(/\s+/g, " ").trim();
  }

  function labelFor(el) {
    const aria = el.getAttribute?.("aria-label");
    if (aria) return aria.trim().slice(0, 80);
    const placeholder = el.getAttribute?.("placeholder");
    if (placeholder) return placeholder.trim().slice(0, 80);
    const txt = (el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
    return txt.slice(0, 80);
  }

  function isInteractive(el) {
    const tag = el.tagName.toLowerCase();
    if (INTERACTIVE_TAGS.has(tag)) {
      if (tag === "a" && !el.hasAttribute("href")) return false;
      return !el.disabled;
    }
    const role = (el.getAttribute("role") || "").toLowerCase();
    if (INTERACTIVE_ROLES.has(role)) return true;
    const tabindex = el.getAttribute("tabindex");
    return tabindex !== null && tabindex !== "-1";
  }

  function isSemantic(el, interactive) {
    const tag = el.tagName.toLowerCase();
    if (interactive || SEMANTIC_TAGS.has(tag) || tag.includes("-")) return true;
    return Boolean(
      el.id || el.getAttribute("role") || el.getAttribute("data-testid") || el.getAttribute("aria-label")
    );
  }

  function selectorHint(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE) return "";
    const tag = el.tagName.toLowerCase();
    if (el.id) return `#${el.id}`;
    const cls = typeof el.className === "string"
      ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).join(".")
      : "";
    return cls ? `${tag}.${cls}` : tag;
  }

  function isVisuallyHidden(el, style, rect) {
    if (el.classList?.contains("sr-only")) return true;
    const clipped =
      style.clip === "rect(0px, 0px, 0px, 0px)" ||
      (typeof style.clipPath === "string" && style.clipPath.includes("inset(50%)"));
    if (clipped) return true;
    return (
      rect.width <= 1 &&
      rect.height <= 1 &&
      (style.overflow === "hidden" || style.overflowX === "hidden" || style.overflowY === "hidden")
    );
  }

  function clippedRect(el, rect) {
    let left = rect.left;
    let top = rect.top;
    let right = rect.right;
    let bottom = rect.bottom;
    let p = el.parentElement;
    while (p && p !== document.body && p !== document.documentElement) {
      const ps = window.getComputedStyle(p);
      const clipsX = ps.overflowX === "hidden" || ps.overflowX === "clip" || ps.overflowX === "auto" || ps.overflowX === "scroll";
      const clipsY = ps.overflowY === "hidden" || ps.overflowY === "clip" || ps.overflowY === "auto" || ps.overflowY === "scroll";
      if (clipsX || clipsY) {
        const pr = p.getBoundingClientRect();
        if (clipsX) {
          left = Math.max(left, pr.left);
          right = Math.min(right, pr.right);
        }
        if (clipsY) {
          top = Math.max(top, pr.top);
          bottom = Math.min(bottom, pr.bottom);
        }
      }
      p = p.parentElement;
    }
    return { left, top, right, bottom };
  }

  function overlayRoot(el) {
    let cur = el;
    while (cur && cur !== document.body && cur !== document.documentElement) {
      const tag = cur.tagName.toLowerCase();
      const role = (cur.getAttribute?.("role") || "").toLowerCase();
      if (
        tag === "dialog" ||
        cur.hasAttribute?.("popover") ||
        cur.hasAttribute?.("data-potto-overlay") ||
        role === "dialog" || role === "alertdialog" || role === "menu" ||
        role === "listbox" || role === "tooltip"
      ) {
        return cur;
      }
      const st = window.getComputedStyle(cur);
      const pos = st.position;
      const z = parseInt(st.zIndex, 10);
      if (pos === "fixed" || pos === "sticky" || (pos === "absolute" && Number.isFinite(z) && z > 0)) {
        return cur;
      }
      cur = cur.parentElement;
    }
    return null;
  }

  function probeCanvasNonBlank(canvas) {
    try {
      const w = canvas.width | 0;
      const h = canvas.height | 0;
      if (w <= 0 || h <= 0) return false;
      const ctx2d = canvas.getContext("2d");
      if (ctx2d) {
        const stepX = Math.max(1, Math.floor(w / 5));
        const stepY = Math.max(1, Math.floor(h / 5));
        let first = null;
        let hasAlpha = false;
        for (let y = Math.floor(stepY / 2); y < h; y += stepY) {
          for (let x = Math.floor(stepX / 2); x < w; x += stepX) {
            const d = ctx2d.getImageData(x, y, 1, 1).data;
            if (d[3] > 0) hasAlpha = true;
            const key = `${d[0]},${d[1]},${d[2]},${d[3]}`;
            if (first === null) first = key;
            else if (first !== key) return true;
          }
        }
        return hasAlpha && first !== "0,0,0,0";
      }
      const gl = canvas.getContext("webgl2") || canvas.getContext("webgl") || canvas.getContext("experimental-webgl");
      if (gl && gl.drawingBufferWidth > 0 && gl.drawingBufferHeight > 0) {
        const bw = gl.drawingBufferWidth;
        const bh = gl.drawingBufferHeight;
        const px = new Uint8Array(4);
        let first = null;
        for (let gy = 1; gy <= 4; gy++) {
          for (let gx = 1; gx <= 4; gx++) {
            const x = Math.min(bw - 1, Math.floor((bw * gx) / 5));
            const y = Math.min(bh - 1, Math.floor((bh * gy) / 5));
            gl.readPixels(x, y, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
            const key = `${px[0]},${px[1]},${px[2]},${px[3]}`;
            if (first === null) first = key;
            else if (first !== key) return true;
          }
        }
        return first !== null && first !== "0,0,0,0" && first !== "0,0,0,255";
      }
      return null;
    } catch (_) {
      return null;
    }
  }

  function runInspect(reqId) {
    refMap.clear();
    const layoutIssues = [];
    const interactiveTargets = [];
    const interactiveBoxes = [];
    const canvases = [];
    let refCounter = 1;
    let nodeBudget = 160;
    let visibleBoxCount = 0;

    const vw = window.innerWidth;
    const vh = window.innerHeight;

    function checkGeometry(el, tag, style, rect, ref, interactive) {
      const w = rect.width;
      const h = rect.height;
      if (w > 0 && h > 0) visibleBoxCount++;

      // 1. Collapsed visible element (ignore sr-only, empty focus sentinels, and Monaco decorative canvases)
      if ((w === 0 || h === 0) && (interactive || MEDIA_OR_DATA_TAGS.has(tag) || tag.includes("-"))) {
        const isFocusSentinel =
          (tag === "div" || tag === "span") &&
          el.hasAttribute("tabindex") &&
          ownText(el).length === 0 &&
          el.children.length === 0;
        const isMonacoAuxCanvas =
          tag === "canvas" && Boolean(el.closest?.(".monaco-editor"));
        if (!isVisuallyHidden(el, style, rect) && !isFocusSentinel && !isMonacoAuxCanvas && layoutIssues.length < 30) {
          layoutIssues.push({
            severity: "error",
            code: "ZERO_SIZE_VISIBLE",
            ref: ref || null,
            tag,
            id: el.id || null,
            rect: roundRect(rect),
          });
        }
        return;
      }

      if (w <= 0 || h <= 0) return;

      // 2. Horizontal viewport overflow (skip elements inside horizontally scrollable containers)
      if (rect.right > vw + 2 && style.position !== "fixed" && el !== document.body && !insideScrollableX(el)) {
        if (layoutIssues.length < 30) {
          layoutIssues.push({
            severity: "warn",
            code: "VIEWPORT_OVERFLOW",
            ref: ref || null,
            tag,
            id: el.id || null,
            overflow_px: Math.round(rect.right - vw),
            rect: roundRect(rect),
          });
        }
      }

      // 3. Clipped/truncated text (only when overflow is hidden/clip, not sr-only, scroll/auto, or intentional ellipsis)
      const ox = style.overflowX;
      const oy = style.overflowY;
      const intentionalEllipsis = style.textOverflow === "ellipsis" && style.whiteSpace === "nowrap";
      const clipX = (ox === "hidden" || ox === "clip") && el.scrollWidth > el.clientWidth + 2 && !intentionalEllipsis;
      const clipY = (oy === "hidden" || oy === "clip") && el.scrollHeight > el.clientHeight + 2;
      if ((clipX || clipY) && ownText(el).length > 0 && !isVisuallyHidden(el, style, rect) && !el.hasAttribute("data-potto-ellipsis-ok")) {
        if (layoutIssues.length < 30) {
          layoutIssues.push({
            severity: "warn",
            code: "TEXT_TRUNCATION",
            ref: ref || null,
            tag,
            text: ownText(el).slice(0, 60),
            overflow_px: {
              x: clipX ? Math.round(el.scrollWidth - el.clientWidth) : 0,
              y: clipY ? Math.round(el.scrollHeight - el.clientHeight) : 0,
            },
          });
        }
      }
    }

    function walk(el, depth) {
      if (!el || el.nodeType !== Node.ELEMENT_NODE || depth > 14 || nodeBudget <= 0) return [];
      const tag = el.tagName.toLowerCase();
      if (SKIP_TAGS.has(tag)) return [];

      const style = window.getComputedStyle(el);
      if (!isVisibleStyle(style)) return [];

      const rect = el.getBoundingClientRect();
      const interactive = isInteractive(el);
      let ref = null;
      if (interactive && rect.width > 0 && rect.height > 0 && interactiveTargets.length < 80) {
        ref = `@e${refCounter++}`;
        refMap.set(ref, el);
        const label = labelFor(el);
        interactiveTargets.push({
          ref,
          tag,
          selector: selectorHint(el),
          role: el.getAttribute("role") || tag,
          label,
          rect: roundRect(rect),
        });
        const vis = clippedRect(el, rect);
        if (vis.right - vis.left > 1 && vis.bottom - vis.top > 1) {
          interactiveBoxes.push({ ref, el, rect: vis, selector: selectorHint(el) });
        }
      }
      if (tag === "canvas" && rect.width > 0 && rect.height > 0 && canvases.length < 16) {
        canvases.push({
          id: el.id || null,
          selector: selectorHint(el),
          rect: roundRect(rect),
          non_blank: probeCanvasNonBlank(el),
        });
      }

      checkGeometry(el, tag, style, rect, ref, interactive);

      const childNodes = [];
      if (el.shadowRoot) {
        for (const sc of el.shadowRoot.children) {
          childNodes.push(...walk(sc, depth + 1));
        }
      }
      for (const ch of el.children) {
        childNodes.push(...walk(ch, depth + 1));
      }

      const text = ownText(el);
      const keep = isSemantic(el, interactive) || (text.length > 0 && childNodes.length === 0);
      if (!keep) return childNodes;

      nodeBudget--;
      const node = { tag, rect: roundRect(rect) };
      if (ref) node.ref = ref;
      if (el.id) node.id = el.id;
      const role = el.getAttribute("role");
      if (role) node.role = role;
      const testid = el.getAttribute("data-testid");
      if (testid) node.testid = testid;
      if (el.shadowRoot) node.shadow = true;
      if (text) node.text = text.slice(0, 80);
      if ("value" in el && (tag === "input" || tag === "textarea" || tag === "select")) {
        node.value = String(el.value ?? "").slice(0, 80);
      }
      if (childNodes.length > 0) node.children = childNodes;
      return [node];
    }

    const tree = document.body ? walk(document.body, 0) : [];

    // 4. Overlap check between non-ancestor interactive targets (layer/overlay aware)
    for (let i = 0; i < interactiveBoxes.length; i++) {
      for (let j = i + 1; j < interactiveBoxes.length; j++) {
        const a = interactiveBoxes[i];
        const b = interactiveBoxes[j];
        if (a.el.contains(b.el) || b.el.contains(a.el)) continue;
        const ox = Math.min(a.rect.right, b.rect.right) - Math.max(a.rect.left, b.rect.left);
        const oy = Math.min(a.rect.bottom, b.rect.bottom) - Math.max(a.rect.top, b.rect.top);
        if (ox > 4 && oy > 4 && layoutIssues.length < 30) {
          const oa = overlayRoot(a.el);
          const ob = overlayRoot(b.el);
          const intentionalOverlay = oa !== ob;
          layoutIssues.push({
            severity: intentionalOverlay ? "info" : "error",
            code: "ELEMENT_OVERLAP",
            refs: [a.ref, b.ref],
            selectors: [a.selector, b.selector],
            intentional_overlay: intentionalOverlay,
            overlap_area_px: Math.round(ox * oy),
          });
        }
      }
    }

    // 5. Empty root check
    const bodyText = (document.body?.innerText || "").trim();
    if (visibleBoxCount === 0 && bodyText.length === 0) {
      layoutIssues.unshift({
        severity: "error",
        code: "EMPTY_ROOT",
        message: "Document body rendered no visible elements or text",
      });
    }

    const errors = window.__pottoInternal?.getErrors() || [];
    const hasFatalLayout = layoutIssues.some((i) => i.severity === "error");
    const viewportOverflowX = Math.max(
      0,
      Math.round((document.documentElement?.scrollWidth || vw) - vw)
    );
    const nav = performance.getEntriesByType?.("navigation")?.[0];
    const paints = performance.getEntriesByType?.("paint") || [];
    const fp =
      paints.find((p) => p.name === "first-contentful-paint") ||
      paints.find((p) => p.name === "first-paint");
    const mem = performance.memory;
    const perf = {
      dom_nodes: document.querySelectorAll("*").length,
      load_ms: nav ? Math.round(nav.loadEventEnd || nav.duration || 0) : null,
      dom_content_loaded_ms: nav ? Math.round(nav.domContentLoadedEventEnd || 0) : null,
      first_paint_ms: fp ? Math.round(fp.startTime) : null,
      js_heap_mb:
        mem && Number.isFinite(mem.usedJSHeapSize)
          ? Math.round((mem.usedJSHeapSize / (1024 * 1024)) * 100) / 100
          : null,
    };
    const report = {
      ok: errors.length === 0 && !hasFatalLayout,
      window: {
        width: vw,
        height: vh,
        dpr: window.devicePixelRatio || 1,
        title: document.title || "",
        viewport_overflow_x: viewportOverflowX,
      },
      perf,
      errors,
      layout_issues: layoutIssues,
      canvases,
      dom_tree: tree,
      interactive_targets: interactiveTargets,
    };

    window.__pottoInternal?.post({
      type: "inspect_result",
      id: reqId,
      report,
    });
  }

  function keyCodeFor(k) {
    if (k === " " || k === "Space") return "Space";
    if (k === "Shift") return "ShiftLeft";
    if (k === "Control" || k === "Ctrl") return "ControlLeft";
    if (k === "Alt") return "AltLeft";
    if (k === "Meta") return "MetaLeft";
    if (k.length === 1 && /[a-zA-Z]/.test(k)) return `Key${k.toUpperCase()}`;
    if (k.length === 1 && /[0-9]/.test(k)) return `Digit${k}`;
    return k;
  }

  function parseChordKeys(rawSpec) {
    const spec = String(rawSpec || "Enter");
    if (spec === "+" || spec === " ") return [spec];
    return spec.split("+").map((part) => part.trim()).filter(Boolean);
  }

  function buildKeyInit(rawKey, chordKeys, action) {
    const key = rawKey === "Space" ? " " : rawKey === "Ctrl" ? "Control" : rawKey;
    const code = keyCodeFor(rawKey);
    const has = (name) => chordKeys.some((k) => k.toLowerCase() === name);
    return {
      key,
      code,
      bubbles: true,
      cancelable: true,
      composed: true,
      shiftKey: has("shift") || Boolean(action.shift),
      ctrlKey: has("control") || has("ctrl") || Boolean(action.ctrl),
      altKey: has("alt") || Boolean(action.alt),
      metaKey: has("meta") || Boolean(action.meta),
    };
  }

  function keyPhase(reqId, action, phase) {
    try {
      const el = action.target ? resolveTarget(action.target) : (document.activeElement || document.body);
      if (!el) throw new Error(`Target not found: ${action.target}`);
      const keys = parseChordKeys(action.key);
      if (phase === "down") {
        for (const k of keys) {
          el.dispatchEvent(new KeyboardEvent("keydown", buildKeyInit(k, keys, action)));
        }
      } else {
        for (const k of keys.slice().reverse()) {
          el.dispatchEvent(new KeyboardEvent("keyup", buildKeyInit(k, keys, action)));
        }
        window.__pottoInternal?.post({ type: "act_result", id: reqId, result: { ok: true, op: "key", keys } });
      }
    } catch (err) {
      window.__pottoInternal?.post({
        type: "act_result",
        id: reqId,
        result: { ok: false, error: String(err?.message || err) },
      });
    }
  }

  function resolveTarget(target) {
    if (!target) return null;
    if (target.startsWith("@e")) return refMap.get(target) || null;
    // Pierce shadow roots for CSS selector fallback
    function queryDeep(root, sel) {
      const hit = root.querySelector(sel);
      if (hit) return hit;
      for (const el of root.querySelectorAll("*")) {
        if (el.shadowRoot) {
          const nested = queryDeep(el.shadowRoot, sel);
          if (nested) return nested;
        }
      }
      return null;
    }
    return queryDeep(document, target);
  }

  async function runAct(reqId, action) {
    try {
      const op = action.op;
      let result = { ok: true, op };
      if (op === "click") {
        const el = resolveTarget(action.target);
        if (!el) throw new Error(`Target not found: ${action.target}`);
        el.scrollIntoView({ block: "nearest", inline: "nearest" });
        el.focus?.();
        el.click();
      } else if (op === "type" || op === "set") {
        const el = resolveTarget(action.target);
        if (!el) throw new Error(`Target not found: ${action.target}`);
        el.focus?.();
        const text = String(action.text ?? action.value ?? "");
        if ("value" in el) {
          const nextVal = action.append ? `${el.value}${text}` : text;
          // Use the native prototype setter so React 18/19 controlled inputs (_valueTracker)
          // detect the value delta and fire synthetic onChange handlers cleanly.
          const proto = el instanceof HTMLTextAreaElement
            ? HTMLTextAreaElement.prototype
            : el instanceof HTMLSelectElement
              ? HTMLSelectElement.prototype
              : HTMLInputElement.prototype;
          const nativeSetter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
          if (nativeSetter) {
            nativeSetter.call(el, nextVal);
          } else {
            el.value = nextVal;
          }
          const inputEv = typeof InputEvent === "function"
            ? new InputEvent("input", { bubbles: true, composed: true, data: text, inputType: "insertText" })
            : new Event("input", { bubbles: true, composed: true });
          el.dispatchEvent(inputEv);
          el.dispatchEvent(new Event("change", { bubbles: true, composed: true }));
        } else if (el.isContentEditable) {
          el.textContent = action.append ? `${el.textContent}${text}` : text;
          el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
        } else {
          throw new Error(`Target ${action.target} is not editable`);
        }
      } else if (op === "key") {
        const el = action.target ? resolveTarget(action.target) : (document.activeElement || document.body);
        const keys = parseChordKeys(action.key);
        for (const k of keys) {
          el.dispatchEvent(new KeyboardEvent("keydown", buildKeyInit(k, keys, action)));
        }
        for (const k of keys.slice().reverse()) {
          el.dispatchEvent(new KeyboardEvent("keyup", buildKeyInit(k, keys, action)));
        }
        result.keys = keys;
      } else if (op === "scroll") {
        const el = action.target ? resolveTarget(action.target) : window;
        if (!el) throw new Error(`Target not found: ${action.target}`);
        el.scrollBy({ left: Number(action.dx || 0), top: Number(action.dy || 0) });
      } else if (op === "wait_ms") {
        const ms = Math.min(5000, Math.max(0, Number(action.ms || 0)));
        await new Promise((r) => setTimeout(r, ms));
      } else if (op === "eval_js") {
        const fn = new Function(`return (async () => { ${String(action.code || "")} })()`);
        const val = await fn();
        result.value = val === undefined ? null : val;
      } else {
        throw new Error(`Unsupported act op: ${op}`);
      }

      await new Promise((r) => setTimeout(r, 16));
      window.__pottoInternal?.post({ type: "act_result", id: reqId, result });
    } catch (err) {
      window.__pottoInternal?.post({
        type: "act_result",
        id: reqId,
        result: { ok: false, error: String(err?.message || err) },
      });
    }
  }

  window.__pottoInspect = { runInspect, runAct, keyPhase, resolveTarget, probeCanvasNonBlank };
})();
