// SPDX-License-Identifier: Apache-2.0
// Unified flicker-free live-reload runtime for shiroa serve (dyn-paged & static-html).
(() => {
  "use strict";

  const LAYOUT_WIDTHS = [750, 650, 550, 450, 350];
  const initialRev =
    typeof window.__shiroaInitialRev === "number" ? window.__shiroaInitialRev : 0;
  const initialServerId =
    typeof window.__shiroaServerId === "string" ? window.__shiroaServerId : "";

  let currentServerId = initialServerId;
  let appliedRev = initialRev;
  let latestKnownRev = initialRev;
  let lastReportedTheme = "";
  let lastReportedWidth = 0;

  let pagedReloader = null;
  let htmlReloader = null;

  function pickLayoutWidth(pxWidth) {
    if (!Number.isFinite(pxWidth) || pxWidth <= 0) {
      return LAYOUT_WIDTHS[0];
    }
    const eps = 0.01;
    const first = LAYOUT_WIDTHS[0];
    if (first < pxWidth + eps) {
      return first;
    }
    const last = LAYOUT_WIDTHS[LAYOUT_WIDTHS.length - 1];
    if (last + eps > pxWidth) {
      return last;
    }
    for (let i = 0; i < LAYOUT_WIDTHS.length; i++) {
      if (LAYOUT_WIDTHS[i] < pxWidth + eps) {
        return LAYOUT_WIDTHS[i];
      }
    }
    return last;
  }

  function currentTheme() {
    if (typeof window.getTypstTheme === "function") {
      try {
        const theme = window.getTypstTheme();
        if (theme) {
          return String(theme);
        }
      } catch (_err) {}
    }
    return "";
  }

  function currentLayoutWidth() {
    const el =
      document.querySelector(".typst-app") ||
      document.querySelector("main") ||
      document.body;
    const w = el ? el.offsetWidth : window.innerWidth;
    return pickLayoutWidth(w);
  }

  function bytesEqual(a, b) {
    if (!a || !b || a.byteLength !== b.byteLength) {
      return false;
    }
    for (let i = 0; i < a.byteLength; i++) {
      if (a[i] !== b[i]) {
        return false;
      }
    }
    return true;
  }

  function findAncestor(el, cls) {
    while (el && (!el.classList || !el.classList.contains(cls))) {
      el = el.parentElement;
    }
    return el;
  }

  function findLinkInSvg(r, xy) {
    const bbox = r.getBoundingClientRect();
    if (
      xy[0] < bbox.left - 1 ||
      xy[0] > bbox.right + 1 ||
      xy[1] < bbox.top - 1 ||
      xy[1] > bbox.bottom + 1
    ) {
      return undefined;
    }
    if (r.classList && r.classList.contains("pseudo-link")) {
      return r;
    }
    for (let i = 0; i < r.children.length; i++) {
      const a = findLinkInSvg(r.children[i], xy);
      if (a) {
        return a;
      }
    }
    return undefined;
  }

  function syncAttrs(cur, next) {
    for (const attr of Array.from(cur.attributes)) {
      if (!next.hasAttribute(attr.name)) {
        cur.removeAttribute(attr.name);
      }
    }
    for (const attr of Array.from(next.attributes)) {
      if (cur.getAttribute(attr.name) !== attr.value) {
        cur.setAttribute(attr.name, attr.value);
      }
    }
  }

  function morphNode(cur, next) {
    if (cur.nodeType !== next.nodeType || cur.nodeName !== next.nodeName) {
      cur.replaceWith(document.importNode(next, true));
      return;
    }
    if (cur.nodeType === Node.TEXT_NODE || cur.nodeType === Node.COMMENT_NODE) {
      if (cur.textContent !== next.textContent) {
        cur.textContent = next.textContent;
      }
      return;
    }
    if (cur.nodeType !== Node.ELEMENT_NODE) {
      return;
    }
    if (cur.nodeName === "SCRIPT") {
      return;
    }
    if (cur.id === "search-wrapper" && next.id === "search-wrapper") {
      return;
    }
    syncAttrs(cur, next);
    const curChildren = Array.from(cur.childNodes);
    const nextChildren = Array.from(next.childNodes);
    const minLen = Math.min(curChildren.length, nextChildren.length);
    for (let i = 0; i < minLen; i++) {
      morphNode(curChildren[i], nextChildren[i]);
    }
    for (let i = minLen; i < nextChildren.length; i++) {
      cur.appendChild(document.importNode(nextChildren[i], true));
    }
    for (let i = curChildren.length - 1; i >= minLen; i--) {
      cur.removeChild(curChildren[i]);
    }
  }

  function syncChromeFromDoc(doc) {
    if (doc.title && document.title !== doc.title) {
      document.title = doc.title;
    }

    const curTitle = document.querySelector("h1.menu-title");
    const nextTitle = doc.querySelector("h1.menu-title");
    if (curTitle && nextTitle) {
      morphNode(curTitle, nextTitle);
    }

    const curSiteTitle = document.querySelector(".site-title");
    const nextSiteTitle = doc.querySelector(".site-title");
    if (curSiteTitle && nextSiteTitle) {
      morphNode(curSiteTitle, nextSiteTitle);
    }

    const sidebarSelectors = [
      "#sidebar .sidebar-scrollbox",
      "nav.sidebar .sidebar-content",
    ];
    for (const sel of sidebarSelectors) {
      const curSidebar = document.querySelector(sel);
      const nextSidebar = doc.querySelector(sel);
      if (curSidebar && nextSidebar) {
        const scrollTop = curSidebar.scrollTop;
        morphNode(curSidebar, nextSidebar);
        curSidebar.scrollTop = scrollTop;
        break;
      }
    }
  }

  function buildStateUrl(endpoint, extraParams) {
    const u = new URL(endpoint, window.location.origin);
    u.searchParams.set("location", window.location.pathname);
    const theme = currentTheme();
    if (theme) {
      u.searchParams.set("theme", theme);
    }
    const width = currentLayoutWidth();
    if (width > 0) {
      u.searchParams.set("width", String(width));
    }
    if (extraParams) {
      for (const [k, v] of Object.entries(extraParams)) {
        if (v !== undefined && v !== null && v !== "") {
          u.searchParams.set(k, String(v));
        }
      }
    }
    return u;
  }

  function reportClientState(force) {
    const theme = currentTheme();
    const width = currentLayoutWidth();
    if (!force && theme === lastReportedTheme && width === lastReportedWidth) {
      return Promise.resolve();
    }
    lastReportedTheme = theme;
    lastReportedWidth = width;
    const u = buildStateUrl("/heartbeat");
    return fetch(u, { cache: "no-store" }).catch((err) => {
      console.error("Failed to report shiroa client state:", err);
    });
  }

  // Install flicker-free double-buffered renderers before typstRenderModuleReady resolves.
  function installDynamicRenderers() {
    if (window.__shiroaDynamicPatched) {
      return;
    }
    window.__shiroaDynamicPatched = true;

    const appSemanticBinders = new WeakMap();
    const dec = new TextDecoder();
    let globalSemaLabels = [];
    let initialHashJumped = false;

    function decodeTypstUrlc(s) {
      return s
        .split("-")
        .map((part) => {
          const n = Number.parseInt(part, 10);
          return Number.isNaN(n) ? part : String.fromCharCode(n);
        })
        .join("");
    }

    function postProcessCrossLinks(appElem, reEnters, allowHashJump) {
      function processLink(a) {
        if (origin) {
          const onclick = a.getAttribute("onclick");
          if (onclick === null) {
            if (a.getAttribute("target") === "_blank") {
              a.removeAttribute("target");
            }
          } else if (globalSemaLabels.length > 0 && onclick.startsWith("handleTypstLocation")) {
            const inner = onclick.split("(")[1];
            const argsStr = inner && inner.split(")")[0];
            if (argsStr) {
              const [u, x, y] = argsStr
                .split(",")
                .slice(1)
                .map((s) => Number.parseFloat(s.trim()));
              for (const [label, _dom, pos] of globalSemaLabels) {
                const [u1, x1, y1] = pos;
                if (u === u1 && Math.abs(x - x1) < 0.01 && Math.abs(y - y1) < 0.01) {
                  a.id = `typst-label-${label}`;
                  a.setAttribute("href", `#label-${label}`);
                  a.setAttribute("xlink:href", `#label-${label}`);
                  break;
                }
              }
            }
          }
        }

        const href = a.getAttribute("href") || a.getAttribute("xlink:href");
        if (href == null && a.tagName !== "A") {
          const sub = a.getElementsByTagName("a");
          if (sub.length > 0) {
            for (const s of sub) {
              processLink(s);
            }
          }
          return;
        }
        if (!href) {
          return;
        }

        if (href.startsWith("cross-link")) {
          const url = new URL(href);
          const pathLabelUnicodes = url.searchParams.get("path-label");
          const labelUnicodes = url.searchParams.get("label");
          if (pathLabelUnicodes) {
            const plb = decodeTypstUrlc(pathLabelUnicodes)
              .replace(".typ", ".html")
              .replace(/^\//g, "");
            let absolutePath = window.typstPathToRoot
              ? window.typstPathToRoot.replace(/\/$/g, "")
              : "";
            absolutePath = new URL(`${absolutePath}/${plb}`, window.location.href).href;
            if (labelUnicodes) {
              absolutePath += "#label-" + encodeURIComponent(decodeTypstUrlc(labelUnicodes));
            }
            a.setAttribute("href", absolutePath);
            a.setAttribute("xlink:href", absolutePath);
          }
        }

        const onclick = a.getAttribute("onclick");
        if (
          onclick &&
          onclick.includes("document.querySelector") &&
          !onclick.includes("window.updateHovers")
        ) {
          a.setAttribute(
            "onclick",
            onclick.replace("return false", "window.updateHovers([sel]); return false")
          );
        }
      }

      const links = appElem.querySelectorAll(".typst-content-link");
      if (links.length === 0) {
        if (reEnters < 1200) {
          setTimeout(() => {
            if (appElem.isConnected) {
              postProcessCrossLinks(appElem, reEnters * 1.5, allowHashJump);
            }
          }, reEnters);
        }
        return;
      }
      links.forEach(processLink);

      if (allowHashJump && window.location.hash && !initialHashJumped) {
        const hash = window.location.hash;
        const firstSep = hash.indexOf("-");
        if (firstSep !== -1 && hash.slice(0, firstSep) === "#label") {
          const labelTarget = hash.slice(firstSep + 1);
          const sel = document.querySelector(
            `[data-typst-label=${JSON.stringify(decodeURIComponent(labelTarget))}]`
          );
          if (sel) {
            window.scroll({
              top: sel.getBoundingClientRect().top + window.scrollY - window.innerHeight * 0.382,
            });
            window.updateHovers?.([sel]);
            initialHashJumped = true;
            return;
          }
          for (const [label, svgDom, pos] of globalSemaLabels) {
            if (label === labelTarget) {
              const [_u, x, y] = pos;
              window.handleTypstLocation?.(svgDom, 1, x, y, { behavior: "smooth" });
              initialHashJumped = true;
              break;
            }
          }
        }
      }
    }

    window.typstBindSvgDom = async () => {};
    window.typstBindCustomSemantics = (root, svg, semantics) => {
      setTimeout(() => {
        const appEl = findAncestor(root, "typst-app");
        const binder = appEl && appSemanticBinders.get(appEl);
        if (binder) {
          binder(root, svg, semantics);
        }
      }, 0);
    };

    window.typstBookRenderHtmlPage = function (relPath, appContainer) {
      let currTheme = currentTheme();
      let lastText = null;
      let lastTheme = null;

      async function reloadHtml(theme, rev) {
        const preloadContent = appContainer && appContainer.querySelector(".typst-preload-content");
        if (!preloadContent) {
          return false;
        }
        const qs = rev ? `?rev=${encodeURIComponent(String(rev))}` : "";
        const resp = await fetch(`${relPath}.${theme}.html${qs}`, { cache: "no-store" });
        if (!resp.ok) {
          return false;
        }
        const artifactData = await resp.text();
        if (lastTheme === theme && lastText === artifactData) {
          return true;
        }
        lastTheme = theme;
        lastText = artifactData;

        const nextContainer = document.createElement("div");
        nextContainer.className = "typst-preload-content";
        nextContainer.style.display = "block";
        nextContainer.innerHTML = artifactData;

        const scrollX = window.scrollX;
        const scrollY = window.scrollY;
        morphNode(preloadContent, nextContainer);
        preloadContent.style.display = "block";
        postProcessCrossLinks(preloadContent, 100, rev === 0);
        if (window.scrollX !== scrollX || window.scrollY !== scrollY) {
          window.scrollTo(scrollX, scrollY);
        }
        return true;
      }

      htmlReloader = (rev) => reloadHtml(currentTheme(), rev);

      reloadHtml(currTheme, 0).then(() => {
        window.typstChangeTheme = () => {
          const nextTheme = currentTheme();
          if (nextTheme === currTheme) {
            return Promise.resolve();
          }
          currTheme = nextTheme;
          reportClientState(true);
          return reloadHtml(currTheme, latestKnownRev);
        };
        window.typstChangeTheme();
      });
    };

    window.typstBookRenderPage = function (plugin, relPath, appContainer) {
      if (!appContainer) {
        return;
      }
      if (getComputedStyle(appContainer).position === "static") {
        appContainer.style.position = "relative";
      }

      let currTheme = currentTheme();
      let activeAppElem = null;
      let activeDom = null;
      let activeDisposeSession = null;
      let activeBytes = null;
      let activeTheme = null;

      let renderSeq = 0;
      let rendering = false;
      let pendingRequest = null;

      const baseHandleTypstLocation = window.handleTypstLocation;
      window.handleTypstLocation = (elem, page, x, y, options) => {
        const docRoot = findAncestor(elem, "typst-app");
        if (!docRoot) {
          return;
        }
        options = options || {};
        options.isDom = true;
        for (const h of docRoot.children) {
          if (h.classList.contains("typst-dom-page")) {
            const idx = Number.parseInt(h.getAttribute("data-index"), 10);
            if (idx + 1 === page) {
              const svg = h.querySelector(".typst-svg-page");
              if (svg && baseHandleTypstLocation) {
                baseHandleTypstLocation(svg, page, x, y, options);
              }
              return;
            }
          }
        }
      };

      window.assignSemaHash = (u, x, y) => {
        for (const [label, svgDom, pos] of globalSemaLabels) {
          const [u1, x1, y1] = pos;
          if (u === u1 && Math.abs(x - x1) < 0.01 && Math.abs(y - y1) < 0.01) {
            location.hash = `label-${label}`;
            window.typstCheckAndRerender?.(false, new Error("assignSemaHash")).then(() => {
              const width = svgDom.viewBox.baseVal.width;
              const height = svgDom.viewBox.baseVal.height;
              const bbox = svgDom.getBoundingClientRect();
              const domX1 = bbox.left + (x1 / width) * bbox.width;
              const domY1 = bbox.top + (y1 / height) * bbox.height;
              const lnk = findLinkInSvg(svgDom, [domX1, domY1]);
              if (!lnk) {
                return;
              }
              const relatedElems = window.typstGetRelatedElements?.(lnk);
              window.updateHovers?.(relatedElems);
            });
            return;
          }
        }
        window.updateHovers?.([]);
        location.hash = `loc-${u}x${x.toFixed(2)}x${y.toFixed(2)}`;
      };

      function visiblePagesPainted(stageElem) {
        const pages = stageElem.querySelectorAll(".typst-dom-page");
        if (pages.length === 0) {
          return false;
        }
        const vw = window.innerWidth;
        const vh = window.innerHeight;
        let sawVisible = false;
        for (const page of pages) {
          const rect = page.getBoundingClientRect();
          const inWin = !(
            rect.left > vw ||
            rect.right < 0 ||
            rect.top > vh ||
            rect.bottom < 0
          );
          if (inWin) {
            sawVisible = true;
            if (!page.querySelector("svg.typst-svg-page > g")) {
              return false;
            }
          }
        }
        return sawVisible || pages[0].querySelector("svg.typst-svg-page > g") !== null;
      }

      async function renderIntoStage(theme, rev, isInitial) {
        const mySeq = ++renderSeq;
        const qs = rev ? `?rev=${encodeURIComponent(String(rev))}` : "";
        const resp = await fetch(`${relPath}.${theme}.multi.sir.in${qs}`, {
          cache: "no-store",
        });
        if (!resp.ok) {
          return resp.status;
        }
        const artifactData = new Uint8Array(await resp.arrayBuffer());
        if (mySeq !== renderSeq) {
          return 200;
        }
        if (activeAppElem && activeTheme === theme && bytesEqual(activeBytes, artifactData)) {
          return 200;
        }

        const stageElem = document.createElement("div");
        stageElem.className = "typst-app";
        const isSwap = activeAppElem !== null;
        if (isSwap) {
          stageElem.style.position = "absolute";
          stageElem.style.top = "0";
          stageElem.style.left = "0";
          stageElem.style.width = "100%";
          stageElem.style.maxHeight = `${Math.max(activeAppElem.offsetHeight, 1)}px`;
          stageElem.style.overflow = "hidden";
          stageElem.style.visibility = "hidden";
          stageElem.style.pointerEvents = "none";
        }
        appContainer.appendChild(stageElem);

        let stageDom = null;
        let stageDisposeSession = null;
        let promoted = false;

        const cleanupStage = () => {
          appSemanticBinders.delete(stageElem);
          if (stageDom) {
            try {
              stageDom.dispose();
            } catch (_e) {}
            stageDom = null;
          }
          if (stageDisposeSession) {
            try {
              stageDisposeSession();
            } catch (_e) {}
            stageDisposeSession = null;
          }
          if (stageElem.parentNode) {
            stageElem.remove();
          }
        };

        try {
          const runningSemantics = {};
          const semanticHandlers = [];
          let stageSemaLabels = [];

          const { dom, disposeSession } = await new Promise((resolve, reject) => {
            plugin
              .runWithSession((sessionRef) => {
                return new Promise(async (doDisposeSession) => {
                  const bindCustomSemantics = async (root, svg, semantics) => {
                    if (!stageElem.isConnected) {
                      return;
                    }
                    const index = root && root.getAttribute("data-index");
                    const width = root && root.getAttribute("data-width");
                    const key = `${index}`;
                    const keyResolving = `${width}`;
                    if (runningSemantics[key] === keyResolving) {
                      return;
                    }
                    runningSemantics[key] = keyResolving;
                    try {
                      const customs = await plugin.getCustomV1({
                        renderSession: sessionRef,
                      });
                      const semaLabel = customs.find((k) => k[0] === "sema-label");
                      if (semaLabel) {
                        const labels = JSON.parse(dec.decode(semaLabel[1]));
                        stageSemaLabels = labels.map(([label, pos]) => {
                          const [_p, u, x, y] = pos.split(/[pxy]/).map(Number.parseFloat);
                          return [encodeURIComponent(label), svg, [u, x, y]];
                        });
                        if (promoted || !isSwap) {
                          globalSemaLabels = stageSemaLabels;
                        }
                      }
                      postProcessCrossLinks(semantics, 100, isInitial);
                    } catch (_err) {
                      // Session may have been disposed by a newer live edit.
                    }
                  };

                  appSemanticBinders.set(stageElem, (root, svg, semantics) => {
                    const handler = () => bindCustomSemantics(root, svg, semantics);
                    handler();
                    semanticHandlers.push(handler);
                  });

                  try {
                    const createdDom = await plugin.renderDom({
                      renderSession: sessionRef,
                      container: stageElem,
                      pixelPerPt: 4.5,
                    });
                    const mod = createdDom.impl.modes.find(([k]) => k === "dom");
                    if (mod) {
                      const origPostRender = mod[1].postRender;
                      mod[1].postRender = function () {
                        origPostRender.apply(this);
                        for (const h of semanticHandlers) {
                          h();
                        }
                      };
                    }
                    resolve({ dom: createdDom, disposeSession: doDisposeSession });
                  } catch (err) {
                    doDisposeSession();
                    reject(err);
                  }
                });
              })
              .catch(reject);
          });

          stageDom = dom;
          stageDisposeSession = disposeSession;

          if (mySeq !== renderSeq) {
            cleanupStage();
            return 200;
          }

          let resolvePaint;
          let paintSettled = false;
          const settlePaint = () => {
            if (!paintSettled) {
              paintSettled = true;
              resolvePaint();
            }
          };
          const paintReady = new Promise((resolve) => {
            resolvePaint = resolve;
          });

          // Hook TypstDomDocument's DOM render pass so we swap only after the
          // visible pages have finished painting SVG + semantics + canvas.
          const impl = stageDom.impl;
          const origDoRender = impl.doRender$dom.bind(impl);
          let hookedFirstRender = false;
          impl.doRender$dom = async function (ctx) {
            const renderPromise = origDoRender(ctx);
            if (!hookedFirstRender) {
              hookedFirstRender = true;
              const pageCount = impl.retrieveDOMPages().length;
              if (pageCount <= 4) {
                await renderPromise;
                requestAnimationFrame(settlePaint);
              } else {
                const poll = () => {
                  if (paintSettled || ctx.isCancelRequested() || mySeq !== renderSeq) {
                    settlePaint();
                    return;
                  }
                  if (visiblePagesPainted(stageElem)) {
                    requestAnimationFrame(settlePaint);
                    return;
                  }
                  requestAnimationFrame(poll);
                };
                requestAnimationFrame(poll);
                renderPromise.finally(settlePaint);
              }
            }
            return renderPromise;
          };

          const origRerender = impl.r.rerender;
          impl.r.rerender = async function () {
            await origRerender();
            if (!hookedFirstRender && impl.retrieveDOMPages().length === 0) {
              settlePaint();
            }
          };

          const safetyTimer = setTimeout(settlePaint, 1500);
          stageDom.addChangement(["new", artifactData]);
          await paintReady;
          clearTimeout(safetyTimer);

          if (mySeq !== renderSeq) {
            cleanupStage();
            return 200;
          }

          // Atomic single-frame swap: zero blank frames, zero scroll jump.
          const scrollX = window.scrollX;
          const scrollY = window.scrollY;
          const oldAppElem = activeAppElem;
          const oldDom = activeDom;
          const oldDisposeSession = activeDisposeSession;

          promoted = true;
          if (stageSemaLabels.length > 0) {
            globalSemaLabels = stageSemaLabels;
          }

          if (oldAppElem) {
            oldAppElem.remove();
          }
          stageElem.style.position = "";
          stageElem.style.top = "";
          stageElem.style.left = "";
          stageElem.style.width = "";
          stageElem.style.maxHeight = "";
          stageElem.style.overflow = "";
          stageElem.style.visibility = "";
          stageElem.style.pointerEvents = "";

          activeAppElem = stageElem;
          activeDom = stageDom;
          activeDisposeSession = stageDisposeSession;
          activeBytes = artifactData;
          activeTheme = theme;

          if (window.scrollX !== scrollX || window.scrollY !== scrollY) {
            window.scrollTo(scrollX, scrollY);
          }

          // Trigger a viewport pass in case document height grew past the previous clip.
          if (isSwap) {
            activeDom.addViewportChange();
          }

          if (oldAppElem) {
            appSemanticBinders.delete(oldAppElem);
          }
          if (oldDom) {
            try {
              oldDom.dispose();
            } catch (_e) {}
          }
          if (oldDisposeSession) {
            try {
              oldDisposeSession();
            } catch (_e) {}
          }

          return 200;
        } catch (err) {
          cleanupStage();
          throw err;
        }
      }

      async function queueRender(theme, rev, isInitial) {
        if (rendering) {
          pendingRequest = { theme, rev, isInitial: false };
          return 200;
        }
        rendering = true;
        let lastStatus = 200;
        try {
          lastStatus = await renderIntoStage(theme, rev, isInitial);
        } catch (err) {
          console.error("Failed to live-render paged artifact:", err);
        } finally {
          rendering = false;
          if (pendingRequest) {
            const next = pendingRequest;
            pendingRequest = null;
            lastStatus = await queueRender(next.theme, next.rev, next.isInitial);
          }
        }
        return lastStatus;
      }

      const viewportHandler = () => {
        if (activeDom) {
          activeDom.addViewportChange();
        }
        reportClientState(false);
      };
      window.addEventListener("resize", viewportHandler);
      window.addEventListener("scroll", viewportHandler, { passive: true });
      window.typstRerender = viewportHandler;

      pagedReloader = (rev) => queueRender(currentTheme(), rev, false);

      queueRender(currTheme, initialRev, true).then(() => {
        reportClientState(true);
        window.typstChangeTheme = () => {
          const nextTheme = currentTheme();
          if (nextTheme === currTheme) {
            return Promise.resolve();
          }
          currTheme = nextTheme;
          reportClientState(true);
          return queueRender(currTheme, latestKnownRev, false);
        };
        window.typstChangeTheme();
      });
    };
  }

  if (typeof window.typstBookRenderPage === "function") {
    installDynamicRenderers();
  } else if (
    window.typstBookJsLoaded &&
    typeof window.typstBookJsLoaded.then === "function"
  ) {
    window.typstBookJsLoaded.then(installDynamicRenderers);
  }

  let updating = false;
  let pendingUpdate = null;

  async function fetchCurrentHtml(rev) {
    const u = new URL(window.location.href);
    if (rev) {
      u.searchParams.set("_shiroa_rev", String(rev));
    }
    const resp = await fetch(u, {
      cache: "no-store",
      headers: { Accept: "text/html" },
    });
    if (!resp.ok) {
      return null;
    }
    const html = await resp.text();
    return new DOMParser().parseFromString(html, "text/html");
  }

  async function applyLiveUpdate(rev, metaChanged) {
    if (updating) {
      if (!pendingUpdate) {
        pendingUpdate = { rev, metaChanged };
      } else {
        pendingUpdate.rev = Math.max(pendingUpdate.rev, rev);
        pendingUpdate.metaChanged = pendingUpdate.metaChanged || metaChanged;
      }
      return;
    }
    updating = true;
    try {
      if (pagedReloader) {
        const status = await pagedReloader(rev);
        if (status === 404) {
          // Server may have switched render mode (e.g. dyn-paged -> static-html).
          const doc = await fetchCurrentHtml(rev);
          if (doc && !doc.querySelector("script#shiroa-js")) {
            window.location.reload();
            return;
          }
        }
        if (metaChanged) {
          const doc = await fetchCurrentHtml(rev);
          if (doc) {
            syncChromeFromDoc(doc);
          }
        }
        appliedRev = Math.max(appliedRev, rev);
        return;
      }

      if (htmlReloader) {
        const ok = await htmlReloader(rev);
        if (!ok) {
          window.location.reload();
          return;
        }
        if (metaChanged) {
          const doc = await fetchCurrentHtml(rev);
          if (doc) {
            syncChromeFromDoc(doc);
          }
        }
        appliedRev = Math.max(appliedRev, rev);
        return;
      }

      // Static HTML mode: morph <main> and page chrome in-place.
      const curMain = document.querySelector("main");
      if (!curMain) {
        window.location.reload();
        return;
      }
      const doc = await fetchCurrentHtml(rev);
      if (!doc) {
        return;
      }
      const nextMain = doc.querySelector("main");
      if (!nextMain || nextMain.querySelector(".typst-app, .typst-preload-content")) {
        window.location.reload();
        return;
      }
      const scrollX = window.scrollX;
      const scrollY = window.scrollY;
      morphNode(curMain, nextMain);
      syncChromeFromDoc(doc);
      if (window.scrollX !== scrollX || window.scrollY !== scrollY) {
        window.scrollTo(scrollX, scrollY);
      }
      appliedRev = Math.max(appliedRev, rev);
    } catch (err) {
      console.error("Shiroa live update failed:", err);
    } finally {
      updating = false;
      if (pendingUpdate) {
        const next = pendingUpdate;
        pendingUpdate = null;
        applyLiveUpdate(next.rev, next.metaChanged);
      }
    }
  }

  function handleSyncMessage(data) {
    if (!data || typeof data.rev !== "number") {
      return;
    }
    latestKnownRev = Math.max(latestKnownRev, data.rev);
    if (data.server_id && currentServerId && data.server_id !== currentServerId) {
      currentServerId = data.server_id;
      appliedRev = 0;
      applyLiveUpdate(data.rev, true);
      return;
    }
    if (data.server_id && !currentServerId) {
      currentServerId = data.server_id;
    }
    if (appliedRev === 0) {
      appliedRev = data.rev;
    } else if (data.rev > appliedRev) {
      applyLiveUpdate(data.rev, true);
    }
  }

  function handleReloadMessage(data) {
    if (!data || typeof data.rev !== "number") {
      return;
    }
    latestKnownRev = Math.max(latestKnownRev, data.rev);
    if (data.server_id && currentServerId && data.server_id !== currentServerId) {
      currentServerId = data.server_id;
      appliedRev = 0;
      applyLiveUpdate(data.rev, true);
      return;
    }
    if (data.rev <= appliedRev) {
      return;
    }
    applyLiveUpdate(data.rev, Boolean(data.meta_changed));
  }

  let eventSource = null;

  function connectEventSource() {
    if (eventSource) {
      try {
        eventSource.close();
      } catch (_e) {}
      eventSource = null;
    }
    const u = buildStateUrl("/live-reload", { last_rev: appliedRev });
    lastReportedTheme = currentTheme();
    lastReportedWidth = currentLayoutWidth();

    eventSource = new EventSource(u);
    eventSource.addEventListener("sync", (ev) => {
      try {
        handleSyncMessage(JSON.parse(ev.data));
      } catch (err) {
        console.error("Invalid sync payload:", err);
      }
    });
    eventSource.addEventListener("reload", (ev) => {
      try {
        handleReloadMessage(JSON.parse(ev.data));
      } catch (err) {
        console.error("Invalid reload payload:", err);
      }
    });
    eventSource.onmessage = (ev) => {
      if (ev.data === "reload") {
        applyLiveUpdate(latestKnownRev + 1, false);
      }
    };
  }

  connectEventSource();

  // Keep server informed if theme/width changed without triggering a resize event,
  // and reconnect cleanly if the page is restored from bfcache.
  window.addEventListener("pageshow", (ev) => {
    if (ev.persisted) {
      connectEventSource();
    }
  });
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") {
      if (!eventSource || eventSource.readyState === EventSource.CLOSED) {
        connectEventSource();
      } else {
        reportClientState(false);
      }
    }
  });
})();
