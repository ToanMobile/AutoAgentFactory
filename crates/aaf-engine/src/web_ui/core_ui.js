/* AAF Web UI — Zero-CDN shared core helpers (CSP-safe, no HTML injection sinks) */
(() => {
  "use strict";

  const TOKEN_KEY = "aaf_ui_token";
  const REMEMBER_KEY = "aaf_ui_remember";
  const THEME_KEY = "aaf_ui_theme";
  const AUTH_CHANNEL_NAME = "aaf_ui_auth";

  const STATE_LABEL_EN = {
    queued: "Queued",
    done: "Done",
    running: "Running",
    gating: "Gating",
    review: "In Review",
    blocked: "Blocked",
    ready: "Ready",
    backlog: "Backlog",
    cancelled: "Cancelled",
  };
  const STATE_LABEL_VI = {
    queued: "Chờ hàng đợi",
    done: "Hoàn thành",
    running: "Đang chạy",
    gating: "Đang kiểm định",
    review: "Chờ duyệt",
    blocked: "Bị chặn",
    ready: "Sẵn sàng",
    backlog: "Tồn đọng",
    cancelled: "Đã huỷ",
  };

  const $ = (id) => document.getElementById(id);

  const esc = (s) =>
    String(s ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;",
      "<": "&lt;",
      ">": "&gt;",
      '"': "&quot;",
      "'": "&#39;",
    }[c]));

  const isValidToken = (t) =>
    typeof t === "string" && t.length > 0 && /^[\x21-\x7E]+$/.test(t);

  function getStore(kind) {
    try {
      if (kind === "local") return window.localStorage;
      if (kind === "session") return window.sessionStorage;
      return kind;
    } catch (_) {
      return null;
    }
  }

  function sGet(kind, k) {
    try {
      const s = getStore(kind);
      return s ? s.getItem(k) : null;
    } catch (_) {
      return null;
    }
  }

  function sSet(kind, k, v) {
    try {
      const s = getStore(kind);
      if (s) s.setItem(k, v);
    } catch (_) {}
  }

  function sDel(kind, k) {
    try {
      const s = getStore(kind);
      if (s) s.removeItem(k);
    } catch (_) {}
  }

  function stateLabel(st, opts) {
    if (opts && opts.useStaticMap) {
      const map = opts.lang === "vi" ? STATE_LABEL_VI : STATE_LABEL_EN;
      return Object.hasOwn(map, st) ? map[st] : st;
    }
    if (window.AafI18n && typeof window.AafI18n.t === "function") {
      const k = "state." + st;
      const v = window.AafI18n.t(k);
      if (v !== k) return v;
    }
    return Object.hasOwn(STATE_LABEL_EN, st) ? STATE_LABEL_EN[st] : String(st || "");
  }

  function dur(s, opts) {
    const n = Number(s) || 0;
    const sec = Math.max(0, opts && opts.round ? Math.round(n) : Math.floor(n));
    if (sec < 60) return sec + "s";
    if (sec < 3600) {
      const mins = Math.floor(sec / 60);
      if (opts && opts.showSecs) {
        return mins + "m " + String(sec % 60).padStart(2, "0") + "s";
      }
      return mins + "m";
    }
    if (sec < 86400) {
      return (
        Math.floor(sec / 3600) +
        "h " +
        String(Math.floor((sec % 3600) / 60)).padStart(2, "0") +
        "m"
      );
    }
    return Math.floor(sec / 86400) + "d " + Math.floor((sec % 86400) / 3600) + "h";
  }

  function durLive(s) {
    const sec = Math.max(0, Math.floor(Number(s) || 0));
    if (sec < 60) return sec + "s";
    if (sec < 3600) {
      return (
        String(Math.floor(sec / 60)).padStart(2, "0") +
        "m " +
        String(sec % 60).padStart(2, "0") +
        "s"
      );
    }
    if (sec < 86400) {
      return (
        Math.floor(sec / 3600) +
        "h " +
        String(Math.floor((sec % 3600) / 60)).padStart(2, "0") +
        "m"
      );
    }
    return Math.floor(sec / 86400) + "d " + Math.floor((sec % 86400) / 3600) + "h";
  }

  function ago(ts, opts) {
    if (!ts) return "";
    const n = Number(ts);
    if (!Number.isFinite(n) || n <= 0) return String(ts);
    const s = Math.max(0, Math.round(Date.now() / 1000 - n));
    if (s < 45) {
      if (opts && typeof opts.justNow === "function") return opts.justNow();
      if (window.AafI18n && typeof window.AafI18n.t === "function") {
        return window.AafI18n.t("time.justNow");
      }
      return "just now";
    }
    const d = opts && typeof opts.durFn === "function" ? opts.durFn(s) : dur(s);
    if (opts && typeof opts.formatAgo === "function") return opts.formatAgo(d);
    if (window.AafI18n && typeof window.AafI18n.t === "function") {
      return window.AafI18n.t("time.ago", { dur: d });
    }
    return d + " ago";
  }

  let toastTimer = null;
  function toast(msg, opts) {
    const el = $("toast");
    if (!el) return;
    el.textContent = msg;
    const ms = (opts && opts.durationMs) || 3200;
    if (opts && opts.useDisplay) {
      el.style.display = "block";
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {
        el.style.display = "none";
      }, ms);
    } else {
      el.classList.add("show");
      clearTimeout(toastTimer);
      toastTimer = setTimeout(() => {
        el.classList.remove("show");
      }, ms);
    }
  }

  async function copyText(text, onResult) {
    try {
      await navigator.clipboard.writeText(text);
      if (typeof onResult === "function") onResult(true);
    } catch (_) {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.cssText = "position:fixed;top:-9999px;left:-9999px;opacity:0";
      document.body.appendChild(ta);
      ta.select();
      let ok = false;
      try {
        ok = Boolean(document.execCommand("copy"));
      } catch (_) {
        ok = false;
      }
      ta.remove();
      if (typeof onResult === "function") onResult(ok);
    }
  }

  async function pasteToken(inp, errEl, msgs, toastFn) {
    if (!inp) return;
    const notify = typeof toastFn === "function" ? toastFn : toast;
    if (!navigator.clipboard || typeof navigator.clipboard.readText !== "function") {
      inp.focus();
      if (errEl) errEl.textContent = msgs.unavailable;
      notify(msgs.manual);
      return;
    }
    try {
      const text = ((await navigator.clipboard.readText()) || "").trim();
      if (!text) {
        notify(msgs.empty);
        inp.focus();
        return;
      }
      inp.value = text;
      if (errEl) errEl.textContent = "";
      inp.focus();
      notify(msgs.pasted);
    } catch (_) {
      inp.focus();
      if (errEl) errEl.textContent = msgs.denied;
      notify(msgs.manual);
    }
  }

  function initTheme(btn) {
    const saved = sGet("local", THEME_KEY);
    if (saved === "dark" || saved === "light") {
      document.documentElement.dataset.theme = saved;
    } else if (
      window.matchMedia &&
      matchMedia("(prefers-color-scheme: dark)").matches
    ) {
      document.documentElement.dataset.theme = "dark";
    }
    if (btn) {
      btn.onclick = () => {
        const next =
          document.documentElement.dataset.theme === "dark" ? "light" : "dark";
        document.documentElement.dataset.theme = next;
        sSet("local", THEME_KEY, next);
      };
    }
  }

  function isLoopbackHost() {
    return ["127.0.0.1", "localhost", "::1", "[::1]"].includes(location.hostname);
  }

  function defaultRemember() {
    const standalone = Boolean(
      (window.matchMedia && matchMedia("(display-mode: standalone)").matches) ||
        window.navigator.standalone === true
    );
    return location.protocol === "https:" || standalone || isLoopbackHost();
  }

  function getRememberPref() {
    const saved = sGet("local", REMEMBER_KEY);
    if (saved === "1") return true;
    if (saved === "0") return false;
    return defaultRemember();
  }

  function setRememberPref(val) {
    sSet("local", REMEMBER_KEY, val ? "1" : "0");
  }

  function saveToken(t) {
    sSet("session", TOKEN_KEY, t);
    if (getRememberPref()) sSet("local", TOKEN_KEY, t);
    else sDel("local", TOKEN_KEY);
  }

  function clearToken() {
    sDel("session", TOKEN_KEY);
    sDel("local", TOKEN_KEY);
  }

  function extractHashToken() {
    const m = (location.hash || "").match(/(?:^#|&)token=([^&]+)/);
    if (m && m[1]) {
      let t = "";
      try {
        t = decodeURIComponent(m[1]).trim();
      } catch (_) {
        t = "";
      }
      history.replaceState(null, "", location.pathname + location.search);
      if (isValidToken(t)) {
        saveToken(t);
        return t;
      }
    }
    const stored =
      sGet("session", TOKEN_KEY) || sGet("local", TOKEN_KEY) || "";
    return isValidToken(stored) ? stored : "";
  }

  function initAuthChannel(handlers) {
    if (typeof BroadcastChannel === "undefined") return null;
    try {
      const chan = new BroadcastChannel(AUTH_CHANNEL_NAME);
      chan.onmessage = (ev) => {
        const msg = ev.data || {};
        const curTok =
          handlers && typeof handlers.getToken === "function"
            ? handlers.getToken()
            : "";
        if (msg.type === "req" && curTok) {
          chan.postMessage({ type: "tok", token: curTok });
        } else if (msg.type === "tok" && !curTok) {
          const candidate = String(msg.token || "").trim();
          if (
            isValidToken(candidate) &&
            handlers &&
            typeof handlers.onToken === "function"
          ) {
            handlers.onToken(candidate);
          }
        } else if (
          msg.type === "clear" &&
          handlers &&
          typeof handlers.onClear === "function"
        ) {
          handlers.onClear();
        }
      };
      return chan;
    } catch (_) {
      return null;
    }
  }

  function postAuthMessage(chan, msg) {
    if (!chan) return;
    try {
      chan.postMessage(msg);
    } catch (_) {}
  }

  function createApiClient(cfg) {
    const getToken = cfg && cfg.getToken;
    const onUnauthorized = cfg && cfg.onUnauthorized;
    const requireValidToken = Boolean(cfg && cfg.requireValidToken);
    const checkDataOk = !cfg || cfg.checkDataOk !== false;
    const unauthError = (cfg && cfg.unauthError) || "unauthorized";
    const useFixedUnauthError = Boolean(cfg && cfg.useFixedUnauthError);

    return async function api(path, opts) {
      opts = opts || {};
      const tok =
        opts.token || (typeof getToken === "function" ? getToken() : "");
      if (requireValidToken && !isValidToken(tok)) {
        throw new Error(unauthError);
      }
      const headers = Object.assign(
        { Authorization: "Bearer " + tok },
        opts.headers || {}
      );
      if (opts.body && !headers["Content-Type"]) {
        headers["Content-Type"] = "application/json";
      }
      const fetchOpts = Object.assign({}, opts, { headers });
      delete fetchOpts.token;
      delete fetchOpts.noLockOn401;

      const res = await fetch(path, fetchOpts);
      let data = {};
      try {
        data = await res.json();
      } catch (_) {}
      if (res.status === 401) {
        if (!opts.noLockOn401 && typeof onUnauthorized === "function") {
          onUnauthorized(data);
        }
        throw new Error(
          useFixedUnauthError ? unauthError : data.error || unauthError
        );
      }
      if (!res.ok || (checkDataOk && data.ok === false)) {
        throw new Error(data.error || data.message || "HTTP " + res.status);
      }
      return data;
    };
  }

  window.AafCoreUI = {
    TOKEN_KEY,
    REMEMBER_KEY,
    THEME_KEY,
    STATE_LABEL_EN,
    STATE_LABEL_VI,
    $,
    esc,
    isValidToken,
    sGet,
    sSet,
    sDel,
    stateLabel,
    dur,
    durLive,
    ago,
    toast,
    copyText,
    pasteToken,
    initTheme,
    isLoopbackHost,
    defaultRemember,
    getRememberPref,
    setRememberPref,
    saveToken,
    clearToken,
    extractHashToken,
    initAuthChannel,
    postAuthMessage,
    createApiClient,
  };
})();
