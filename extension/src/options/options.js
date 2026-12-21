import { api } from '../lib/api.js';
import { localizePage, t } from '../lib/i18n.js';
import { ALL_SITES, FEATURES, siteFeatures } from '../lib/permissions.js';
import {
  STORAGE_KEYS, loadState, mergeSettings, parseList, patchUser,
} from '../lib/settings.js';

const $ = (id) => document.getElementById(id);
const state = { user: {}, appConfig: {}, settings: null };

function send(message) {
  return Promise.resolve(api.runtime.sendMessage(message)).catch(() => null);
}

function has(request) {
  return Promise.resolve(api.permissions.contains(request)).catch(() => false);
}

async function request(permissions) {
  try {
    return await api.permissions.request(permissions);
  } catch (error) {
    showResult(String(error && error.message ? error.message : error), true);
    return false;
  }
}

function saveUser(patch) {
  state.user = patchUser(state.user, patch);
  state.settings = mergeSettings(state.appConfig, state.user);
  return api.storage.local.set({ [STORAGE_KEYS.user]: state.user });
}

function showResult(text, bad = false) {
  $('result').textContent = text || '';
  $('result').classList.toggle('bad', bad);
}

async function renderStatus() {
  $('status-dot').className = 'dot';
  $('status-text').textContent = t('statusChecking');
  $('status-help').hidden = true;
  const status = await send({ type: 'status' });
  if (status && status.reachable) {
    $('status-dot').className = `dot ${status.compatible ? 'ok' : 'bad'}`;
    $('status-text').textContent = status.compatible
      ? t('statusConnected', [status.version])
      : t('statusIncompatible', [status.version]);
    return;
  }
  $('status-dot').className = 'dot bad';
  $('status-text').textContent = t('statusUnreachable');
  $('status-help').hidden = false;
}

function siteList(listId, emptyId, sites, removeLabel, onRemove) {
  const list = $(listId);
  list.replaceChildren();
  $(emptyId).hidden = sites.length > 0;
  for (const site of sites) {
    const row = document.createElement('li');
    const name = document.createElement('div');
    name.className = 'name';
    name.textContent = site;
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = t('remove');
    button.setAttribute('aria-label', t(removeLabel, [site]));
    button.addEventListener('click', () => onRemove(site));
    row.append(name, button);
    list.append(row);
  }
}

async function render() {
  const { settings } = state;
  $('capture-enabled').checked = settings.capture.enabled && await has({ permissions: ['downloads'] });
  $('capture-extensions').value = settings.capture.extensions.join(', ');
  $('capture-min-size').value = String(settings.capture.minSizeKib);
  $('capture-excluded').value = settings.capture.excludedSites.join('\n');
  $('capture-only').value = settings.capture.onlySites.join('\n');
  $('bypass-modifier').value = settings.bypassModifier;
  $('send-cookies').checked = settings.sendCookies;

  let origins = [];
  try {
    origins = (await api.permissions.getAll()).origins || [];
  } catch {
    origins = [];
  }
  const all = origins.includes(ALL_SITES) || origins.includes('<all_urls>');
  $('all-sites').checked = all;
  siteList(
    'granted-sites', 'granted-empty',
    origins.filter((origin) => origin !== ALL_SITES && origin !== '<all_urls>'),
    'removeAccessFor',
    async (origin) => {
      await api.permissions.remove({ origins: [origin] }).catch(() => false);
      render();
    },
  );
  siteList('detect-sites', 'detect-empty', settings.detectSites, 'removeDetectFor', async (site) => {
    await saveUser({ detectSites: state.settings.detectSites.filter((other) => other !== site) });
    render();
  });
}

function bind() {
  $('retry').addEventListener('click', renderStatus);

  $('capture-enabled').addEventListener('change', async (event) => {
    if (event.target.checked) {
      // Asked for here, at the moment the feature is switched on.
      const granted = await request({ permissions: FEATURES.capture.permissions });
      if (granted) await saveUser({ capture: { enabled: true } });
    } else {
      await saveUser({ capture: { enabled: false } });
    }
    render();
  });

  $('capture-extensions').addEventListener('change', async (event) => {
    await saveUser({ capture: { extensions: parseList(event.target.value) } });
    render();
  });
  $('capture-min-size').addEventListener('change', async (event) => {
    const value = Number(event.target.value);
    if (Number.isFinite(value) && value >= 0) await saveUser({ capture: { minSizeKib: value } });
    render();
  });
  $('capture-excluded').addEventListener('change', async (event) => {
    await saveUser({ capture: { excludedSites: parseList(event.target.value) } });
    render();
  });
  $('capture-only').addEventListener('change', async (event) => {
    await saveUser({ capture: { onlySites: parseList(event.target.value) } });
    render();
  });

  $('bypass-modifier').addEventListener('change', async (event) => {
    const value = event.target.value;
    if (value !== 'none') await request({ permissions: FEATURES.bypassKey.permissions });
    await saveUser({ bypassModifier: value });
    render();
  });

  $('send-cookies').addEventListener('change', async (event) => {
    if (event.target.checked) await request({ permissions: FEATURES.cookies.permissions });
    await saveUser({ sendCookies: event.target.checked });
    render();
  });

  $('all-sites').addEventListener('change', async (event) => {
    if (event.target.checked) {
      const permissions = [];
      for (const name of siteFeatures(state.settings)) permissions.push(...FEATURES[name].permissions);
      if (state.settings.detectSites.length > 0) permissions.push(...FEATURES.detect.permissions);
      await request({ permissions, origins: [ALL_SITES] });
    } else {
      await api.permissions.remove({ origins: [ALL_SITES] }).catch(() => false);
    }
    render();
  });

  $('reset').addEventListener('click', async () => {
    await api.storage.local.remove(STORAGE_KEYS.user);
    await send({ type: 'refresh-config' });
    Object.assign(state, await loadState(api));
    showResult(t('resetDone'));
    render();
  });
}

async function init() {
  localizePage();
  bind();
  Object.assign(state, await loadState(api));
  await render();
  renderStatus();
  // Pick up newer defaults from the app; the user's own choices stay on top.
  if ((await send({ type: 'refresh-config' }))?.ok) {
    Object.assign(state, await loadState(api));
    render();
  }
}

init();
