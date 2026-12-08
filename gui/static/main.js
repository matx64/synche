import { clearInlineError, requestApi, showToast } from './api_feedback.js';
import {
  conflictRow,
  deviceRow,
  errorBlock,
  escapeHtml,
  folderCard,
  nearbyRow,
  offerRow,
  pendingRow,
  repoGroup,
  settingsDeviceRows,
  shortId,
} from './views.js';

const VIEWS = ['overview', 'devices', 'folders', 'repos', 'conflicts', 'settings'];
const THEME_KEY = 'synche-theme';

const cache = {
  info: null,
  devices: [],
  pending: [],
  nearby: [],
  folders: [],
  offers: [],
  conflicts: [],
  settings: null,
};

function currentView() {
  const name = window.location.hash.replace(/^#/, '');
  return VIEWS.includes(name) ? name : 'overview';
}

function showView(name) {
  for (const view of VIEWS) {
    const section = document.getElementById(`view-${view}`);
    if (section) section.hidden = view !== name;
    const tab = document.querySelector(`.app-nav a[href="#${view}"]`);
    if (tab) {
      if (view === name) {
        tab.setAttribute('aria-current', 'page');
      } else {
        tab.removeAttribute('aria-current');
      }
    }
  }
  window.scrollTo(0, 0);
}

function applyTheme(choice) {
  if (choice === 'light' || choice === 'dark') {
    document.documentElement.dataset.theme = choice;
  } else {
    delete document.documentElement.dataset.theme;
  }
  document
    .querySelectorAll('#theme-toggle [data-theme-choice]')
    .forEach((btn) => {
      btn.setAttribute('aria-pressed', String(btn.dataset.themeChoice === choice));
    });
}

function savedTheme() {
  try {
    const stored = localStorage.getItem(THEME_KEY);
    if (stored === 'light' || stored === 'dark') {
      return stored;
    }
  } catch (err) {}
  return 'system';
}

async function copyOwnId() {
  const id = cache.info ? cache.info.device : '';
  if (!id) return;
  try {
    await navigator.clipboard.writeText(id);
    showToast('Device id copied.');
  } catch (err) {
    showToast('Copy failed. Select the id and copy it manually.');
  }
}

function renderList(containerId, items, buildRow) {
  const container = document.getElementById(containerId);
  if (!container) return;
  const itemsEl = container.querySelector('.list-items');
  const emptyEl = container.querySelector('.empty-state');
  if (itemsEl) itemsEl.innerHTML = items.map(buildRow).join('');
  if (emptyEl) emptyEl.hidden = items.length > 0;
}

async function jsonOf(result) {
  try {
    return await result.response.json();
  } catch (err) {
    console.error('Could not read the Synche response:', err);
    showToast('Could not read Synche response.');
    return null;
  }
}

function renderOverview() {
  const info = cache.info;
  if (info) {
    document.getElementById('overview-name').textContent =
      info.device_name || 'This device';
    document.getElementById('overview-id').textContent = info.device_short || '';
    document.getElementById('own-id').textContent = info.device || '';
    document.getElementById('overview-version').textContent =
      `Version ${info.version}`;

    const git = document.getElementById('overview-git');
    git.classList.remove('git-missing');
    if (info.git && info.git.supported) {
      git.textContent = `git ${info.git.version || 'available'}. Repositories sync between devices.`;
    } else {
      git.textContent = 'git is not available. Folders sync files only.';
      git.classList.add('git-missing');
    }

    const warnings = document.getElementById('overview-warnings');
    const rows = info.warnings || [];
    warnings.hidden = rows.length === 0;
    warnings.innerHTML = rows
      .map((row) => `<p class="notice">${escapeHtml(row)}</p>`)
      .join('');
  }

  const online = cache.devices.filter((device) => device.connected).length;
  document.getElementById('stat-devices').textContent = String(online);
  document.getElementById('stat-folders').textContent = String(cache.folders.length);
  document.getElementById('stat-conflicts').textContent = String(cache.conflicts.length);
}

function renderDevices() {
  renderList('device-list', cache.devices, deviceRow);
  renderList('pending-list', cache.pending, pendingRow);
  renderList('nearby-list', cache.nearby, nearbyRow);
}

function renderOffers() {
  renderList('offer-list', cache.offers, offerRow);
}

function renderFolders() {
  const container = document.getElementById('folder-list');
  if (!container) return;
  const active = document.activeElement;
  if (
    active &&
    container.contains(active) &&
    (active.closest('form') || active.tagName === 'SELECT')
  ) {
    return;
  }
  const itemsEl = container.querySelector('.list-items');
  const emptyEl = container.querySelector('.empty-state');
  const open = new Set();
  itemsEl
    .querySelectorAll('details.folder-item[open]')
    .forEach((el) => open.add(el.dataset.folderId));
  itemsEl.innerHTML = cache.folders
    .map((folder) => folderCard(folder, shareCandidates(folder), cache.devices.length > 0))
    .join('');
  for (const folder of cache.folders) {
    if (!open.has(String(folder.id))) continue;
    const el = itemsEl.querySelector(`details[data-folder-id="${folder.id}"]`);
    if (el) el.open = true;
  }
  if (emptyEl) emptyEl.hidden = cache.folders.length > 0;
}

function shareCandidates(folder) {
  const shared = new Set((folder.shares || []).map((share) => share.id));
  return cache.devices.filter((device) => !shared.has(device.id));
}

function renderRepos() {
  const groups = document.getElementById('repo-groups');
  const empty = document.getElementById('repos-empty');
  if (!groups || !empty) return;
  groups.innerHTML = cache.folders.map(repoGroup).join('');
  empty.hidden = cache.folders.some(
    (folder) => (folder.repos || []).length > 0,
  );
}

function renderConflicts() {
  renderList('conflict-list', cache.conflicts, conflictRow);
}

function renderSettingsDevice() {
  const dl = document.getElementById('settings-device');
  if (dl) dl.innerHTML = settingsDeviceRows(cache.info);
}

function fillSettingsForm() {
  const settings = cache.settings;
  if (!settings) return;
  const homeForm = document.getElementById('home-form');
  homeForm.elements['home-path'].value = settings.home_path;
  const networkForm = document.getElementById('network-form');
  networkForm.elements['relays'].value = settings.relays;
  networkForm.elements['lan-discovery'].checked =
    settings.lan_discovery === true;
  networkForm.elements['tailscale-approve'].checked =
    settings.tailscale_auto_approve === true;
}

export async function refreshInfo() {
  const result = await requestApi('/api/info', {}, {
    statusMessages: { 500: 'Could not load device info.' },
  });
  if (!result.ok) return;
  const info = await jsonOf(result);
  if (!info) return;
  cache.info = info;
  renderOverview();
  renderSettingsDevice();
}

export async function refreshDevices() {
  const result = await requestApi('/api/devices', {}, {
    statusMessages: { 500: 'Could not load devices.' },
  });
  if (!result.ok) return;
  const data = await jsonOf(result);
  if (!data) return;
  cache.devices = data.devices || [];
  cache.pending = data.pending || [];
  cache.nearby = data.nearby || [];
  renderDevices();
  renderFolders();
  renderOverview();
}

export async function refreshFolders() {
  const result = await requestApi('/api/folders', {}, {
    statusMessages: { 500: 'Could not load folders.' },
  });
  if (!result.ok) return;
  const data = await jsonOf(result);
  if (!data) return;
  cache.folders = data.folders || [];
  cache.offers = data.offers || [];
  renderOffers();
  renderFolders();
  renderRepos();
  renderOverview();
}

export async function refreshConflicts() {
  const result = await requestApi('/api/conflicts', {}, {
    statusMessages: { 500: 'Could not load conflicts.' },
  });
  if (!result.ok) return;
  const data = await jsonOf(result);
  if (!data) return;
  cache.conflicts = data.conflicts || [];
  renderConflicts();
  renderOverview();
}

export async function refreshSettings() {
  const result = await requestApi('/api/settings', {}, {
    statusMessages: { 500: 'Could not load settings.' },
  });
  if (!result.ok) return;
  const settings = await jsonOf(result);
  if (!settings) return;
  cache.settings = settings;
  fillSettingsForm();
}

async function loadFolderErrors(folderId) {
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(folderId)}/errors`,
    {},
    {
      statusMessages: {
        404: 'This folder is gone.',
        500: 'Could not load errors.',
      },
    },
  );
  const block = document.querySelector(`[data-errors-for="${folderId}"]`);
  if (!block) return;
  if (!result.ok) {
    block.innerHTML = '<p class="muted">Could not load errors.</p>';
    return;
  }
  const data = await jsonOf(result);
  if (!data) return;
  const current = document.querySelector(`[data-errors-for="${folderId}"]`);
  if (current) current.innerHTML = errorBlock(data);
}

async function submitPair(form) {
  const id = form.elements['device-id'].value.trim();
  const name = form.elements['device-name'].value.trim();
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    '/api/devices',
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id, name: name || undefined }),
    },
    {
      expectedStatus: 200,
      inlineError: document.getElementById('pair-error'),
      statusMessages: {
        400: 'Enter a valid device id.',
        500: 'Could not pair the device.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    form.reset();
    showToast('Device paired.');
    await refreshDevices();
  }
}

async function submitAddFolder(form) {
  const name = String(form.elements['name'].value ?? '').trim();
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    '/api/folders',
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name }),
    },
    {
      expectedStatus: 201,
      inlineError: document.getElementById('add-folder-error'),
      statusMessages: {
        400: 'Choose a single folder name that does not start with a dot.',
        500: 'Could not create the folder.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    form.closest('dialog').close();
    form.reset();
    showToast('Folder added.');
    await refreshFolders();
  }
}

async function submitShare(form) {
  const folderId = form.dataset.folderId;
  const device = form.elements['device'].value;
  if (!folderId || !device) return;
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(folderId)}/share`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ device }),
    },
    {
      expectedStatus: 204,
      statusMessages: {
        400: 'Pick a paired device to share with.',
        404: 'This folder is gone.',
        500: 'Could not share the folder.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    await refreshFolders();
  }
}

