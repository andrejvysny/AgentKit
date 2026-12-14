# Loopback browser policy lab

This probe measures whether a browser driver can stop a request before the
destination receives it. It starts two HTTP servers on `127.0.0.1` and
`127.0.0.2`, uses Chromium plus the preinstalled Python Playwright package,
and requires no package installation or external URL. Set `CHROMIUM` to
override the executable path.

Run from the AgentKit checkout:

```sh
python3 rust/scripts/browser-lab/browser_lab.py
```

The JSON report lists browser request events, events seen by each interception
hook, and requests measured at both servers. Both policies allow only the
first origin. Chromium also starts with external DNS names mapped to
`NOTFOUND`; page requests outside the two loopback origins are aborted and
counted as external attempts.

The current result covers three cases:

- An explicit top-level navigation to origin B is caught and blocked before
  origin B receives it.
- An image subresource to origin B is caught and blocked before contact.
- With Playwright's `context.route`, a page at A redirects to B. Chromium
  follows the redirect and B logs `/destination`; the route callback does not
  run for the second request.
- The comparison then repeats all three cases with CDP
  `Fetch.requestPaused`. CDP blocks the image, the explicit navigation, and
  the redirect target before origin B receives any requests.

On the Playwright route pass, A receives `/research` and `/to-other-origin`
once each, while B receives `/destination` once from the redirect. On the CDP
pass, A receives the same two paths once each (plus `/favicon.ico`); B receives
no additional requests. Neither pass makes an external request. The report
also records the direct B navigation separately from the redirected one.

CDP Fetch appears able to enforce redirect policy in this Chromium run. That
does not establish that the production driver exposes the same hook: Tauri's
current `WebviewBuilder::on_navigation` callback is synchronous, covers
top-level navigation only, and offers neither subresource interception nor a
pause/resume owner-approval flow. The lab does not certify production
Tauri/WebKit ordering or isolation from non-loopback network traffic.

## Disposable mediated session

`mediation.py` provides a separate synchronous CDP Fetch driver used by
`test_mediation.py`. It starts a fresh Chromium process and context, asks for
exact normalized scheme/host/port approval on each new origin (including each
redirect hop), and checks the decision before releasing the paused request.
It fails closed for invalid URLs, non-GET/HEAD methods, revoked sessions,
request limits, oversized declared response bodies, and responses without a
Content-Length. JavaScript and service workers are disabled for the public
research profile; WebSocket URLs are blocked, cookie/auth request headers are
cleared before requests continue. `citations()` returns the current page title
and visible HTTP(S) links with query strings and common secret patterns
redacted. Cookie values can exist inside the isolated run, but are never sent on
a subsequent request and are destroyed when that process closes.

Run the local synthetic adversarial checks with:

```sh
python3 -m unittest discover -s rust/scripts/browser-lab -p 'test_*.py' -v
```

The byte limit can only be enforced before releasing a response when the server
provides a Content-Length; the driver rejects unknown lengths and the lab
doesn't claim to protect against a malicious Chromium binary or OS network
bypass. Production still requires the dedicated browser guest and host-enforced
broker-only egress called out by W02.

Synthetic hostile HTML also attempts cross-origin frame loads, service worker
registration, `sendBeacon`, POST fetch, WebSockets, and `window.open`. The test
asserts these produce no side effects under the no-JavaScript public profile;
the cross-origin child frame is independently denied at the CDP request pause.
This does not qualify manually initiated target-blank popup handling or a
JavaScript-enabled browser mode.
