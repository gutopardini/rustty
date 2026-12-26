(() => {
  "use strict";

  const TOKEN_KEY = "rustty_remote_token";
  const MODE_KEY = "rustty_remote_mode";
  const FONT_KEY = "rustty_remote_font_px";

  const state = {
    token: "",
    ws: null,
    wsRetry: null,
    connected: false,
    data: { host: "—", tabs: [], limits: [], available_agents: [], vapid_public_key: "", push_subscribers: 0 },
    activeTabId: null,
    pendingNewTabPrevIds: null,
    mode: localStorage.getItem(MODE_KEY) || "term", // "term" | "read"
    fontSize: Number(localStorage.getItem(FONT_KEY) || "11"),
    pushSubscribed: false,
    installPrompt: null,
  };

  const $ = (id) => document.getElementById(id);

  // Capture Chrome/Android's native install prompt as early as possible (before any async work).
  window.addEventListener("beforeinstallprompt", (e) => {
    e.preventDefault();
    state.installPrompt = e;
    const btn = $("btn-install");
    if (btn && !isStandaloneMode()) {
      btn.classList.remove("hidden");
      btn.classList.add("ready");
    }
  });

  window.addEventListener("appinstalled", () => {
    state.installPrompt = null;
    const btn = $("btn-install");
    if (btn) btn.classList.add("hidden");
    toast("Rustty instalado na Tela de Início!");
  });

  // Extract token from QR URL hash (`#t=...` or `#token=...`) and clean the address bar.
  function bootstrapToken() {
    const hash = window.location.hash || "";
    const match = hash.match(/(?:^#|&)(?:t|token)=([^&]+)/);
    if (match) {
      const tok = decodeURIComponent(match[1]);
      localStorage.setItem(TOKEN_KEY, tok);
      const cleanUrl = window.location.pathname + window.location.search;
      window.history.replaceState(null, "", cleanUrl);
      return tok;
    }
    return localStorage.getItem(TOKEN_KEY) || "";
  }

  function initialTabFromQuery() {
    const params = new URLSearchParams(window.location.search);
    const id = Number(params.get("tab") || "0");
    return id > 0 ? id : null;
  }

  function showView(name) {
    $("view-auth").classList.toggle("hidden", name !== "auth");
    $("view-home").classList.toggle("hidden", name !== "home");
    $("view-session").classList.toggle("hidden", name !== "session");
  }

  let toastTimer = null;
  function toast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add("hidden"), 2600);
  }

  async function api(path, opts = {}) {
    const headers = Object.assign({ Authorization: `Bearer ${state.token}` }, opts.headers || {});
    if (opts.body && typeof opts.body !== "string") {
      headers["Content-Type"] = "application/json";
      opts.body = JSON.stringify(opts.body);
    }
    const resp = await fetch(path, Object.assign({}, opts, { headers }));
    if (resp.status === 401) {
      localStorage.removeItem(TOKEN_KEY);
      state.token = "";
      disconnectWs();
      showView("auth");
      throw new Error("unauthorized");
    }
    return resp;
  }

  function shortenCwd(cwd) {
    if (!cwd) return "";
    return cwd.replace(/^\/home\/[^/]+/, "~").replace(/^\/Users\/[^/]+/, "~");
  }

  function agentGlyph(agent) {
    switch ((agent || "").toLowerCase()) {
      case "claude": return "✳";
      case "codex": return "◉";
      case "antigravity": return "Λ";
      case "cursor": return "◈";
      case "grok": return "✦";
      case "kiro": return "◇";
      default: return ">_";
    }
  }

  function renderHome() {
    $("host-label").textContent = state.data.host || "rustty";
    $("conn-dot").classList.toggle("online", state.connected);

    const limitsEl = $("limits-section");
    const limits = state.data.limits || [];
    if (limits.length === 0) {
      limitsEl.classList.add("hidden");
    } else {
      limitsEl.classList.remove("hidden");
      limitsEl.innerHTML = "";
      for (const lim of limits) {
        const card = document.createElement("div");
        card.className = "limit-pill";
        const pctColor =
          lim.percent < 20 ? "#f85a62" : lim.percent < 45 ? "#fb923c" : lim.color || "#38bdf8";
        card.innerHTML = `
          <div class="limit-top">
            <span class="limit-name">${escapeHtml(lim.label)}</span>
            <span class="limit-pct">${lim.percent}%</span>
          </div>
          <div class="limit-track">
            <div class="limit-fill" style="width:${clamp(lim.percent, 0, 100)}%;background:${pctColor}"></div>
          </div>
          ${
            typeof lim.sub_percent === "number"
              ? `<div class="limit-sub-track"><div class="limit-fill" style="width:${clamp(
                  lim.sub_percent,
                  0,
                  100
                )}%;background:${lim.color || "#b1a7ff"}"></div></div>`
              : ""
          }
        `;
        limitsEl.appendChild(card);
      }
    }

    const list = $("tabs-list");
    const tabs = state.data.tabs || [];
    list.innerHTML = "";
    if (tabs.length === 0) {
      list.innerHTML = `<div class="empty-state">Nenhuma aba aberta no Rustty.</div>`;
    } else {
      for (const tab of tabs) {
        const card = document.createElement("button");
        card.type = "button";
        card.className = `tab-card status-${tab.status || "idle"}`;
        if (tab.agent_color) {
          card.style.setProperty("--tab-accent", tab.agent_color);
        }
        const statusLabel =
          tab.status === "attention"
            ? "Atenção"
            : tab.status === "working"
            ? typeof tab.progress === "number"
              ? `${tab.progress}%`
              : "Rodando"
            : "Idle";
        card.innerHTML = `
          <div class="tab-badge">${escapeHtml(agentGlyph(tab.agent))}</div>
          <div class="tab-info">
            <div class="tab-row1">
              <span class="tab-title">${escapeHtml(tab.title || "shell")}</span>
              <span class="tab-status ${escapeHtml(tab.status || "idle")}">${statusLabel}</span>
            </div>
            <div class="tab-cwd">${escapeHtml(shortenCwd(tab.cwd) || tab.agent || "shell")}</div>
          </div>
        `;
        card.addEventListener("click", () => openSession(tab.id));
        list.appendChild(card);
      }
    }

    updateSessionHeader();
    renderAgentGrid();
  }

  function renderAgentGrid() {
    const grid = $("agent-grid");
    if (!grid) return;
    grid.innerHTML = "";
    const items = [{ id: "", label: "Shell", color: "#f0a77d" }].concat(
      state.data.available_agents || []
    );
    for (const item of items) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "agent-choice";
      btn.dataset.agent = item.id;
      const glyph = agentGlyph(item.id);
      const color = item.color || "#edeae4";
      btn.innerHTML = `<span style="color:${escapeHtml(color)};margin-right:6px">${escapeHtml(glyph)}</span>${escapeHtml(item.label)}`;
      grid.appendChild(btn);
    }
  }

  function updateSessionHeader() {
    if (!state.activeTabId) return;
    const tab = (state.data.tabs || []).find((t) => t.id === state.activeTabId);
    if (!tab) return;
    $("session-title").textContent = tab.title || "shell";
    $("session-dot").className = `status-dot ${tab.status || "idle"}`;
  }

  function applyScreen(html, text) {
    const termWrap = $("terminal-wrap");
    const nearTermBottom = termWrap.scrollHeight - termWrap.scrollTop - termWrap.clientHeight < 60;
    $("terminal-screen").innerHTML = html || "";
    if (nearTermBottom) {
      termWrap.scrollTop = termWrap.scrollHeight;
    }

    const readWrap = $("read-wrap");
    const nearReadBottom = readWrap.scrollHeight - readWrap.scrollTop - readWrap.clientHeight < 60;
    $("read-screen").textContent = text || "";
    if (nearReadBottom) {
      readWrap.scrollTop = readWrap.scrollHeight;
    }
  }

  function applySessionMode() {
    const isRead = state.mode === "read";
    $("terminal-wrap").classList.toggle("hidden", isRead);
    $("read-wrap").classList.toggle("hidden", !isRead);
    $("btn-mode").textContent = isRead ? "Terminal" : "Leitura";
    $("btn-mode").classList.toggle("active", isRead);
    document.documentElement.style.setProperty("--term-size", `${state.fontSize}px`);
    if (isRead) {
      const wrap = $("read-wrap");
      wrap.scrollTop = wrap.scrollHeight;
    } else {
      const wrap = $("terminal-wrap");
      wrap.scrollTop = wrap.scrollHeight;
    }
  }

  function openSession(tabId) {
    state.activeTabId = tabId;
    $("terminal-screen").innerHTML = "";
    $("read-screen").textContent = "";
    showView("session");
    updateSessionHeader();
    applySessionMode();
    if (state.ws && state.ws.readyState === WebSocket.OPEN) {
      state.ws.send(JSON.stringify({ type: "subscribe_tab", tab_id: tabId }));
    } else {
      loadScreenFallback(tabId);
    }
  }

  async function loadScreenFallback(tabId) {
    try {
      const resp = await api(`/api/tabs/${tabId}/screen`);
      if (!resp.ok) return;
      const json = await resp.json();
      if (state.activeTabId === tabId) {
        applyScreen(json.html, json.text);
      }
    } catch {}
  }

  function closeSession() {
    state.activeTabId = null;
    showView("home");
  }

  async function sendToActive(data) {
    if (!state.activeTabId || !data) return;
    if (state.ws && state.ws.readyState === WebSocket.OPEN) {
      state.ws.send(JSON.stringify({ type: "input", tab_id: state.activeTabId, data }));
      return;
    }
    try {
      await api(`/api/tabs/${state.activeTabId}/input`, {
        method: "POST",
        body: { data },
      });
    } catch {
      toast("Sem conexão com o desktop");
    }
  }

  function connectWs() {
    if (!state.token) return;
    disconnectWs();
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    const url = `${proto}//${window.location.host}/api/ws?token=${encodeURIComponent(state.token)}`;
    const ws = new WebSocket(url);
    state.ws = ws;

    ws.onopen = () => {
      state.connected = true;
      $("conn-dot").classList.add("online");
      if (state.activeTabId) {
        ws.send(JSON.stringify({ type: "subscribe_tab", tab_id: state.activeTabId }));
      }
    };

    ws.onmessage = (ev) => {
      let msg;
      try {
        msg = JSON.parse(ev.data);
      } catch {
        return;
      }
      if (msg.type === "state") {
        state.data = msg;
        renderHome();
        if (state.pendingNewTabPrevIds) {
          const created = (msg.tabs || []).find((t) => !state.pendingNewTabPrevIds.has(t.id));
          if (created) {
            state.pendingNewTabPrevIds = null;
            openSession(created.id);
            return;
          }
        }
        const pending = initialTabFromQuery();
        if (pending && !state.activeTabId && msg.tabs.some((t) => t.id === pending)) {
          window.history.replaceState(null, "", window.location.pathname);
          openSession(pending);
        }
      } else if (msg.type === "screen" && msg.tab_id === state.activeTabId) {
        applyScreen(msg.html, msg.text);
      } else if (msg.type === "alert") {
        toast(`${msg.summary}: ${msg.body}`);
      }
    };

    ws.onclose = () => {
      state.connected = false;
      $("conn-dot").classList.remove("online");
      clearTimeout(state.wsRetry);
      if (state.token) {
        state.wsRetry = setTimeout(connectWs, 2000);
      }
    };
  }

  function disconnectWs() {
    clearTimeout(state.wsRetry);
    if (state.ws) {
      state.ws.onclose = null;
      state.ws.close();
      state.ws = null;
    }
    state.connected = false;
  }

  function isStandaloneMode() {
    return (
      window.matchMedia("(display-mode: standalone)").matches ||
      window.navigator.standalone === true
    );
  }

  function initInstallUi() {
    const btn = $("btn-install");
    if (!btn) return;
    if (isStandaloneMode()) {
      btn.classList.add("hidden");
    } else if (state.installPrompt) {
      btn.classList.remove("hidden");
      btn.classList.add("ready");
    }
  }

  async function onInstallClick() {
    if (state.installPrompt) {
      const promptEvent = state.installPrompt;
      state.installPrompt = null;
      promptEvent.prompt();
      try {
        const choice = await promptEvent.userChoice;
        if (choice && choice.outcome === "accepted") {
          $("btn-install").classList.add("hidden");
          return;
        }
      } catch {}
      $("btn-install").classList.remove("ready");
      return;
    }
    const isHttps =
      window.location.protocol === "https:" ||
      window.location.hostname === "localhost" ||
      window.location.hostname === "127.0.0.1";
    const isIos = /iPad|iPhone|iPod/.test(navigator.userAgent);
    const body = $("install-sheet-body");
    if (!isHttps) {
      body.innerHTML = `
        <p>Você está acessando via <strong>HTTP</strong>. Para instalar como app nativo e receber <strong>Push</strong>:</p>
        <ol>
          <li>No desktop, clique no ícone do celular → <strong>[HTTPS]</strong> → <strong>[Open Tailscale]</strong>.</li>
          <li>Ou abra o menu <strong>⋮ / ≡</strong> do navegador e toque em <strong>Adicionar à tela inicial</strong>.</li>
        </ol>
      `;
    } else if (isIos) {
      body.innerHTML = `
        <p>No <strong>Safari (iOS)</strong>, siga os passos:</p>
        <ol>
          <li>Toque no ícone <strong>Compartilhar (□↑)</strong>.</li>
          <li>Role e toque em <strong>Adicionar à Tela de Início</strong>.</li>
          <li>Abra o <strong>Rustty</strong> pela Tela de Início para liberar notificações Push.</li>
        </ol>
      `;
    } else {
      body.innerHTML = `
        <p>Para transformar em app no celular:</p>
        <ol>
          <li>Abra o menu <strong>⋮</strong> (Chrome) ou <strong>≡</strong> (Samsung Internet).</li>
          <li>Toque em <strong>Instalar app</strong> ou <strong>Adicionar à tela inicial</strong>.</li>
        </ol>
      `;
    }
    $("install-sheet").classList.remove("hidden");
  }

  async function initPushUi() {
    const isIos = /iPad|iPhone|iPod/.test(navigator.userAgent);
    if (isIos && !isStandaloneMode()) {
      const banner = $("push-banner");
      banner.textContent =
        "No iOS, toque em Compartilhar → Adicionar à Tela de Início para ativar notificações Push.";
      banner.classList.remove("hidden");
    }
    if (!("serviceWorker" in navigator) || !("PushManager" in window)) return;
    try {
      const reg = await navigator.serviceWorker.ready;
      const sub = await reg.pushManager.getSubscription();
      state.pushSubscribed = Boolean(sub);
      $("btn-push").classList.toggle("active", state.pushSubscribed);
    } catch {}
  }

  async function togglePush() {
    if (!("serviceWorker" in navigator) || !("PushManager" in window)) {
      toast("Push não disponível neste navegador");
      return;
    }
    const vapidKey = state.data.vapid_public_key;
    if (!vapidKey) {
      toast("Chave VAPID ainda não carregada");
      return;
    }
    try {
      const reg = await navigator.serviceWorker.ready;
      const existing = await reg.pushManager.getSubscription();
      if (existing) {
        await api("/api/push/test", { method: "POST" });
        toast("Notificação de teste enviada!");
        return;
      }
      const perm = await Notification.requestPermission();
      if (perm !== "granted") {
        toast("Permissão de notificação negada");
        return;
      }
      const sub = await reg.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey: urlB64ToBytes(vapidKey),
      });
      const json = sub.toJSON();
      await api("/api/push/subscribe", {
        method: "POST",
        body: {
          endpoint: json.endpoint,
          p256dh: json.keys.p256dh,
          auth: json.keys.auth,
          label: navigator.platform || "mobile",
        },
      });
      state.pushSubscribed = true;
      $("btn-push").classList.add("active");
      $("push-banner").classList.add("hidden");
      toast("Push ativado neste dispositivo!");
    } catch (err) {
      toast(`Falha ao ativar Push: ${err.message || err}`);
    }
  }

  function clamp(v, lo, hi) {
    return Math.max(lo, Math.min(hi, v));
  }

  function escapeHtml(str) {
    return String(str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function b64ToBytes(b64) {
    const bin = atob(b64);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }

  function urlB64ToBytes(base64String) {
    const padding = "=".repeat((4 - (base64String.length % 4)) % 4);
    const base64 = (base64String + padding).replace(/-/g, "+").replace(/_/g, "/");
    return b64ToBytes(base64);
  }

  async function refreshAll() {
    const btnHome = $("btn-refresh");
    const btnSess = $("btn-session-refresh");
    if (btnHome) btnHome.classList.add("spinning");
    if (btnSess) btnSess.textContent = "…";
    try {
      if ("serviceWorker" in navigator) {
        const reg = await navigator.serviceWorker.getRegistration();
        if (reg) reg.update().catch(() => {});
      }
      const resp = await api("/api/state");
      if (resp.ok) {
        state.data = await resp.json();
        renderHome();
      }
      if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
        connectWs();
      } else if (state.activeTabId) {
        state.ws.send(JSON.stringify({ type: "subscribe_tab", tab_id: state.activeTabId }));
      }
      if (state.activeTabId) {
        await loadScreenFallback(state.activeTabId);
      }
      toast("Atualizado");
    } catch {
      toast("Sem conexão com o desktop");
    } finally {
      if (btnHome) btnHome.classList.remove("spinning");
      if (btnSess) btnSess.textContent = "↻";
    }
  }

  function bindEvents() {
    $("auth-form").addEventListener("submit", async (e) => {
      e.preventDefault();
      const tok = $("auth-token-input").value.trim();
      if (!tok) return;
      state.token = tok;
      try {
        const resp = await api("/api/state");
        if (!resp.ok) throw new Error("invalid");
        localStorage.setItem(TOKEN_KEY, tok);
        state.data = await resp.json();
        showView("home");
        renderHome();
        connectWs();
        initPushUi();
      } catch {
        $("auth-error").textContent = "Token inválido.";
        $("auth-error").classList.remove("hidden");
      }
    });

    $("btn-refresh").addEventListener("click", refreshAll);
    $("btn-session-refresh").addEventListener("click", refreshAll);
    $("btn-install").addEventListener("click", onInstallClick);
    $("btn-install-close").addEventListener("click", () => {
      $("install-sheet").classList.add("hidden");
    });
    $("install-sheet").addEventListener("click", (e) => {
      if (e.target === $("install-sheet")) $("install-sheet").classList.add("hidden");
    });
    $("btn-push").addEventListener("click", togglePush);
    $("btn-back").addEventListener("click", closeSession);

    $("btn-new-tab").addEventListener("click", () => {
      $("new-tab-sheet").classList.remove("hidden");
    });
    $("btn-sheet-close").addEventListener("click", () => {
      $("new-tab-sheet").classList.add("hidden");
    });
    $("new-tab-sheet").addEventListener("click", (e) => {
      if (e.target === $("new-tab-sheet")) $("new-tab-sheet").classList.add("hidden");
    });
    $("agent-grid").addEventListener("click", async (e) => {
      const btn = e.target.closest(".agent-choice");
      if (!btn) return;
      const agent = btn.dataset.agent || null;
      const cwd = $("new-tab-cwd").value.trim() || null;
      state.pendingNewTabPrevIds = new Set((state.data.tabs || []).map((t) => t.id));
      $("new-tab-sheet").classList.add("hidden");
      try {
        await api("/api/tabs", { method: "POST", body: { agent, cwd } });
        toast(agent ? `Abrindo ${agent}…` : "Abrindo shell…");
      } catch {
        state.pendingNewTabPrevIds = null;
        toast("Não foi possível abrir aba");
      }
    });

    $("btn-mode").addEventListener("click", () => {
      state.mode = state.mode === "term" ? "read" : "term";
      localStorage.setItem(MODE_KEY, state.mode);
      applySessionMode();
    });
    $("btn-font-dec").addEventListener("click", () => {
      state.fontSize = clamp(state.fontSize - 1, 8, 18);
      localStorage.setItem(FONT_KEY, String(state.fontSize));
      document.documentElement.style.setProperty("--term-size", `${state.fontSize}px`);
    });
    $("btn-font-inc").addEventListener("click", () => {
      state.fontSize = clamp(state.fontSize + 1, 8, 18);
      localStorage.setItem(FONT_KEY, String(state.fontSize));
      document.documentElement.style.setProperty("--term-size", `${state.fontSize}px`);
    });
    $("btn-focus-desk").addEventListener("click", async () => {
      if (!state.activeTabId) return;
      await api(`/api/tabs/${state.activeTabId}/focus`, { method: "POST" }).catch(() => {});
      toast("Aba focada no desktop");
    });

    document.querySelectorAll(".qkey").forEach((btn) => {
      btn.addEventListener("click", () => sendToActive(btn.dataset.send));
    });

    const input = $("composer-input");
    input.addEventListener("input", () => {
      input.style.height = "auto";
      input.style.height = `${Math.min(input.scrollHeight, 120)}px`;
    });
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey) {
        e.preventDefault();
        $("composer-form").requestSubmit();
      }
    });
    $("composer-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const text = input.value;
      if (!text) {
        sendToActive("\r");
        return;
      }
      sendToActive(text + "\r");
      input.value = "";
      input.style.height = "auto";
    });

    if (window.visualViewport) {
      const syncViewport = () => {
        const vv = window.visualViewport;
        const view = $("view-session");
        view.style.height = `${vv.height}px`;
        view.style.top = `${vv.offsetTop}px`;
      };
      window.visualViewport.addEventListener("resize", syncViewport);
      window.visualViewport.addEventListener("scroll", syncViewport);
    }

    if ("serviceWorker" in navigator) {
      let reloadingForSw = false;
      navigator.serviceWorker.addEventListener("controllerchange", () => {
        if (!reloadingForSw) {
          reloadingForSw = true;
          window.location.reload();
        }
      });
      navigator.serviceWorker.register("/sw.js").catch(() => {});
      navigator.serviceWorker.addEventListener("message", (ev) => {
        if (ev.data && ev.data.type === "open_tab" && ev.data.tab_id > 0) {
          openSession(Number(ev.data.tab_id));
        }
      });
    }
  }

  async function start() {
    bindEvents();
    initInstallUi();
    state.token = bootstrapToken();
    if (!state.token) {
      showView("auth");
      return;
    }
    try {
      const resp = await api("/api/state");
      if (!resp.ok) throw new Error("auth");
      state.data = await resp.json();
      showView("home");
      renderHome();
      connectWs();
      initPushUi();
      const tabFromUrl = initialTabFromQuery();
      if (tabFromUrl && state.data.tabs.some((t) => t.id === tabFromUrl)) {
        openSession(tabFromUrl);
      }
    } catch {
      showView("auth");
    }
  }

  start();
})();
