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

const e = escapeHtml;

export function shortId(id) {
  const text = String(id ?? "");
  if (text.length <= 13) {
    return text;
  }
  return `${text.slice(0, 8)}…${text.slice(-4)}`;
}

export function plural(count, word) {
  return `${count} ${word}${count === 1 ? "" : "s"}`;
}

function basename(path) {
  const text = String(path ?? "");
  return text.slice(text.lastIndexOf("/") + 1);
}

function nameOrShort(name, id) {
  return name || shortId(id);
}

function icon(name) {
  return `<svg class="icon" aria-hidden="true"><use href="#i-${name}" /></svg>`;
}

function age(ms) {
  const seconds = Math.max(0, (Date.now() - ms) / 1000);
  if (seconds < 60) return "now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h`;
  return `${Math.floor(seconds / 86400)}d`;
}

function seenText(device) {
  if (device.connected) return "online";
  if (device.awaiting_accept) return "not accepted yet";
  if (!device.last_seen) return "not seen yet";
  const seen = new Date(device.last_seen);
  const today = seen.toDateString() === new Date().toDateString();
  return today
    ? `seen ${seen.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}`
    : `seen ${seen.toLocaleDateString([], { month: "short", day: "numeric" })}`;
}

function status(tone, text) {
  return `<span class="status" data-tone="${tone}">${tone === "plain" ? "" : '<span class="dot"></span>'}<span class="status-text" title="${e(text)}">${e(text)}</span></span>`;
}

function deviceStatus(device) {
  if (device.error) return status("danger", device.error);
  return status(device.connected ? "sync" : "muted", seenText(device));
}

function section(title, note, body, action = "") {
  return `<section class="block">
    <header class="block-head"><h3>${e(title)}</h3>${note ? `<span>${e(note)}</span>` : ""}${action}</header>
    ${body}
  </section>`;
}

function table(rows) {
  return `<div class="table">${rows.join("")}</div>`;
}

function emptyState(text) {
  return `<p class="empty-state">${e(text)}</p>`;
}

function notice(tone, name, body, action = "") {
  return `<div class="banner" data-tone="${tone}">${icon(name)}<p>${body}</p>${action}</div>`;
}

function detailHead({ back, tile, title, subtitle, actions }) {
  return `<header class="detail-head">
    <a class="icon-btn back" href="#${back}" aria-label="Back to ${back}">${icon("arrow-left")}</a>
    <span class="tile">${icon(tile)}</span>
    <div class="detail-title"><h2>${e(title)}</h2><p class="mono">${e(subtitle)}</p></div>
    <div class="detail-actions">${actions}</div>
  </header>`;
}

export function folderStatus(folder, conflicts, online) {
  const state = String(folder.state ?? "");
  const own = conflicts.filter((row) => row.folder_id === folder.id).length;
  const active = folder.activity.active.filter((row) => row.direction === "received").length;
  const sending = new Set(
    folder.activity.active.filter((row) => row.direction === "sent").map((row) => row.path),
  ).size;
  const receiving = Math.max(active, folder.pending);
  if (state.startsWith("error")) return { tone: "danger", text: "Stopped by an error" };
  if (state.startsWith("paused")) return { tone: "danger", text: "Paused" };
  if (active > 0 || (folder.pending > 0 && folder.shares.some((share) => online.has(share.id)))) {
    return { tone: "sync", text: `Receiving ${plural(receiving, "file")}`, receiving };
  }
  if (folder.errors > 0) {
    return { tone: "danger", text: plural(folder.errors, "failed file") };
  }
  if (own > 0) return { tone: "conflict", text: plural(own, "conflict") };
  if (folder.pending > 0) {
    return { tone: "muted", text: `Waiting for ${plural(folder.pending, "file")}` };
  }
  if (sending > 0) return { tone: "sync", text: `Sending ${plural(sending, "file")}`, sending };
  if (state === "scanning") return { tone: "muted", text: "Scanning" };
  return { tone: "plain", text: "Up to date" };
}

function listLink({ href, iconName, name, meta, side, selected, nested }) {
  return `<a class="list-row${nested ? " list-row-nested" : ""}" href="#${e(href)}"${selected ? ' aria-current="true"' : ""}>
    ${icon(iconName)}
    <span class="list-main"><strong>${e(name)}</strong>${meta}</span>
    <span class="list-side">${e(side)}</span>
  </a>`;
}

