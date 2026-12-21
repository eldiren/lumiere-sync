import { api } from '../lib/api.js';
import { formatBytes, localizePage, t } from '../lib/i18n.js';
import { ALL_SITES, FEATURES, siteFeatures } from '../lib/permissions.js';
import { STORAGE_KEYS, loadState, mergeSettings, patchUser } from '../lib/settings.js';
import { hostInList, hostOf, normalizeHttpUrl, originPattern, siteMatches } from '../lib/urls.js';

const $ = (id) => document.getElementById(id);
const state = { tab: null, host: '', user: {}, appConfig: {}, settings: null };

function send(message) {
  return Promise.resolve(api.runtime.sendMessage(message)).catch(() => null);
}

function has(request) {
  return Promise.resolve(api.permissions.contains(request)).catch(() => false);
}

/** Starts the write at once (no await before a permission request: it needs the click). */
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

function siteFeaturePermissions() {
  const permissions = [];
  for (const name of siteFeatures(state.settings)) permissions.push(...FEATURES[name].permissions);
  return permissions;
}

async function renderSite() {
  const { host, settings } = state;
  if (!host) return;
  $('site').hidden = false;
  $('site-title').textContent = t('siteTitle', [host]);

  const captureOn = settings.capture.enabled && await has({ permissions: ['downloads'] });
  $('site-capture').disabled = !captureOn;
  $('site-capture').checked = captureOn && !hostInList(host, settings.capture.excludedSites);
  $('capture-hint').hidden = captureOn;
  $('bypass-row').hidden = !captureOn;

  const all = await has({ origins: [ALL_SITES] });
  const siteAccess = all || await has({ origins: [originPattern(host)] });
  $('site-access').checked = siteAccess;
  $('site-access').disabled = all; // managed on the settings page

  const detectOn = hostInList(host, settings.detectSites)
    && await has({ permissions: ['webRequest'], origins: [originPattern(host)] });
  $('site-detect').checked = detectOn;
  $('detect-hint').hidden = !detectOn || all;
  $('media').hidden = !detectOn;
  if (detectOn) await renderMedia();
}

function mediaLabel(item) {
  const kind = item.kind === 'hls' ? t('kindHls') : (item.media === 'audio' ? t('kindAudio') : t('kindVideo'));
  const size = formatBytes(item.size);
  return size ? `${kind} \u00b7 ${size}` : kind;
}

async function renderMedia() {
  const answer = await send({ type: 'media', tabId: state.tab.id });
  const items = (answer && answer.items) || [];
  const list = $('media-list');
  list.replaceChildren();
  $('media-empty').hidden = items.length > 0;
  for (const item of items) {
    const name = item.filename || hostOf(item.url);
    const row = document.createElement('li');
    const text = document.createElement('div');
    text.className = 'name';
    const title = document.createElement('strong');
    title.textContent = name;
    title.title = item.url;
    const meta = document.createElement('small');
    meta.textContent = mediaLabel(item);
    text.append(title, meta);
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'primary';
    button.textContent = t('download');
    button.setAttribute('aria-label', t('downloadNamed', [name]));
    button.addEventListener('click', async () => {
      button.disabled = true;
      showResult(t('sending'));
      await send({ type: 'download-media', tabId: state.tab.id, url: item.url });
      const after = await send({ type: 'media', tabId: state.tab.id });
      const last = after && after.lastResult;
      showResult(last ? last.text : '', !last || last.outcome !== 'app');
      button.disabled = false;
    });
    row.append(text, button);
    list.append(row);
  }
  if (answer && answer.lastResult && Date.now() - answer.lastResult.at < 60000 && !$('result').textContent) {
    showResult(answer.lastResult.text, answer.lastResult.outcome !== 'app');
  }
}

function bind() {
  $('open-options').addEventListener('click', () => api.runtime.openOptionsPage());
  $('retry').addEventListener('click', renderStatus);

  $('site-capture').addEventListener('change', async (event) => {
    const excluded = state.settings.capture.excludedSites
      .filter((site) => !siteMatches(state.host, site));
    if (!event.target.checked) excluded.push(state.host);
    await saveUser({ capture: { excludedSites: excluded } });
    renderSite();
  });

  $('bypass-next').addEventListener('click', async () => {
    await send({ type: 'bypass-next' });
    showResult(t('bypassArmed'));
  });

  $('site-access').addEventListener('change', async (event) => {
    const origins = [originPattern(state.host)];
    try {
      if (event.target.checked) {
        await api.permissions.request({ permissions: siteFeaturePermissions(), origins });
      } else {
        await api.permissions.remove({ origins });
      }
    } catch (error) {
      showResult(String(error && error.message ? error.message : error), true);
    }
    renderSite();
  });

  $('site-detect').addEventListener('change', async (event) => {
    const sites = state.settings.detectSites.filter((site) => !siteMatches(state.host, site));
    if (!event.target.checked) {
      await saveUser({ detectSites: sites });
      renderSite();
      return;
    }
    // Firefox may close the popup when the permission prompt opens: store the choice first.
    // It has no effect unless the permission is granted.
    const saved = saveUser({ detectSites: [...sites, state.host] });
    let granted = false;
    try {
      granted = await api.permissions.request({
        permissions: ['webRequest'],
        origins: [originPattern(state.host)],
      });
    } catch (error) {
      showResult(String(error && error.message ? error.message : error), true);
    }
    await saved;
    if (!granted) await saveUser({ detectSites: sites });
    else showResult(t('detectEnabledNote'));
    renderSite();
  });

  $('grant-all').addEventListener('click', async () => {
    try {
      await api.permissions.request({
        permissions: ['webRequest', ...siteFeaturePermissions()],
        origins: [ALL_SITES],
      });
    } catch (error) {
      showResult(String(error && error.message ? error.message : error), true);
    }
    renderSite();
  });
}

async function init() {
  localizePage();
  bind();
  Object.assign(state, await loadState(api));
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    state.tab = tabs[0] || null;
  } catch {
    state.tab = null;
  }
  // The address is visible because opening the popup grants activeTab for this tab.
  const url = state.tab && normalizeHttpUrl(state.tab.url || '');
  state.host = url ? hostOf(url) : '';
  renderStatus();
  renderSite();
}

init();
