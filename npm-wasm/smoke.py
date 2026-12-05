"""Exercise the packaged module in a sandboxed iframe without COOP/COEP."""
import argparse
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
from threading import Thread

from PIL import Image, ImageDraw
from playwright.sync_api import sync_playwright


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path)
    parser.add_argument("cli", type=Path)
    parser.add_argument("--module-url", help="Exercise a published CDN module instead of the packaged file.")
    args = parser.parse_args()
    with tarfile.open(args.package, "r:gz") as archive:
        manifest = json.load(archive.extractfile("package/package.json"))
        assert manifest["name"] == "openvector-wasm"
        assert manifest["license"] == "AGPL-3.0-only"
        modules = {name: archive.extractfile(f"package/{name}").read()
                   for name in ("engine.mjs", "index.mjs")}
    with tempfile.TemporaryDirectory() as isolated:
        directory = Path(isolated)
        image = Image.new("RGB", (32, 32), "white")
        ImageDraw.Draw(image).rectangle((7, 7, 25, 25), fill="#a30068")
        cases = []
        expected = []
        for fmt in ("png", "jpeg", "bmp", "gif", "tiff", "png"):
            path = directory / f"example.{fmt}"
            image.save(path)
            layout = len(expected) == 5
            options = {"layout": "stacked", "thinStroke": True} if layout else {}
            flags = ["--layout", "stacked", "--thin-stroke"] if layout else []
            cases.append([base64.b64encode(path.read_bytes()).decode(), options])
            expected.append(subprocess.check_output(
                [str(args.cli.resolve()), "vectorize", str(path), "--format", "svg", *flags],
                cwd=directory, timeout=60,
            ).decode('utf-8'))
    class FixtureServer(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/":
                payload, content_type = b"<title>Worker package smoke</title>", "text/html"
            elif self.path == "/favicon.ico":
                self.send_response(204)
                self.end_headers()
                return
            elif self.path[1:] in modules:
                payload, content_type = modules[self.path[1:]], "text/javascript"
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Access-Control-Allow-Origin", "*")
            self.end_headers()
            self.wfile.write(payload)

    with ThreadingHTTPServer(("127.0.0.1", 0), FixtureServer) as server:
        server_thread = Thread(target=server.serve_forever)
        server_thread.start()
        origin = f"http://127.0.0.1:{server.server_port}"
        try:
            result = run_worker(origin, args.module_url or f"{origin}/index.mjs", cases)
        finally:
            server.shutdown()
            server_thread.join()
    assert "failure" not in result, result
    assert result["isolated"] is False
    assert result["svg"] == expected
    assert result["retry"] == expected[0]
    assert result["reuse"] == expected[0]
    assert len(result["errors"]) == 2, result["errors"]
    assert "Unsupported image format" in result["errors"][0]
    assert "valid layout" in result["errors"][1]
    print(f"{len(cases)} conversions matched the CLI in a non-isolated iframe module worker; errors and reuse passed.")


def run_worker(origin, module_url, cases):
    worker = "import createTracer from " + json.dumps(module_url) + ";\n" + '''
        const tracerReady = createTracer();
        const bytes = string => Uint8Array.from(atob(string), character => character.charCodeAt(0));
        self.onmessage = async ({ data }) => {
          try {
            const tracer = await tracerReady;
            const svg = data.map(([encoded, options], index) => {
              const image = bytes(encoded);
              return tracer.convert(index === 1 ? image.buffer : image, options);
            });
            const errors = [];
            for (const [image, options] of [[bytes('AAAA'), {}], [bytes(data[0][0]), { layout: 'invalid' }]]) {
              try { tracer.convert(image, options); }
              catch (error) { errors.push(error.message); }
            }
            const retry = tracer.convert(bytes(data[0][0]), {
              toJSON() {
                const nested = tracer.convert(bytes(data[1][0]));
                return nested === svg[1] ? {} : { layout: 'stacked' };
              },
            });
            postMessage({ svg, errors, isolated: self.crossOriginIsolated,
              retry, reuse: tracer.convert(bytes(data[0][0])) });
          } catch (error) { postMessage({ failure: error.message }); }
        };
    '''
    iframe = f"""
      <script>
      const worker = new Worker(URL.createObjectURL(new Blob([{json.dumps(worker)}],
        {{ type: 'text/javascript' }})), {{ type: 'module' }});
      worker.onmessage = ({{ data }}) => parent.postMessage(data, '*');
      worker.onerror = (error) => parent.postMessage({{ failure: error.message }}, '*');
      worker.postMessage({json.dumps(cases)});
      </script>
    """
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=os.environ.get("CHROMIUM"))
        page = browser.new_page()
        page.goto(origin)
        result = page.evaluate("""html => new Promise((resolve, reject) => {
          const deadline = setTimeout(() => reject(new Error('Worker timed out')), 60_000);
          const iframe = document.createElement('iframe');
          iframe.sandbox = 'allow-scripts allow-same-origin';
          iframe.srcdoc = html;
          window.addEventListener('message', message => {
            if (message.source !== iframe.contentWindow) return;
            clearTimeout(deadline);
            resolve(message.data);
          });
          document.body.append(iframe);
        })""", iframe)
        browser.close()
    return result


if __name__ == "__main__":
    main()