function listOffer({ iconName, name, meta, actions }) {
  return `<div class="list-row list-row-idle">
    ${icon(iconName)}
    <span class="list-main"><span>${e(name)}</span><span class="status">${meta}</span></span>
    <span class="list-actions">${actions}</span>
  </div>`;
}

function listGroup(title, rows) {
  return `<h3 class="list-group">${e(title)}</h3>${rows.join("")}`;
}

export function offerRow(offer, devices) {
  const from = devices.find((device) => device.id === offer.from);
  const fromName = from ? from.name : shortId(offer.from);
  return listOffer({
    iconName: "folder",
    name: offer.name,
    meta: `on ${e(fromName)}`,
    actions: `<button class="btn btn-sync" data-action="accept-offer" data-folder-id="${e(offer.id)}" data-offer-name="${e(offer.name)}" data-offer-path="${e(offer.path ?? "")}" data-offer-from="${e(fromName)}" type="button">${icon("plus")}Sync</button>`,
  });
}

export function folderRow(folder, conflicts, devices) {
  const { tone, text } = folderStatus(folder, conflicts, onlineSet(devices));
  const names = folder.shares.map((share) => share.name || share.short);
  return listOffer({
    iconName: "folder",
    name: folder.name,
    meta: names.length ? `shared with ${e(names.join(", "))}` : "not shared yet",
    actions: status(tone, text),
  });
}

export function pendingRow(row) {
  return listOffer({
    iconName: "laptop",
    name: row.name,
    meta: `wants to pair · <span class="mono">${e(shortId(row.id))}</span>`,
    actions: `<button class="btn btn-sync" data-action="accept-device" data-device-id="${e(row.id)}" type="button">${icon("check")}Accept</button><button class="icon-btn" data-action="reject-device" data-device-id="${e(row.id)}" aria-label="Reject ${e(row.name)}" title="Reject" type="button">${icon("x")}</button>`,
  });
}

export function nearbyRow(row) {
  const name = nameOrShort(row.name, row.id);
  return listOffer({
    iconName: "laptop",
    name,
    meta: `<span class="mono">${e(row.addr ?? shortId(row.id))}</span>`,
    actions: `<button class="btn btn-sync" data-action="pair-nearby" data-device-id="${e(row.id)}" data-device-name="${e(name)}" type="button">${icon("plus")}Pair</button>`,
  });
}

export function deviceRow(device) {
  const waiting = !device.connected && !device.error;
  return listOffer({
    iconName: "laptop",
    name: device.name,
    meta: waiting ? "Accept the request on that device to connect" : e(device.addr ?? ""),
    actions: waiting ? status("muted", "waiting") : deviceStatus(device),
  });
}

export function hint(text, warnings) {
  return `<p class="list-hint">${e(text)}</p>${warningRows(warnings)}`;
}

export function shareChoices(devices) {
  return devices
    .map(
      (device) =>
        `<label class="check-row"><input checked name="share" type="checkbox" value="${e(device.id)}" /><span>Share with ${e(device.name)}</span></label>`,
    )
    .join("");
}

export function ownFolders(folders) {
  return folders.filter((folder) => !folder.worktree_of);
}

export function folderList({ folders, offers, devices, conflicts, selected }) {
  const online = onlineSet(devices);
  const ordered = ownFolders(folders).flatMap((folder) => [
    folder,
    ...folders.filter((row) => row.worktree_of === folder.id),
  ]);
  const rows = ordered.map((folder) => {
    const { tone, text } = folderStatus(folder, conflicts, online);
    const nested = Boolean(folder.worktree_of);
    const shared = folder.shares.length ? plural(folder.shares.length + 1, "device") : "not shared";
    return listLink({
      href: `folders/${folder.id}`,
      iconName: nested ? "branch" : "folder",
      name: folder.name,
      meta: status(tone, text),
      side: nested ? "worktree" : shared,
      selected: folder.id === selected,
      nested,
    });
  });
  const offered = offers.map((offer) => offerRow(offer, devices));
  return [
    rows.length ? rows.join("") : emptyState("No folders yet. Add one to start syncing."),
    offered.length ? listGroup("Available from peers", offered) : "",
  ].join("");
}

