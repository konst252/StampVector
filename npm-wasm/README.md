# openvector-wasm

Trace an encoded PNG, JPEG, BMP, GIF, or TIFF image into an SVG string in a browser. The package uses the OpenVector Rust engine and requires no cross-origin isolation.

```js
import createTracer from 'openvector-wasm';

const tracer = await createTracer();
const svg = tracer.convert(imageBytes, { layout: 'cutouts' });
```

Pass a `Uint8Array` or `ArrayBuffer`. The loader detects the image format from the bytes and throws an error when tracing fails. The optional SVG layout is `stacked`, `cutouts`, or `grouped-cutouts` (the default). Set `thinStroke: true` to enable the same SVG stroke option as the CLI.

Use a dedicated module worker for large images so tracing leaves the interface responsive. To cancel a trace, terminate that worker and create a fresh one for the next image.

```js
// Inside a module worker. Pin the version for CDN imports.
import createTracer from 'https://cdn.jsdelivr.net/npm/openvector-wasm@0.1.0/index.mjs';

const tracerReady = createTracer();
self.onmessage = async ({ data }) => {
  try {
    const tracer = await tracerReady;
    self.postMessage({ svg: tracer.convert(data) });
  } catch (error) {
    self.postMessage({ error: error.message });
  }
};
```

## Source and build

The package includes the AGPLv3 license, third-party notices, and `source.tar.gz` with the matching Rust and JavaScript sources, Cargo lockfile, vendored dependencies, and build script. Dependencies retain their original licenses. The archive's `src/` directory contains the JPEG and TIFF notices.

To rebuild on a system with Bash and GNU coreutils, install Rust 1.100.0 with `rust-docs` and the `wasm32-unknown-emscripten` target, and activate Emscripten 4.0.22. Extract `source.tar.gz` into an empty directory and run `bash npm-wasm/compile.sh /absolute/path/to/output` from that directory.

To package a source checkout with those tools, run `bash scripts/wasm-prototype/build.sh /absolute/path/to/output npm`. To exercise a packed release in Chromium, install Python's Pillow and Playwright packages, install Chromium with `python -m playwright install chromium`, and run `python npm-wasm/smoke.py <package.tgz> <openvector-cli>`. Use the CLI from the same OpenVector engine version.
