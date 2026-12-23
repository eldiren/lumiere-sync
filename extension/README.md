# Lumiere Sync browser extension

One Manifest V3 source for Chrome, Edge and Firefox (spec UI-12 to UI-15). It hands downloads to
the Lumiere Sync desktop app over native messaging and does nothing else: no network connection
of its own, no analytics, no remote code, no data collection.

- "Download with Lumiere Sync" in the context menu of links, media and selected text.
- Optional automatic capture of browser downloads, by file type, size and site.
- Optional detection of media files and HLS playlists on sites the user picks.

The message format is in [PROTOCOL.md](PROTOCOL.md).

## Build and test

Only Node.js 18 or newer is needed (developed with 22). There are no npm dependencies, so there
is no install step.

```sh
node extension/build.mjs                              # all three browsers
node extension/build.mjs --browser firefox            # one browser
node extension/build.mjs --store                      # store upload: no "key" in the manifest
node extension/scripts/validate-manifests.mjs         # checks the three built manifests
cd extension && node --test                           # unit tests
node extension/scripts/make-icons.mjs                 # checks the icons (made by script/lib/make-icons.py)
```

`build.mjs` writes `dist/<browser>/` (loadable as an unpacked extension) and
`dist/LumiereSync-extension-<browser>-<version>.zip`. The version is read from
`[workspace.package]` in the root `Cargo.toml` (spec PKG-4) and replaces the one in
`src/manifest.json`, which is kept the same by hand. The archives are reproducible: same input, same bytes.

To try a build: Chrome/Edge `chrome://extensions` > Developer mode > Load unpacked >
`dist/chrome`; Firefox `about:debugging` > This Firefox > Load Temporary Add-on > the zip.

## Layout

| Path | Content |
|---|---|
| `src/manifest.json` | The one source manifest, in Chromium form |
| `src/background.js` | Service worker (Chrome, Edge) or event page (Firefox): wiring only |
| `src/lib/` | The logic, free of browser globals, unit-tested |
| `src/popup/`, `src/options/`, `src/ui/` | Popup and settings page |
| `src/content/bypass.js` | The only content script; registered on demand (see below) |
| `src/_locales/en/messages.json` | Every visible string |
| `icons/` | PNG icons, made from the app's `resources/icons/png/icon-1024.png` by `script/lib/make-icons.py` |
| `scripts/` | Manifest generation and validation, zip and PNG writers, icon check |
| `ids.json` | The extension IDs the native host accepts |
| `test/` | `node --test` suites; `test-support/fake-chrome.mjs` is the fake browser API |

Differences between the browsers are handled in `scripts/manifest.mjs`:

| | Chrome, Edge | Firefox |
|---|---|---|
| Background | `service_worker` | `scripts` (Firefox has no extension service worker) |
| Identity | `key` (public key) gives a fixed ID | `browser_specific_settings.gecko.id` |
| Extra keys | `minimum_chrome_version` 116, `version_name` for pre-releases | `strict_min_version` 128.0, `data_collection_permissions: none` |

## Permissions

Required at install. None of them shows a warning that mentions web sites or browsing data.

| Permission | Why |
|---|---|
| `nativeMessaging` | The only way to reach the app (UI-13). |
| `contextMenus` | The "Download with Lumiere Sync" entries. |
| `storage` | Settings, kept in the browser profile. |
| `activeTab` | Lets the popup see the address of the tab it was opened on, which the per-site switches need. It gives access to that one tab, only after the user clicks the toolbar button, a menu entry or the shortcut, and only until the tab navigates. |

Optional. Each is requested at the moment the user switches on the feature that needs it, and
can be taken back in the browser's extension settings.

| Permission | Asked for when | Used for |
|---|---|---|
| `downloads` | "Send browser downloads to Lumiere Sync" is ticked | Seeing new downloads; cancelling one after the app took it; letting the browser download a file when the app is not there. |
| `cookies` | "Send a download's cookies" or site access is switched on | Reading the cookies for the address of one download, at the moment of the hand-off. |
| `scripting` | A bypass key is chosen, or site access is switched on while one is set | Registering `content/bypass.js`, which reports whether Alt/Ctrl/Shift/Meta was held during a click. Also reads the link addresses inside a selection after "Download selected links". |
| `webRequest` | "Detect media" is switched on for a site | Observing response headers (never bodies) to find media files and playlists. Not `webRequestBlocking`: nothing is modified or blocked. |
| Site access (`*://*/*` is the optional ceiling) | Per site from the popup, or for all sites from the settings page | Cookies, the bypass key and media detection work only on sites the user granted. |

Without any optional permission the context menu still works; downloads then go to the app
without cookies.

What is stored: settings in `storage.local`; the list of media detected in open tabs and the text
of the last result in `storage.session` (memory, gone when the browser closes). No address of a
page or download is written to disk by the extension.

## Automatic capture and "a captured download is never lost" (UI-14)

Capture is off by default. When it is on, a new browser download is checked against the rules
(`src/lib/rules.js`): http(s) only, file type, smallest size, excluded sites, optional
"only these sites", not in a private window, not started by this extension, bypass not armed.