export function onlineSet(devices) {
  return new Set(devices.filter((device) => device.connected).map((device) => device.id));
}

export function activityRow(row, folderName = "") {
  const sent = row.direction === "sent";
  const label = row.live
    ? sent ? "Sending to" : "Receiving from"
    : sent ? "Sent to" : "Received from";
  const path = folderName ? `${folderName}/${row.path}` : row.path;
  return `<div class="table-row activity-row">
    ${icon(sent ? "arrow-up" : "arrow-down")}
    <span class="mono grow" title="${e(path)}">${e(path)}</span>
    <span class="cell-note">${label} ${e(nameOrShort(row.name, row.device))}</span>
    <span class="mono cell-time">${row.live ? "now" : e(age(row.at))}</span>
  </div>`;
}

export function activityRows(folder) {
  return [
    ...folder.activity.active.map((row) => ({ ...row, live: true })),
    ...folder.activity.recent,
  ];
}

function addrCell(addr) {
  return `<span class="mono cell-addr" title="${e(addr ?? "")}">${e(addr ?? "")}</span>`;
}

function shareRow(share, folder, devices) {
  const device = devices.find((row) => row.id === share.id);
  const name = share.name || share.short;
  return `<div class="table-row device-row">
    ${icon("laptop")}
    <strong class="grow">${e(name)}</strong>
    ${addrCell(device?.addr)}
    <span class="mono cell-id" title="${e(share.id)}">${e(shortId(share.id))}</span>
    ${device ? deviceStatus(device) : status("muted", "not paired")}
    ${folder.worktree_of ? '<span class="icon-btn" aria-hidden="true"></span>' : `<button class="icon-btn" data-action="unshare-folder" data-folder-id="${e(folder.id)}" data-device-id="${e(share.id)}" aria-label="Stop sharing with ${e(name)}" title="Stop sharing" type="button">${icon("x")}</button>`}
  </div>`;
}

function errorRows(errors) {
  const byPath = new Map([...errors.items, ...errors.failed_needs].map((row) => [row.path, row]));
  return [...byPath.values()].map(
    (row) => `<div class="table-row error-row">
      ${icon("alert")}
      <span class="mono grow" title="${e(row.path)}">${e(row.path)}</span>
      <span class="cell-note">${e(row.error)}${row.attempts ? ` · ${plural(row.attempts, "attempt")}` : ""}</span>
    </div>`,
  );
}

function transferBanner(folder) {
  const { active } = folder.activity;
  const first = active.find((row) => row.direction === "received") ?? active[0];
  if (!first) return "";
  const sent = first.direction === "sent";
  const rest = [
    ...new Set(active.filter((row) => row.direction === first.direction).map((row) => row.path)),
  ].slice(1);
  const more = rest.length ? ` and ${plural(rest.length, "more file")}` : "";
  return notice(
    "sync",
    sent ? "arrow-up" : "arrow-down",
    `<strong>${sent ? "Sending" : "Receiving"}</strong> <code>${e(first.path)}</code> <span>${sent ? "to" : "from"} ${e(nameOrShort(first.name, first.device))}${more}</span>`,
  );
}

function stateBanner(folder) {
  const state = String(folder.state ?? "");
  if (state.startsWith("error")) return notice("danger", "alert", e(state));
  if (!state.startsWith("paused")) return "";
  return notice(
    "danger",
    "alert",
    `<strong>Paused</strong> <span>${e(state.replace(/^paused:?\s*/, ""))}</span>`,
    `<button class="btn btn-ghost" data-action="adopt-folder" data-folder-id="${e(folder.id)}" type="button">Re-adopt</button>`,
  );
}

function worktreeNote(folder, folders) {
  const parent = folders.find((row) => row.id === folder.worktree_of);
  if (!parent) return "";
  return notice(
    "muted",
    "branch",
    `<span>A worktree of a repository in <a href="#folders/${e(parent.id)}">${e(parent.name)}</a>. It syncs with the same devices as that folder.</span>`,
  );
}

