"""Disposable, loopback-testable Chromium mediation over CDP Fetch.

This is a qualification driver, not a production network boundary. Production
use still needs an OS-enforced egress broker and an isolated browser guest.
"""

from __future__ import annotations

import threading
import ipaddress
import re
import time
from dataclasses import dataclass
from typing import Any, Callable
from urllib.parse import urlsplit

from playwright.sync_api import Browser, BrowserContext, Page, Playwright, sync_playwright


def canonical_origin(url: str) -> str:
    """Return a strict HTTP(S) origin; malformed/credentialed URLs fail closed."""
    try:
        parsed = urlsplit(url)
        if parsed.scheme.lower() not in ("http", "https") or not parsed.hostname:
            raise ValueError("unsupported URL scheme or missing host")
        if parsed.username is not None or parsed.password is not None:
            raise ValueError("userinfo is forbidden")
        raw_host = parsed.hostname
        if "%" in raw_host:
            raise ValueError("scoped IP addresses are forbidden")
        try:
            ip = ipaddress.ip_address(raw_host)
            host = f"[{ip.compressed}]" if ip.version == 6 else ip.compressed
        except ValueError:
            host = raw_host.encode("idna").decode("ascii").lower().rstrip(".")
        port = parsed.port
        scheme = parsed.scheme.lower()
        if not host or any(c in host for c in "\r\n\x00"):
            raise ValueError("invalid host")
        default = 80 if scheme == "http" else 443
        return f"{scheme}://{host}" + (f":{port}" if port is not None and port != default else "")
    except (UnicodeError, ValueError, OSError) as exc:
        raise ValueError("invalid or unsupported URL") from exc


@dataclass(frozen=True)
class Budget:
    max_requests: int = 32
    max_duration_seconds: float = 30.0
    max_response_bytes: int = 2_000_000

    def __post_init__(self) -> None:
        if self.max_requests < 1 or self.max_duration_seconds <= 0 or self.max_response_bytes < 1:
            raise ValueError("budgets must be positive")


