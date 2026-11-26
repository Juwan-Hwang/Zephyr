// The browser's UMD parser (the file index.html loads). Vitest loads it as a
// CommonJS-style module, so it does not install itself on globalThis: each
// suite decides whether its production code should have a parser available.
import * as parserModule from '../js-yaml.min.js';

const loaded = /** @type {any} */ (parserModule);
export const yaml = /** @type {any} */ (typeof loaded.load === 'function' ? loaded : loaded.default);
if (typeof yaml?.load !== 'function') throw new Error('Vendored js-yaml did not load as a module');
