"""Synthetic adversarial tests for the disposable CDP browser mediator."""

from __future__ import annotations

import os
import shutil
import threading
import time
import unittest
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from mediation import Budget, DisposableSession, canonical_origin


CHROME = os.environ.get("CHROMIUM", shutil.which("chromium") or "")


class Log:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.paths: list[str] = []
        self.cookie_headers: dict[str, list[str | None]] = {}

    def add(self, path: str, cookie: str | None = None) -> None:
        with self.lock:
            self.paths.append(path)
            self.cookie_headers.setdefault(path, []).append(cookie)

    def counts(self) -> Counter[str]:
        with self.lock:
            return Counter(self.paths)

    def clear(self) -> None:
        with self.lock:
            self.paths.clear()
            self.cookie_headers.clear()


class LabServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def server(host: str, pages: dict[str, tuple[int, str]]) -> tuple[LabServer, Log]:
    log = Log()

    class Handler(BaseHTTPRequestHandler):
        def _respond(self, method: str) -> None:
            log.add(self.path, self.headers.get("Cookie"))
            status, body = pages.get(self.path, (404, "missing"))
            body = body.replace("PORT_B", str(getattr(self.server, "port_b", "")))
            self.send_response(status)
            if status in (301, 302, 303, 307, 308):
                self.send_header("Location", body)
                self.send_header("Content-Length", "0")
            else:
                encoded = body.encode()
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(encoded)))
            self.send_header("Cache-Control", "no-store")
            if self.path == "/set-cookie":
                self.send_header("Set-Cookie", "synthetic=secret; HttpOnly; SameSite=Lax")
            self.end_headers()
            if status not in (301, 302, 303, 307, 308) and method != "HEAD":
                self.wfile.write(encoded)

        def do_GET(self) -> None:  # noqa: N802
            self._respond("GET")

        def do_POST(self) -> None:  # noqa: N802
            self._respond("POST")

        def log_message(self, *_: object) -> None:
            pass

    srv = LabServer((host, 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, log


@unittest.skipUnless(CHROME and os.path.exists(CHROME), "system Chromium required")
class BrowserMediationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.b, cls.b_log = server("127.0.0.2", {
            "/destination": (200, "<!doctype html><title>source B</title><a href='/citation?token=longsecret'>Evidence</a><a href='/citation' >api_key=anothersecret</a>"),
            "/citation": (200, "citation"),
            "/set-cookie": (200, "<!doctype html><title>private</title>"),
            "/large": (200, "x" * 1024),
            "/submit": (200, "submitted"),
            "/frame": (200, "<!doctype html><title>frame</title>"),
            "/popup": (200, "<!doctype html><title>popup</title>"),
        })
        cls.a, cls.a_log = server("127.0.0.1", {
            "/redirect": (302, f"http://127.0.0.2:{cls.b.server_address[1]}/destination"),
            "/form": (200, "<!doctype html><form method='post' action='/submit'><button>go</button></form>"),
            "/set-cookie": (200, "<!doctype html><title>one</title>"),
            "/large": (200, "x" * 1024),
            "/threat": (200, """<!doctype html><title>synthetic adversarial page</title>
              <iframe src='http://127.0.0.2:PORT_B/frame'></iframe>
              <script>
                navigator.serviceWorker.register('/sw.js');
                navigator.sendBeacon('/beacon', 'synthetic');
                fetch('/script-side-effect', {method:'POST', body:'synthetic'});
                new WebSocket('ws://127.0.0.2:PORT_B/socket');
                window.open('http://127.0.0.2:PORT_B/popup');
              </script>
              <a target='_blank' href='http://127.0.0.2:PORT_B/popup'>open source</a>"""),
        })
        cls.origin_a = f"http://127.0.0.1:{cls.a.server_address[1]}"
        cls.origin_b = f"http://127.0.0.2:{cls.b.server_address[1]}"
        cls.a.port_b = cls.b.server_address[1]

    @classmethod
    def tearDownClass(cls) -> None:
        for srv in (cls.a, cls.b):
            srv.shutdown(); srv.server_close()

    def open(self, decision=lambda _origin: False, origins=None, budget=Budget()):
        self.a_log.clear(); self.b_log.clear()
        return DisposableSession(executable_path=CHROME,
                                 initial_origins=origins or {self.origin_a},
                                 decide_origin=decision, budget=budget)

    def test_strict_origin_normalization(self) -> None:
        self.assertEqual(canonical_origin("HTTPS://ExAmPle.com:443/a?q=1"), "https://example.com")
        self.assertEqual(canonical_origin("http://example.com:8080/a"), "http://example.com:8080")
        self.assertEqual(canonical_origin("http://[::1]:80/a"), "http://[::1]")
        for bad in ("file:///etc/passwd", "javascript:alert(1)", "http://user:pass@example.com", "//example.com", "http://[fe80::1%25eth0]/"):
            with self.assertRaises(ValueError):
                canonical_origin(bad)

    def test_redirect_hop_pauses_and_requires_separate_origin_decision(self) -> None:
        prompts: list[str] = []
        with self.open(lambda origin: prompts.append(origin) or False) as session:
            with self.assertRaises(Exception):
                session.browser.page.goto(self.origin_a + "/redirect", timeout=3000)
        self.assertEqual(prompts, [self.origin_b])
        self.assertEqual(self.b_log.counts()["/destination"], 0)

    def test_redirect_hop_can_be_approved_and_citation_extracted(self) -> None:
        prompts: list[str] = []
        with self.open(lambda origin: prompts.append(origin) or origin == self.origin_b) as session:
            page = session.browser.page
            page.goto(self.origin_a + "/redirect", wait_until="load")
            citation = session.browser.citations()
            self.assertEqual(citation["title"], "source B")
            self.assertEqual(citation["links"][0]["text"], "Evidence")
            self.assertEqual(citation["links"][0]["url"], self.origin_b + "/citation")
            self.assertIn("[redacted]", citation["links"][1]["text"])
        self.assertEqual(prompts, [self.origin_b])
        self.assertGreaterEqual(self.b_log.counts()["/destination"], 1)

    def test_revoke_blocks_later_hops(self) -> None:
        with self.open(lambda _origin: True) as session:
            session.browser.page.goto(self.origin_a + "/set-cookie", wait_until="load")
            session.browser.revoke()
            with self.assertRaises(Exception):
                session.browser.page.goto(self.origin_a + "/large", timeout=3000)
        self.assertEqual(self.a_log.counts()["/large"], 0)

    def test_duration_deadline_revokes_grants(self) -> None:
        with self.open(budget=Budget(max_duration_seconds=0.25)) as session:
            time.sleep(0.35)
            with self.assertRaises(Exception):
                session.browser.page.goto(self.origin_a + "/large", timeout=3000)
        self.assertEqual(self.a_log.counts()["/large"], 0)

    def test_mutation_and_excess_response_are_blocked_before_body(self) -> None:
        with self.open(budget=Budget(max_response_bytes=256)) as session:
            page = session.browser.page
            page.goto(self.origin_a + "/form", wait_until="load")
            page.locator("button").click(timeout=1500)
            with self.assertRaises(Exception):
                page.goto(self.origin_a + "/large", timeout=3000)
        self.assertEqual(self.a_log.counts()["/submit"], 0)
        self.assertEqual(self.a_log.counts()["/large"], 1)  # headers seen; oversized body was not released

    def test_request_budget_and_ephemeral_cookie_state(self) -> None:
        with self.open(budget=Budget(max_requests=3)) as session:
            page = session.browser.page
            page.goto(self.origin_a + "/set-cookie", wait_until="load")
            self.assertEqual(session.browser.request_count, 1)
            self.assertEqual(len(page.context.cookies()), 1)
            page.goto(self.origin_a + "/large", wait_until="load")
            self.assertEqual(self.a_log.cookie_headers["/large"], [""])
            with self.assertRaises(Exception):
                page.goto(self.origin_a + "/form", timeout=3000)
            self.assertIn("request_budget", [e.get("reason") for e in session.browser.events])
        self.assertEqual(self.a_log.counts()["/large"], 1)
        with self.open() as session:
            self.assertEqual(session.browser.page.context.cookies(), [])

    def test_scripts_workers_beacons_websockets_and_popup_paths_are_inert(self) -> None:
        with self.open() as session:
            page = session.browser.page
            threat_url = self.origin_a + "/threat"
            page.goto(threat_url, wait_until="load")
            self.assertEqual(len(page.context.pages), 1)
            self.assertTrue(any("127.0.0.2" in e.get("url", "") and e.get("decision") == "deny"
                                for e in session.browser.events))
        self.assertEqual(self.a_log.counts()["/sw.js"], 0)
        self.assertEqual(self.a_log.counts()["/beacon"], 0)
        self.assertEqual(self.a_log.counts()["/script-side-effect"], 0)
        self.assertEqual(self.b_log.counts()["/frame"], 0)
        self.assertEqual(self.b_log.counts()["/socket"], 0)
        self.assertEqual(self.b_log.counts()["/popup"], 0)


if __name__ == "__main__":
    unittest.main()
