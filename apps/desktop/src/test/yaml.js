import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';

// Load the browser's UMD parser without installing it on globalThis. Each
// suite decides whether its production code should have a parser available.
const source = readFileSync(resolve(dirname(fileURLToPath(import.meta.url)), '../js-yaml.min.js'), 'utf8');
const parserModule = { exports: {} };
// eslint-disable-next-line no-new-func -- trusted vendored test fixture
new Function('exports', 'module', source)(parserModule.exports, parserModule);
export const yaml = /** @type {any} */ (parserModule.exports);