async function submitHome(form) {
  const homePath = String(form.elements['home-path'].value ?? '').trim();
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    '/api/settings',
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ home_path: homePath }),
    },
    {
      expectedStatus: 200,
      inlineError: document.getElementById('home-error'),
      statusMessages: {
        400: 'Choose an existing directory path.',
        500: 'Could not change the home path.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    showToast('Home path saved. Folder syncing restarts under it.');
    await refreshFolders();
  }
}

async function submitNetwork(form) {
  if (!cache.settings) return;
  const body = {};
  const relays = form.elements['relays'].value.trim();
  if (relays !== cache.settings.relays) body.relays = relays;
  const lanDiscovery = form.elements['lan-discovery'].checked;
  if (lanDiscovery !== (cache.settings.lan_discovery === true)) {
    body.lan_discovery = lanDiscovery;
  }
  const autoApprove = form.elements['tailscale-approve'].checked;
  if (autoApprove !== (cache.settings.tailscale_auto_approve === true)) {
    body.tailscale_auto_approve = autoApprove;
  }
  if (Object.keys(body).length === 0) return;
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    '/api/settings',
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    },
    {
      expectedStatus: 200,
      inlineError: document.getElementById('network-error'),
      statusMessages: {
        400: 'Enter off, n0, or a relay URL for relays.',
        500: 'Could not save the network settings.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    const data = await jsonOf(result);
    if (!data) return;
    const note = document.getElementById('network-note');
    note.hidden = !data.restart_required;
    note.textContent = data.restart_required
      ? 'Restart Synche to apply the network changes.'
      : '';
    showToast('Network settings saved.');
  }
}

