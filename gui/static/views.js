export function escapeHtml(value) {
  return String(value ?? "").replace(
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

export function shortId(id) {
  const text = String(id ?? "");
  if (text.length <= 13) {
    return text;
  }
  return `${text.slice(0, 8)}…${text.slice(-4)}`;
}

function plural(count, word) {
  return `${count} ${word}${count === 1 ? "" : "s"}`;
}

function basename(path) {
  const text = String(path ?? "");
  const i = text.lastIndexOf("/");
  return i >= 0 ? text.slice(i + 1) : text;
}

function nameOrShort(name, id) {
  return name || shortId(id);
}

const ICON_PATHS = {
  "arrow-down": '<path d="M12 5v14"/><path d="m19 12-7 7-7-7"/>',
  "arrow-up": '<path d="m5 12 7-7 7 7"/><path d="M12 19V5"/>',
  x: '<path d="M18 6 6 18"/><path d="m6 6 12 12"/>',
};

function icon(name, size = 12) {
  return `<svg fill="none" height="${size}" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" stroke-width="2" viewBox="0 0 24 24" width="${size}" xmlns="http://www.w3.org/2000/svg" aria-hidden="true">${ICON_PATHS[name]}</svg>`;
}

function aheadBehind(ahead, behind) {
  return `<span class="mono ahead-behind" role="img" aria-label="${Number(ahead)} ahead, ${Number(behind)} behind" title="ahead, behind"><span class="ab">${icon("arrow-up")}${escapeHtml(ahead)}</span><span class="ab">${icon("arrow-down")}${escapeHtml(behind)}</span></span>`;
}

function pill(kind, label) {
  return `<span class="pill pill-${kind}">${escapeHtml(label)}</span>`;
}

function devicePill(device) {
  if (device.error) {
    return pill("danger", device.error);
  }
  return device.connected
    ? pill("sync", "Connected")
    : pill("muted", "Disconnected");
}

function folderStatePill(state) {
  const text = String(state ?? "");
  if (text.startsWith("error")) {
    return pill("danger", text);
  }
  if (text === "active") {
    return pill("sync", "active");
  }
  return pill("muted", text);
}

export function deviceRow(device) {
  const path = device.path
    ? `<span class="row-meta">via ${escapeHtml(device.path)}</span>`
    : "";
  return `<div class="list-item">
    <div class="row-main">
      <span class="row-title"><span class="item-name">${escapeHtml(device.name)}</span>${devicePill(device)}</span>
      <span class="row-meta mono" title="${escapeHtml(device.id)}">${escapeHtml(device.short)}<span class="sr-only">${escapeHtml(device.id)}</span></span>
      ${path}
    </div>
    <div class="row-actions">
      <button class="btn btn-danger-soft btn-sm" data-action="revoke-device" data-device-id="${escapeHtml(device.id)}" data-device-name="${escapeHtml(device.name)}" type="button">Revoke</button>
    </div>
  </div>`;
}

export function pendingRow(request) {
  return `<div class="list-item">
    <div class="row-main">
      <span class="row-title">${escapeHtml(request.name)}</span>
      <span class="row-meta mono">${escapeHtml(request.short)}</span>
    </div>
    <div class="row-actions">
      <button class="btn btn-primary btn-sm" data-action="accept-device" data-device-id="${escapeHtml(request.id)}" type="button">Accept</button>
      <button class="btn btn-ghost btn-sm" data-action="reject-device" data-device-id="${escapeHtml(request.id)}" type="button">Reject</button>
    </div>
  </div>`;
}

export function nearbyRow(peer) {
  const addr = peer.addr ? ` · ${escapeHtml(peer.addr)}` : "";
  return `<div class="list-item">
    <div class="row-main">
      <span class="row-title">${escapeHtml(peer.name)}</span>
      <span class="row-meta mono">${escapeHtml(peer.short)}${addr}</span>
    </div>
    <div class="row-actions">
      <button class="btn btn-ghost btn-sm" data-action="pair-nearby" data-device-id="${escapeHtml(peer.id)}" data-device-name="${escapeHtml(peer.name)}" type="button">Pair</button>
    </div>
  </div>`;
}

export function offerRow(offer) {
  return `<div class="list-item">
    <div class="row-main">
      <span class="row-title">${escapeHtml(offer.name)}</span>
      <span class="row-meta">offered by <span class="mono">${escapeHtml(shortId(offer.from))}</span></span>
    </div>
    <div class="row-actions">
      <button class="btn btn-primary btn-sm" data-action="accept-offer" data-folder-id="${escapeHtml(offer.id)}" data-offer-name="${escapeHtml(offer.name)}" data-offer-from="${escapeHtml(offer.from)}" type="button">Review offer</button>
    </div>
  </div>`;
}

function worktreeToggle(worktree, folderId) {
  if (worktree.state !== "synced" && worktree.state !== "local") {
    return "";
  }
  const local = worktree.state === "local";
  return `<button class="btn btn-ghost btn-sm" data-action="toggle-worktree-local" data-folder-id="${escapeHtml(folderId)}" data-worktree-path="${escapeHtml(worktree.path)}" data-worktree-local="${local ? "false" : "true"}" type="button">${local ? "Publish" : "Local only"}</button>`;
}

function worktreeLine(worktree, folderId) {
  const note = worktree.note ? ` title="${escapeHtml(worktree.note)}"` : "";
  const head = worktree.head ? ` · ${escapeHtml(worktree.head)}` : "";
  return `<div class="repo-line wrap"${note}><code>${escapeHtml(worktree.path)}</code><span>${escapeHtml(worktree.state)}${head}</span>${worktreeToggle(worktree, folderId)}</div>`;
}

function repoCard(repo, folderId) {
  const head = repo.head
    ? `<span class="chip mono">${escapeHtml(repo.head)}</span>`
    : "";
  const dirty =
    repo.dirty === true
      ? `<span class="chip chip-dirty">dirty</span>`
      : repo.dirty === false
        ? `<span class="chip">clean</span>`
        : "";
  const peers = (repo.peers || [])
    .map(
      (peer) =>
        `<div class="repo-line"><span>${escapeHtml(nameOrShort(peer.name, peer.device))}</span>${aheadBehind(peer.ahead, peer.behind)}</div>`,
    )
    .join("");
  const diverged = (repo.diverged || [])
    .map(
      (row) =>
        `<div class="repo-line diverged"><span>${escapeHtml(nameOrShort(row.name, row.device))} · ${escapeHtml(row.branch)}</span>${aheadBehind(row.ahead, row.behind)}</div>`,
    )
    .join("");
  const worktrees = (repo.worktrees || [])
    .map((worktree) => worktreeLine(worktree, folderId))
    .join("");
  return `<div class="repo-card">
    <div class="repo-head"><code>${escapeHtml(repo.path)}</code>${head}${dirty}</div>
    ${peers}
    ${diverged}
    ${worktrees}
  </div>`;
}

export function repoGroup(folder) {
  const repos = folder.repos || [];
  if (repos.length === 0) {
    return "";
  }
  return `<section class="card repo-group">
    <h3>${escapeHtml(folder.name)}</h3>
    ${repos.map((repo) => repoCard(repo, folder.id)).join("")}
  </section>`;
}

export function folderCard(folder, candidates, hasDevices) {
  const warning = folder.warning
    ? `<p class="notice">${escapeHtml(folder.warning)}</p>`
    : "";
  const shares = folder.shares || [];
  const chips = shares
    .map(
      (share) =>
        `<span class="share-chip"><span>${escapeHtml(share.name || share.short)}</span><button class="share-x" data-action="unshare-folder" data-folder-id="${escapeHtml(folder.id)}" data-device-id="${escapeHtml(share.id)}" aria-label="Stop sharing with ${escapeHtml(share.name || share.short)}" type="button">${icon("x")}</button></span>`,
    )
    .join("");
  const shareForm = candidates.length
    ? `<form class="share-form" data-share-form data-folder-id="${escapeHtml(folder.id)}">
        <select aria-label="Device to share with" name="device">${candidates
          .map(
            (device) =>
              `<option value="${escapeHtml(device.id)}">${escapeHtml(device.name)} (${escapeHtml(device.short)})</option>`,
          )
          .join("")}</select>
        <button class="btn btn-ghost btn-sm" type="submit">Share</button>
      </form>`
    : `<p class="row-meta">${hasDevices ? "All paired devices have this folder." : "Pair a device to share this folder."}</p>`;
  const adopt = String(folder.state || "").startsWith("paused")
    ? `<button class="btn btn-ghost btn-sm" data-action="adopt-folder" data-folder-id="${escapeHtml(folder.id)}" type="button">Re-adopt</button>`
    : "";
  const counts = `${plural(folder.items, "item")} · ${plural(folder.needs, "need")} · ${plural(folder.errors, "error")}`;
  return `<details class="folder-item" data-folder-id="${escapeHtml(folder.id)}">
    <summary>
      <span class="row-title"><span class="item-name">${escapeHtml(folder.name)}</span>${folderStatePill(folder.state)}</span>
      <span class="row-meta">${counts}</span>
    </summary>
    ${warning}
    <div class="folder-body">
      <div class="folder-section">
        <h4>Shared with</h4>
        ${chips ? `<div class="share-chips">${chips}</div>` : `<p class="row-meta">Not shared with any device.</p>`}
        ${shareForm}
      </div>
      <div class="folder-section">
        <h4>Errors</h4>
        <div class="folder-errors" data-errors-for="${escapeHtml(folder.id)}">Loading errors.</div>
      </div>
      <div class="row-actions">
        <button class="btn btn-ghost btn-sm" data-action="rescan-folder" data-folder-id="${escapeHtml(folder.id)}" type="button">Rescan</button>
        ${adopt}
        <button class="btn btn-ghost btn-sm" data-action="clear-vouches" data-folder-id="${escapeHtml(folder.id)}" data-folder-name="${escapeHtml(folder.name)}" type="button">Clear vouches</button>
        <button class="btn btn-danger-soft btn-sm" data-action="remove-folder" data-folder-id="${escapeHtml(folder.id)}" data-folder-name="${escapeHtml(folder.name)}" type="button">Stop syncing</button>
      </div>
    </div>
  </details>`;
}

export function conflictRow(conflict) {
  return `<div class="list-item">
    <div class="row-main">
      <span class="row-title">${escapeHtml(basename(conflict.origin_path))}</span>
      <span class="row-meta">${escapeHtml(conflict.folder)}</span>
      <span class="row-meta mono">${escapeHtml(conflict.copy_path)}</span>
    </div>
    <div class="row-actions">
      <button class="btn btn-ghost btn-sm" data-action="resolve-conflict" data-resolve="keep-mine" data-folder-id="${escapeHtml(conflict.folder_id)}" data-conflict="${escapeHtml(conflict.copy_path)}" type="button">Keep current</button>
      <button class="btn btn-primary btn-sm" data-action="resolve-conflict" data-resolve="keep-theirs" data-folder-id="${escapeHtml(conflict.folder_id)}" data-conflict="${escapeHtml(conflict.copy_path)}" type="button">Use this copy</button>
    </div>
  </div>`;
}

export function errorBlock(data) {
  const items = (data && data.items) || [];
  const failed = (data && data.failed_needs) || [];
  const lines = [
    ...items.map(
      (row) =>
        `<div class="error-line"><span class="mono">${escapeHtml(row.path)}</span><span class="error-text">${escapeHtml(row.error)}</span></div>`,
    ),
    ...failed.map(
      (row) =>
        `<div class="error-line"><span class="mono">${escapeHtml(row.path)}</span><span class="error-text">${escapeHtml(row.error)}</span><span class="muted">${plural(row.attempts, "attempt")}</span></div>`,
    ),
  ];
  return lines.length
    ? lines.join("")
    : `<p class="muted">No item errors.</p>`;
}

export function settingsDeviceRows(info) {
  if (!info) {
    return "";
  }
  return `
    <div><dt>Name</dt><dd>${escapeHtml(info.device_name)}</dd></div>
    <div><dt>Version</dt><dd>${escapeHtml(info.version)}</dd></div>
    <div><dt>HTTP port</dt><dd class="mono">${escapeHtml(info.http_port)}</dd></div>
    <div><dt>Sync port</dt><dd class="mono">${escapeHtml((info.sync_ports || []).join(", "))}</dd></div>`;
}
