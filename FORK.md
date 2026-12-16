# What this fork adds

This fork runs Webland as a shared desktop: several people and automated
agents use the same session at once through a reverse proxy, and some of them
look at a single window rather than the whole desktop. Everything below is in
addition to the [upstream README](README.md); the rest of Webland behaves as
described there.

## Who can do what

Everyone who gets in, by the greeter or by the proxy's cookie, gets the whole
shared session: every window, the clipboard, the sound, the launcher and its
`Run`, which starts any command as the server's user, the window API and the
audit journal. Signing a cookie for someone is giving them that.

`/?window=<id>` and `?viewer=agent` are ways of looking at the session, not
limits on it. A single-window page is sent only its window's frames and keeps
its focus there, but it still learns of the other windows, and nothing on the
server stops it from asking for more. `viewer=agent` is the page's own say
about what it is, and only decides who sizes what.

## Logging in through a reverse proxy

The greeter on `WEBLAND_WS` / `WEBLAND_PORT` is unchanged. `WEBLAND_PROXY_WS`
opens a second listener, meant for a reverse proxy that logs people in
itself. It serves the same desktop and API, has no greeter, and lets in only
requests that carry a cookie the proxy signed. The greeter's listener knows
nothing of that cookie, and the proxy's listener takes no session cookie, so
whoever reaches one cannot use the other's way in.

The proxy issues the cookie (named by `WEBLAND_PROXY_COOKIE`):

```
v1.<payload>.<signature>
payload   = base64url, unpadded, of {"u": "<key>", "n": "<name>", "exp": <unix seconds>, "sid": "<session>"}
signature = base64url, unpadded, of HMAC-SHA256("v1.<payload>") keyed with the contents of WEBLAND_PROXY_TOKEN_FILE
```

- `sid` is the proxy's own and is not read by the server.
- `u` is a short stable name for the person, kept to `[A-Za-z0-9._-]`; `n` is
  what to call them. Both show up in the logs, the window list and the audit
  journal.
- `exp` is checked when a request arrives. An open WebSocket is not cut when
  the cookie expires.
- A page load (`GET /`) without a valid cookie is redirected to
  `WEBLAND_PROXY_REFRESH?next=<the page>`, where the proxy renews the cookie
  and sends the browser back. Any other request without one gets `401` at
  once.
- With no `WEBLAND_PROXY_COOKIE` set, the proxy's listener lets nobody in.
- The key is read on every request, so replacing the key file takes effect
  at once for new requests. A socket already open stays open: to cut someone
  off at once, restart the server.

`WEBLAND_HOME_URL` gives the proxy's people a home page of the proxy's own (a
list of windows, say): on the proxy's listener a bare `GET /` is redirected
there, `/?desktop` is the desktop, and the panel shows a way back to the home
page.

## Environment added by the fork

| Variable | Default | Effect |
|---|---|---|
| `WEBLAND_PROXY_WS` | none | Address of the reverse proxy's listener, for example `127.0.0.1:3031` |
| `WEBLAND_PROXY_TOKEN_FILE` | none | Key the proxy signs its cookie with. Same rules as the password file: the server user's, mode `0600` |
| `WEBLAND_PROXY_COOKIE` | none | Name of the proxy's signed cookie |
| `WEBLAND_PROXY_REFRESH` | none | Path on the same site where a page without a valid cookie is sent to have it renewed |
| `WEBLAND_HOME_URL` | none | Path on the same site that a bare `GET /` on the proxy's listener is redirected to |
| `WEBLAND_AUDIT_DIR` | `$XDG_STATE_HOME/webland/audit` | Where the audit journal is kept |
| `WEBLAND_PASSWORD_FILE` | none | Check the greeter's password against this file instead of PAM; the server user's, mode `0600` |
| `WEBLAND_AUTOSTART` | on | `0` skips the entries in `/etc/xdg/autostart` and `~/.config/autostart` |

## HTTP API

Both listeners serve it, each behind its own login.

`GET /api/windows` lists the windows, with who is looking at each:

```json
[{"id": 3, "title": "Example Domain - Google Chrome", "app_id": "google-chrome",
  "width": 1600, "height": 900, "viewers": ["Ann"]}]
```

`POST /api/windows/new` with `{"url": "https://example.org/"}` starts
`WEBLAND_SPAWN` with `--new-window` and the address (`202`: started, not yet
shown). Only `http` and `https` addresses with a host are accepted (`400`
otherwise); without `url` it opens an empty window. With no `WEBLAND_SPAWN`
the answer is `503`.

`POST /api/windows/{id}/close` asks a window to close (`200`, or `404` for no
such window).