let offerState = null;

function openOfferDialog(ds) {
  offerState = {
    folderId: ds.folderId,
    name: ds.offerName,
    merging: false,
  };
  document.getElementById('offer-text').textContent =
    `Accept folder "${ds.offerName}" offered by ${shortId(ds.offerFrom)}?`;
  const form = document.getElementById('offer-form');
  form.elements['name'].value = ds.offerName;
  const note = document.getElementById('offer-note');
  note.hidden = true;
  note.textContent = '';
  document.getElementById('offer-confirm').textContent = 'Accept offer';
  clearInlineError(document.getElementById('offer-error'));
  document.getElementById('offer-dialog').showModal();
}

async function submitOffer(form) {
  if (!offerState) return;
  const name = String(form.elements['name'].value ?? '').trim();
  const body = { name };
  if (offerState.merging) body.merge_existing = true;
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(offerState.folderId)}/accept`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    },
    {
      expectedStatus: [204, 409],
      inlineError: document.getElementById('offer-error'),
      statusMessages: {
        400: 'Enter a folder name that does not start with a dot.',
        500: 'Could not accept the offer.',
      },
    },
  );
  submitBtn.disabled = false;
  if (!result.ok) return;
  if (result.status === 409) {
    offerState.merging = true;
    const note = document.getElementById('offer-note');
    note.hidden = false;
    note.textContent =
      'The target directory exists. Confirm to merge into it.';
    document.getElementById('offer-confirm').textContent = 'Merge into it';
    return;
  }
  form.closest('dialog').close();
  offerState = null;
  showToast('Folder accepted.');
  await refreshFolders();
}

let confirmRun = null;

function openConfirm({ title, text, label, run }) {
  document.getElementById('confirm-title').textContent = title;
  document.getElementById('confirm-text').textContent = text;
  document.getElementById('confirm-accept').textContent = label;
  clearInlineError(document.getElementById('confirm-error'));
  confirmRun = run;
  document.getElementById('confirm-dialog').showModal();
}

async function deleteDevice(id) {
  const result = await requestApi(
    `/api/devices/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
    {
      expectedStatus: 200,
      inlineError: document.getElementById('confirm-error'),
      statusMessages: {
        400: 'This device id is not valid.',
        404: 'This device is not paired.',
        500: 'Could not revoke the device.',
      },
    },
  );
  if (!result.ok) return false;
  showToast('Device revoked.');
  await refreshDevices();
  return true;
}