export function folderDetail({ folder, folders, devices, conflicts, info, errors }) {
  const own = conflicts.filter((row) => row.folder_id === folder.id);
  const rows = activityRows(folder);
  const repos = folder.repos || [];
  const canShare =
    !folder.worktree_of &&
    devices.some((device) => !folder.shares.some((share) => share.id === device.id));
  const self = `<div class="table-row device-row">
    ${icon("laptop")}
    <strong class="grow">${e(info?.device_name)}</strong>
    ${addrCell(info?.addr)}
    <span class="mono cell-id" title="${e(info?.device)}">${e(shortId(info?.device))}</span>
    ${status("sync", "this device")}
    <span class="icon-btn" aria-hidden="true"></span>
  </div>`;
  const shareButton = canShare
    ? `<button class="btn btn-ghost" data-action="open-share" data-folder-id="${e(folder.id)}" type="button">${icon("plus")}Share</button>`
    : "";
  return `${detailHead({
    back: "folders",
    tile: folder.worktree_of ? "branch" : "folder",
    title: folder.name,
    subtitle: folder.path ?? "",
    actions: `<button class="icon-btn" data-action="rescan-folder" data-folder-id="${e(folder.id)}" aria-label="Rescan ${e(folder.name)}" title="Rescan" type="button">${icon("refresh")}</button>
      <button class="btn btn-danger-soft" data-action="remove-folder" data-folder-id="${e(folder.id)}" data-folder-name="${e(folder.name)}" data-worktree="${folder.worktree_of ? "true" : "false"}" type="button">${icon("x")}Stop syncing</button>`,
  })}
  <div class="detail-body">
    ${worktreeNote(folder, folders)}
    ${stateBanner(folder)}
    ${folder.warning ? notice("muted", "alert", e(folder.warning)) : ""}
    ${transferBanner(folder)}
    ${own.length ? notice("conflict", "alert", `<strong>${plural(own.length, "conflict")}</strong> <span>Both versions are kept until you pick one.</span>`, '<a class="btn btn-ghost" href="#conflicts">Resolve</a>') : ""}
    ${folder.errors > 0 && errors ? section("Failed files", plural(folder.errors, "file"), table(errorRows(errors))) : ""}
    ${section(
      "Shared with",
      folder.shares.length ? plural(folder.shares.length + 1, "device") : "not shared yet",
      table([self, ...folder.shares.map((share) => shareRow(share, folder, devices))]),
      shareButton,
    )}
    ${repos.length ? section("Repositories", String(repos.length), table(repos.map((repo) => repoRow(repo, folder.id))) + gitOffNotes(folder, devices)) : ""}
    ${section(
      "Recent activity",
      "this session",
      rows.length
        ? table(rows.slice(0, 10).map((row) => activityRow(row)))
        : emptyState("No files sent or received this session."),
    )}
    <div class="note">${icon("branch")}<p>${gitNote(info)}</p></div>
    <div class="maintenance"><p>Folder records from other devices look wrong?</p><button class="btn btn-ghost" data-action="clear-vouches" data-folder-id="${e(folder.id)}" data-folder-name="${e(folder.name)}" type="button">Clear vouches</button></div>
  </div>`;
}

function gitOffNotes(folder, devices) {
  return devices
    .filter((device) => device.git === false)
    .filter((device) => folder.shares.some((share) => share.id === device.id))
    .map((device) =>
      notice(
        "muted",
        "alert",
        `<span><strong>${e(device.name)}</strong> gets the files but not the commits or branches. It needs git 2.48 or newer and an up-to-date Synche. Restart Synche there after installing git.</span>`,
      ),
    )
    .join("");
}

function gitNote(info) {
  if (info && !info.git.supported) {
    const found = info.git.version ? `This device has git ${e(info.git.version)}. ` : info.git.reason ? `Reason: ${e(info.git.reason)}. ` : "";
    return `<strong>Git sync is off on this device.</strong> ${found}Syncing commits and branches needs git 2.48 or newer. Restart Synche after installing it. Files still sync and .git/ is left alone.`;
  }
  return "<strong>Git aware.</strong> .gitignore rules apply. Commits and branches sync through git, and .git/ is never copied.";
}

