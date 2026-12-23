import {
  cache,
  refreshAll,
  refreshConflicts,
  refreshDevices,
  refreshFolders,
  refreshInfo,
  refreshSettings,
  setReachable,
} from './main.js';
import {
  conflictDetected,
  deviceDiscovered,
  deviceFailed,
  folderOffered,
  itemFailed,
  pairingRequested,
  presenceChanged,
} from './notify.js';

const RETRY_MS = 2000;

const HANDLERS = {
  DeviceConnected: [refreshDevices, presenceChanged],
  DeviceDisconnected: [refreshDevices, presenceChanged],
  DeviceError: [refreshDevices, deviceFailed],
  DeviceDiscovered: [refreshDevices, deviceDiscovered],
  DevicesChanged: [refreshDevices],
  PairingRequested: [refreshDevices, pairingRequested],
  PairingResolved: [() => Promise.all([refreshDevices(), refreshFolders()])],
  FolderOffered: [refreshFolders, folderOffered],
  FolderStateChanged: [refreshFolders],
  FolderActivity: [refreshFolders],
  ItemFailed: [refreshFolders, itemFailed],
  RepoStateChanged: [refreshFolders],
  ConflictDetected: [refreshConflicts, conflictDetected],
  ConflictResolved: [refreshConflicts],
  SettingsChanged: [() => Promise.all([refreshSettings(), refreshFolders(), refreshInfo()])],
};

let dropped = false;

async function reconnected() {
  if (!dropped) return;
  dropped = false;
  const version = cache.info?.version;
  setReachable(true);
  await refreshAll();
  if (version && cache.info.version !== version) window.location.reload();
}

function connect() {
  const source = new EventSource('/api/events');
  for (const [name, [refresh, notify]] of Object.entries(HANDLERS)) {
    source.addEventListener(name, async (event) => {
      await refresh();
      notify?.(JSON.parse(event.data).data);
    });
  }
  source.onopen = reconnected;
  source.onerror = () => {
    dropped = true;
    setReachable(false);
    source.close();
    window.setTimeout(connect, RETRY_MS);
  };
}

connect();
