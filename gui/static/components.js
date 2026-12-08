import { requestApi, showApiError } from './api_feedback.js';

function escapeHtml(s) {
  return String(s).replace(
    /[&<>"']/g,
    (c) =>
      ({
        "&": "&amp;",
        "<": "&lt;",
        ">": "&gt;",
        '"': "&quot;",
        "'": "&#39;",
      })[c],
  );
}

export function dirListItem({ id, name, warning, repos }) {
  const safeId = escapeHtml(id);
  const safeName = escapeHtml(name);
  return `<details class="list-item dir-item" id="dir-${safeId}" data-name="${safeName}">
            <summary>
              <strong>
                <span class="item-icon item-icon-folder">
                  <svg class="lucide lucide-folder-open-icon lucide-folder-open" fill="none" height="20"
                       stroke="currentColor" stroke-linecap="round"
                       stroke-linejoin="round" stroke-width="2" viewBox="0 0 24 24" width="20"
                       xmlns="http://www.w3.org/2000/svg">
                    <path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/>
                  </svg>
                </span>
                <span>${safeName}</span>
              </strong>
            </summary>

            <div class="dir-activity" hidden></div>

            ${warning ? `<div class="dir-warning">${escapeHtml(warning)}</div>` : ""}
            ${repositoryBlock(repos)}

            <div class="dir-actions">
            <button class="btn btn-danger-soft icon-btn remove-dir-btn" type="button">
                <svg
                    xmlns="http://www.w3.org/2000/svg"
                    width="18"
                    height="18"
                    viewBox="0 0 24 24"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    class="lucide lucide-folder-x-icon lucide-folder-x"
                >
                    <path
                        d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"
                    />
                    <path d="m9.5 10.5 5 5" />
                    <path d="m14.5 10.5-5 5" />
                </svg>
                <span>Stop Syncing</span>
            </button>
            </div>
          </details>`;
}

function compactId(value) {
  if (!value || value.length <= 13) {
    return value ?? "";
  }

  return `${value.slice(0, 8)}...${value.slice(-4)}`;
}

function deviceStatus(connected) {
  return connected
    ? `<span class="status-pill status-pill-online">
                  <svg class="lucide lucide-cloud-check-icon lucide-cloud-check connected" fill="none" height="15"
                       stroke="currentColor" stroke-linecap="round"
                       stroke-linejoin="round" stroke-width="2" viewBox="0 0 24 24" width="15"
                       xmlns="http://www.w3.org/2000/svg">
                    <path d="m17 15-5.5 5.5L9 18"/>
                    <path d="M5 17.743A7 7 0 1 1 15.71 10h1.79a4.5 4.5 0 0 1 1.5 8.742"/>
                  </svg>
                  Connected
                </span>`
    : `<span class="status-pill status-pill-offline">
                  <svg xmlns="http://www.w3.org/2000/svg" width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="lucide lucide-cloud-alert-icon lucide-cloud-alert disconnected"><path d="M12 12v4"/><path d="M12 20h.01"/><path d="M17 18h.5a1 1 0 0 0 0-9h-1.79A7 7 0 1 0 7 17.708"/></svg>
                  Disconnected
                </span>`;
}

export function peerListItem({ id, name, short, connected, error }) {
  const status = error
    ? `<span class="status-pill status-pill-offline">${escapeHtml(error)}</span>`
    : deviceStatus(connected);
  return `<details class="list-item peer-item" id="peer-${escapeHtml(id)}">
            <summary>
              <strong>
                <span class="item-icon item-icon-device">
                  <svg class="lucide lucide-laptop-minimal-icon lucide-laptop-minimal" fill="none" height="20" stroke="currentColor" stroke-linecap="round"
                       stroke-linejoin="round" stroke-width="2" viewBox="0 0 24 24" width="20"
                       xmlns="http://www.w3.org/2000/svg">
                    <rect height="12" rx="2" ry="2" width="18" x="3" y="4"/>
                    <line x1="2" x2="22" y1="20" y2="20"/>
                  </svg>
                </span>
                <span>${escapeHtml(name)}</span>
              </strong><small class="peer-status">${status}</small>
            </summary>
            <dl class="details-list">
              <div><dt>ID</dt><dd class="identifier-value"><span class="id-chip" title="${escapeHtml(id)}"><span aria-hidden="true">${escapeHtml(short || compactId(id))}</span><span class="sr-only">${escapeHtml(id)}</span></span></dd></div>
            </dl>
          </details>`;
}

function repositoryBlock(repos) {
  const items = (repos || []).map((repo) => repositoryItem(repo)).join("");
  if (!items) {
    return "";
  }
  return `<div class="repo-list">${items}</div>`;
}

function repositoryItem(repo) {
  const lines = [];
  const branch = repo.head ? `<span class="repo-branch">${escapeHtml(repo.head)}</span>` : "";
  const dirty =
    repo.dirty === true
      ? `<span class="repo-dirty is-dirty">dirty</span>`
      : repo.dirty === false
        ? `<span class="repo-dirty">clean</span>`
        : "";
  lines.push(
    `<div class="repo-line"><span class="repo-path"><code>${escapeHtml(repo.path)}</code></span>${branch}${dirty}</div>`,
  );
  for (const peer of repo.peers || []) {
    lines.push(
      `<div class="repo-line"><span class="repo-peer-name">${escapeHtml(peer.name || peer.device)}</span><span class="repo-counts">↑${peer.ahead} ↓${peer.behind}</span></div>`,
    );
  }
  for (const row of repo.diverged || []) {
    lines.push(
      `<div class="repo-line repo-diverged"><span class="repo-peer-name">${escapeHtml(row.name || row.device)}</span><span class="repo-counts">${escapeHtml(row.branch)} diverged ↑${row.ahead} ↓${row.behind}</span></div>`,
    );
  }
  for (const worktree of repo.worktrees || []) {
    const note = worktree.note ? ` title="${escapeHtml(worktree.note)}"` : "";
    const head = worktree.head ? ` · ${escapeHtml(worktree.head)}` : "";
    lines.push(
      `<div class="repo-line"${note}><span class="repo-path"><code>${escapeHtml(worktree.path)}</code></span><span class="repo-counts">${escapeHtml(worktree.state)}${head}</span>${worktreeToggle(worktree)}</div>`,
    );
  }
  if (lines.length === 0) {
    return "";
  }
  return `<div class="repo-item">${lines.join("")}</div>`;
}

function worktreeToggle(worktree) {
  if (worktree.state !== "synced" && worktree.state !== "local") {
    return "";
  }
  const local = worktree.state === "local";
  return `<button class="btn btn-ghost repo-local-btn" data-path="${escapeHtml(worktree.path)}" data-local="${local ? "false" : "true"}" type="button">${local ? "Publish" : "Local only"}</button>`;
}

function insertListItem(listElement, html) {
  const emptyState = listElement.querySelector(".empty-state");
  if (emptyState) {
    emptyState.insertAdjacentHTML("beforebegin", html);
    return;
  }

  listElement.insertAdjacentHTML("beforeend", html);
}

function setEmptyStateVisibility(listElement, itemSelector) {
  const emptyState = listElement?.querySelector(".empty-state");
  if (!emptyState) {
    return;
  }

  emptyState.hidden = listElement.querySelector(itemSelector) !== null;
}

export function updatePeerEmptyState(
  listElement = document.getElementById("peer-list"),
) {
  setEmptyStateVisibility(listElement, 'details[id^="peer-"]');
}

export function updateDirEmptyState(
  listElement = document.getElementById("dir-list"),
) {
  setEmptyStateVisibility(listElement, 'details[id^="dir-"]');
}

export function syncEmptyStates() {
  updatePeerEmptyState();
  updateDirEmptyState();
}

export function addDirToList(dir, listElement) {
  removeDirFromList(dir.id);
  insertListItem(listElement, dirListItem(dir));
  updateDirEmptyState(listElement);
}

export function removeDirFromList(dirId) {
  document.getElementById(`dir-${dirId}`)?.remove();
  updateDirEmptyState();
}

export async function refreshFolders() {
  const result = await requestApi("/api/folders", {}, {
    statusMessages: {
      500: "Could not load folders.",
    },
  });
  if (!result.ok) return false;

  const list = document.getElementById("dir-list");
  if (!list) return false;
  try {
    const data = await result.response.json();
    const open = new Set();
    list
      .querySelectorAll('details[id^="dir-"]')
      .forEach((el) => {
        if (el.open) open.add(el.id);
        el.remove();
      });
    for (const dir of data.folders || []) {
      insertListItem(list, dirListItem(dir));
    }
    open.forEach((id) => {
      const el = document.getElementById(id);
      if (el) el.open = true;
    });
    updateDirEmptyState(list);
    return true;
  } catch (err) {
    console.error("Failed to load folders:", err);
    showApiError("Could not read Synche response.");
    return false;
  }
}

export async function refreshDevices() {
  const result = await requestApi("/api/devices", {}, {
    statusMessages: {
      500: "Could not load devices.",
    },
  });
  if (!result.ok) return false;

  const list = document.getElementById("peer-list");
  if (!list) return false;
  try {
    const data = await result.response.json();
    list
      .querySelectorAll('details[id^="peer-"]')
      .forEach((el) => el.remove());
    for (const device of data.devices || []) {
      insertListItem(list, peerListItem(device));
    }
    for (const pending of data.pending || []) {
      insertListItem(
        list,
        peerListItem({
          id: pending.id,
          name: `${pending.name} (wants to pair)`,
          short: pending.short,
          connected: false,
          error: null,
        }),
      );
    }
    updatePeerEmptyState(list);
    return true;
  } catch (err) {
    console.error("Failed to load devices:", err);
    showApiError("Could not read Synche response.");
    return false;
  }
}

function basename(path) {
  const p = String(path);
  const i = p.lastIndexOf("/");
  return i >= 0 ? p.slice(i + 1) : p;
}

function conflictItem({ folder_id, folder, copy_path, origin_path }) {
  const safePath = escapeHtml(copy_path);
  return `<div class="list-item conflict-item">
            <div class="conflict-info">
              <strong>${escapeHtml(basename(origin_path))}</strong>
              <span class="conflict-copy">copy: <code>${escapeHtml(basename(copy_path))}</code></span>
              <span class="conflict-path">${escapeHtml(folder)}</span>
            </div>
            <div class="conflict-actions">
              <button class="btn btn-ghost keep-mine-btn" data-folder="${escapeHtml(folder_id)}" data-conflict="${safePath}" type="button">Keep current</button>
              <button class="btn btn-primary use-theirs-btn" data-folder="${escapeHtml(folder_id)}" data-conflict="${safePath}" type="button">Use this copy</button>
            </div>
          </div>`;
}

function conflictGroup(items) {
  const body = (items || []).map(conflictItem).join("");
  return body;
}

export function renderConflicts(data) {
  const container = document.getElementById("conflicts-container");
  const list = document.getElementById("conflict-list");
  if (!container || !list) return;

  const conflicts = (data && data.conflicts) || [];
  if (conflicts.length === 0) {
    list.innerHTML = "";
    container.hidden = true;
    return;
  }

  list.innerHTML = conflictGroup(conflicts);
  container.hidden = false;
}

export async function refreshConflicts() {
  const result = await requestApi("/api/conflicts", {}, {
    statusMessages: {
      500: "Could not load conflicts.",
    },
  });

  if (!result.ok) {
    return false;
  }

  try {
    renderConflicts(await result.response.json());
    return true;
  } catch (err) {
    console.error("Failed to load conflicts:", err);
    showApiError("Could not read Synche response.");
    return false;
  }
}