function aheadBehind(ahead, behind) {
  return `<span class="mono ahead-behind" role="img" aria-label="${Number(ahead)} ahead, ${Number(behind)} behind" title="ahead, behind">${icon("arrow-up")}${e(ahead)}${icon("arrow-down")}${e(behind)}</span>`;
}

function repoLine(tone, label, side) {
  return `<div class="repo-line" data-tone="${tone}"><span>${label}</span>${side}</div>`;
}

function worktreeLine(worktree, folderId) {
  const local = worktree.state === "local";
  const toggle =
    local || worktree.state === "synced"
      ? `<button class="btn btn-ghost" data-action="toggle-worktree-local" data-folder-id="${e(folderId)}" data-worktree-path="${e(worktree.path)}" data-worktree-local="${local ? "false" : "true"}" type="button">${local ? "Publish" : "Local only"}</button>`
      : "";
  const notes = [worktree.state, worktree.head, worktree.note].filter(Boolean).join(" · ");
  return repoLine(
    "plain",
    `worktree <code>${e(worktree.path)}</code> ${e(notes)}`,
    toggle,
  );
}

function repoRow(repo, folderId) {
  const lines = [
    ...(repo.diverged || []).map((row) =>
      repoLine(
        "conflict",
        `<code>${e(row.branch)}</code> diverged from ${e(nameOrShort(row.name, row.device))}`,
        aheadBehind(row.ahead, row.behind),
      ),
    ),
    ...(repo.peers || []).map((row) =>
      repoLine("plain", e(nameOrShort(row.name, row.device)), aheadBehind(row.ahead, row.behind)),
    ),
    ...(repo.worktrees || []).map((row) => worktreeLine(row, folderId)),
  ];
  return `<div class="table-row repo-row">
    ${icon("branch")}
    <span class="mono grow">${e(repo.path === "." ? "folder root" : repo.path)}</span>
    <span class="mono cell-note">${e(repo.head ?? "")}</span>
    <span class="status">${repo.dirty === true ? "uncommitted changes" : repo.dirty === false ? "clean" : ""}</span>
    ${lines.length ? `<div class="repo-lines">${lines.join("")}</div>` : ""}
  </div>`;
}

export function deviceList({ devices, pending, nearby, info, selected }) {
  const self = listLink({
    href: "devices/self",
    iconName: "laptop",
    name: info?.device_name ?? "This device",
    meta: status("sync", "this device"),
    side: "",
    selected: selected === "self",
  });
  const paired = devices.map((device) =>
    listLink({
      href: `devices/${device.id}`,
      iconName: "laptop",
      name: device.name,
      meta: deviceStatus(device),
      side: device.connected && device.path !== "last-success" ? device.path : "",
      selected: device.id === selected,
    }),
  );
  const waiting = pending.map(pendingRow);
  const near = nearby.map(nearbyRow);
  return [
    waiting.length ? listGroup("Pairing requests", waiting) : "",
    self,
    paired.join(""),
    listGroup("Nearby, not paired", near),
    near.length ? "" : hint("No unpaired devices found on the local network.", info.warnings),
  ].join("");
}

function factRow(label, value, mono = false) {
  return `<div class="table-row fact-row"><span class="fact-label">${e(label)}</span><span class="grow${mono ? " mono" : ""}">${e(value)}</span></div>`;
}

function idBlock(id, note) {
  return section(
    "Device id",
    note,
    `<div class="table"><div class="table-row"><span class="mono grow id-text">${e(id)}</span><button class="btn btn-ghost" data-action="copy-id" data-copy="${e(id)}" type="button">${icon("copy")}Copy</button></div></div>`,
  );
}

export function selfDetail(info, settings) {
  return `${detailHead({
    back: "devices",
    tile: "laptop",
    title: info.device_name,
    subtitle: info.addr ?? shortId(info.device),
    actions: "",
  })}
  <div class="detail-body">
    ${idBlock(info.device, "paste it on another device to pair")}
    ${section(
      "This device",
      "",
      table([
        factRow("Home path", settings?.home_path ?? "", true),
        factRow("Sync port", (info.sync_ports || []).join(", "), true),
        factRow("Version", info.version, true),
        factRow("Git", info.git.supported ? info.git.version || "available" : "not available, files only"),
      ]),
    )}
  </div>`;
}

