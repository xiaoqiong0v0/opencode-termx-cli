/* termx 本机 Web 全屏终端：xterm.js + HTTP 轮询，无 WebSocket/SSE。 */
(() => {
  "use strict";

  const READ_INTERVAL_MS = 150;
  const TREE_INTERVAL_MS = 2000;
  const INFO_INTERVAL_MS = 2000;
  const FONT_SIZE = 13;
  const FONT_FAMILY =
    '"Cascadia Mono", Consolas, "Courier New", monospace';
  const MIN_COLS = 2;
  const MAX_COLS = 500;
  const MIN_ROWS = 2;
  const MAX_ROWS = 500;
  const TERMINATE_LABEL = "终止 / Terminate";
  const TERMINATE_ARMED_LABEL = "再次点击终止 / Click again";

  const els = {
    list: document.getElementById("session-list"),
    treeEmpty: document.getElementById("tree-empty"),
    terminal: document.getElementById("terminal"),
    statusBar: document.getElementById("status-bar"),
    hint: document.getElementById("hint"),
    message: document.getElementById("message"),
    refresh: document.getElementById("refresh"),
    terminate: document.getElementById("terminate"),
    tabTerminal: document.getElementById("tab-terminal"),
    tabInfo: document.getElementById("tab-info"),
    terminalView: document.getElementById("terminal-view"),
    infoView: document.getElementById("info-view"),
    infoStatus: document.getElementById("info-status"),
    infoResources: document.getElementById("info-resources"),
    infoTranscript: document.getElementById("info-transcript"),
    infoTranscriptHint: document.getElementById("info-transcript-hint"),
  };

  const term = new Terminal({
    cursorBlink: true,
    convertEol: false,
    fontSize: FONT_SIZE,
    fontFamily: FONT_FAMILY,
    scrollback: 5000,
    theme: { background: "#0a0c10", foreground: "#e6e6e6" },
  });
  term.open(els.terminal);

  const cell = measureCell();
  let sessions = [];
  let selected = null;
  let cursor = 0;
  let generation = 0;
  let terminateArmedFor = null;
  let terminateTimer = null;
  let lastResizeKey = "";
  let sendQueue = Promise.resolve();
  let treeBusy = false;
  let fitScheduled = false;
  let activeTab = "terminal";
  let infoBusy = false;

  /** 用 canvas 量一个等宽字符，供无 fit addon 时估算行列。 */
  function measureCell() {
    const context = document.createElement("canvas").getContext("2d");
    if (!context) {
      return { width: FONT_SIZE * 0.6, height: Math.ceil(FONT_SIZE * 1.3) };
    }
    context.font = `${FONT_SIZE}px ${FONT_FAMILY}`;
    const width = context.measureText("W").width;
    return {
      width: width > 0 ? width : FONT_SIZE * 0.6,
      height: Math.ceil(FONT_SIZE * 1.3),
    };
  }

  function clamp(value, min, max) {
    return Math.min(max, Math.max(min, value));
  }

  function delay(ms) {
    return new Promise((resolve) => window.setTimeout(resolve, ms));
  }

  function clearMessage() {
    els.message.textContent = "";
    els.message.classList.remove("notice");
  }

  function showError(error) {
    els.message.classList.remove("notice");
    els.message.textContent = String((error && error.message) || error);
  }

  function showNotice(text) {
    els.message.classList.add("notice");
    els.message.textContent = text;
  }

  async function request(path, init) {
    const response = await fetch(path, init);
    const body = await response.json().catch(() => ({}));
    if (!response.ok) {
      const detail = (body && body.error) || {};
      const code = detail.code ? `${detail.code}: ` : "";
      throw new Error(`${code}${detail.message || response.statusText}`);
    }
    return body;
  }

  function postJson(path, payload) {
    return request(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
  }

  function decodeBase64(text) {
    const binary = window.atob(text);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index += 1) {
      bytes[index] = binary.charCodeAt(index);
    }
    return bytes;
  }

  function selectedEntry() {
    return sessions.find((entry) => entry.session_id === selected) || null;
  }

  function renderStatus() {
    const entry = selectedEntry();
    if (!entry) {
      els.statusBar.textContent = "未选择会话 / No session selected";
      return;
    }
    const runtime = (entry.runtime && entry.runtime.id) || "native";
    els.statusBar.textContent =
      `${entry.path} · state=${entry.state} · tty=${entry.tty} · ` +
      `runtime=${runtime} · depth=${entry.depth} · cursor=${cursor}`;
  }

  /** 字节数同时给出原始值与 MiB，避免大数字难读。 */
  function formatBytes(bytes) {
    const value = Number(bytes) || 0;
    return `${value} (${(value / (1024 * 1024)).toFixed(1)} MiB)`;
  }

  /** 生成一对 `<dt>/<dd>` 节点。 */
  function infoRow(term, value) {
    const dt = document.createElement("dt");
    dt.textContent = term;
    const dd = document.createElement("dd");
    dd.textContent = value === undefined || value === null || value === "" ? "-" : String(value);
    return [dt, dd];
  }

  /** 渲染 Info 区的 status 字段（取自最新 tree 条目）。 */
  function renderInfoStatus() {
    const entry = selectedEntry();
    els.infoStatus.replaceChildren();
    if (!entry) {
      els.infoStatus.append(...infoRow("会话 / Session", "未选择 / No session"));
      return;
    }
    const runtime = (entry.runtime && entry.runtime.id) || "native";
    const rows = [
      ["路径 / Path", entry.path],
      ["ID", entry.session_id],
      ["状态 / State", entry.state],
      ["阶段 / Phase", entry.phase || "-"],
      ["TTY", entry.tty],
      ["运行时 / Runtime", runtime],
      ["深度 / Depth", entry.depth],
      ["父级 / Parent", entry.parent || "-"],
    ];
    els.infoStatus.append(...rows.flatMap(([label, value]) => infoRow(label, value)));
  }

  /** 渲染 `/api/resources` 返回的资源计数。 */
  function renderInfoResources(result) {
    const resources = (result && result.resources) || {};
    const rows = [
      ["进程 / Processes", resources.processes],
      ["内存 / RSS", formatBytes(resources.rss_bytes)],
      ["文件描述符 / FDs", resources.fds],
      ["子会话 / Children", resources.children],
      ["PTY", resources.pty ? "true" : "false"],
    ];
    els.infoResources.replaceChildren(...rows.flatMap(([label, value]) => infoRow(label, value)));
  }

  /** 渲染 transcript 命令列表；空列表显示提示。 */
  function renderTranscript(commands) {
    els.infoTranscript.replaceChildren();
    if (!commands.length) {
      els.infoTranscriptHint.textContent = "暂无命令记录 / No command records";
      els.infoTranscriptHint.classList.remove("hidden");
      return;
    }
    els.infoTranscriptHint.textContent = "";
    els.infoTranscriptHint.classList.add("hidden");
    for (const command of commands) {
      const item = document.createElement("li");
      const name = document.createElement("div");
      name.className = "transcript-command";
      name.textContent = command.command || command.command_id;
      const meta = document.createElement("div");
      meta.className = "transcript-meta";
      const exit = command.exit_code === null || command.exit_code === undefined
        ? ""
        : ` · exit=${command.exit_code}`;
      meta.textContent = `${command.status}${exit} · ${command.started_at || ""}`;
      item.append(name, meta);
      els.infoTranscript.append(item);
    }
  }

  /** Info 区清空（无选中会话时）。 */
  function clearInfo() {
    renderInfoStatus();
    els.infoResources.replaceChildren();
    els.infoTranscript.replaceChildren();
    els.infoTranscriptHint.textContent = "";
    els.infoTranscriptHint.classList.add("hidden");
  }

  /** 拉取 resources 与 transcript；错误只显示在 Info 区，不影响终端。 */
  async function loadInfo() {
    if (infoBusy || activeTab !== "info" || !selected) {
      return;
    }
    infoBusy = true;
    const session = selected;
    const gen = generation;
    renderInfoStatus();
    const query = encodeURIComponent(session);
    try {
      const [resources, transcript] = await Promise.allSettled([
        request(`/api/resources?session=${query}&subtree=1`),
        request(`/api/transcript?session=${query}&limit=50`),
      ]);
      if (gen !== generation || session !== selected || activeTab !== "info") {
        return;
      }
      if (resources.status === "fulfilled") {
        renderInfoResources(resources.value);
      } else {
        els.infoResources.replaceChildren(
          ...infoRow("资源 / Resources", "不可用 / Unavailable"),
        );
      }
      if (transcript.status === "fulfilled") {
        const commands = Array.isArray(transcript.value.commands)
          ? transcript.value.commands
          : [];
        renderTranscript(commands);
      } else {
        const reason = transcript.reason;
        const message = String((reason && reason.message) || reason);
        els.infoTranscript.replaceChildren();
        els.infoTranscriptHint.textContent = message.includes("unsupported_in_native")
          ? "native 会话无命令记录 / Native session has no transcript"
          : `命令记录不可用 / Transcript unavailable: ${message}`;
        els.infoTranscriptHint.classList.remove("hidden");
      }
    } finally {
      infoBusy = false;
    }
  }

  /** 切换 Tab；不重置 xterm/cursor。 */
  function setActiveTab(tab) {
    if (tab !== "terminal" && tab !== "info") {
      return;
    }
    activeTab = tab;
    const info = tab === "info";
    els.tabTerminal.classList.toggle("active", !info);
    els.tabInfo.classList.toggle("active", info);
    els.tabTerminal.setAttribute("aria-selected", String(!info));
    els.tabInfo.setAttribute("aria-selected", String(info));
    els.terminalView.classList.toggle("hidden", info);
    els.infoView.classList.toggle("hidden", !info);
    if (info) {
      loadInfo();
    } else {
      scheduleFit();
      term.focus();
    }
  }

  function updateControls() {
    els.terminate.disabled = !selected;
    if (!selected) {
      els.terminate.textContent = TERMINATE_LABEL;
      terminateArmedFor = null;
    }
  }

  function renderSessions() {
    els.list.replaceChildren();
    els.treeEmpty.classList.toggle("hidden", sessions.length > 0);
    for (const entry of sessions) {
      const item = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.className = entry.session_id === selected ? "selected" : "";

      const path = document.createElement("span");
      path.textContent = entry.path;

      const meta = document.createElement("span");
      meta.className = "session-meta";
      const runtime = (entry.runtime && entry.runtime.id) || "native";
      meta.textContent =
        `state=${entry.state} · tty=${entry.tty} · ` +
        `runtime=${runtime} · depth=${entry.depth}`;

      button.append(path, meta);
      button.addEventListener("click", () => selectSession(entry.session_id));
      item.append(button);
      els.list.append(item);
    }
    updateControls();
  }

  function estimateSize() {
    const width = els.terminal.clientWidth;
    const height = els.terminal.clientHeight;
    if (width < 20 || height < 20) {
      return null;
    }
    return {
      cols: clamp(Math.floor(width / cell.width), MIN_COLS, MAX_COLS),
      rows: clamp(Math.floor(height / cell.height), MIN_ROWS, MAX_ROWS),
    };
  }

  /** 容器尺寸变化时只调整本地 xterm，后端同步由 `onResize` 负责。 */
  function fitTerminal() {
    if (!selected) {
      return;
    }
    const size = estimateSize();
    if (!size || (size.cols === term.cols && size.rows === term.rows)) {
      return;
    }
    term.resize(size.cols, size.rows);
  }

  function scheduleFit() {
    if (fitScheduled) {
      return;
    }
    fitScheduled = true;
    window.requestAnimationFrame(() => {
      fitScheduled = false;
      fitTerminal();
    });
  }

  function applyResize(session, cols, rows) {
    const key = `${session}:${cols}x${rows}`;
    if (key === lastResizeKey) {
      return;
    }
    lastResizeKey = key;
    postJson("/api/resize", { session, cols, rows }).catch((error) => {
      if (lastResizeKey === key) {
        lastResizeKey = "";
      }
      showError(error);
    });
  }

  term.onResize(({ cols, rows }) => {
    if (selected) {
      applyResize(selected, cols, rows);
    }
  });

  term.onData((data) => {
    if (!selected || !data) {
      return;
    }
    const session = selected;
    sendQueue = sendQueue
      .then(() =>
        postJson("/api/send", { session, text: data, enter: false }),
      )
      .catch((error) => {
        showError(error);
      });
  });

  async function loadTree() {
    if (treeBusy) {
      return;
    }
    treeBusy = true;
    try {
      const tree = await request("/api/tree");
      sessions = Array.isArray(tree.sessions) ? tree.sessions : [];
      const stillExists =
        selected && sessions.some((entry) => entry.session_id === selected);
      if (selected && !stillExists) {
        selected = null;
        cursor = 0;
        generation += 1;
        term.reset();
      }
      renderSessions();
      renderStatus();
      if (!selected) {
        clearInfo();
      } else if (activeTab === "info") {
        renderInfoStatus();
      }
      if (!selected && sessions.length > 0) {
        selectSession(sessions[0].session_id);
      }
    } catch (error) {
      showError(error);
    } finally {
      treeBusy = false;
    }
  }

  async function claimSession(session) {
    try {
      await postJson("/api/claim", { session });
    } catch (error) {
      // claim 失败只提示，不阻断只读轮询 / claim failure is non-blocking.
      showError(error);
    }
  }

  async function readOnce(gen) {
    const session = selected;
    if (!session) {
      return;
    }
    let result;
    try {
      const query = encodeURIComponent(session);
      result = await request(
        `/api/read?session=${query}&diff=1&cursor=${cursor}`,
      );
    } catch (error) {
      if (gen === generation) {
        showError(error);
      }
      return;
    }
    if (gen !== generation || session !== selected) {
      return;
    }
    if (result.dropped) {
      term.reset();
      showNotice("输出已覆盖，已重置 / Output dropped; terminal reset");
    }
    if (result.data) {
      try {
        term.write(decodeBase64(result.data));
      } catch (error) {
        showError(error);
      }
    }
    if (typeof result.cursor === "number") {
      cursor = result.cursor;
    }
    renderStatus();
  }

  async function pollLoop(gen) {
    while (gen === generation && selected) {
      await readOnce(gen);
      await delay(READ_INTERVAL_MS);
    }
  }

  function selectSession(id) {
    if (selected === id) {
      clearMessage();
      term.focus();
      return;
    }
    selected = id;
    cursor = 0;
    generation += 1;
    lastResizeKey = "";
    terminateArmedFor = null;
    if (terminateTimer) {
      window.clearTimeout(terminateTimer);
      terminateTimer = null;
    }
    els.terminate.textContent = TERMINATE_LABEL;
    clearMessage();
    term.reset();
    renderSessions();
    renderStatus();
    if (activeTab === "info") {
      loadInfo();
    }
    fitTerminal();
    applyResize(id, term.cols, term.rows);
    claimSession(id);
    term.focus();
    pollLoop(generation);
  }

  async function terminateSelected() {
    if (!selected) {
      return;
    }
    if (terminateArmedFor !== selected) {
      terminateArmedFor = selected;
      els.terminate.textContent = TERMINATE_ARMED_LABEL;
      showNotice("再次点击终止 / Click again to terminate");
      if (terminateTimer) {
        window.clearTimeout(terminateTimer);
      }
      terminateTimer = window.setTimeout(() => {
        terminateArmedFor = null;
        els.terminate.textContent = TERMINATE_LABEL;
        clearMessage();
      }, 3000);
      return;
    }
    terminateArmedFor = null;
    if (terminateTimer) {
      window.clearTimeout(terminateTimer);
      terminateTimer = null;
    }
    els.terminate.textContent = TERMINATE_LABEL;
    clearMessage();
    try {
      await postJson("/api/terminate", { session: selected, subtree: false });
      await loadTree();
    } catch (error) {
      showError(error);
    }
  }

  els.terminate.addEventListener("click", terminateSelected);
  els.tabTerminal.addEventListener("click", () => setActiveTab("terminal"));
  els.tabInfo.addEventListener("click", () => setActiveTab("info"));
  els.refresh.addEventListener("click", () => {
    clearMessage();
    loadTree();
  });
  els.terminal.addEventListener("click", () => term.focus());

  const observer = new ResizeObserver(scheduleFit);
  observer.observe(els.terminal);

  loadTree();
  window.setInterval(loadTree, TREE_INTERVAL_MS);
  window.setInterval(() => {
    if (activeTab === "info" && selected) {
      loadInfo();
    }
  }, INFO_INTERVAL_MS);
})();
