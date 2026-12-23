import {
  refreshConflicts,
  refreshDevices,
  refreshFolders,
  refreshInfo,
  refreshSettings,
} from './main.js';

const es = new EventSource('/api/events');

es.addEventListener('DeviceConnected', () => refreshDevices());
es.addEventListener('DeviceDisconnected', () => refreshDevices());
es.addEventListener('DeviceError', () => refreshDevices());
es.addEventListener('PairingRequested', () => refreshDevices());
es.addEventListener('PairingResolved', () => {
  refreshDevices();
  refreshFolders();
});
es.addEventListener('FolderOffered', () => refreshFolders());
es.addEventListener('FolderStateChanged', () => refreshFolders());
es.addEventListener('FolderActivity', () => refreshFolders());
es.addEventListener('ItemFailed', () => refreshFolders());
es.addEventListener('RepoStateChanged', () => refreshFolders());
es.addEventListener('ConflictDetected', () => refreshConflicts());
es.addEventListener('ConflictResolved', () => refreshConflicts());
es.addEventListener('SettingsChanged', () => {
  refreshSettings();
  refreshFolders();
  refreshInfo();
});

es.onerror = (error) => {
  console.error('SSE connection error:', error);
  reload();
};

function reload() {
  console.log('Server connection error. Reloading page...');
  es.close();
  setTimeout(() => {
    window.location.reload();
  }, 1000);
}