const PATH_TEXT = {
  lan: "Local network",
  tailscale: "Tailscale",
  static: "Static address",
  "last-success": "Last known address",
};

export function deviceDetail({ device, folders, conflicts, devices }) {
  const online = onlineSet(devices);
  const shared = ownFolders(folders).filter((folder) =>
    folder.shares.some((share) => share.id === device.id),
  );
  const rows = shared.map((folder) => {
    const { tone, text } = folderStatus(folder, conflicts, online);
    return `<a class="table-row" href="#folders/${e(folder.id)}">${icon("folder")}<strong class="grow">${e(folder.name)}</strong>${status(tone, text)}</a>`;
  });
  return `${detailHead({
    back: "devices",
    tile: "laptop",
    title: device.name,
    subtitle: device.addr ?? shortId(device.id),
    actions: `<button class="btn btn-danger-soft" data-action="revoke-device" data-device-id="${e(device.id)}" data-device-name="${e(device.name)}" type="button">${icon("x")}Revoke</button>`,
  })}
  <div class="detail-body">
    ${device.error ? notice("danger", "alert", e(device.error)) : ""}
    ${device.awaiting_accept ? notice("muted", "laptop", `Open Synche on ${e(device.name)} and accept the pairing request there.`) : ""}
    ${section(
      "Connection",
      "",
      table([
        `<div class="table-row fact-row"><span class="fact-label">Status</span><span class="grow">${deviceStatus({ ...device, error: null })}</span></div>`,
        factRow("Address", device.addr ?? "unknown", true),
        ...(device.path ? [factRow("Found through", PATH_TEXT[device.path] ?? device.path)] : []),
      ]),
    )}
    ${section(
      "Shared folders",
      shared.length ? String(shared.length) : "",
      rows.length ? table(rows) : emptyState("No folders shared with this device. Share one from its folder page."),
    )}
    ${idBlock(device.id, "")}
  </div>`;
}

export function conflictView(conflicts) {
  if (!conflicts.length) {
    return emptyState(
      "No conflicts. When two devices change the same file at the same time, both copies are kept here.",
    );
  }
  const groups = new Map();
  for (const row of conflicts) {
    const group = groups.get(row.folder_id) ?? { name: row.folder, rows: [] };
    group.rows.push(row);
    groups.set(row.folder_id, group);
  }
  return [...groups.values()]
    .map((group) =>
      section(group.name, plural(group.rows.length, "conflict"), table(group.rows.map(conflictRow))),
    )
    .join("");
}

function conflictRow(conflict) {
  const button = (kind, action, label) =>
    `<button class="btn ${kind}" data-action="resolve-conflict" data-resolve="${action}" data-folder-id="${e(conflict.folder_id)}" data-conflict="${e(conflict.copy_path)}" type="button">${label}</button>`;
  return `<div class="table-row conflict-row">
    ${icon("alert")}
    <div class="grow"><strong class="mono">${e(conflict.origin_path)}</strong><span class="mono">copy: ${e(basename(conflict.copy_path))}</span></div>
    <div class="row-actions">${button("btn-ghost", "keep-mine", "Keep current")}${button("btn-primary", "keep-theirs", "Use this copy")}</div>
  </div>`;
}

export function activityView(folders) {
  const rows = folders
    .flatMap((folder) => activityRows(folder).map((row) => ({ row, name: folder.name })))
    .sort((a, b) => Number(b.row.live ?? 0) - Number(a.row.live ?? 0) || b.row.at - a.row.at);
  return rows.length
    ? table(rows.map(({ row, name }) => activityRow(row, name)))
    : emptyState("No files sent or received this session.");
}

export function warningRows(warnings) {
  return warnings.map((row) => `<p class="form-note">${e(row)}</p>`).join("");
}

export function settingsDeviceRows(info) {
  return `
    <div><dt>Name</dt><dd>${e(info.device_name)}</dd></div>
    <div><dt>Version</dt><dd>${e(info.version)}</dd></div>
    <div><dt>HTTP port</dt><dd class="mono">${e(info.http_port)}</dd></div>
    <div><dt>Sync port</dt><dd class="mono">${e((info.sync_ports || []).join(", "))}</dd></div>`;
}
