import { showToast } from './api_feedback.js';
import { cache, inSetup } from './main.js';
import { plural, shortId } from './views.js';

const PRESENCE_SETTLE_MS = 5000;
const NOTICE_MS = 12_000;

const presence = new Map();
const settling = new Map();
const tallies = new Map();

const deviceNamed = (id) =>
  [...cache.devices, ...cache.pending, ...cache.nearby].find((row) => row.id === id)?.name ||
  shortId(id);

const folderNamed = (id) =>
  cache.folders?.find((folder) => folder.id === id)?.name ?? 'a folder';

function notice(text, options) {
  if (inSetup()) return;
  showToast(text, { duration: NOTICE_MS, ...options });
}

export function recordPresence() {
  for (const device of cache.devices) presence.set(device.id, device.connected);
}

export function presenceChanged({ device }) {
  window.clearTimeout(settling.get(device));
  settling.set(
    device,
    window.setTimeout(() => {
      settling.delete(device);
      const row = cache.devices.find((item) => item.id === device);
      if (!row || presence.get(device) === row.connected) return;
      presence.set(device, row.connected);
      notice(`${row.name} ${row.connected ? 'is connected.' : 'went offline.'}`, {
        tone: row.connected ? 'success' : 'info',
        icon: 'laptop',
        key: `presence-${device}`,
        action: { label: 'View', href: `#devices/${device}` },
      });
    }, PRESENCE_SETTLE_MS),
  );
}

export function deviceDiscovered({ device, name }) {
  notice(`${name || shortId(device)} is on your network.`, {
    icon: 'laptop',
    key: `device-${device}`,
    action: { label: 'Pair', href: '#devices' },
  });
}

export function pairingRequested({ device, name }) {
  notice(`${name || shortId(device)} wants to pair with this device.`, {
    icon: 'laptop',
    key: `device-${device}`,
    action: { label: 'Review', href: '#devices' },
  });
}

export function deviceFailed({ device, error }) {
  notice(`${deviceNamed(device)}: ${error}`, {
    tone: 'error',
    key: `error-${device}`,
    action: { label: 'View', href: `#devices/${device}` },
  });
}

export function folderOffered({ name, from }) {
  notice(`${deviceNamed(from)} shared the folder ${name} with you.`, {
    icon: 'folder',
    key: `offer-${name}-${from}`,
    action: { label: 'Review', href: '#folders' },
  });
}

function tally(kind, folder, item) {
  const key = `${kind}-${folder}`;
  const known = tallies.get(key) ?? new Set();
  known.add(item);
  tallies.set(key, known);
  return { key, count: known.size, onClose: () => tallies.delete(key) };
}

export function conflictDetected({ folder, copy_path: copy }) {
  const { key, count, onClose } = tally('conflict', folder, copy);
  notice(`${plural(count, 'new conflict')} in ${folderNamed(folder)}.`, {
    tone: 'conflict',
    icon: 'alert',
    key,
    onClose,
    action: { label: 'Resolve', href: '#conflicts' },
  });
}

export function itemFailed({ folder, path }) {
  const { key, count, onClose } = tally('failed', folder, path);
  notice(`${plural(count, 'file')} failed to sync in ${folderNamed(folder)}.`, {
    tone: 'error',
    key,
    onClose,
    action: { label: 'View', href: `#folders/${folder}` },
  });
}