async function deleteFolder(id) {
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
    {
      expectedStatus: 204,
      inlineError: document.getElementById('confirm-error'),
      statusMessages: {
        400: 'This folder id is not valid.',
        404: 'This folder is already gone.',
        500: 'Could not stop syncing this folder.',
      },
    },
  );
  if (!result.ok) return false;
  showToast('Folder removed from syncing.');
  await refreshFolders();
  return true;
}

async function clearVouches(id) {
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(id)}/vouches/clear`,
    { method: 'POST' },
    {
      expectedStatus: 200,
      inlineError: document.getElementById('confirm-error'),
      statusMessages: {
        400: 'This folder id is not valid.',
        404: 'This folder is already gone.',
        500: 'Could not clear the vouches.',
      },
    },
  );
  if (!result.ok) return false;
  const data = await jsonOf(result);
  if (data) {
    showToast(data.removed === 1 ? 'Cleared 1 vouch.' : `Cleared ${data.removed} vouches.`);
  }
  return true;
}

async function runAction(btn) {
  const ds = btn.dataset;
  switch (ds.action) {
    case 'open-add-folder': {
      const form = document.getElementById('add-folder-form');
      form.reset();
      clearInlineError(document.getElementById('add-folder-error'));
      document.getElementById('add-folder-dialog').showModal();
      break;
    }
    case 'copy-own-id':
      await copyOwnId();
      break;
    case 'revoke-device':
      openConfirm({
        title: 'Revoke device',
        text: `Stop trusting ${ds.deviceName}? Sessions close and folder shares end. Files already synced stay.`,
        label: 'Revoke',
        run: () => deleteDevice(ds.deviceId),
      });
      break;
    case 'accept-device': {
      btn.disabled = true;
      const result = await requestApi(
        `/api/devices/${encodeURIComponent(ds.deviceId)}/accept`,
        { method: 'POST' },
        {
          expectedStatus: 200,
          statusMessages: {
            400: 'This device id is not valid.',
            404: 'No pairing request is waiting for this device.',
            500: 'Could not accept the device.',
          },
        },
      );
      if (result.ok) {
        showToast('Device paired.');
      }
      await refreshDevices();
      break;
    }
    case 'reject-device': {
      btn.disabled = true;
      await requestApi(
        `/api/devices/${encodeURIComponent(ds.deviceId)}/reject`,
        { method: 'POST' },
        {
          expectedStatus: 200,
          statusMessages: {
            400: 'This device id is not valid.',
            404: 'No pairing request is waiting for this device.',
            500: 'Could not reject the device.',
          },
        },
      );
      await refreshDevices();
      break;
    }
    case 'pair-nearby': {
      btn.disabled = true;
      const result = await requestApi(
        '/api/devices',
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ id: ds.deviceId, name: ds.deviceName }),
        },
        {
          expectedStatus: 200,
          statusMessages: {
            400: 'This device id is not valid.',
            500: 'Could not pair the device.',
          },
        },
      );
      if (result.ok) {
        showToast('Device paired.');
      }
      await refreshDevices();
      break;
    }
    case 'rescan-folder': {
      btn.disabled = true;
      const result = await requestApi(
        `/api/folders/${encodeURIComponent(ds.folderId)}/rescan`,
        { method: 'POST' },
        {
          expectedStatus: 204,
          statusMessages: {
            404: 'This folder is gone.',
            409: 'The folder actor is not running.',
            500: 'Could not start the rescan.',
          },
        },
      );
      btn.disabled = false;
      if (result.ok) {
        showToast('Rescan started.');
      }
      break;
    }
    case 'adopt-folder': {
      btn.disabled = true;
      const result = await requestApi(
        `/api/folders/${encodeURIComponent(ds.folderId)}/adopt`,
        { method: 'POST' },
        {
          expectedStatus: 204,
          statusMessages: {
            404: 'This folder is gone.',
            409: 'The folder actor is not running.',
            500: 'Could not re-adopt the folder.',
          },
        },
      );
      btn.disabled = false;
      if (result.ok) {
        showToast('Folder re-adopted. A scan runs now.');
        await refreshFolders();
      }
      break;
    }
    case 'remove-folder':
      openConfirm({
        title: 'Stop syncing folder',
        text: `Stop syncing ${ds.folderName}? The folder is removed from Synche; files on disk are not deleted.`,
        label: 'Stop syncing',
        run: () => deleteFolder(ds.folderId),
      });
      break;
    case 'clear-vouches':
      openConfirm({
        title: 'Clear vouches',
        text: `Forget the vouches kept for ${ds.folderName}? Devices sharing this folder re-send them on their next folder handshake.`,
        label: 'Clear',
        run: () => clearVouches(ds.folderId),
      });
      break;
    case 'unshare-folder': {
      btn.disabled = true;
      const result = await requestApi(
        `/api/folders/${encodeURIComponent(ds.folderId)}/unshare`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ device: ds.deviceId }),
        },
        {
          expectedStatus: 204,
          statusMessages: {
            400: 'This device is not paired.',
            404: 'This folder is gone.',
            500: 'Could not stop sharing.',
          },
        },
      );
      btn.disabled = false;
      if (result.ok) {
        await refreshFolders();
      }
      break;
    }
    case 'resolve-conflict': {
      btn.disabled = true;
      const result = await requestApi(
        '/api/conflicts/resolve',
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            folder_id: ds.folderId,
            copy_path: ds.conflict,
            action: ds.resolve,
          }),
        },
        {
          expectedStatus: 204,
          statusMessages: {
            400: 'This conflict cannot be resolved.',
            404: 'This conflict has already been resolved.',
            500: 'Could not resolve the conflict.',
          },
        },
      );
      btn.disabled = false;
      if (result.ok) {
        showToast('Conflict resolved.');
        await refreshConflicts();
      }
      break;
    }
    case 'toggle-worktree-local': {
      btn.disabled = true;
      const local = ds.worktreeLocal === 'true';
      const result = await requestApi(
        `/api/folders/${encodeURIComponent(ds.folderId)}/worktrees/local`,
        {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ path: ds.worktreePath, local }),
        },
        {
          expectedStatus: 200,
          statusMessages: {
            400: 'This worktree cannot change.',
            404: 'This folder is gone.',
            500: 'Could not update the worktree.',
          },
        },
      );
      btn.disabled = false;
      if (result.ok) {
        await refreshFolders();
      }
      break;
    }
    case 'accept-offer':
      openOfferDialog(ds);
      break;
    default:
      break;
  }
}

document.addEventListener('click', (event) => {
  const closeBtn = event.target.closest('[data-action="close-dialog"]');
  if (closeBtn) {
    closeBtn.closest('dialog')?.close();
    return;
  }
  const btn = event.target.closest('button[data-action]');
  if (btn) {
    runAction(btn).catch((err) => console.error('Action failed:', err));
  }
});

document.addEventListener('submit', (event) => {
  const form = event.target;
  if (form.id === 'pair-form') {
    event.preventDefault();
    submitPair(form);
  } else if (form.id === 'add-folder-form') {
    event.preventDefault();
    submitAddFolder(form);
  } else if (form.matches('[data-share-form]')) {
    event.preventDefault();
    submitShare(form);
  } else if (form.id === 'home-form') {
    event.preventDefault();
    submitHome(form);
  } else if (form.id === 'network-form') {
    event.preventDefault();
    submitNetwork(form);
  } else if (form.id === 'offer-form') {
    event.preventDefault();
    submitOffer(form);
  }
});

document
  .getElementById('confirm-accept')
  .addEventListener('click', async () => {
    if (!confirmRun) return;
    const btn = document.getElementById('confirm-accept');
    btn.disabled = true;
    const done = await confirmRun();
    btn.disabled = false;
    if (done) {
      confirmRun = null;
      document.getElementById('confirm-dialog').close();
    }
  });

document
  .getElementById('folder-list')
  .addEventListener(
    'toggle',
    (event) => {
      if (event.target.open && event.target.dataset.folderId) {
        loadFolderErrors(event.target.dataset.folderId);
      }
    },
    true,
  );

document.getElementById('theme-toggle').addEventListener('click', (event) => {
  const btn = event.target.closest('[data-theme-choice]');
  if (!btn) return;
  const choice = btn.dataset.themeChoice;
  applyTheme(choice);
  try {
    localStorage.setItem(THEME_KEY, choice);
  } catch (err) {}
});

window.addEventListener('hashchange', () => showView(currentView()));

applyTheme(savedTheme());
showView(currentView());

async function init() {
  await refreshInfo();
  await refreshDevices();
  await refreshFolders();
  await refreshConflicts();
  await refreshSettings();
}

init().catch((err) => console.error('Startup failed:', err));