`GET /api/audit?before=<ms>&since=<ms>&limit=<1..1000>` returns the journal,
newest first, 200 events by default. `before` (exclusive) gives the page
before the oldest event shown.

```json
[{"at": 1765900000000, "event": "opened", "who": {"key": "ann", "name": "Ann"},
  "agent": false, "window": {"id": 3, "title": "Example Domain - Google Chrome"}, "via": "api"}]
```

- `event` is `joined` or `left` for a viewer, and `opened` or `closed` for a
  window. Menus are not windows; dialogs are.
- `via` says how: `page` (a viewer, or a window's close button), `api`,
  `launcher`, `app` (the application on its own), or `start` (windows put
  back when the server started).
- A window opened or closed soon after someone asked for it is put down to
  them. That is a best guess: a window that opens by itself in those seconds
  is put down to them too. The journal is a history of activity, not
  evidence.
- The journal's directory and files are the server user's alone (`0700`,
  `0600`), and links in it are neither written to nor read.
- `opened` carries the window's first real title. Chrome calls a new window
  "Untitled" until its page loads.
- No two events share a millisecond, so `before` set to the oldest `at` shown
  gives the next page exactly.
- The journal is a file a day (UTC). Days older than 90 are deleted.

## Viewers

- **One window on its own.** `/?window=<id>` shows only that window, with its
  menus and dialogs, and the panel. The server sends that page the frames of
  that window alone. The viewer showing a window on its own sizes it; if
  several do, the first one does.
- **Agents.** `?viewer=agent` marks an automated viewer. While a person is
  connected an agent never sizes anything; its page scales windows down to
  fit instead.
- **Who sizes the desktop.** One viewer at a time: the person connected
  longest, or an agent when no person is there. Once the sizing viewer has
  pressed nothing for ten minutes, the next person to press a key or a button takes
  over. A page that does not size a
  window it shows scales it to fit, once its own size has settled.
- **Keyboard.** One `wl_seat` is shared, so the keyboard is leased. Whoever is
  typing keeps it while keys are held and for a second after the last one;
  everyone else's keys wait in order (up to 512 keys or 10 seconds), people
  ahead of agents. Each viewer's keys go to the window that viewer last
  clicked.
- **Keyboard layout.** Each viewer's keys are read with that viewer's own
  layout. With no layout picked in the settings, a page that types Cyrillic
  switches its viewer to `ru,us`, and back to the desktop's layout on the
  next Latin letter.
- **Back and forward.** The mouse's side buttons, the browser's back and
  forward keys, and the outer browser's own back button and swipe go to the
  focused window instead of leaving the page.

## Video and pacing

- **NVENC.** Where VA-API cannot encode (NVIDIA), windows are read back and
  encoded with FFmpeg's `h264_nvenc` in its low-latency mode.
- **Refresh rate.** The compositor draws at the pace of the fastest screen a
  person is watching on, and says so in `wl_output` and in `wp_presentation`
  feedback. Chrome takes its frame rate from that feedback, so a 120 Hz screen
  gets 120 frames a second.
- **Dialogs.** `xdg-foreign` lets a dialog from another Wayland connection,
  GTK's file chooser in Chrome for example, name the window it belongs to.
- **Hidden windows.** A window idles at two frames a second only when no
  viewer shows it: minimized, on another workspace, covered by another window
  or left out of a single-window page on every page that is open.
- **Cropped buffers.** A buffer the client crops with `wp_viewport`, as Chrome
  does while a window shrinks, is shown cropped.

## Where the README no longer holds

- On NVIDIA nothing is zero-copy: see the limits below.
- A client that draws its own titlebar and asks to (`xdg-decoration`) gets no
  second one from the desktop.
- Keys are sent as physical key codes and read with each viewer's own layout,
  so the same key can type different letters for two viewers.

## Known limits

- Chrome binds only the first `wl_seat` it is offered, so there is one seat
  for everyone. The keyboard lease above stands in for a seat per viewer.
- On NVIDIA each frame is read back to the CPU before NVENC, about a
  millisecond for a browser window. FFmpeg has no DRM PRIME to CUDA mapping, so
  zero-copy encoding would need CUDA interop of its own.
- A keyboard layout takes effect for a viewer's keys from when it arrives.
  Keys of theirs still waiting for the keyboard lease when they switch are
  read with the new layout.
- There is one output scale, the sizing viewer's. A viewer with a different
  device pixel ratio gets the picture scaled.
- Key to frame, measured in Chrome on the same machine, is about 8.5 ms: about 4.5 ms of Chrome itself, 2.5 ms of readback and encoding,
  1 ms of decoding, and the rest in transit.