For a download that matches, the order of events is the whole design (`src/lib/handoff.js`):

1. The extension asks the app to take it. **The browser's own download keeps running.** It is
   not paused and not cancelled.
2. The app requests the file itself, with the same cookies. It accepts only if it gets the same
   file: no error, the same size, and no web page in place of a file.
3. Only if the app answers `ok` within 4 seconds is the browser download cancelled and removed
   from the list.
4. In every other case (app not installed, host refuses the extension, no answer in time,
   malformed answer, `error` answer) the extension does nothing at all to the browser download.

So there is no state in which the download exists nowhere, and nothing has to be restarted:
the failure path is "do nothing". Even if the extension's background script is stopped in the
middle of a hand-off, the browser download is intact. The cost is up to 4 seconds of duplicated
traffic for downloads the app accepts.

The alternative, pausing or cancelling first and calling `downloads.download` again on failure,
was rejected: a restarted download is a new GET request, which loses POST downloads, one-time
links and anything else the server ties to the first request, and it depends on pause and
resume behaving the same in every browser.

Edge cases, all on the safe side:

- The browser finished the file before the cancel arrived, or the cancel failed: the file exists
  in both places.
- The app answers `ok` later than 4 seconds: the answer is ignored and the browser keeps the
  download. PROTOCOL.md tells the host not to queue late.
- Size unknown (no `Content-Length`): the size rule is skipped, the type rule still applies.

Per browser:

- **Chrome, Edge**: the trigger is `downloads.onDeterminingFilename`, which carries the file name
  the browser chose (including `Content-Disposition` names). The listener holds the file-name
  step, and with it a "Save as" dialog, for the at most 4 seconds of the hand-off and always
  releases it (`settleOnce`, hard limit 5.5 seconds).
- **Firefox**: there is no `onDeterminingFilename`; the trigger is `downloads.onCreated`, whose
  item already has the file name.

Known limits:

- **What the app cannot fetch** stays in the browser, because the app tries the link before it
  accepts (a form result, a link that works once, a file behind a login when cookie access was
  not granted). One case is left: a link that works exactly twice passes the trial and then
  fails. The job then shows the error in the app, and the file has to be requested again.
- **Bypass key.** A browser does not tell an extension which keys were held when a download
  started. The key therefore needs a content script, which needs site access, so holding the key
  works only on sites the user granted (or all sites). The keyboard shortcut (default
  Alt+Shift+L, changeable in the browser's shortcut settings) and the popup button
  "Let the browser handle the next download" work everywhere and need no site access.
- **Cookies** are sent only for hosts the user granted. A download served from another host than
  the page (a CDN) needs access to that host; "all sites" covers it.
- **Private windows** are never captured.

A download the user starts from the context menu or the popup has a different fallback, because
no browser download exists yet: if the app does not answer within 10 seconds the extension asks
the browser to download the address (if `downloads` is granted) or opens it in a new tab. For HLS
there is no browser fallback. If the app answers `error`, its message is shown and nothing else
happens.

## Media detection

Off until the user switches it on for a site in the popup. The extension then watches response
headers (`webRequest.onHeadersReceived`) of tabs showing that site and lists in the popup:

- HLS playlists: `.m3u8` or an HLS content type.
- Direct media files: `video/*` or `audio/*`, or a media extension with a generic content type.
  Stream segments (`.ts`, `.m4s`, ...), DASH manifests and files under 100 KiB are ignored.

Limits:

- Both Chrome and Firefox show an extension a request only if it has access to the requested
  host **and** to the page that requested it. With access to the page's site alone, media served
  from another host stays invisible. The popup says so and offers access to all sites; detection
  still runs only on the sites the user switched on.
- Detection sees what is requested after it was switched on: reload the page or start playback.
- Streams played through Media Source Extensions (`blob:` addresses, DASH) are not downloadable
  files and are not listed, except for their HLS playlist.
- No DRM circumvention. The extension does not read playlists or keys; the app refuses
  DRM-protected streams (spec XFER-9) and its message is shown in the popup.

## Extension IDs and the key (PKG-12)

The native host accepts only the IDs in `ids.json`.

- **Chrome, Edge**: `src/manifest.json` contains the public half of an RSA 2048 key in `key`, so
  an unpacked or self-distributed build always has the ID in `ids.json`. The ID is the first 16
  bytes of the SHA-256 of the DER-encoded public key, written with the letters a to p
  (`extensionIdFromKey` in `scripts/manifest.mjs`). The private key is **not** in this
  repository; whoever packs a signed `.crx` needs it.
- **Stores**: the Chrome Web Store and Edge Add-ons sign with their own keys and assign their
  own IDs. After the first upload, add those IDs to `ids.json` (the lists exist for that) and, to
  keep one ID everywhere, replace `key` with the public key shown in the store dashboard.
  Upload archives built with `--store`.
- **Firefox**: the ID is `lumiere-sync@lumiere-sync.app`, set in the manifest.

## Not covered here

- The native host, its manifest and its registration belong to the app and its installers.
- Store listings, signing and review.
