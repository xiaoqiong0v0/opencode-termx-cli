/* termx 本机最小面板：2s 轮询 tree/status/read，无 WebSocket。 */
(() => {
  "use strict";

  const listEl = document.getElementById("session-list");
  const treeEmpty = document.getElementById("tree-empty");
  const detailTitle = document.getElementById("detail-title");
  const statusEl = document.getElementById("status");
  const outputEl = document.getElementById("output");
  const inputEl = document.getElementById("send-input");
  const sendButton = document.getElementById("send-button");
  const terminateButton = document.getElementById("terminate");
  const messageEl = document.getElementById("message");
  const refreshButton = document.getElementById("refresh");

  let sessions = [];
  let selected = null;
  let terminateArmedFor = null;
  let busy = false;

  function clearMessage() {
    messageEl.textContent = "";
  }

  function showError(error) {
    messageEl.textContent = String((error && error.message) || error);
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

  function updateControls() {
    const enabled = Boolean(selected);
    inputEl.disabled = !enabled;
    sendButton.disabled = !enabled;
    terminateButton.disabled = !enabled;
  }

  function renderSessions() {
    listEl.replaceChildren();
    treeEmpty.classList.toggle("hidden", sessions.length > 0);
    for (const session of sessions) {
      const item = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.className = session.session_id === selected ? "selected" : "";

      const path = document.createElement("span");
      path.textContent = session.path;

      const meta = document.createElement("span");
      meta.className = "session-meta";
      const runtime = (session.runtime && session.runtime.id) || "native";
      meta.textContent =
        `state=${session.state} · tty=${session.tty} · ` +
        `runtime=${runtime} · depth=${session.depth}`;

      button.append(path, meta);
      button.addEventListener("click", () => selectSession(session.session_id));
      item.append(button);
      listEl.append(item);
    }
    updateControls();
  }

  function clearDetail() {
    detailTitle.textContent = "选择会话 / Select a session";
    statusEl.textContent = "-";
    outputEl.textContent = "";
  }

  async function loadTree() {
    const tree = await request("/api/tree");
    sessions = Array.isArray(tree.sessions) ? tree.sessions : [];
    if (selected && !sessions.some((s) => s.session_id === selected)) {
      selected = null;
    }
    if (!selected && sessions.length > 0) {
      selected = sessions[0].session_id;
    }
    renderSessions();
  }

  async function refreshDetail() {
    if (!selected) {
      clearDetail();
      return;
    }
    const query = encodeURIComponent(selected);
    const [status, read] = await Promise.all([
      request(`/api/status?session=${query}`),
      request(`/api/read?session=${query}&lines=100&text=1`),
    ]);

    detailTitle.textContent = `${status.path} · ${status.session_id}`;
    const runtime = (status.runtime && status.runtime.id) || "native";
    statusEl.textContent = [
      `state=${status.state}`,
      `path=${status.path}`,
      `tty=${status.tty}`,
      `runtime=${runtime}`,
      `depth=${status.depth}`,
      `created=${status.created_at}`,
      `last_activity=${status.last_activity_at}`,
    ].join("\n");
    outputEl.textContent = read.data || "";
    outputEl.scrollTop = outputEl.scrollHeight;
  }

  async function refresh() {
    if (busy) {
      return;
    }
    busy = true;
    try {
      await loadTree();
      await refreshDetail();
    } catch (error) {
      showError(error);
    } finally {
      busy = false;
    }
  }

  function selectSession(id) {
    selected = id;
    clearMessage();
    renderSessions();
    refreshDetail().catch(showError);
  }

  async function sendInput(event) {
    event.preventDefault();
    if (!selected || !inputEl.value) {
      return;
    }
    clearMessage();
    const payload = { session: selected, text: inputEl.value, enter: true };
    const init = {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    };
    try {
      await request("/api/claim", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ session: selected }),
      });
      await request("/api/send", init);
      inputEl.value = "";
      await refreshDetail();
    } catch (error) {
      showError(error);
    }
  }

  async function terminateSelected() {
    if (!selected) {
      return;
    }
    if (terminateArmedFor !== selected) {
      terminateArmedFor = selected;
      terminateButton.textContent = "再次点击终止 / Click again";
      messageEl.textContent = "再次点击终止 / Click again to terminate";
      setTimeout(() => {
        if (terminateArmedFor === selected) {
          terminateArmedFor = null;
          terminateButton.textContent = "终止 / Terminate";
        }
      }, 3000);
      return;
    }
    terminateArmedFor = null;
    terminateButton.textContent = "终止 / Terminate";
    clearMessage();
    try {
      await request("/api/terminate", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ session: selected, subtree: false }),
      });
      await refresh();
    } catch (error) {
      showError(error);
    }
  }

  document.getElementById("send-form").addEventListener("submit", sendInput);
  terminateButton.addEventListener("click", terminateSelected);
  refreshButton.addEventListener("click", () => {
    clearMessage();
    refresh();
  });

  refresh();
  window.setInterval(refresh, 2000);
})();
