import createEngine from './engine.mjs';

export default async function createTracer() {
  const { FS, _convert_image: convertImage } = await createEngine();

  return {
    convert(imageBytes, options = {}) {
      if (!(imageBytes instanceof Uint8Array || imageBytes instanceof ArrayBuffer)) {
        throw new TypeError('Expected encoded image bytes as a Uint8Array or ArrayBuffer.');
      }
      const encodedOptions = JSON.stringify(options);
      try {
        FS.writeFile('input', imageBytes instanceof Uint8Array ? imageBytes : new Uint8Array(imageBytes));
        FS.writeFile('options.json', encodedOptions);
        if (convertImage() !== 0) {
          throw new Error(FS.readFile('error.txt', { encoding: 'utf8' }));
        }
        return FS.readFile('output.svg', { encoding: 'utf8' });
      } finally {
        for (const file of ['input', 'options.json', 'output.svg', 'error.txt']) {
          if (FS.analyzePath(file).exists) FS.unlink(file);
        }
      }
    },
  };
}