class PublicBrowser:
    """One disposable Chromium context with exact-origin grants and fail-closed routing."""

    def __init__(
        self,
        playwright: Playwright,
        *,
        executable_path: str,
        initial_origins: set[str],
        decide_origin: Callable[[str], bool],
        budget: Budget = Budget(),
    ) -> None:
        self._started = time.monotonic()
        self._budget = budget
        self._decide = decide_origin
        self._grants = {canonical_origin(x) for x in initial_origins}
        self._revoked = False
        self._lock = threading.Lock()
        self._request_count = 0
        self._response_bytes = 0
        self._reserved_response_bytes = 0
        self._events: list[dict[str, Any]] = []
        self._browser: Browser = playwright.chromium.launch(
            executable_path=executable_path,
            headless=True,
            args=["--no-sandbox", "--disable-dev-shm-usage", "--no-proxy-server",
                  "--disable-background-networking", "--disable-component-update",
                  "--disable-default-apps", "--disable-sync", "--no-first-run",
                  "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE 127.0.0.2"],
        )
        self._context: BrowserContext = self._browser.new_context(accept_downloads=False, service_workers="block")
        self._page: Page = self._context.new_page()
        self._cdp = self._context.new_cdp_session(self._page)
        self._cdp.send("Network.enable")
        self._cdp.send("Network.setCacheDisabled", {"cacheDisabled": True})
        self._cdp.send("Network.setBlockedURLs", {"urls": ["ws://*", "wss://*"]})
        self._cdp.send("Browser.setDownloadBehavior", {"behavior": "deny"})
        # Public research only reads already-rendered document content. Disabling
        # scripts removes beacon, popup, fetch, form-handler and SW script paths.
        self._cdp.send("Emulation.setScriptExecutionDisabled", {"value": True})
        self._cdp.on("Fetch.requestPaused", self._on_request)
        self._cdp.on("Network.loadingFinished", self._on_loading_finished)
        self._cdp.send("Fetch.enable", {"patterns": [
            {"urlPattern": "*", "requestStage": "Request"},
            {"urlPattern": "*", "requestStage": "Response"},
        ]})
        self._deadline_timer = threading.Timer(budget.max_duration_seconds, self._expire)
        self._deadline_timer.daemon = True
        self._deadline_timer.start()

    @property
    def page(self) -> Page:
        return self._page

    @property
    def events(self) -> list[dict[str, Any]]:
        return list(self._events)

    @property
    def request_count(self) -> int:
        return self._request_count

    @property
    def response_bytes(self) -> int:
        return self._response_bytes

    def revoke(self) -> None:
        with self._lock:
            self._revoked = True
            self._grants.clear()

    def _expire(self) -> None:
        # The timer only changes policy state; Fetch's owner thread performs CDP calls.
        self.revoke()

    def _deny(self, event: dict[str, Any], reason: str) -> None:
        self._events.append({"url": event.get("request", {}).get("url", ""), "decision": "deny", "reason": reason})
        try:
            self._cdp.send("Fetch.failRequest", {"requestId": event["requestId"], "errorReason": "BlockedByClient"})
        except Exception:
            pass

    def _on_request(self, event: dict[str, Any]) -> None:
        req = event.get("request", {})
        if "responseStatusCode" in event:
            headers = {str(h.get("name", "")).lower(): str(h.get("value", ""))
                       for h in event.get("responseHeaders", [])}
            raw_size = headers.get("content-length")
            try:
                size = int(raw_size) if raw_size is not None else -1
            except ValueError:
                size = -1
            if size < 0 or self._reserved_response_bytes + size > self._budget.max_response_bytes:
                self._deny(event, "response_byte_budget_or_unknown_length")
                return
            self._reserved_response_bytes += size
            try:
                self._cdp.send("Fetch.continueResponse", {"requestId": event["requestId"]})
            except Exception as exc:
                self._events.append({"url": req.get("url", ""), "decision": "error", "reason": str(exc)})
                self._deny(event, "response_continue_failed")
                self.revoke()
            return
        url, method = req.get("url", ""), req.get("method", "").upper()
        with self._lock:
            revoked = self._revoked
        if revoked:
            self._deny(event, "revoked")
            return
        if time.monotonic() - self._started >= self._budget.max_duration_seconds:
            self.revoke(); self._deny(event, "duration_budget"); return
        if self._request_count >= self._budget.max_requests:
            self._deny(event, "request_budget"); return
        self._request_count += 1
        if method not in ("GET", "HEAD"):
            self._deny(event, "mutating_method"); return
        try:
            origin = canonical_origin(url)
        except ValueError:
            self._deny(event, "invalid_or_unsupported_url"); return
        with self._lock:
            granted = origin in self._grants
        if not granted:
            # Approval is per exact scheme/host/port and re-run for every redirect hop.
            try:
                allowed = bool(self._decide(origin))
            except Exception:
                allowed = False
            with self._lock:
                allowed = allowed and not self._revoked
                if allowed:
                    self._grants.add(origin)
            if not allowed:
                self._deny(event, "origin_not_approved"); return
        self._events.append({"url": url, "origin": origin, "decision": "allow", "method": method})
        try:
            headers = req.get("headers", {})
            if isinstance(headers, dict):
                safe_headers = [{"name": str(k), "value": "" if str(k).lower() in
                                 ("cookie", "authorization", "proxy-authorization") else str(v)}
                                for k, v in headers.items()]
            else:
                safe_headers = [{**h, "value": ""} if str(h.get("name", "")).lower()
                                in ("cookie", "authorization", "proxy-authorization") else h
                                for h in headers]
            self._cdp.send("Fetch.continueRequest", {"requestId": event["requestId"], "headers": safe_headers})
        except Exception as exc:
            self._events.append({"url": url, "decision": "error", "reason": str(exc)})
            self.revoke()

    def _on_loading_finished(self, event: dict[str, Any]) -> None:
        self._response_bytes += int(event.get("encodedDataLength", 0))

    def citations(self) -> list[dict[str, str]]:
        """Return visible page title and HTTP(S) links from the current document."""
        result = self._page.evaluate("""() => ({title: document.title, links: [...document.querySelectorAll('a[href]')]
          .map(a => ({url: a.href, text: (a.innerText || a.textContent || '').trim()}))
          .filter(x => /^https?:/.test(x.url) && x.text).slice(0, 100)})""")
        for link in result["links"]:
            parsed = urlsplit(link["url"])
            link["url"] = parsed._replace(query="", fragment="").geturl()
            link["text"] = re.sub(r"(?i)\b[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}\b", "[redacted-email]", link["text"])
            link["text"] = re.sub(r"(?i)\b(?:token|secret|password|api[_-]?key)=?\s*[^\s&]+", "[redacted]", link["text"])
            link["text"] = re.sub(r"\b[A-Za-z0-9_-]{32,}\b", "[redacted-value]", link["text"])
        result["title"] = re.sub(r"\b[A-Za-z0-9_-]{32,}\b", "[redacted-value]", result["title"])
        return result

    def close(self) -> None:
        self._deadline_timer.cancel()
        self.revoke()
        try:
            self._context.close()
        finally:
            self._browser.close()


class DisposableSession:
    """Own one Playwright process and its fresh, disposable browser profile."""

    def __init__(self, *, executable_path: str, initial_origins: set[str], decide_origin: Callable[[str], bool], budget: Budget = Budget()) -> None:
        self._pw = sync_playwright().start()
        try:
            self.browser = PublicBrowser(self._pw, executable_path=executable_path,
                                         initial_origins=initial_origins, decide_origin=decide_origin, budget=budget)
        except Exception:
            self._pw.stop(); raise

    def close(self) -> None:
        try:
            self.browser.close()
        finally:
            self._pw.stop()

    def __enter__(self) -> "DisposableSession":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()
