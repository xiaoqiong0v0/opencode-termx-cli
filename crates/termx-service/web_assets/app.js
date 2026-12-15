/* termx 本机 Web 全屏终端：xterm.js + HTTP 轮询，无 WebSocket/SSE。 */
(() => {
  "use strict";

  const READ_INTERVAL_MS = 150;
  const TREE_INTERVAL_MS = 2000;
  const INFO_INTERVAL_MS = 2000;
  const FONT_SIZE = 13;
  const FONT_MIN = 10;
  const FONT_MAX = 20;
  const MESSAGE_DEDUPE_MS = 3000;
  const FONT_FAMILY =
    '"Cascadia Mono", Consolas, "Courier New", monospace';
  const MIN_COLS = 2;
  const MAX_COLS = 500;
  const MIN_ROWS = 2;
  const MAX_ROWS = 500;
  const TERMINATE_LABEL = "终止 / Terminate";
  const TERMINATE_ARMED_LABEL = "再次点击终止 / Click again";
  const DEFAULT_SSH_PORT = 22;
  const DEFAULT_SSH_HELPER = "/usr/local/bin/termx-helper";
  const DEFAULT_SSH_CMD = "/usr/local/bin/termx-pwsh";

  const els = {
    layout: document.querySelector(".layout"),
    list: document.getElementById("session-list"),
    treeEmpty: document.getElementById("tree-empty"),
    terminal: document.getElementById("terminal"),
    statusBar: document.getElementById("status-bar"),
    hint: document.getElementById("hint"),
    message: document.getElementById("message"),
    messageText: document.getElementById("message-text"),
    messageClose: document.getElementById("message-close"),
    sidebarToggle: document.getElementById("sidebar-toggle"),
    fontDec: document.getElementById("font-dec"),
    fontInc: document.getElementById("font-inc"),
    fit: document.getElementById("fit"),
    clear: document.getElementById("clear"),
    refresh: document.getElementById("refresh"),
    logout: document.getElementById("logout"),
    terminate: document.getElementById("terminate"),
    tabTerminal: document.getElementById("tab-terminal"),
    tabInfo: document.getElementById("tab-info"),
    terminalView: document.getElementById("terminal-view"),
    infoView: document.getElementById("info-view"),
    infoStatus: document.getElementById("info-status"),
    infoResources: document.getElementById("info-resources"),
    infoTranscript: document.getElementById("info-transcript"),
    infoTranscriptHint: document.getElementById("info-transcript-hint"),
    createOpen: document.getElementById("create-open"),
    createModal: document.getElementById("create-modal"),
    createForm: document.getElementById("create-form"),
    createMode: document.getElementById("create-mode"),
    createName: document.getElementById("create-name"),
    createTty: document.getElementById("create-tty"),
    createCmd: document.getElementById("create-cmd"),
    createArgs: document.getElementById("create-args"),
    createCwd: document.getElementById("create-cwd"),
    createCols: document.getElementById("create-cols"),
    createRows: document.getElementById("create-rows"),
    createRuntimeFields: document.getElementById("create-runtime-fields"),
    createRuntimeId: document.getElementById("create-runtime-id"),
    createRuntimeInjection: document.getElementById("create-runtime-injection"),
    createSshFields: document.getElementById("create-ssh-fields"),
    createSshUser: document.getElementById("create-ssh-user"),
    createSshHost: document.getElementById("create-ssh-host"),
    createSshPort: document.getElementById("create-ssh-port"),
    createSshAuth: document.getElementById("create-ssh-auth"),
    createSshPasswordRow: document.getElementById("create-ssh-password-row"),
    createSshKeyRow: document.getElementById("create-ssh-key-row"),
    createSshPassword: document.getElementById("create-ssh-password"),
    createSshKey: document.getElementById("create-ssh-key"),
    createSshHelper: document.getElementById("create-ssh-helper"),
    createSshCmd: document.getElementById("create-ssh-cmd"),
    createSshAnyHostKey: document.getElementById("create-ssh-any-host-key"),
    createSshInjection: document.getElementById("create-ssh-injection"),
    createError: document.getElementById("create-error"),
    createSubmit: document.getElementById("create-submit"),
    createCancel: document.getElementById("create-cancel"),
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

  let fontSize = FONT_SIZE;
  let cell = measureCell();
  let sidebarVisible = true;
  let sessions = [];
  const collapsedSessions = new Set();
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
  let messageDedupe = null;

  /** 用 canvas 量一个等宽字符，供无 fit addon 时估算行列。 */
  function measureCell() {
    const context = document.createElement("canvas").getContext("2d");
    if (!context) {
      return { width: fontSize * 0.6, height: Math.ceil(fontSize * 1.3) };
    }
    context.font = `${fontSize}px ${FONT_FAMILY}`;
    const width = context.measureText("W").width;
    return {
      width: width > 0 ? width : fontSize * 0.6,
      height: Math.ceil(fontSize * 1.3),
    };
  }

  /** 会话生命周期状态集合；未知值回退到 `unknown`。 */
  const SESSION_STATES = new Set([
    "created",
    "running",
    "waiting_input",
    "exited",
    "interrupted",
    "error",
  ]);

  function stateKey(state) {
    const key = String(state || "");
    return SESSION_STATES.has(key) ? key : "unknown";
  }

  function clamp(value, min, max) {
    return Math.min(max, Math.max(min, value));
  }

  function delay(ms) {
    return new Promise((resolve) => window.setTimeout(resolve, ms));
  }

  function clearMessage() {
    els.messageText.textContent = "";
    els.message.classList.remove("notice", "error");
    els.message.classList.add("hidden");
  }

  /** 统一渲染提示条；`dedupeMs > 0` 时同文本在窗口内只显示一次。 */
  function presentMessage(text, kind, dedupeMs) {
    const now = Date.now();
    if (
      dedupeMs > 0 &&
      messageDedupe &&
      messageDedupe.text === text &&
      now - messageDedupe.at < dedupeMs
    ) {
      return;
    }
    messageDedupe = { text, at: now };
    els.messageText.textContent = text;
    els.message.classList.toggle("notice", kind === "notice");
    els.message.classList.toggle("error", kind === "error");
    els.message.classList.remove("hidden");
  }

  function showError(error) {
    presentMessage(
      String((error && error.message) || error),
      "error",
      MESSAGE_DEDUPE_MS,
    );
  }

  function showNotice(text) {
    presentMessage(String(text), "notice", 0);
  }

  async function request(path, init) {
    const response = await fetch(path, init);
    const body = await response.json().catch(() => ({}));
    if (response.status === 401) {
      window.location.href = "/login";
      throw new Error("auth_failed: 请先登录 / login required");
    }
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
      delete els.statusBar.dataset.state;
      return;
    }
    const runtime = (entry.runtime && entry.runtime.id) || "native";
    els.statusBar.textContent =
      `${entry.path} · state=${entry.state} · tty=${entry.tty} · ` +
      `runtime=${runtime} · depth=${entry.depth} · cursor=${cursor}`;
    els.statusBar.dataset.state = stateKey(entry.state);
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
      const incomplete = command.incomplete ? " · incomplete" : "";
      meta.textContent =
        `${command.status}${exit}${incomplete} · ${command.started_at || ""}`;
      item.append(name, meta);
      if (command.output) {
        const output = document.createElement("pre");
        output.className = "transcript-output";
        output.textContent = command.output;
        item.append(output);
      }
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

  /** 按 parent 把扁平列表组装成树；父不在列表或成环的条目当根，同级按 path 排序。 */
  function buildSessionTree(entries) {
    const byId = new Map();
    for (const entry of entries) {
      if (entry && entry.session_id) {
        byId.set(entry.session_id, entry);
      }
    }
    const childrenOf = new Map();
    for (const entry of entries) {
      if (!entry || !entry.session_id) {
        continue;
      }
      const parentId = entry.parent;
      if (parentId && parentId !== entry.session_id && byId.has(parentId)) {
        const siblings = childrenOf.get(parentId) || [];
        siblings.push(entry);
        childrenOf.set(parentId, siblings);
      }
    }
    const comparePath = (a, b) =>
      String(a.path || "").localeCompare(String(b.path || ""));
    const visited = new Set();
    const buildNode = (entry, depth) => {
      visited.add(entry.session_id);
      const childEntries = (childrenOf.get(entry.session_id) || [])
        .filter((child) => !visited.has(child.session_id))
        .sort(comparePath);
      return {
        entry,
        depth,
        children: childEntries.map((child) => buildNode(child, depth + 1)),
      };
    };
    const isRootEntry = (entry) => {
      if (!entry || !entry.session_id) {
        return false;
      }
      const parentId = entry.parent;
      return !(parentId && parentId !== entry.session_id && byId.has(parentId));
    };
    const roots = entries
      .filter(isRootEntry)
      .sort(comparePath)
      .map((entry) => buildNode(entry, 0));
    // 环上的条目无法从根到达，降级为根避免丢失 / cycle fallback.
    for (const entry of entries) {
      if (entry && entry.session_id && !visited.has(entry.session_id)) {
        roots.push(buildNode(entry, 0));
      }
    }
    roots.sort((a, b) => comparePath(a.entry, b.entry));
    return roots;
  }

  /** 更新折叠按钮的展开态、图标与中英双语 aria-label。 */
  function updateSessionToggle(toggle, entry, collapsed) {
    const glyph = toggle.querySelector(".session-toggle-glyph");
    if (glyph) {
      glyph.textContent = collapsed ? "▸" : "▾";
    }
    const label = collapsed
      ? `展开子会话 / Expand children: ${entry.path}`
      : `折叠子会话 / Collapse children: ${entry.path}`;
    toggle.setAttribute("aria-expanded", String(!collapsed));
    toggle.setAttribute("aria-label", label);
    toggle.title = label;
  }

  /** 创建折叠/展开按钮；点击只切换折叠，不触发选中。 */
  function createSessionToggle(entry, childrenList, collapsed) {
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "session-toggle";
    toggle.setAttribute("aria-controls", childrenList.id);
    const glyph = document.createElement("span");
    glyph.className = "session-toggle-glyph";
    glyph.setAttribute("aria-hidden", "true");
    toggle.append(glyph);
    updateSessionToggle(toggle, entry, collapsed);
    toggle.addEventListener("click", (event) => {
      event.stopPropagation();
      const nowCollapsed = !collapsedSessions.has(entry.session_id);
      if (nowCollapsed) {
        collapsedSessions.add(entry.session_id);
      } else {
        collapsedSessions.delete(entry.session_id);
      }
      childrenList.hidden = nowCollapsed;
      updateSessionToggle(toggle, entry, nowCollapsed);
    });
    return toggle;
  }

  /** 构建会话选择按钮（保留状态徽标、路径段、meta 与选中态）。 */
  function createSessionSelect(entry, depth) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "session-select";
    const isSelected = entry.session_id === selected;
    if (isSelected) {
      button.classList.add("selected");
      button.setAttribute("aria-current", "true");
    }
    const state = stateKey(entry.state);
    button.dataset.state = state;
    button.dataset.depth = String(depth);
    button.style.setProperty("--session-depth", String(depth));
    button.title = `${entry.path} · ${state}`;
    button.setAttribute("aria-level", String(depth + 1));

    // 头部：路径 + 状态徽标（带文字，不仅靠颜色区分）。
    const head = document.createElement("span");
    head.className = "session-head";
    const path = document.createElement("span");
    path.className = "session-path";
    const segment = entry.path.split("/").filter(Boolean).pop() || entry.path;
    path.textContent = depth > 0 ? `↳ ${segment}` : entry.path;
    path.title = entry.path;
    const badge = document.createElement("span");
    badge.className = "state-badge";
    badge.dataset.state = state;
    badge.textContent = state;
    head.append(path, badge);

    const meta = document.createElement("span");
    meta.className = "session-meta";
    const runtime = (entry.runtime && entry.runtime.id) || "native";
    meta.textContent = `tty=${entry.tty} · runtime=${runtime} · depth=${entry.depth}`;

    button.append(head, meta);
    button.addEventListener("click", () => selectSession(entry.session_id));
    return button;
  }

  /** 递归渲染树节点：行 = 折叠按钮/占位 + 选择按钮，子节点用嵌套 <ul>。 */
  function renderSessionNode(node, nextId) {
    const { entry, depth, children } = node;
    const item = document.createElement("li");
    item.className = "session-item";
    item.dataset.sessionId = entry.session_id;

    const row = document.createElement("div");
    row.className = "session-row";
    const hasChildren = children.length > 0;
    const collapsed = hasChildren && collapsedSessions.has(entry.session_id);
    let childrenList = null;
    if (hasChildren) {
      childrenList = document.createElement("ul");
      childrenList.className = "session-children";
      childrenList.id = `session-children-${nextId.value}`;
      nextId.value += 1;
      childrenList.hidden = collapsed;
      for (const child of children) {
        childrenList.append(renderSessionNode(child, nextId));
      }
      row.append(createSessionToggle(entry, childrenList, collapsed));
    } else {
      const placeholder = document.createElement("span");
      placeholder.className = "session-toggle-placeholder";
      placeholder.setAttribute("aria-hidden", "true");
      row.append(placeholder);
    }
    row.append(createSessionSelect(entry, depth));
    item.append(row);
    if (childrenList) {
      item.append(childrenList);
    }
    return item;
  }

  function renderSessions() {
    els.list.replaceChildren();
    els.treeEmpty.classList.toggle("hidden", sessions.length > 0);
    const roots = buildSessionTree(sessions);
    const nextId = { value: 0 };
    for (const root of roots) {
      els.list.append(renderSessionNode(root, nextId));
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

  /** 同步字号按钮的可用态。 */
  function updateFontButtons() {
    els.fontDec.disabled = fontSize <= FONT_MIN;
    els.fontInc.disabled = fontSize >= FONT_MAX;
  }

  /** 调整字号：更新 xterm 选项、重算单元格并同步后端行列。 */
  function setFontSize(next) {
    const size = clamp(next, FONT_MIN, FONT_MAX);
    if (size === fontSize) {
      return;
    }
    fontSize = size;
    term.options.fontSize = size;
    cell = measureCell();
    const estimated = estimateSize();
    if (estimated) {
      // 行列变化时 xterm 的 onResize 会同步后端；未变化则无需 resize。
      term.resize(estimated.cols, estimated.rows);
    }
    updateFontButtons();
  }

  /** 侧栏显隐；切换后重新适配终端。 */
  function setSidebarVisible(visible) {
    sidebarVisible = visible;
    els.layout.classList.toggle("sidebar-collapsed", !visible);
    els.sidebarToggle.setAttribute("aria-expanded", String(visible));
    scheduleFit();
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
      const liveIds = new Set(
        sessions.map((entry) => entry && entry.session_id).filter(Boolean),
      );
      for (const id of collapsedSessions) {
        if (!liveIds.has(id)) {
          collapsedSessions.delete(id);
        }
      }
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

  /** 按当前模式显示/隐藏 runtime 与 SSH 字段。 */
  function updateCreateMode() {
    const mode = els.createMode.value;
    els.createRuntimeFields.classList.toggle("hidden", mode !== "runtime");
    els.createSshFields.classList.toggle("hidden", mode !== "ssh");
    updateSshAuthRows();
  }

  /** SSH 认证方式切换：密码与私钥路径互斥。 */
  function updateSshAuthRows() {
    const useKey = els.createSshAuth.value === "key";
    els.createSshPasswordRow.classList.toggle("hidden", useKey);
    els.createSshKeyRow.classList.toggle("hidden", !useKey);
  }

  /** 打开新建面板；默认值只在字段为空时补齐。 */
  function openCreate() {
    els.createError.textContent = "";
    if (!els.createSshPort.value) {
      els.createSshPort.value = String(DEFAULT_SSH_PORT);
    }
    if (!els.createSshHelper.value) {
      els.createSshHelper.value = DEFAULT_SSH_HELPER;
    }
    if (!els.createSshCmd.value) {
      els.createSshCmd.value = DEFAULT_SSH_CMD;
    }
    updateCreateMode();
    els.createModal.classList.remove("hidden");
    els.createName.focus();
  }

  /** 关闭之前清空密码，避免留在 DOM 里。 */
  function closeCreate() {
    els.createModal.classList.add("hidden");
    els.createSshPassword.value = "";
    els.createError.textContent = "";
  }

  /** 参数框按行拆分，忽略空行。 */
  function parseArgs(raw) {
    return raw
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line.length > 0);
  }

  /** 读取可选数值字段；空或非法时不传。 */
  function optionalU16(input) {
    const value = Number.parseInt(input.value, 10);
    return Number.isFinite(value) && value > 0 ? value : undefined;
  }

  /** 把表单转换成 `CreateParams`；缺省字段不写进 JSON。 */
  function buildCreateParams() {
    const mode = els.createMode.value;
    const params = { tty: els.createTty.checked };
    const name = els.createName.value.trim();
    if (name) {
      params.name = name;
    }
    const cmd = (mode === "ssh" ? els.createSshCmd.value : els.createCmd.value).trim();
    if (cmd) {
      params.cmd = cmd;
    }
    const args = parseArgs(els.createArgs.value);
    if (args.length) {
      params.args = args;
    }
    const cwd = els.createCwd.value.trim();
    if (cwd) {
      params.cwd = cwd;
    }
    const cols = optionalU16(els.createCols);
    if (cols !== undefined) {
      params.cols = cols;
    }
    const rows = optionalU16(els.createRows);
    if (rows !== undefined) {
      params.rows = rows;
    }
    if (mode === "runtime") {
      const runtimeId = els.createRuntimeId.value.trim();
      if (!runtimeId) {
        throw new Error("runtime 模式需要 runtime_id / runtime_id is required");
      }
      params.runtime_id = runtimeId;
      params.allow_injection = els.createRuntimeInjection.checked;
    } else if (mode === "ssh") {
      const user = els.createSshUser.value.trim();
      const host = els.createSshHost.value.trim();
      if (!user || !host) {
        throw new Error("SSH 需要 user 和 host / SSH requires user and host");
      }
      let auth;
      if (els.createSshAuth.value === "key") {
        const path = els.createSshKey.value.trim();
        if (!path) {
          throw new Error("key 认证需要私钥路径 / key auth requires a key path");
        }
        auth = { type: "key", path };
      } else {
        const password = els.createSshPassword.value;
        if (!password) {
          throw new Error("password 认证需要密码 / password auth requires a password");
        }
        auth = { type: "password", password };
      }
      const ssh = { host, user, port: optionalU16(els.createSshPort) || DEFAULT_SSH_PORT, auth };
      const helper = els.createSshHelper.value.trim();
      if (helper) {
        ssh.helper_path = helper;
      }
      ssh.accept_any_host_key = els.createSshAnyHostKey.checked;
      params.ssh = ssh;
      params.allow_injection = els.createSshInjection.checked;
    }
    return params;
  }

  /** 提交创建请求；成功后刷新树并选中新会话。 */
  async function submitCreate(event) {
    event.preventDefault();
    els.createError.textContent = "";
    let params;
    try {
      params = buildCreateParams();
    } catch (error) {
      const text = String((error && error.message) || error);
      els.createError.textContent = text;
      showError(text);
      return;
    }
    els.createSubmit.disabled = true;
    try {
      const result = await postJson("/api/create", params);
      closeCreate();
      await loadTree();
      const created = result && result.session && result.session.session_id;
      if (created) {
        selectSession(created);
      }
      showNotice("已创建 / Created");
    } catch (error) {
      const text = String((error && error.message) || error);
      els.createError.textContent = text;
      showError(text);
    } finally {
      els.createSubmit.disabled = false;
    }
  }

  els.terminate.addEventListener("click", terminateSelected);
  els.messageClose.addEventListener("click", clearMessage);
  els.sidebarToggle.addEventListener("click", () => {
    setSidebarVisible(!sidebarVisible);
  });
  els.fontDec.addEventListener("click", () => setFontSize(fontSize - 1));
  els.fontInc.addEventListener("click", () => setFontSize(fontSize + 1));
  els.fit.addEventListener("click", () => {
    fitTerminal();
    if (activeTab === "terminal") {
      term.focus();
    }
  });
  els.clear.addEventListener("click", () => {
    term.clear();
    if (activeTab === "terminal") {
      term.focus();
    }
  });
  els.tabTerminal.addEventListener("click", () => setActiveTab("terminal"));
  els.tabInfo.addEventListener("click", () => setActiveTab("info"));
  els.refresh.addEventListener("click", () => {
    clearMessage();
    loadTree();
  });
  els.logout.addEventListener("click", async () => {
    try {
      await fetch("/logout", { method: "POST", credentials: "same-origin" });
    } catch (_) {
      // 网络失败也回到登录页，避免停留在无 cookie 的界面。
    }
    window.location.href = "/login";
  });
  els.terminal.addEventListener("click", () => term.focus());
  els.createOpen.addEventListener("click", openCreate);
  els.createCancel.addEventListener("click", closeCreate);
  els.createMode.addEventListener("change", updateCreateMode);
  els.createSshAuth.addEventListener("change", updateSshAuthRows);
  els.createForm.addEventListener("submit", submitCreate);
  els.createModal.addEventListener("click", (event) => {
    if (event.target === els.createModal) {
      closeCreate();
    }
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !els.createModal.classList.contains("hidden")) {
      closeCreate();
    }
  });

  const observer = new ResizeObserver(scheduleFit);
  observer.observe(els.terminal);

  updateFontButtons();
  // 窄屏默认收起侧栏，避免挤占终端；宽屏保持展开。
  setSidebarVisible(!window.matchMedia("(max-width: 720px)").matches);

  loadTree();
  window.setInterval(loadTree, TREE_INTERVAL_MS);
  window.setInterval(() => {
    if (activeTab === "info" && selected) {
      loadInfo();
    }
  }, INFO_INTERVAL_MS);
})();
