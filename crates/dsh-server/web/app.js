/* DeepSeek Harness web client: talks to the Rust HTTP API. */
const state = {
  sessions: [],
  current: null,
  busy: false,
  pendingQuestion: null,
  pendingApproval: null,
};

const $ = (id) => document.getElementById(id);

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

function renderText(s) {
  // Minimal markdown-ish rendering with fenced code blocks.
  const text = String(s || '');
  const parts = text.split(/```/);
  let html = '';
  for (let i = 0; i < parts.length; i++) {
    if (i % 2 === 1) {
      const body = parts[i].replace(/^[a-zA-Z0-9_+-]*\n/, '');
      html += `<pre><code>${escapeHtml(body)}</code></pre>`;
    } else {
      let chunk = escapeHtml(parts[i]);
      chunk = chunk.replace(/`([^`]+)`/g, '<code>$1</code>');
      html += chunk;
    }
  }
  return html;
}

async function api(path, opts = {}) {
  const res = await fetch(path, {
    headers: { 'content-type': 'application/json', ...(opts.headers || {}) },
    ...opts,
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    throw new Error(data?.error?.message || data?.message || `HTTP ${res.status}`);
  }
  return data;
}

function setStatus(status) {
  const el = $('runtime-status');
  el.textContent = status;
  el.classList.toggle('running', status === 'running');
  $('cancel-btn').disabled = status !== 'running';
  $('send-btn').disabled = status === 'running';
}

function renderSessions() {
  const list = $('session-list');
  list.innerHTML = '';
  for (const s of state.sessions) {
    const div = document.createElement('div');
    div.className = 'session-item' + (s.id === state.current ? ' active' : '');
    div.innerHTML = `<div class="stitle">${escapeHtml(s.title || s.id)}</div>
      <div class="smeta"><span>${escapeHtml((s.cwd || '').split('/').pop() || 'workspace')}</span><span>${s.eventCount || 0} ev</span>${s.running ? '<span>running</span>' : ''}</div>`;
    div.onclick = () => selectSession(s.id);
    list.appendChild(div);
  }
}

function renderPending() {
  const box = $('pending-box');
  if (state.pendingQuestion) {
    const q = state.pendingQuestion;
    const questions = q.questions || [];
    box.classList.remove('hidden');
    const first = questions[0] || {};
    box.innerHTML = `<div><strong>Question:</strong> ${escapeHtml(first.question || '')}</div>
      <input id="pending-answer" placeholder="Type your answer..." />
      <div style="margin-top:8px;display:flex;gap:8px;">
        <button id="pending-send" class="primary-btn">Answer</button>
        <button id="pending-cancel" class="ghost-btn">Cancel</button>
      </div>`;
    $('pending-send').onclick = async () => {
      const custom = $('pending-answer').value;
      const answers = questions.map((item) => ({ id: item.id, selected: [], custom }));
      await api(`/api/questions/${encodeURIComponent(q.id)}/answer`, {
        method: 'POST',
        body: JSON.stringify({ answers }),
      });
      state.pendingQuestion = null;
      renderPending();
    };
    $('pending-cancel').onclick = async () => {
      await api(`/api/questions/${encodeURIComponent(q.id)}/answer`, {
        method: 'POST',
        body: JSON.stringify({ cancelled: true }),
      });
      state.pendingQuestion = null;
      renderPending();
    };
  } else if (state.pendingApproval) {
    const a = state.pendingApproval;
    box.classList.remove('hidden');
    box.innerHTML = `<div><strong>Approval needed:</strong> ${escapeHtml(a.toolName || 'tool')} — ${escapeHtml(a.reason || '')}</div>
      <div style="margin-top:8px;display:flex;gap:8px;">
        <button id="approve-once" class="primary-btn">Allow once</button>
        <button id="approve-reject" class="ghost-btn">Reject</button>
      </div>`;
    $('approve-once').onclick = async () => {
      await api(`/api/approvals/${encodeURIComponent(a.id)}/decide`, {
        method: 'POST',
        body: JSON.stringify({ outcome: 'allowed-once' }),
      });
      state.pendingApproval = null;
      renderPending();
    };
    $('approve-reject').onclick = async () => {
      await api(`/api/approvals/${encodeURIComponent(a.id)}/decide`, {
        method: 'POST',
        body: JSON.stringify({ outcome: 'rejected' }),
      });
      state.pendingApproval = null;
      renderPending();
    };
  } else {
    box.classList.add('hidden');
    box.innerHTML = '';
  }
}

async function pollPending() {
  if (!state.busy) return;
  try {
    const qs = await api('/api/questions');
    if (qs.questions && qs.questions.length > 0) {
      if (!state.pendingQuestion || state.pendingQuestion.id !== qs.questions[0].id) {
        state.pendingQuestion = qs.questions[0];
        renderPending();
      }
    }
    const as = await api('/api/approvals');
    if (as.approvals && as.approvals.length > 0) {
      if (!state.pendingApproval || state.pendingApproval.id !== as.approvals[0].id) {
        state.pendingApproval = as.approvals[0];
        renderPending();
      }
    }
  } catch (_) {}
}

function renderMessages(messages) {
  const box = $('messages');
  box.innerHTML = '';
  if (!messages || messages.length === 0) {
    box.innerHTML = `<div class="empty-state"><h1>DeepSeek Harness</h1>
      <p>All-in-Rust agent harness: sessions, tools, subagents, goals, plans, MCP, SDK, and web UI.</p></div>`;
    return;
  }
  for (const m of messages) {
    if (!m || m.role === 'system') continue;
    const div = document.createElement('div');
    div.className = `msg ${m.role}`;
    const role = document.createElement('div');
    role.className = 'role';
    role.textContent = m.role === 'tool' ? 'tool result' : m.role;
    div.appendChild(role);
    let body = '';
    for (const b of m.content || []) {
      if (b.type === 'text') body += renderText(b.text) + '\n';
      else if (b.type === 'reasoning') body += `<div class="thinking">${escapeHtml(b.text)}</div>`;
      else if (b.type === 'tool-call') body += `<div><code>${escapeHtml(b.name)}</code> ${escapeHtml(b.arguments)}</div>`;
    }
    const content = document.createElement('div');
    content.innerHTML = body || '<em>(empty)</em>';
    div.appendChild(content);
    box.appendChild(div);
  }
  box.scrollTop = box.scrollHeight;
}

async function refreshSessions() {
  const data = await api('/api/sessions');
  state.sessions = data.sessions || [];
  renderSessions();
}

async function selectSession(id) {
  state.current = id;
  renderSessions();
  const data = await api(`/api/sessions/${encodeURIComponent(id)}`);
  const s = state.sessions.find((x) => x.id === id);
  $('session-title').textContent = data.title || s?.title || id;
  $('session-meta').textContent = `${id} · ${data.header?.cwd || ''}`;
  renderMessages(data.messages || []);
  if (data.modelSelection) {
    $('model-badge').textContent = `${data.modelSelection.provider || ''}/${data.modelSelection.model || ''}`;
  }
}

async function newSession() {
  const cwd = prompt('Workspace directory (absolute path):', state.sessions[0]?.cwd || '');
  if (cwd === null) return;
  const data = await api('/api/sessions', {
    method: 'POST',
    body: JSON.stringify({ cwd: cwd || undefined }),
  });
  await refreshSessions();
  await selectSession(data.session.id);
}

async function sendPrompt() {
  if (state.busy) return;
  const text = $('prompt').value.trim();
  if (!text) return;
  if (!state.current) {
    await newSession();
    if (!state.current) return;
  }
  $('prompt').value = '';
  state.busy = true;
  setStatus('running');
  // Optimistically show user message.
  const box = $('messages');
  if (box.querySelector('.empty-state')) box.innerHTML = '';
  const u = document.createElement('div');
  u.className = 'msg user';
  u.innerHTML = `<div class="role">user</div><div>${renderText(text)}</div>`;
  box.appendChild(u);
  const statusEl = document.createElement('div');
  statusEl.className = 'msg assistant';
  statusEl.innerHTML = `<div class="role">assistant</div><div>Working…</div>`;
  box.appendChild(statusEl);
  box.scrollTop = box.scrollHeight;
  const poll = setInterval(pollPending, 400);
  try {
    const res = await api(`/api/sessions/${encodeURIComponent(state.current)}/prompt`, {
      method: 'POST',
      body: JSON.stringify({ text }),
    });
    if (res.command) {
      statusEl.innerHTML = `<div class="role">command</div><div>${renderText(res.command.text || '')}</div>`;
    }
    await selectSession(state.current);
    await refreshSessions();
    if (res.error) {
      const err = document.createElement('div');
      err.className = 'error-banner';
      err.textContent = `${res.error.code}: ${res.error.message}`;
      $('messages').appendChild(err);
    }
  } catch (e) {
    statusEl.innerHTML = `<div class="role">error</div><div>${escapeHtml(e.message)}</div>`;
  } finally {
    clearInterval(poll);
    state.busy = false;
    state.pendingQuestion = null;
    state.pendingApproval = null;
    renderPending();
    setStatus('idle');
  }
}

async function cancelRun() {
  if (!state.current) return;
  try {
    await api(`/api/sessions/${encodeURIComponent(state.current)}/cancel`, { method: 'POST', body: '{}' });
  } catch (_) {}
}

async function loadSettings() {
  const data = await api('/api/settings');
  const s = data.settings || {};
  const model = s.model || {};
  const prov = (s.providers && (s.providers[model.provider] || s.providers.deepseek)) || {};
  $('set-provider').value = model.provider || 'deepseek-official';
  $('set-model').value = model.model || '';
  $('set-base-url').value = prov.base_url || '';
  $('set-api-key-env').value = prov.api_key_env || 'DEEPSEEK_API_KEY';
  $('set-api-key').value = prov.api_key || '';
  $('set-effort').value = model.reasoning_effort || 'high';
  $('set-permission').value = s.permission_mode || 'workspace-write';
  $('settings-status').textContent = '';
  $('settings-modal').classList.remove('hidden');
}

async function saveSettings() {
  const provider = $('set-provider').value.trim() || 'deepseek-official';
  const model = $('set-model').value.trim() || 'deepseek-flash';
  const body = {
    model: {
      provider,
      model,
      reasoning_effort: $('set-effort').value,
    },
    providers: {
      [provider]: {
        base_url: $('set-base-url').value.trim() || undefined,
        api_key_env: $('set-api-key-env').value.trim() || undefined,
        api_key: $('set-api-key').value.trim() || undefined,
      },
    },
    permission_mode: $('set-permission').value,
  };
  try {
    const res = await api('/api/settings', { method: 'POST', body: JSON.stringify(body) });
    $('settings-status').textContent = 'Saved.';
    $('model-badge').textContent = `${res.effective?.provider || provider}/${res.effective?.model || model}`;
    setTimeout(() => $('settings-modal').classList.add('hidden'), 400);
  } catch (e) {
    $('settings-status').textContent = `Error: ${e.message}`;
  }
}

async function init() {
  $('new-session').onclick = newSession;
  $('send-btn').onclick = sendPrompt;
  $('cancel-btn').onclick = cancelRun;
  $('open-settings').onclick = loadSettings;
  $('close-settings').onclick = () => $('settings-modal').classList.add('hidden');
  $('save-settings').onclick = saveSettings;
  $('prompt').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendPrompt();
    }
  });
  setStatus('idle');
  try {
    const health = await api('/api/health');
    if (health.effective) {
      $('model-badge').textContent = `${health.effective.provider}/${health.effective.model}`;
    }
    await refreshSessions();
    if (state.sessions.length > 0) await selectSession(state.sessions[0].id);
  } catch (e) {
    console.error(e);
  }
}
init();
