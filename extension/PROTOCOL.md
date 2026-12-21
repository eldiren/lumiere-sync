# Lumiere Sync native-messaging protocol, version 1

The browser extension and the desktop app talk only through the browser's native messaging
(spec UI-13). There is no socket, no HTTP and no file drop. This document is the contract for the
native host on the app side. The extension's implementation is `src/lib/messages.js`.

## Transport

- Host name: `com.lumiere_sync.host`
- The extension uses `runtime.sendNativeMessage`: the browser starts the host process, writes one
  request to its stdin, reads one response from its stdout and closes the pipe. One request, one
  response, one process. The host must exit after answering.
- Framing is the browsers' standard one: a 32-bit length in native byte order, then that many
  bytes of UTF-8 JSON. A response may be at most 1 MB. Nothing else may be written to stdout.
- The host must accept only these callers (spec PKG-12). The lists are in `ids.json`:

  | Browser | Host manifest key | Value |
  |---|---|---|
  | Chrome, Edge | `allowed_origins` | `chrome-extension://<id>/` for each ID under `chrome` / `edge` |
  | Firefox | `allowed_extensions` | each ID under `firefox` |

  Chrome and Edge pass the caller's origin (`chrome-extension://<id>/`) as the first argument of
  the host process; Firefox passes the path of the host manifest and then the add-on ID. The host
  should check this argument against the same list and refuse to run otherwise.

## General rules

- Every message is a JSON object with a string `type`.
- Unknown fields are ignored by both sides. New optional fields do not change the version.
- A request the host does not understand is answered with
  `{"type":"error","message":"..."}`.
- Anything that is not one of the answers listed below counts as "the app did not answer".
- The host has to answer every request within **2 seconds**. A late answer is thrown away.
  A `download` with `captured: true` has **4 seconds**, because the link is tried first.
  (The extension waits 4 s for a captured download, 3 s for `ping` and `config`, and 10 s for a
  download the user started by hand.)

## `ping`

Request:

```json
{"type":"ping"}
```

Response:

```json
{"type":"pong","version":"<app version>","protocol":1}
```

`version` is the app version as a string (shown to the user). `protocol` is the number `1`. If it
is any other number the extension reports "update needed" and sends nothing else that depends on
the app.

## `download`

Request:

```json
{
  "type": "download",
  "url": "https://cdn.example.net/files/archive.zip",
  "filename": "archive.zip",
  "referrer": "https://www.example.com/downloads",
  "userAgent": "Mozilla/5.0 ...",
  "pageUrl": "https://www.example.com/downloads",
  "cookies": "sid=abc; theme=dark",
  "headers": [["Accept", "*/*"]],
  "kind": "file",
  "size": 734003200,
  "mime": "application/zip",
  "captured": true
}
```

| Field | Type | Meaning |
|---|---|---|
| `url` | string | Always `http:` or `https:`. For a captured download it is the address after redirects. |
| `filename` | string or `null` | Suggested name: a bare file name, never a path. **Untrusted** (spec SEC-4): the app validates it again. |
| `referrer` | string or `null` | The `Referer` the browser used or would use. http(s) only. |
| `userAgent` | string | The browser's `User-Agent`. |
| `pageUrl` | string or `null` | Address of the page the download came from. `null` for captured downloads (the browser does not say which tab started them). |
| `cookies` | string | Value for a `Cookie` header: `name=value; name2=value2`. Only the cookies the browser itself would send to `url`, read for this one download. `""` when there are none or the user has not allowed cookie access for that host. |
| `headers` | array of `[name, value]` pairs, optional | Extra request headers. Never contains `Cookie`, `Referer`, `User-Agent` or `Host`. Version 1 of the extension does not send this field; the host must accept it. |
| `kind` | `"file"` or `"hls"` | `"hls"`: `url` is an HLS playlist (`.m3u8`) to be handled per spec XFER-9. |
| `size` | number or `null` | Size in bytes if the browser knows it, else `null`. A hint, not a promise. |
| `mime` | string or `null` | Content type without parameters, lower case, if known. |
| `captured` | `true`, optional | The browser is downloading this already and will stop when the answer is `ok`. |

Response, accepted:

```json
{"type":"ok","id":"<job id>"}
```

`id` is the app's job identifier, a string or a number.

Response, refused:

```json
{"type":"error","message":"This stream is DRM-protected and cannot be downloaded."}
```

`message` is shown to the user as it is: one short, plain sentence, no secrets.

### What `ok` commits the app to

For a captured download the extension cancels the browser's own download as soon as it has `ok`.
From that moment the app's job is the only copy, so:

- Request `url` first, with the given cookies and headers. Answer `error` if that fails, if the
  size differs from `size`, or if a web page arrives where the browser got something else. This
  is what keeps form results, links that work once and files behind a login in the browser.
- Answer `ok` only after the job is durably queued (written to the journal).
- If that cannot be done within the 4 seconds, answer `error` (or nothing) and do **not** queue
  the job. A job queued after the deadline would be downloaded twice, once by the app and once
  by the browser.
- Refuse with `error` what the app will not download: DRM-protected HLS (XFER-9), an address
  it cannot handle, a full or locked queue.
- `cookies` and the query string of `url` are secrets in the sense of spec SEC-2: not in logs,
  crash reports or exports.

If the answer is `error`, missing, late or malformed, the browser's download simply continues.

## `config`

Request:

```json
{"type":"config"}
```

Response:

```json
{
  "type": "config",
  "capture": {
    "enabled": false,
    "extensions": ["zip", "iso", "mp4"],
    "minSizeKib": 1024,
    "excludedSites": ["bank.example"]
  }
}
```

| Field | Type | Meaning |
|---|---|---|
| `capture.enabled` | boolean | Suggested default for automatic capture. It never takes effect by itself: the user still has to switch capture on in the browser, because that is where the `downloads` permission is granted. |
| `capture.extensions` | array of strings | File extensions without the dot, lower case. Empty: all types. |
| `capture.minSizeKib` | number | Smallest size to capture, in KiB (1024 bytes). `0`: no limit. |
| `capture.excludedSites` | array of strings | Host names. Each also covers its subdomains. |

These are the app's defaults. A setting the user changed in the extension overrides the
corresponding key; keys the user never touched follow the app. A missing or wrongly typed key is
ignored and the extension's built-in default is used. The extension asks for the configuration
when it is installed, when the browser starts and when its settings page opens.

## Versioning

`protocol` changes only for incompatible changes (a field removed or its meaning changed, a new
required field, a new required message). The host then has to keep answering `ping` in the
version 1 form so that an old extension can tell the user to update.
