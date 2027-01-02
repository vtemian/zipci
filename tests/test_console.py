"""Offline DOM checks in an isolated Chromium profile. Run with python3 tests/test_console.py."""
import hashlib
import http.server
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
CHROME = (
    os.getenv("CHROME")
    or shutil.which("google-chrome")
    or shutil.which("google-chrome-stable")
    or shutil.which("chromium")
    or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
)


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = self.path.split("?")[0]
        if path == "/favicon.ico":
            self.send_response(204)
            self.end_headers()
            return
        if path == "/fixture.js":
            self.server.fixture_requested.set()
        site = self.server.site
        if (site and path == "/") or (not site and path == "/about"):
            page = site / "index.html" if site else ROOT / "web/landing.html"
            body = page.read_bytes().replace(
                b"</body>", b'<script type="module" src="/demo-test.js"></script></body>'
            )
            mime = "text/html"
        elif path in ("/landing.js", "/landing.css", "/stack.svg", "/demo-test.js",
                      "/build.mjs", "/pipeline.mjs"):
            if path == "/demo-test.js":
                self.server.fixture_requested.set()
            file = {"/demo-test.js": "tests/landing.js",
                    "/build.mjs": "examples/build-demo/build.mjs", "/pipeline.mjs": "examples/build-demo/pipeline.mjs"}
            if site and path != "/demo-test.js":
                body = (site / path[1:]).read_bytes()
            else:
                body = (ROOT / file.get(path, "web" + path)).read_bytes()
            mime = {"/landing.css": "text/css", "/stack.svg": "image/svg+xml"}.get(path, "text/javascript")
        elif site:
            self.send_error(404)
            return
        elif path in ("/app.css", "/app.js", "/fixture.js"):
            file = ROOT / ("tests/console.js" if path == "/fixture.js" else "web" + path)
            mime = "text/css" if path.endswith("css") else "text/javascript"
            body = file.read_bytes()
        else:
            body = (ROOT / "web/index.html").read_bytes().replace(
                b"<script defer", b'<script src="/fixture.js"></script><script defer'
            )
            mime = "text/html"
        self.send_response(200)
        if site:
            # The public site has one header rule covering all paths.
            for line in (site / "_headers").read_text().splitlines()[1:]:
                name, value = line.strip().split(": ", 1)
                self.send_header(name, value)
        else:
            self.send_header("Content-Security-Policy", "default-src 'self'; object-src 'none'; base-uri 'none'")
        self.send_header("Content-Type", mime + ";charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != "/verdict":
            self.send_error(404)
            return
        self.server.verdict = self.rfile.read(int(self.headers["Content-Length"])).decode()
        self.send_response(204)
        self.end_headers()
        self.server.done.set()

    def log_message(self, *_):
        pass


class Console(unittest.TestCase):
    def wait_for_browser(self, browser, errors, path, event, timeout, stage):
        deadline = time.monotonic() + timeout
        while not event.wait(0.1):
            code = browser.poll()
            if code is not None or time.monotonic() >= deadline:
                reason = "timed out" if code is None else f"exited with {code}"
                errors.seek(max(0, errors.tell() - 2048))
                detail = errors.read(2048).decode(errors="replace")
                self.fail(f"{CHROME} {reason} while {stage} for {path}\n{detail}")

    def check_page(self, path, width=1100, site=None):
        with tempfile.TemporaryDirectory() as profile, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            server.site = site
            server.done = threading.Event()
            server.fixture_requested = threading.Event()
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                with tempfile.TemporaryFile() as errors, subprocess.Popen([
                    CHROME, "--headless", "--no-first-run", "--disable-background-networking",
                    "--disable-gpu", "--disable-component-update",
                    "--disable-extensions", "--user-data-dir=" + profile,
                    "--window-size=%d,900" % width,
                    "http://127.0.0.1:%s%s" % (server.server_port, path)
                ], stdout=subprocess.DEVNULL, stderr=errors) as browser:
                    try:
                        # A cold browser can spend more than 15s starting on a fresh runner.
                        self.wait_for_browser(browser, errors, path, server.fixture_requested, 60, "loading the fixture")
                        self.wait_for_browser(browser, errors, path, server.done, 15, "waiting for a verdict")
                        self.assertEqual(server.verdict, "passed")
                    finally:
                        if browser.poll() is None:
                            browser.terminate()
                            try:
                                browser.wait(timeout=2)
                            except subprocess.TimeoutExpired:
                                browser.kill()
            finally:
                server.shutdown()

    def test_landing(self):
        self.check_page("/about", 375)

    def test_public_site(self):
        with tempfile.TemporaryDirectory() as tmp:
            site = Path(tmp) / "public"
            subprocess.run([sys.executable, ROOT / "scripts/landing.py", site], check=True)
            self.assertEqual({file.name for file in site.iterdir()}, {
                "index.html", "landing.css", "landing.js", "stack.svg",
                "pipeline.mjs", "build.mjs", "mark.svg", "console.png",
                "_headers", "_redirects",
            })
            page = (site / "index.html").read_text(encoding="utf-8")
            for asset in ("landing.js", "landing.css"):
                version = hashlib.sha256((site / asset).read_bytes()).hexdigest()[:12]
                self.assertIn(f'"/{asset}?v={version}"', page)
            self.assertIn("<title>ZipCI · CI for coding agents</title>", page)
            self.assertIn('property="og:title" content="ZipCI · CI for coding agents"', page)
            self.assertNotIn("signin", page)
            self.assertEqual(page.count('href="#get-started">Install ZipCI'), 2)
            self.assertIn('rel="canonical" href="https://tryzipci.com/"', page)
            self.check_page("/?utm_source=github", site=site)

    def test_history(self):
        self.check_page("/?test=history")
        self.check_page("/?test=history", 820)
        self.check_page("/?test=history", 375)

    def test_detail(self):
        self.check_page("/runs/app/101?test=detail", 375)
        self.check_page("/runs/app/101?test=reader&job=%40runner")
        self.check_page("/runs/app/101?test=cancel")
        self.check_page("/runs/app/101?test=title")
        self.check_page("/runs/app/101?test=many", 375)
        self.check_page("/runs/app/101?test=early")
        self.check_page("/runs/app/101?test=selected-job")

    def test_logs(self):
        self.check_page("/runs/app/101?test=logs", 375)
        self.check_page("/runs/app/101?test=live")
        self.check_page("/runs/app/101?test=parts", 375)

    def test_results(self):
        self.check_page("/runs/app/101?test=tests&view=tests", 375)
        self.check_page("/runs/app/101?test=artifacts&view=artifacts", 375)

    def test_expired_data(self):
        for view in ("jobs", "tests", "artifacts"):
            with self.subTest(view=view):
                self.check_page("/runs/app/101?test=expired&view=" + view, 375)

    def test_deployments(self):
        for scenario in ("deploy", "reader", "ineligible", "selected-job", "deploy-pages",
                         "recover-requester", "recover-applied", "recover-unchanged"):
            with self.subTest(scenario=scenario):
                self.check_page("/?repo=app&view=deployments&run=101&test=" + scenario, 375)

    def test_setup(self):
        self.check_page("/?test=admin")
        self.check_page("/?setup=1&test=no-admin")
        self.check_page("/?test=setup", 375)
        self.check_page("/?setup=1&test=setup-errors", 375)

    def test_auth(self):
        self.check_page("/?test=auth", 390)


if __name__ == "__main__":
    unittest.main()
