import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, resolve } from 'node:path';
import { runInThisContext } from 'node:vm';

// Load the browser's UMD parser without installing it on globalThis. Each
// suite decides whether its production code should have a parser available.
// The vendored file is wrapped the way Node wraps a CommonJS module, in this
// realm so its objects compare equal to test literals.
const filename = resolve(dirname(fileURLToPath(import.meta.url)), '../js-yaml.min.js');
const source = readFileSync(filename, 'utf8');
const parserModule = { exports: {} };
const load = runInThisContext(`(function (exports, module) {${source}\n})`, { filename });
load(parserModule.exports, parserModule);
export const yaml = /** @type {any} */ (parserModule.exports);
