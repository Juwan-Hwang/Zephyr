// @ts-check
/**
 * The adapter contract applies to configs, proxy lists and providers only.
 * @template T
 * @param {T} response
 * @param {string} [dialect]
 * @returns {T}
 */
export function normalize(response, dialect = 'ClashMihomo') {
    if (dialect === 'ClashMihomo') return response;
    throw new Error('Unsupported controller dialect');
}
