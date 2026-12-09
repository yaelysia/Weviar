"""The package smoke must follow actual HTTP assets, including missing CSS routes."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
from pathlib import Path
import tempfile
import threading
import unittest
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, build_opener


script = Path(__file__).resolve().parents[1] / 'tools/test-node-package.py'
spec = importlib.util.spec_from_file_location('test_node_package', script)
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)


class PackageAssetsTest(unittest.TestCase):
    def setUp(self):
        self.requests = []
        self.routes = {
            '/': ('text/html', b'''<!doctype html><script>/* inline */</script>
                <script src="/nodes.js?version=1#entry" defer></script>
                <link rel="stylesheet" href="styles/panel.css">
                <script src="https://example.invalid/external.js"></script>
                <link rel="icon" href="/favicon.ico">'''),
            '/nodes.js?version=1': ('application/javascript; charset=utf-8', b'window.ready = true;'),
            '/styles/panel.css': ('text/css; charset=utf-8', b'body { color: black; }'),
        }
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.assets = Path(folder.name)
        for route, (_, content) in self.routes.items():
            if route == '/':
                continue
            asset = self.assets / urlsplit(route).path.lstrip('/')
            asset.parent.mkdir(parents=True, exist_ok=True)
            asset.write_bytes(content)
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                owner.requests.append(self.path)
                content_type, body = owner.routes.get(self.path, ('text/plain', b'not found'))
                self.send_response(200 if self.path in owner.routes else 404)
                self.send_header('Content-Type', content_type)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.addCleanup(self.close_server)
        self.origin = f'http://127.0.0.1:{self.server.server_port}'
        self.opener = build_opener(ProxyHandler({}))

    def close_server(self):
        self.server.shutdown()
        self.thread.join()
        self.server.server_close()

    def test_follows_local_scripts_and_styles_from_the_page(self):
        package.verify_page_assets(self.opener, self.origin, self.assets)
        self.assertCountEqual(self.requests, ['/', '/nodes.js?version=1', '/styles/panel.css'])

    def test_missing_stylesheet_route_fails(self):
        del self.routes['/styles/panel.css']
        with self.assertRaises(HTTPError) as failure:
            package.verify_page_assets(self.opener, self.origin, self.assets)
        self.assertEqual(failure.exception.code, 404)
        self.assertTrue(failure.exception.url.endswith('/styles/panel.css'))

    def test_successful_response_with_wrong_mime_or_empty_asset_fails(self):
        cases = [
            ('/nodes.js?version=1', 'text/html', b'<html>fallback</html>', 'MIME'),
            ('/styles/panel.css', 'application/javascript', b'body {}', 'MIME'),
            ('/nodes.js?version=1', 'text/javascript', b' \n', 'empty script'),
        ]
        for resource, content_type, body, message in cases:
            with self.subTest(resource=resource, content_type=content_type, body=body):
                previous = self.routes[resource]
                self.routes[resource] = (content_type, body)
                try:
                    with self.assertRaisesRegex(AssertionError, message):
                        package.verify_page_assets(self.opener, self.origin, self.assets)
                finally:
                    self.routes[resource] = previous

    def test_correct_mime_with_wrong_or_truncated_asset_fails(self):
        for resource, content in (
            ('/nodes.js?version=1', b'/* valid JavaScript, wrong route content */'),
            ('/styles/panel.css', b'body { color: black;'),
        ):
            with self.subTest(resource=resource):
                previous = self.routes[resource]
                self.routes[resource] = (previous[0], content)
                try:
                    with self.assertRaisesRegex(AssertionError, 'does not match the packaged asset'):
                        package.verify_page_assets(self.opener, self.origin, self.assets)
                finally:
                    self.routes[resource] = previous

    def test_page_without_local_assets_fails(self):
        self.routes['/'] = ('text/html', b'<html>error page</html>')
        with self.assertRaisesRegex(AssertionError, 'local scripts and styles'):
            package.verify_page_assets(self.opener, self.origin, self.assets)


if __name__ == '__main__':
    unittest.main()
