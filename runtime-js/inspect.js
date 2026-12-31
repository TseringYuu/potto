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
    const w = r.width !== undefined ? r.width : (r.right - r.left);
    const h = r.height !== undefined ? r.height : (r.bottom - r.top);
    return [
      Math.round(r.left),
      Math.round(r.top),
      Math.round(w),
      Math.round(h),
    ];
  }

  function hasSignificantTranslation(transform) {
    if (!transform || transform === "none") return false;
    const m2 = transform.match(/^matrix\(([^)]+)\)$/);
    if (m2) {
      const parts = m2[1].split(",").map((v) => parseFloat(v.trim()));
      return parts.length === 6 && (Math.abs(parts[4]) >= 24 || Math.abs(parts[5]) >= 24);
    }
    const m3 = transform.match(/^matrix3d\(([^)]+)\)$/);
    if (m3) {
      const parts = m3[1].split(",").map((v) => parseFloat(v.trim()));
      return parts.length === 16 && (Math.abs(parts[12]) >= 24 || Math.abs(parts[13]) >= 24);
    }
    return true;
  }

  function isOffscreenTranslated(el, rect, boundLeft, boundTop, boundRight, boundBottom, stopAt) {
    const fullyOutside =
      rect.right <= boundLeft + 1 ||
      rect.left >= boundRight - 1 ||
      rect.bottom <= boundTop + 1 ||
      rect.top >= boundBottom - 1;
    if (!fullyOutside) return false;
    let cur = el;
    while (cur && cur !== stopAt && cur !== document.documentElement) {
      const st = window.getComputedStyle(cur);
      if (hasSignificantTranslation(st.transform)) return true;
      cur = cur.parentElement;
    }
    return false;
  }

  function isSelfDragHandle(el, style) {
    if (el.hasAttribute?.("data-potto-drag-region") || el.hasAttribute?.("data-potto-drag")) {
      return true;
    }
    const region = style.webkitAppRegion || style.getPropertyValue?.("-webkit-app-region")?.trim() || "";
    return region === "drag";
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
        // Dense Uint32Array stride scan (~16k pixels in <0.5ms) so thin-stroke charts/sparklines
        // never false-negative like a sparse 5x5 grid.
        const img = ctx2d.getImageData(0, 0, w, h);
        const u32 = new Uint32Array(img.data.buffer, img.data.byteOffset, img.data.byteLength >>> 2);
        const len = u32.length;
        if (len === 0) return false;
        const stride = Math.max(1, Math.floor(len / 16384));
        const first = u32[0];
        let hasAlpha = (first >>> 24) > 0;
        for (let i = stride; i < len; i += stride) {
          const px = u32[i];
          if (px !== first) return true;
          if ((px >>> 24) > 0) hasAlpha = true;
        }
        return hasAlpha && first !== 0;
      }
      const gl = canvas.getContext("webgl2") || canvas.getContext("webgl") || canvas.getContext("experimental-webgl");
      if (gl && gl.drawingBufferWidth > 0 && gl.drawingBufferHeight > 0) {
        const bw = gl.drawingBufferWidth;
        const bh = gl.drawingBufferHeight;
        const px = new Uint8Array(4);
        let first = null;
        for (let gy = 1; gy <= 8; gy++) {
          for (let gx = 1; gx <= 8; gx++) {
            const x = Math.min(bw - 1, Math.floor((bw * gx) / 9));
            const y = Math.min(bh - 1, Math.floor((bh * gy) / 9));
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

  function collectAllCanvases(out, seen) {
    function scanRoot(root) {
      if (!root || out.length >= 32) return;
      for (const c of root.querySelectorAll("canvas")) {
        if (out.length >= 32) break;
        if (seen.has(c)) continue;
        seen.add(c);
        const st = window.getComputedStyle(c);
        if (!isVisibleStyle(st)) continue;
        const r = c.getBoundingClientRect();
        if (r.width > 0 && r.height > 0) {
          out.push({
            id: c.id || null,
            selector: selectorHint(c),
            rect: roundRect(r),
            non_blank: probeCanvasNonBlank(c),
          });
        }
      }
      for (const el of root.querySelectorAll("*")) {
        if (out.length >= 32) break;
        if (el.shadowRoot) scanRoot(el.shadowRoot);
      }
    }
    scanRoot(document);
  }

  function waitTwoAnimationFrames(cb) {
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      cb();
    };
    const fallback = setTimeout(finish, 250);
    window.requestAnimationFrame(() => {
      window.requestAnimationFrame(() => {
        clearTimeout(fallback);
        finish();
      });
    });
  }

  function runInspect(reqId, waitPaint = false) {
    if (waitPaint) {
      waitTwoAnimationFrames(() => runInspectNow(reqId));
    } else {
      runInspectNow(reqId);
    }
  }

  function isElementVisible(el) {
    if (!el || el.nodeType !== Node.ELEMENT_NODE || !el.isConnected) return false;
    let cur = el;
    while (cur && cur.nodeType === Node.ELEMENT_NODE) {
      const st = window.getComputedStyle(cur);
      if (st.display === "none" || st.visibility === "hidden" || parseFloat(st.opacity || "1") <= 0) {
        return false;
      }
      if (cur === document.documentElement) break;
      cur = cur.parentElement || (cur.getRootNode?.()?.host ?? null);
    }
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const vis = clippedRect(el, r);
    return (vis.right - vis.left) > 0.5 && (vis.bottom - vis.top) > 0.5;
  }

  function deepElementFromPoint(x, y) {
    let root = document;
    let hit = root.elementFromPoint ? root.elementFromPoint(x, y) : null;
    let guard = 0;
    while (hit && hit.shadowRoot && hit.shadowRoot.elementFromPoint && guard++ < 8) {
      const inner = hit.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  }

  function isElementClickable(el) {
    if (!isElementVisible(el)) return { ok: false, reason: "not_visible" };
    if (el.disabled || el.getAttribute?.("aria-disabled") === "true") {
      return { ok: false, reason: "disabled" };
    }
    const st = window.getComputedStyle(el);
    if (st.pointerEvents === "none") return { ok: false, reason: "pointer_events_none" };
    const r = el.getBoundingClientRect();
    const vis = clippedRect(el, r);
    const left = Math.max(0, vis.left);
    const top = Math.max(0, vis.top);
    const right = Math.min(window.innerWidth, vis.right);
    const bottom = Math.min(window.innerHeight, vis.bottom);
    if (right - left < 1 || bottom - top < 1) {
      return { ok: false, reason: "outside_viewport" };
    }
    const cx = Math.floor((left + right) / 2);
    const cy = Math.floor((top + bottom) / 2);
    const hit = deepElementFromPoint(cx, cy);
    if (!hit) return { ok: false, reason: "no_hit", x: cx, y: cy };
    const hitOk = hit === el || el.contains(hit) || hit.contains(el);
    if (!hitOk) {
      return { ok: false, reason: "occluded", occluded_by: selectorHint(hit), x: cx, y: cy };
    }
    return { ok: true, x: cx, y: cy };
  }

  function queryAllDeep(sel) {
    const out = [];
    const seen = new Set();
    function scan(root) {
      if (!root) return;
      try {
        for (const el of root.querySelectorAll(sel)) {
          if (!seen.has(el)) {
            seen.add(el);
            out.push(el);
          }
        }
      } catch (_) {}
      for (const el of root.querySelectorAll("*")) {
        if (el.shadowRoot) scan(el.shadowRoot);
      }
    }
    scan(document);
    return out;
  }

  function getMaskRects(selectors) {
    const rects = [];
    for (const sel of (selectors || [])) {
      for (const el of queryAllDeep(sel)) {
        if (!isElementVisible(el)) continue;
        const r = el.getBoundingClientRect();
        if (r.width <= 0 || r.height <= 0) continue;
        rects.push([r.left, r.top, r.width, r.height]);
      }
    }
    return {
      vw: window.innerWidth || 1,
      vh: window.innerHeight || 1,
      dpr: window.devicePixelRatio || 1,
      rects,
    };
  }

  const CODE_OR_EDITABLE_ANCESTOR =
    "pre, code, textarea, input, select, .cm-editor, .monaco-editor, .hljs, [contenteditable='true'], [data-potto-ignore-text]";

  function detectPlaceholderLeak(text) {
    if (!text) return null;
    if (text.includes("[object Object]")) return "[object Object]";
    const nanMatch = text.match(/(?:[$€£¥]|^|[\s:(])NaN(?:%|$|[\s),.;])/);
    if (nanMatch) return nanMatch[0].trim();
    if (/(?:[$€£¥]|^|[\s:(])undefined(?:%|$|[\s),.;])/.test(text) || text.trim() === "undefined") {
      return "undefined";
    }
    return null;
  }

  function runInspectNow(reqId) {
    refMap.clear();
    const layoutIssues = [];
    const interactiveTargets = [];
    const interactiveBoxes = [];
    const canvases = [];
    const seenCanvases = new Set();
    const brokenImages = [];
    let refCounter = 1;
    let treeBudget = 160;
    let auditBudget = 4000;
    let visibleBoxCount = 0;

    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const docEl = document.documentElement;
    const bodyEl = document.body;
    const docStyle = docEl ? window.getComputedStyle(docEl) : null;
    const bodyStyle = bodyEl ? window.getComputedStyle(bodyEl) : null;
    const rootLockedY = Boolean(
      (docStyle && (docStyle.overflowY === "hidden" || docStyle.overflowY === "clip")) ||
      (bodyStyle && (bodyStyle.overflowY === "hidden" || bodyStyle.overflowY === "clip"))
    );
    const isOverlayTitlebar =
      window.__pottoTitlebar === "overlay" &&
      vw >= (Number(window.__pottoMinDesktopWidth) || 0);

    function checkGeometry(el, tag, style, rect, ref, interactive) {
      const w = rect.width;
      const h = rect.height;
      if (w > 0 && h > 0) visibleBoxCount++;

      // 0. Broken <img> detection (even when CSS forces non-zero width/height!)
      if (tag === "img" && !el.hasAttribute("data-potto-ignore-image")) {
        const src = el.currentSrc || el.getAttribute("src") || "";
        if (src && (!el.complete || el.naturalWidth === 0)) {
          const sel = selectorHint(el);
          brokenImages.push({ selector: sel, src: src.slice(0, 200), rect: roundRect(rect) });
          if (layoutIssues.length < 40) {
            layoutIssues.push({
              severity: "error",
              code: "BROKEN_IMAGE",
              ref: ref || null,
              tag,
              id: el.id || null,
              selector: sel,
              src: src.slice(0, 200),
              rect: roundRect(rect),
            });
          }
        }
      }

      // 1. Collapsed visible element (ignore sr-only, empty focus sentinels, and Monaco decorative canvases)
      if ((w === 0 || h === 0) && (interactive || MEDIA_OR_DATA_TAGS.has(tag) || tag.includes("-"))) {
        const isFocusSentinel =
          (tag === "div" || tag === "span") &&
          el.hasAttribute("tabindex") &&
          ownText(el).length === 0 &&
          el.children.length === 0;
        const isMonacoAuxCanvas =
          tag === "canvas" && Boolean(el.closest?.(".monaco-editor"));
        if (!isVisuallyHidden(el, style, rect) && !isFocusSentinel && !isMonacoAuxCanvas && layoutIssues.length < 40) {
          layoutIssues.push({
            severity: "error",
            code: "ZERO_SIZE_VISIBLE",
            ref: ref || null,
            tag,
            id: el.id || null,
            selector: selectorHint(el),
            rect: roundRect(rect),
          });
        }
        return;
      }

      if (w <= 0 || h <= 0) return;

      const txt = ownText(el);
      const hiddenA11y =
        isVisuallyHidden(el, style, rect) ||
        el.getAttribute("aria-hidden") === "true" ||
        el.hasAttribute("inert");

      // 1b. Native overlay titlebar traffic-light collision (`titlebar = "overlay"`, top-left 76x34 zone)
      if (
        isOverlayTitlebar &&
        interactive &&
        !hiddenA11y &&
        style.pointerEvents !== "none" &&
        !el.hasAttribute("data-potto-ignore-titlebar") &&
        !isSelfDragHandle(el, style) &&
        !(w >= vw * 0.5 && h >= 80)
      ) {
        const vis = clippedRect(el, rect);
        if (
          vis.right - vis.left > 1 &&
          vis.bottom - vis.top > 1 &&
          vis.left < 74 &&
          vis.top < 32 &&
          vis.right > 4 &&
          vis.bottom > 4 &&
          layoutIssues.length < 40
        ) {
          layoutIssues.push({
            severity: "error",
            code: "TITLEBAR_OCCLUSION",
            ref: ref || null,
            tag,
            id: el.id || null,
            selector: selectorHint(el),
            rect: roundRect(vis),
          });
        }
      }

      // 2. Desktop horizontal + fixed-shell vertical + non-scrolling overflow:hidden clipping
      const skipOverflowSubtree =
        el === document.body ||
        el === document.documentElement ||
        hiddenA11y ||
        el.hasAttribute("data-potto-overflow-ok") ||
        Boolean(
          el.closest?.(
            "[aria-hidden='true'], [inert], [data-potto-overflow-ok], .monaco-editor, .cm-editor, .xterm"
          )
        );
      if (!skipOverflowSubtree) {
        const mustStayVisible =
          (interactive && style.pointerEvents !== "none") ||
          tag === "canvas" ||
          (txt.length > 0 && style.pointerEvents !== "none");
        let scrollableX = false;
        let scrollableY = false;
        let collapsedClip = false;
        let containedByHiddenX = false;
        let nonRootHiddenX = null;
        let nonRootHiddenY = null;

        let p = el.parentElement;
        while (p && p !== document.documentElement) {
          const ps = window.getComputedStyle(p);
          const pox = ps.overflowX;
          const poy = ps.overflowY;
          if (p !== document.body) {
            if (pox === "auto" || pox === "scroll") {
              scrollableX = true;
            } else if (!scrollableX && (pox === "hidden" || pox === "clip")) {
              const pr = p.getBoundingClientRect();
              if (pr.width <= 4 || pr.height <= 4) {
                collapsedClip = true;
              } else {
                if (pr.right <= vw + 2 && pr.left >= -2) containedByHiddenX = true;
                const ellipsisParent = ps.textOverflow === "ellipsis" && ps.whiteSpace === "nowrap";
                if (
                  !nonRootHiddenX &&
                  !ellipsisParent &&
                  (rect.right > pr.right + 4 || rect.left < pr.left - 4) &&
                  !isOffscreenTranslated(el, rect, pr.left, pr.top, pr.right, pr.bottom, p)
                ) {
                  nonRootHiddenX = {
                    el: p,
                    px: Math.round(Math.max(rect.right - pr.right, pr.left - rect.left)),
                  };
                }
              }
            }
          }
          if (poy === "auto" || poy === "scroll") {
            scrollableY = true;
          } else if (p !== document.body && !scrollableY && (poy === "hidden" || poy === "clip")) {
            const pr = p.getBoundingClientRect();
            if (pr.width <= 4 || pr.height <= 4) {
              collapsedClip = true;
            } else if (
              !nonRootHiddenY &&
              (rect.bottom > pr.bottom + 4 || rect.top < pr.top - 4) &&
              !isOffscreenTranslated(el, rect, pr.left, pr.top, pr.right, pr.bottom, p)
            ) {
              nonRootHiddenY = {
                el: p,
                height: pr.height,
                px: Math.round(Math.max(rect.bottom - pr.bottom, pr.top - rect.top)),
              };
            }
          }
          p = p.parentElement;
        }

        if (!collapsedClip) {
          if (!scrollableX) {
            const outViewportX =
              (rect.right > vw + 2 || rect.left < -2) &&
              !isOffscreenTranslated(el, rect, 0, 0, vw, vh, document.body);
            if (outViewportX && (mustStayVisible || (style.position !== "fixed" && !containedByHiddenX))) {
              const ovX = Math.round(Math.max(rect.right - vw, -rect.left));
              if (ovX > 2 && layoutIssues.length < 40) {
                layoutIssues.push({
                  severity: "warn",
                  code: "VIEWPORT_OVERFLOW",
                  axis: "x",
                  ref: ref || null,
                  tag,
                  id: el.id || null,
                  selector: selectorHint(el),
                  overflow_px: ovX,
                  rect: roundRect(rect),
                });
              }
            } else if (
              nonRootHiddenX &&
              (interactive || tag === "canvas") &&
              style.pointerEvents !== "none" &&
              layoutIssues.length < 40
            ) {
              layoutIssues.push({
                severity: "warn",
                code: "VIEWPORT_OVERFLOW",
                axis: "x",
                clipped_by: selectorHint(nonRootHiddenX.el),
                ref: ref || null,
                tag,
                id: el.id || null,
                selector: selectorHint(el),
                overflow_px: nonRootHiddenX.px,
                rect: roundRect(rect),
              });
            }
          }

          if (!scrollableY && mustStayVisible) {
            const outViewportY =
              rootLockedY &&
              (rect.bottom > vh + 2 || rect.top < -2) &&
              !isOffscreenTranslated(el, rect, 0, 0, vw, vh, document.body);
            if (outViewportY) {
              const ovY = Math.round(Math.max(rect.bottom - vh, -rect.top));
              if (ovY > 2 && layoutIssues.length < 40) {
                layoutIssues.push({
                  severity: "warn",
                  code: "VIEWPORT_OVERFLOW",
                  axis: "y",
                  ref: ref || null,
                  tag,
                  id: el.id || null,
                  selector: selectorHint(el),
                  overflow_px: ovY,
                  rect: roundRect(rect),
                });
              }
            } else if (
              nonRootHiddenY &&
              (interactive || tag === "canvas" || nonRootHiddenY.height >= vh - 40) &&
              layoutIssues.length < 40
            ) {
              layoutIssues.push({
                severity: "warn",
                code: "VIEWPORT_OVERFLOW",
                axis: "y",
                clipped_by: selectorHint(nonRootHiddenY.el),
                ref: ref || null,
                tag,
                id: el.id || null,
                selector: selectorHint(el),
                overflow_px: nonRootHiddenY.px,
                rect: roundRect(rect),
              });
            }
          }
        }
      }

      // 3. Clipped/truncated text (only when overflow is hidden/clip, not sr-only, scroll/auto, or intentional ellipsis)
      const ox = style.overflowX;
      const oy = style.overflowY;
      const intentionalEllipsis = style.textOverflow === "ellipsis" && style.whiteSpace === "nowrap";
      const clipX = (ox === "hidden" || ox === "clip") && el.scrollWidth > el.clientWidth + 2 && !intentionalEllipsis;
      const clipY = (oy === "hidden" || oy === "clip") && el.scrollHeight > el.clientHeight + 2;
      if ((clipX || clipY) && txt.length > 0 && !isVisuallyHidden(el, style, rect) && !el.hasAttribute("data-potto-ellipsis-ok")) {
        if (layoutIssues.length < 40) {
          layoutIssues.push({
            severity: "warn",
            code: "TEXT_TRUNCATION",
            ref: ref || null,
            tag,
            selector: selectorHint(el),
            text: txt.slice(0, 60),
            overflow_px: {
              x: clipX ? Math.round(el.scrollWidth - el.clientWidth) : 0,
              y: clipY ? Math.round(el.scrollHeight - el.clientHeight) : 0,
            },
          });
        }
      }

      // 3b. Unintended JS runtime placeholder leaks (`NaN`, `undefined%`, `[object Object]`) outside code/editors
      if (txt.length > 0 && !isVisuallyHidden(el, style, rect) && !el.closest?.(CODE_OR_EDITABLE_ANCESTOR)) {
        const leak = detectPlaceholderLeak(txt);
        if (leak && layoutIssues.length < 40) {
          layoutIssues.push({
            severity: "warn",
            code: "PLACEHOLDER_LEAK",
            ref: ref || null,
            tag,
            selector: selectorHint(el),
            token: leak,
            text: txt.slice(0, 80),
          });
        }
      }
    }

    function walk(el, depth) {
      if (!el || el.nodeType !== Node.ELEMENT_NODE || depth > 32 || auditBudget <= 0) return [];
      const tag = el.tagName.toLowerCase();
      if (SKIP_TAGS.has(tag)) return [];

      const style = window.getComputedStyle(el);
      if (!isVisibleStyle(style)) return [];
      auditBudget--;

      const rect = el.getBoundingClientRect();
      const interactive = isInteractive(el);
      let ref = null;
      if (interactive && rect.width > 0 && rect.height > 0) {
        if (interactiveTargets.length < 80) {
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
        }
        const pointerNone = style.pointerEvents === "none" || el.getAttribute("aria-hidden") === "true";
        if (!pointerNone && interactiveBoxes.length < 300) {
          const vis = clippedRect(el, rect);
          if (vis.right - vis.left > 1 && vis.bottom - vis.top > 1) {
            interactiveBoxes.push({ ref: ref || selectorHint(el), el, rect: vis, selector: selectorHint(el) });
          }
        }
      }
      if (tag === "canvas" && rect.width > 0 && rect.height > 0 && canvases.length < 32 && !seenCanvases.has(el)) {
        seenCanvases.add(el);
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

      if (treeBudget <= 0 || depth > 14) return [];
      const text = ownText(el);
      const keep = isSemantic(el, interactive) || (text.length > 0 && childNodes.length === 0);
      if (!keep) return childNodes;

      treeBudget--;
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
    // Deep-scan all visible canvases (including nested grids & shadow roots beyond depth/budget caps).
    collectAllCanvases(canvases, seenCanvases);

    // 4b. Check local stylesheet load failures & failed @font-face entries
    for (const link of document.querySelectorAll('link[rel~="stylesheet"]')) {
      const href = link.href || link.getAttribute("href") || "";
      const isLocal = href.startsWith("potto://") || href.startsWith("https://potto.") || href.startsWith(window.location.origin);
      const loadFailed = !link.sheet || link.getAttribute("data-potto-load-failed") === "1";
      if (isLocal && loadFailed && layoutIssues.length < 40) {
        layoutIssues.push({
          severity: "error",
          code: "STYLESHEET_FAILED",
          href: href.slice(0, 200),
          selector: selectorHint(link),
        });
      }
    }
    try {
      if (document.fonts) {
        for (const face of document.fonts) {
          if (face.status === "error" && layoutIssues.length < 40) {
            layoutIssues.push({
              severity: "warn",
              code: "FONT_LOAD_FAILED",
              family: String(face.family || "unknown"),
            });
          }
        }
      }
    } catch (_) {}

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
      broken_images: brokenImages,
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

  function legacyKeyCodeFor(rawKey) {
    const map = {
      Backspace: 8, Tab: 9, Enter: 13, Shift: 16, Control: 17, Ctrl: 17, Alt: 18,
      Pause: 19, CapsLock: 20, Escape: 27, Esc: 27, " ": 32, Space: 32,
      PageUp: 33, PageDown: 34, End: 35, Home: 36,
      ArrowLeft: 37, ArrowUp: 38, ArrowRight: 39, ArrowDown: 40,
      Insert: 45, Delete: 46, Meta: 91,
      F1: 112, F2: 113, F3: 114, F4: 115, F5: 116, F6: 117,
      F7: 118, F8: 119, F9: 120, F10: 121, F11: 122, F12: 123,
      ";": 186, "=": 187, ",": 188, "-": 189, ".": 190, "/": 191, "`": 192,
      "[": 219, "\\": 220, "]": 221, "'": 222,
    };
    if (Object.prototype.hasOwnProperty.call(map, rawKey)) return map[rawKey];
    if (rawKey.length === 1) {
      const up = rawKey.toUpperCase();
      const ch = up.charCodeAt(0);
      if ((ch >= 65 && ch <= 90) || (ch >= 48 && ch <= 57)) return ch;
    }
    return 0;
  }

  function makeKeyboardEvent(type, rawKey, chordKeys, action) {
    const init = buildKeyInit(rawKey, chordKeys, action);
    const kc = legacyKeyCodeFor(rawKey);
    const ev = new KeyboardEvent(type, { ...init, keyCode: kc, which: kc });
    try {
      if (ev.keyCode !== kc) {
        Object.defineProperty(ev, "keyCode", { configurable: true, get: () => kc });
      }
      if (ev.which !== kc) {
        Object.defineProperty(ev, "which", { configurable: true, get: () => kc });
      }
    } catch (_) {}
    return ev;
  }

  function parseClickCoords(action) {
    if (typeof action.x === "number" && typeof action.y === "number") {
      return { x: action.x, y: action.y };
    }
    if (typeof action.at === "string" && action.at.includes(",")) {
      const [xs, ys] = action.at.split(",");
      const x = Number(xs.trim());
      const y = Number(ys.trim());
      if (Number.isFinite(x) && Number.isFinite(y)) return { x, y };
    }
    return null;
  }

  function keyPhase(reqId, action, phase) {
    try {
      const el = action.target ? resolveTarget(action.target) : (document.activeElement || document.body);
      if (!el) throw new Error(`Target not found: ${action.target}`);
      const keys = parseChordKeys(action.key);
      if (phase === "down") {
        for (const k of keys) {
          el.dispatchEvent(makeKeyboardEvent("keydown", k, keys, action));
        }
      } else {
        for (const k of keys.slice().reverse()) {
          el.dispatchEvent(makeKeyboardEvent("keyup", k, keys, action));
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
      if (op === "click" || op === "pointer_click") {
        const coords = parseClickCoords(action);
        const dispatchPointerClickAt = (hit, cx, cy) => {
          hit.focus?.();
          const mouseInit = {
            bubbles: true,
            cancelable: true,
            composed: true,
            clientX: cx,
            clientY: cy,
            button: 0,
            buttons: 1,
            view: window,
          };
          if (typeof PointerEvent === "function") {
            hit.dispatchEvent(new PointerEvent("pointerdown", { ...mouseInit, pointerId: 1, pointerType: "mouse", isPrimary: true }));
          }
          hit.dispatchEvent(new MouseEvent("mousedown", mouseInit));
          if (typeof PointerEvent === "function") {
            hit.dispatchEvent(new PointerEvent("pointerup", { ...mouseInit, buttons: 0, pointerId: 1, pointerType: "mouse", isPrimary: true }));
          }
          hit.dispatchEvent(new MouseEvent("mouseup", { ...mouseInit, buttons: 0 }));
          hit.dispatchEvent(new MouseEvent("click", { ...mouseInit, buttons: 0 }));
        };
        if (coords) {
          const hit = document.elementFromPoint(coords.x, coords.y) || document.body;
          if (!hit) throw new Error(`No element at (${coords.x}, ${coords.y})`);
          dispatchPointerClickAt(hit, coords.x, coords.y);
          result.x = coords.x;
          result.y = coords.y;
          result.target = selectorHint(hit);
        } else {
          const el = resolveTarget(action.target);
          if (!el) throw new Error(`Target not found: ${action.target}`);
          el.scrollIntoView?.({ block: "nearest", inline: "nearest" });
          const r = el.getBoundingClientRect();
          const cx = Math.round(r.left + r.width / 2);
          const cy = Math.round(r.top + r.height / 2);
          const elTag = el.tagName?.toLowerCase?.() || "";
          if (
            op === "pointer_click" ||
            action.pointer === true ||
            elTag === "canvas" ||
            elTag === "svg" ||
            typeof el.click !== "function"
          ) {
            dispatchPointerClickAt(el, cx, cy);
            result.x = cx;
            result.y = cy;
          } else {
            el.focus?.();
            el.click();
          }
        }
      } else if (op === "drag") {
        const resolvePoint = (sel, xVal, yVal, label) => {
          if (typeof xVal === "number" && typeof yVal === "number") {
            return { x: xVal, y: yVal, el: document.elementFromPoint(xVal, yVal) || document.body };
          }
          if (sel) {
            const el = resolveTarget(sel);
            if (!el) throw new Error(`Drag ${label} target not found: ${sel}`);
            el.scrollIntoView?.({ block: "nearest", inline: "nearest" });
            const r = el.getBoundingClientRect();
            return { x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2), el };
          }
          throw new Error(`Drag missing ${label} selector or coordinates`);
        };
        const start = resolvePoint(action.from || action.target, action.from_x, action.from_y, "from");
        const end = resolvePoint(action.to, action.to_x, action.to_y, "to");
        const steps = Math.max(2, Math.min(40, Number(action.steps || 8)));
        const mkInit = (x, y, buttons) => ({
          bubbles: true,
          cancelable: true,
          composed: true,
          clientX: x,
          clientY: y,
          button: 0,
          buttons,
          view: window,
        });
        if (typeof PointerEvent === "function") {
          start.el.dispatchEvent(new PointerEvent("pointerdown", { ...mkInit(start.x, start.y, 1), pointerId: 1, pointerType: "mouse", isPrimary: true }));
        }
        start.el.dispatchEvent(new MouseEvent("mousedown", mkInit(start.x, start.y, 1)));
        for (let step = 1; step <= steps; step++) {
          const t = step / steps;
          const cx = Math.round(start.x + (end.x - start.x) * t);
          const cy = Math.round(start.y + (end.y - start.y) * t);
          const curTarget = document.elementFromPoint(cx, cy) || end.el || document.body;
          if (typeof PointerEvent === "function") {
            curTarget.dispatchEvent(new PointerEvent("pointermove", { ...mkInit(cx, cy, 1), pointerId: 1, pointerType: "mouse", isPrimary: true }));
          }
          curTarget.dispatchEvent(new MouseEvent("mousemove", mkInit(cx, cy, 1)));
          await new Promise((r) => setTimeout(r, 8));
        }
        const dropTarget = document.elementFromPoint(end.x, end.y) || end.el || document.body;
        if (typeof PointerEvent === "function") {
          dropTarget.dispatchEvent(new PointerEvent("pointerup", { ...mkInit(end.x, end.y, 0), pointerId: 1, pointerType: "mouse", isPrimary: true }));
        }
        dropTarget.dispatchEvent(new MouseEvent("mouseup", mkInit(end.x, end.y, 0)));
        result.from = [start.x, start.y];
        result.to = [end.x, end.y];
        result.steps = steps;
      } else if (op === "type" || op === "set") {
        const el = resolveTarget(action.target);
        if (!el) throw new Error(`Target not found: ${action.target}`);
        el.focus?.();
        const text = String(action.text ?? action.value ?? "");
        const lastKey = text.length > 0 ? text[text.length - 1] : "Unidentified";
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
          el.dispatchEvent(makeKeyboardEvent("keyup", lastKey, [lastKey], {}));
        } else if (el.isContentEditable) {
          el.textContent = action.append ? `${el.textContent}${text}` : text;
          el.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
          el.dispatchEvent(makeKeyboardEvent("keyup", lastKey, [lastKey], {}));
        } else {
          throw new Error(`Target ${action.target} is not editable`);
        }
      } else if (op === "key") {
        const el = action.target ? resolveTarget(action.target) : (document.activeElement || document.body);
        if (!el) throw new Error(`Target not found: ${action.target}`);
        const keys = parseChordKeys(action.key);
        let prevented = false;
        for (const k of keys) {
          const kd = makeKeyboardEvent("keydown", k, keys, action);
          if (!el.dispatchEvent(kd) || kd.defaultPrevented) prevented = true;
        }
        if (
          !prevented &&
          keys.length === 1 &&
          keys[0] === "Enter" &&
          !action.ctrl &&
          !action.alt &&
          !action.meta &&
          el instanceof HTMLInputElement &&
          el.form
        ) {
          if (typeof el.form.requestSubmit === "function") {
            el.form.requestSubmit();
          } else {
            el.form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
          }
        }
        for (const k of keys.slice().reverse()) {
          el.dispatchEvent(makeKeyboardEvent("keyup", k, keys, action));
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

  window.__pottoInspect = {
    runInspect,
    runAct,
    keyPhase,
    resolveTarget,
    queryAllDeep,
    probeCanvasNonBlank,
    isElementVisible,
    isElementClickable,
    getMaskRects,
  };
})();
