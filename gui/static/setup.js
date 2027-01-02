import { deviceRow, folderRow, offerRow, ownFolders, pendingRow, nearbyRow, hint, shareChoices } from './views.js';

export const SETUP_STEPS = ['welcome', 'home', 'devices', 'folder', 'done'];
const SETUP_KEY = 'synche-setup';
const DONE = 'done';

const byId = (id) => document.getElementById(id);

function stored() {
  try {
    return localStorage.getItem(SETUP_KEY);
  } catch (err) {
    return DONE;
  }
}

function store(value) {
  try {
    localStorage.setItem(SETUP_KEY, value);
  } catch (err) {}
}

export function finishSetup() {
  store(DONE);
}

export function setupToOpen({ devices, folders }) {
  const saved = stored();
  if (saved === DONE) return null;
  if (SETUP_STEPS.includes(saved)) return saved;
  return devices.length === 0 && folders.length === 0 ? SETUP_STEPS[0] : null;
}

export function showStep(step) {
  if (step === DONE) {
    finishSetup();
  } else {
    store(step);
  }
  const position = SETUP_STEPS.indexOf(step);
  for (const name of SETUP_STEPS) {
    byId(`setup-${name}`).hidden = name !== step;
  }
  document.querySelectorAll('#setup-progress li').forEach((el, index) => {
    el.dataset.state = index < position ? 'done' : index === position ? 'now' : 'next';
    if (index === position) {
      el.setAttribute('aria-current', 'step');
    } else {
      el.removeAttribute('aria-current');
    }
  });
  byId('setup-skip').style.visibility = step === DONE ? 'hidden' : '';
  byId('setup').scrollTo(0, 0);
  byId(`setup-${step}`).querySelector('h2').focus({ preventScroll: true });
}

export function renderSetup(cache, setHtml) {
  const { info, devices, pending, nearby, folders, offers, settings } = cache;
  byId('setup-device-name').textContent = info.device_name;
  byId('setup-start').hidden = !info.signed_in;
  byId('setup-unlock').hidden = info.signed_in;
  byId('setup-command').textContent = info.sign_in_command ?? '';
  byId('setup-id').textContent = info.device;
  byId('setup-copy-id').dataset.copy = info.device;

  const found = [
    ...pending.map(pendingRow),
    ...devices.map(deviceRow),
    ...nearby.map(nearbyRow),
  ];
  setHtml(
    byId('setup-device-list'),
    found.join('') || hint('Looking for devices on your network…', info.warnings),
  );
  byId('setup-devices-next').textContent = devices.length ? 'Continue' : 'Skip for now';

  const listed = [
    ...offers.map((offer) => offerRow(offer, devices)),
    ...ownFolders(folders).map((folder) => folderRow(folder, cache.conflicts, devices)),
  ];
  setHtml(byId('setup-folder-list'), listed.join(''));
  byId('setup-folder-list').hidden = listed.length === 0;
  setHtml(byId('setup-share'), shareChoices(devices));
  byId('setup-folder-next').textContent = folders.length ? 'Continue' : 'Skip for now';

  byId('setup-done-home').textContent = settings?.home_text ?? '';
  byId('setup-done-devices').textContent = devices.length
    ? devices.map((device) => device.name).join(', ')
    : 'None yet. Pair one from Devices.';
  byId('setup-done-folders').textContent = folders.length
    ? ownFolders(folders).map((folder) => folder.name).join(', ')
    : 'None yet. Add one from Folders.';
}
