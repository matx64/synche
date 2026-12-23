import { SIGN_IN_NEEDED, clearInlineError, requestApi, showToast } from './api_feedback.js';
import {
  activityView,
  conflictView,
  deviceDetail,
  deviceList,
  escapeHtml,
  folderDetail,
  folderList,
  folderStatus,
  onlineSet,
  plural,
  selfDetail,
  settingsDeviceRows,
  warningRows,
} from './views.js';

const VIEWS = ['folders', 'devices', 'conflicts', 'activity', 'settings'];
const THEME_KEY = 'synche-theme';
const CLOCK_TICK_MS = 30_000;
const SIGN_IN_POLL_MS = 1000;

const cache = {
  info: null,
  devices: [],
  pending: [],
  nearby: [],
  folders: null,
  offers: [],
  conflicts: [],
  settings: null,
  errors: new Map(),
};

const byId = (id) => document.getElementById(id);

function route() {
  const [name, item = ''] = window.location.hash.replace(/^#/, '').split('/');
  return VIEWS.includes(name) ? { view: name, item } : { view: 'folders', item: '' };
}

function showView() {
  const { view } = route();
  for (const name of VIEWS) {
    byId(`view-${name}`).hidden = name !== view;
    const link = document.querySelector(`.sidebar a[href="#${name}"]`);
    if (name === view) {
      link.setAttribute('aria-current', 'page');
    } else {
      link.removeAttribute('aria-current');
    }
  }
  window.scrollTo(0, 0);
  document.querySelectorAll('.pane-detail').forEach((el) => el.scrollTo(0, 0));
  render();
  loadFolderErrors();
}

function selected(items, view) {
  const current = route();
  const item = current.view === view ? current.item : '';
  const found = items.find((row) => row.id === item);
  byId(`view-${view}`).dataset.open = String(found !== undefined);
  return found ?? items[0] ?? null;
}

const rendered = new WeakMap();

function setHtml(el, html) {
  if (rendered.get(el) === html) return;
  const active = el.contains(document.activeElement) ? document.activeElement : null;
  const key = active && focusKey(active);
  el.innerHTML = html;
  rendered.set(el, html);
  if (!key) return;
  [...el.querySelectorAll('a, button')]
    .find((candidate) => focusKey(candidate) === key)
    ?.focus({ preventScroll: true });
}

function focusKey(el) {
  return JSON.stringify([el.getAttribute('href'), { ...el.dataset }]);
}

function setCount(view, count, tone) {
  const el = byId(`count-${view}`);
  el.textContent = String(count);
  el.dataset.tone = tone;
  el.hidden = count === 0 && tone !== 'sync';
}

function render() {
  if (!cache.info || !cache.folders) return;
  renderSidebar();
  renderFolders();
  renderDevices();
  setHtml(byId('conflict-list'), conflictView(cache.conflicts));
  setHtml(byId('activity-list'), activityView(cache.folders));
}

function overallStatus(onlineIds) {
  const folders = cache.folders;
  const online = onlineIds.size;
  const receiving = folders.reduce(
    (sum, folder) => sum + (folderStatus(folder, cache.conflicts, onlineIds).receiving ?? 0),
    0,
  );
  const stopped = folders.filter((folder) => /^(paused|error)/.test(folder.state)).length;
  const failed = folders.reduce((sum, folder) => sum + folder.errors, 0);
  if (stopped > 0) return ['danger', `${plural(stopped, 'folder')} stopped`];
  if (receiving > 0) return ['sync', `Syncing ${plural(receiving, 'file')}`];
  if (failed > 0) return ['danger', plural(failed, 'failed file')];
  if (cache.devices.length === 0) return ['muted', 'No paired devices'];
  if (online === 0) return ['muted', 'Offline'];
  const waiting = folders.reduce((sum, folder) => sum + folder.pending, 0);
  if (waiting > 0) return ['muted', `Waiting for ${plural(waiting, 'file')}`];
  return ['sync', 'Up to date'];
}

function renderSidebar() {
  const { info, settings } = cache;
  const onlineIds = onlineSet(cache.devices);
  const online = onlineIds.size;
  const [tone, text] = overallStatus(onlineIds);
  byId('sync-status').dataset.tone = tone;
  byId('sync-status-text').textContent = text;
  byId('sync-status-peers').textContent = cache.devices.length
    ? `${plural(online, 'peer')} online`
    : 'Pair one to start';
  setCount('folders', cache.folders.length, 'plain');
  setCount('devices', cache.devices.length, cache.pending.length ? 'sync' : 'plain');
  setCount('conflicts', cache.conflicts.length, 'conflict');
  byId('own-name').textContent = info.device_name;
  byId('own-addr').textContent = info.addr ?? '';
  byId('own-home').textContent = settings ? settings.home_text : '';
  byId('own-version').textContent = `v${info.version}`;
}

function renderFolders() {
  const folder = selected(cache.folders, 'folders');
  setHtml(byId('folder-list'), folderList({ ...cache, selected: folder?.id }));
  setHtml(
    byId('folder-detail'),
    folder
      ? folderDetail({ ...cache, folder, errors: cache.errors.get(folder.id) })
      : '<div class="detail-body"><p class="empty-state">Add a folder to see its devices and activity here.</p></div>',
  );
}

function renderDevices() {
  const self = { id: 'self' };
  const device = selected([self, ...cache.devices], 'devices');
  setHtml(byId('device-list'), deviceList({ ...cache, selected: device.id }));
  setHtml(
    byId('device-detail'),
    device === self
      ? selfDetail(cache.info, cache.settings)
      : deviceDetail({ ...cache, device }),
  );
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

function saveTheme(choice) {
  applyTheme(choice);
  try {
    localStorage.setItem(THEME_KEY, choice);
  } catch (err) {}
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

function shownTheme() {
  const forced = document.documentElement.dataset.theme;
  if (forced) return forced;
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

async function copyId(id) {
  try {
    await navigator.clipboard.writeText(id);
    showToast('Device id copied.');
  } catch (err) {
    showToast('Copy failed. Select the id and copy it manually.');
  }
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

function fillSettingsForm() {
  const settings = cache.settings;
  if (!settings) return;
  const homeForm = byId('home-form');
  homeForm.elements['home-path'].value = settings.home_path;
  const networkForm = byId('network-form');
  networkForm.elements['relays'].value = settings.relays;
  networkForm.elements['lan-discovery'].checked =
    settings.lan_discovery === true;
  networkForm.elements['tailscale-approve'].checked =
    settings.tailscale_auto_approve === true;
}

function coalesced(load) {
  let running = null;
  let again = false;
  return () => {
    if (running) {
      again = true;
      return running;
    }
    running = (async () => {
      try {
        do {
          again = false;
          await load();
        } while (again);
      } finally {
        running = null;
      }
    })();
    return running;
  };
}

function loader(url, failure, store) {
  return coalesced(async () => {
    const result = await requestApi(url, {}, { statusMessages: { 500: failure } });
    if (!result.ok) return;
    const data = await jsonOf(result);
    if (!data) return;
    store(data);
    render();
  });
}

export const refreshInfo = loader('/api/info', 'Could not load device info.', (data) => {
  cache.info = data;
  showSignedIn(data.signed_in);
  byId('settings-device').innerHTML = settingsDeviceRows(data);
  const warnings = byId('settings-warnings');
  warnings.innerHTML = warningRows(data.warnings || []);
  warnings.hidden = !warnings.innerHTML;
});

export const refreshDevices = loader('/api/devices', 'Could not load devices.', (data) => {
  cache.devices = data.devices || [];
  cache.pending = data.pending || [];
  const waiting = new Set(cache.pending.map((row) => row.id));
  cache.nearby = (data.nearby || []).filter((row) => !waiting.has(row.id));
});

export const refreshFolders = loader('/api/folders', 'Could not load folders.', (data) => {
  cache.folders = (data.folders || []).sort((a, b) => a.name.localeCompare(b.name));
  cache.offers = data.offers || [];
  loadFolderErrors();
});

export const refreshConflicts = loader('/api/conflicts', 'Could not load conflicts.', (data) => {
  cache.conflicts = data.conflicts || [];
});

export const refreshSettings = loader('/api/settings', 'Could not load settings.', (data) => {
  cache.settings = data;
  fillSettingsForm();
});

const loadFolderErrors = coalesced(async () => {
  if (!cache.folders || route().view !== 'folders') return;
  const folder = selected(cache.folders, 'folders');
  if (!folder || folder.errors === 0) return;
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(folder.id)}/errors`,
    {},
    {
      statusMessages: {
        404: 'This folder is gone.',
        500: 'Could not load errors.',
      },
    },
  );
  if (!result.ok) return;
  const data = await jsonOf(result);
  if (!data) return;
  cache.errors.set(folder.id, data);
  render();
});

function openDialog(id, prepare) {
  const dialog = byId(id);
  const form = dialog.querySelector('form');
  form.reset();
  clearInlineError(dialog.querySelector('.form-error'));
  prepare?.(form);
  showDialog(dialog);
}

function showDialog(dialog) {
  const key = focusKey(document.activeElement);
  dialog.addEventListener(
    'close',
    () => {
      const current = document.activeElement;
      if (current !== document.body && !dialog.contains(current)) return;
      [...document.querySelectorAll('main a, main button')]
        .find((el) => focusKey(el) === key)
        ?.focus({ preventScroll: true });
    },
    { once: true },
  );
  dialog.showModal();
}

function openSignIn() {
  const dialog = byId('sign-in-dialog');
  if (dialog.open) return;
  openDialog('sign-in-dialog', (form) => {
    form.hidden = true;
    byId('sign-in-start').hidden = false;
    byId('sign-in-text').textContent =
      'You can look around without signing in. To make changes, sign in: Synche opens your browser signed in.';
  });
  const poll = window.setInterval(checkSignedIn, SIGN_IN_POLL_MS);
  dialog.addEventListener('close', () => window.clearInterval(poll), { once: true });
}

async function checkSignedIn() {
  const info = await fetch('/api/info')
    .then((response) => response.json())
    .catch(() => null);
  if (info?.signed_in) await refreshInfo();
}

async function startSignIn(btn) {
  btn.disabled = true;
  const result = await requestApi('/api/sign-in', { method: 'POST' });
  btn.disabled = false;
  const data = result.ok && (await jsonOf(result));
  if (!data) return;
  byId('sign-in-text').textContent = data.opened
    ? 'Synche is opening in your browser, signed in. Continue there.'
    : 'Synche could not open a browser for you.';
  byId('sign-in-command').textContent = data.command;
  byId('sign-in-start').hidden = true;
  byId('sign-in-form').hidden = false;
}

async function submitTicket(form) {
  const submitBtn = form.querySelector('button[type="submit"]');
  submitBtn.disabled = true;
  const result = await requestApi(
    '/auth',
    {
      method: 'POST',
      body: new URLSearchParams({ ticket: form.elements['ticket'].value.trim() }),
    },
    {
      inlineError: byId('sign-in-error'),
      statusMessages: { 401: 'This ticket is wrong, expired or already used.' },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) await refreshInfo();
}

function showSignedIn(signedIn) {
  byId('sign-in-button').hidden = signedIn;
  const dialog = byId('sign-in-dialog');
  if (signedIn && dialog.open) {
    dialog.close();
    document.querySelectorAll('.form-error').forEach(clearInlineError);
    showToast('Signed in.');
  }
}

let shareFolderId = null;

function openShareDialog(folderId) {
  const folder = cache.folders.find((row) => row.id === folderId);
  if (!folder) return;
  shareFolderId = folderId;
  byId('share-text').textContent =
    `The device gets an offer for ${folder.name} and starts syncing once it accepts.`;
  const shared = new Set(folder.shares.map((share) => share.id));
  openDialog('share-dialog', (form) => {
    form.elements['device'].innerHTML = cache.devices
      .filter((device) => !shared.has(device.id))
      .map((device) => `<option value="${escapeHtml(device.id)}">${escapeHtml(device.name)}</option>`)
      .join('');
  });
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
      inlineError: byId('pair-error'),
      statusMessages: {
        400: 'Enter a valid device id.',
        500: 'Could not pair the device.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    form.closest('dialog').close();
    showToast('Device paired. Accept the request on the other device.');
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
      inlineError: byId('add-folder-error'),
      statusMessages: {
        400: 'Choose a single folder name that does not start with a dot.',
        500: 'Could not create the folder.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    form.closest('dialog').close();
    showToast('Folder added.');
    const data = await jsonOf(result);
    await refreshFolders();
    if (data) window.location.hash = `#folders/${data.id}`;
  }
}

async function submitShare(form) {
  const folderId = shareFolderId;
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
      inlineError: byId('share-error'),
      statusMessages: {
        400: 'Pick a paired device to share with.',
        404: 'This folder is gone.',
        500: 'Could not share the folder.',
      },
    },
  );
  submitBtn.disabled = false;
  if (result.ok) {
    form.closest('dialog').close();
    showToast('Folder shared.');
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
      inlineError: byId('home-error'),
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
      inlineError: byId('network-error'),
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
    const note = byId('network-note');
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
  byId('offer-text').textContent =
    `Accept folder "${ds.offerName}" offered by ${ds.offerFrom}?`;
  const form = byId('offer-form');
  form.elements['name'].value = ds.offerName;
  const note = byId('offer-note');
  note.hidden = true;
  note.textContent = '';
  byId('offer-confirm').textContent = 'Accept offer';
  clearInlineError(byId('offer-error'));
  showDialog(byId('offer-dialog'));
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
      inlineError: byId('offer-error'),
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
    const note = byId('offer-note');
    note.hidden = false;
    note.textContent =
      'The target directory exists. Confirm to merge into it.';
    byId('offer-confirm').textContent = 'Merge into it';
    return;
  }
  form.closest('dialog').close();
  offerState = null;
  showToast('Folder accepted.');
  await refreshFolders();
}

let confirmRun = null;

function openConfirm({ title, text, label, run }) {
  byId('confirm-title').textContent = title;
  byId('confirm-text').textContent = text;
  byId('confirm-accept').textContent = label;
  clearInlineError(byId('confirm-error'));
  confirmRun = run;
  showDialog(byId('confirm-dialog'));
}

async function deleteDevice(id) {
  const result = await requestApi(
    `/api/devices/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
    {
      expectedStatus: 200,
      inlineError: byId('confirm-error'),
      statusMessages: {
        400: 'This device id is not valid.',
        404: 'This device is not paired.',
        500: 'Could not revoke the device.',
      },
    },
  );
  if (!result.ok) return false;
  showToast('Device revoked.');
  await Promise.all([refreshDevices(), refreshFolders()]);
  return true;
}

async function deleteFolder(id) {
  const result = await requestApi(
    `/api/folders/${encodeURIComponent(id)}`,
    { method: 'DELETE' },
    {
      expectedStatus: 204,
      inlineError: byId('confirm-error'),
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
      inlineError: byId('confirm-error'),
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
    case 'open-add-folder':
      openDialog('add-folder-dialog');
      break;
    case 'open-sign-in':
      openSignIn();
      break;
    case 'sign-in':
      await startSignIn(btn);
      break;
    case 'open-pair':
      openDialog('pair-dialog');
      break;
    case 'open-share':
      openShareDialog(ds.folderId);
      break;
    case 'copy-id':
      await copyId(ds.copy);
      break;
    case 'switch-theme':
      saveTheme(shownTheme() === 'dark' ? 'light' : 'dark');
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
      btn.disabled = false;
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
      btn.disabled = false;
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
      btn.disabled = false;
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
  if (form.id === 'sign-in-form') {
    event.preventDefault();
    submitTicket(form);
  } else if (form.id === 'pair-form') {
    event.preventDefault();
    submitPair(form);
  } else if (form.id === 'add-folder-form') {
    event.preventDefault();
    submitAddFolder(form);
  } else if (form.id === 'share-form') {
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
    const btn = byId('confirm-accept');
    btn.disabled = true;
    const done = await confirmRun();
    btn.disabled = false;
    if (done) {
      confirmRun = null;
      byId('confirm-dialog').close();
    }
  });

byId('theme-toggle').addEventListener('click', (event) => {
  const btn = event.target.closest('[data-theme-choice]');
  if (btn) saveTheme(btn.dataset.themeChoice);
});

window.addEventListener('hashchange', showView);
window.addEventListener('focus', () => {
  if (cache.info?.signed_in === false) refreshInfo();
});
document.addEventListener(SIGN_IN_NEEDED, openSignIn);

applyTheme(savedTheme());
showView();
window.setInterval(render, CLOCK_TICK_MS);

async function init() {
  await Promise.all([
    refreshInfo(),
    refreshSettings(),
    refreshDevices(),
    refreshFolders(),
    refreshConflicts(),
  ]);
}

init().catch((err) => console.error('Startup failed:', err));
