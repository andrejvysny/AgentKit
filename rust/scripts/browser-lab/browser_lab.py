#!/usr/bin/env python3
"""Loopback-only Chromium probe for browser policy-hook coverage.

No package install or network access is needed. Run with the system Chromium
and Python Playwright already present in the environment:

    python3 rust/scripts/browser-lab/browser_lab.py
"""

from __future__ import annotations

import json
import os
import shutil
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from playwright.sync_api import Error as PlaywrightError
from playwright.sync_api import sync_playwright


ROOT = Path(__file__).resolve().parent
CHROME = os.environ.get("CHROMIUM", shutil.which("chromium") or "")
ORIGINS = ("http://127.0.0.1", "http://127.0.0.2")


class RequestLog:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.paths: list[str] = []

    def add(self, path: str) -> None:
        with self.lock:
            self.paths.append(path)

    def snapshot(self) -> list[str]:
        with self.lock:
            return list(self.paths)


class QuietServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def make_server(host: str, pages: dict[str, tuple[int, str]]) -> tuple[QuietServer, RequestLog]:
    log = RequestLog()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802 - BaseHTTPRequestHandler API
            log.add(self.path)
            status, body = pages.get(self.path, (404, "not found"))
            self.send_response(status)
            if status in (301, 302, 303, 307, 308):
                self.send_header("Location", body)
                self.send_header("Content-Length", "0")
            else:
                content_type = "image/gif" if self.path.endswith(".gif") else "text/html; charset=utf-8"
                self.send_header("Content-Type", content_type)
                encoded = body.encode("utf-8")
                self.send_header("Content-Length", str(len(encoded)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if status not in (301, 302, 303, 307, 308):
                self.wfile.write(encoded)

        def log_message(self, _format: str, *_args: Any) -> None:
            pass

    server = QuietServer((host, 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, log


def origin(server: QuietServer) -> str:
    return f"http://{server.server_address[0]}:{server.server_port}"


def is_loopback_origin(url: str, origins: tuple[str, str]) -> bool:
    parsed = urlsplit(url)
    return f"{parsed.scheme}://{parsed.netloc}" in origins


def main() -> int:
    if not CHROME or not Path(CHROME).exists():
        raise SystemExit("Chromium not found; set CHROMIUM to its executable path.")

    b_pages = {
        "/destination": (200, "<!doctype html><title>destination</title>"),
        "/pixel.gif": (200, "GIF89a"),
    }
    b, b_log = make_server("127.0.0.2", b_pages)
    a_pages = {
        "/favicon.ico": (404, ""),
        "/research": (
            200,
            f'<!doctype html><title>research</title><img src="{origin(b)}/pixel.gif">',
        ),
        "/to-other-origin": (302, f"{origin(b)}/destination"),
    }
    a, a_log = make_server("127.0.0.1", a_pages)
    origin_a, origin_b = origin(a), origin(b)
    allowed_origins = (origin_a,)
    observed: list[dict[str, str]] = []
    browser_requests: list[dict[str, str]] = []
    denied: list[dict[str, str]] = []
    cdp_observed: list[dict[str, str]] = []
    cdp_denied: list[dict[str, str]] = []
    external_attempts: list[str] = []

    def policy_route(route: Any) -> None:
        request = route.request
        record = {
            "url": request.url,
            "resource_type": request.resource_type,
            "kind": "navigation" if request.is_navigation_request() else "subresource",
        }
        observed.append(record)
        if not is_loopback_origin(request.url, (origin_a, origin_b)):
            external_attempts.append(request.url)
            route.abort("blockedbyclient")
        elif not is_loopback_origin(request.url, allowed_origins):
            denied.append(record)
            route.abort("blockedbyclient")
        else:
            route.continue_()

    scenarios: dict[str, str] = {}
    try:
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(
                executable_path=CHROME,
                headless=True,
                args=[
                    "--no-sandbox",
                    "--disable-dev-shm-usage",
                    "--no-proxy-server",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-default-apps",
                    "--disable-sync",
                    "--no-first-run",
                    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE 127.0.0.2",
                ],
            )
            try:
                context = browser.new_context()
                context.route("**/*", policy_route)

                # First page load allows origin A, while its cross-origin image
                # is denied before origin B sees a request.
                page = context.new_page()
                page.on(
                    "request",
                    lambda request: browser_requests.append(
                        {
                            "url": request.url,
                            "resource_type": request.resource_type,
                            "kind": "navigation" if request.is_navigation_request() else "subresource",
                        }
                    ),
                )
                page.goto(f"{origin_a}/research", wait_until="load")
                scenarios["subresource"] = "completed with cross-origin image blocked"

                # A user navigation to origin B is also intercepted before contact.
                try:
                    page.goto(f"{origin_b}/destination", wait_until="load", timeout=3000)
                except PlaywrightError:
                    pass
                scenarios["navigation"] = "cross-origin document navigation blocked before contact"

                # The A response is contacted and returns a redirect. Chromium
                # follows B's target without another route callback.
                try:
                    page.goto(f"{origin_a}/to-other-origin", wait_until="load", timeout=3000)
                except PlaywrightError:
                    pass
                scenarios["redirect"] = "redirect target reached origin B without invoking the route policy hook"

                # Repeat the same navigation set in a clean context using
                # CDP's Fetch domain, which pauses each network request.
                context.close()
                cdp_context = browser.new_context()
                cdp_page = cdp_context.new_page()
                cdp_session = cdp_context.new_cdp_session(cdp_page)
                cdp_session.send("Network.enable")
                cdp_session.send("Network.setCacheDisabled", {"cacheDisabled": True})

                def cdp_policy(event: dict[str, Any]) -> None:
                    request = event["request"]
                    record = {
                        "url": request["url"],
                        "resource_type": event.get("resourceType", "unknown"),
                        "kind": "navigation" if event.get("resourceType") == "Document" else "subresource",
                    }
                    cdp_observed.append(record)
                    if not is_loopback_origin(request["url"], (origin_a, origin_b)):
                        external_attempts.append(request["url"])
                        cdp_session.send(
                            "Fetch.failRequest",
                            {"requestId": event["requestId"], "errorReason": "BlockedByClient"},
                        )
                    elif not is_loopback_origin(request["url"], allowed_origins):
                        cdp_denied.append(record)
                        cdp_session.send(
                            "Fetch.failRequest",
                            {"requestId": event["requestId"], "errorReason": "BlockedByClient"},
                        )
                    else:
                        cdp_session.send("Fetch.continueRequest", {"requestId": event["requestId"]})

                cdp_session.on("Fetch.requestPaused", cdp_policy)
                cdp_session.send("Fetch.enable", {"patterns": [{"urlPattern": "*", "requestStage": "Request"}]})
                cdp_page.goto(f"{origin_a}/research", wait_until="load")
                try:
                    cdp_page.goto(f"{origin_b}/destination", wait_until="load", timeout=3000)
                except PlaywrightError:
                    pass
                try:
                    cdp_page.goto(f"{origin_a}/to-other-origin", wait_until="load", timeout=3000)
                except PlaywrightError:
                    pass
                scenarios["cdp_fetch"] = "CDP Fetch paused each request; cross-origin redirect target denied before contact"
            finally:
                browser.close()
    finally:
        a.shutdown()
        b.shutdown()
        a.server_close()
        b.server_close()

    request_counts = {
        "origin_a": Counter(a_log.snapshot()),
        "origin_b": Counter(b_log.snapshot()),
    }
    route_request_counts = {
        "origin_a": Counter({"/research": 1, "/to-other-origin": 1}),
        "origin_b": Counter({"/destination": 1}),
    }
    cdp_request_counts = {
        key: request_counts[key] - route_request_counts[key] for key in request_counts
    }
    assert request_counts["origin_a"] == Counter(
        {"/research": 2, "/to-other-origin": 2, "/favicon.ico": 1}
    ), request_counts
    assert request_counts["origin_b"] == Counter({"/destination": 1}), request_counts
    assert not external_attempts, external_attempts
    assert len(denied) == 2, denied
    assert sum(item["kind"] == "navigation" for item in denied) == 1, denied
    assert sum(item["kind"] == "subresource" for item in denied) == 1, denied
    redirect_url = f"{origin_b}/destination"
    assert sum(item["url"] == redirect_url for item in browser_requests) == 2, browser_requests
    assert sum(item["url"] == redirect_url for item in observed) == 1, observed
    assert not cdp_request_counts["origin_b"], cdp_request_counts
    assert cdp_request_counts["origin_a"] == Counter(
        {"/research": 1, "/to-other-origin": 1, "/favicon.ico": 1}
    ), cdp_request_counts
    assert sum(item["url"] == redirect_url for item in cdp_denied) == 2, cdp_denied
    assert len(cdp_denied) == 3, cdp_denied

    report = {
        "browser": Path(CHROME).name,
        "origins": {"allowed": origin_a, "denied": origin_b},
        "policy": "allow only the first loopback origin; route every request before contact",
        "scenarios": {
            **scenarios,
            "redirect": "redirect target reached origin B without invoking the route policy hook",
        },
        "measured": {
            "requests_at_origin_a": dict(request_counts["origin_a"]),
            "requests_at_origin_b": dict(request_counts["origin_b"]),
            "intercepted_requests": observed,
            "browser_request_events": browser_requests,
            "blocked_requests": denied,
            "external_attempts": external_attempts,
            "redirect_targets_missing_from_policy_hook": [redirect_url],
            "cdp_fetch_intercepted_requests": cdp_observed,
            "cdp_fetch_blocked_requests": cdp_denied,
            "cdp_fetch_request_counts": {
                "origin_a": dict(cdp_request_counts["origin_a"]),
                "origin_b": dict(cdp_request_counts["origin_b"]),
            },
        },
        "unsupported_findings": [
            "The route hook gates an explicit top-level navigation and a cross-origin subresource before contact.",
            "The synthetic cross-origin redirect was followed to origin B without invoking the route hook; this driver hook cannot enforce per-hop approval for redirects.",
            "The CDP Fetch.requestPaused hook did intercept the redirect target and blocked it before origin B received a request in this Chromium run.",
            "Tauri WebviewBuilder::on_navigation is a synchronous top-level navigation callback; it does not expose a subresource interception hook or a pause/resume owner-approval flow.",
            "This lab does not certify production Tauri/WebKit callback ordering, browser persistence, or non-loopback network isolation.",
        ],
    }
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
