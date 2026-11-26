import { readFileSync } from 'node:fs';
import { URL } from 'node:url';

// Load the browser's UMD parser without installing it on globalThis. Each
// suite decides whether its production code should have a parser available.
const source = readFileSync(new URL('../js-yaml.min.js', import.meta.url), 'utf8');
const parserModule = { exports: {} };
// eslint-disable-next-line no-new-func -- trusted vendored test fixture
new Function('exports', 'module', source)(parserModule.exports, parserModule);
export const yaml = /** @type {any} */ (parserModule.exports);
