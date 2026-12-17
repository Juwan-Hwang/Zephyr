// @ts-check
/**
 * A service's mark on the unlock page: its official logo on a neutral plate,
 * one image per theme where the brand publishes a black and a white version
 * (CSS shows the one matching html.dark, so a theme switch needs no re-render),
 * with the lettered mark underneath as the fallback when an image cannot load.
 * @module ui/unlock/mark
 */
import { escapeHtml, escapeAttr } from '../../utils/sanitize.js';
import { LOGO_DATA } from './logos.js';

/**
 * @param {import('./model.js').ServiceSpec} spec
 * @param {{ small?: boolean }} [opts]
 */
export function serviceMark(spec, opts = {}) {
    const sm = opts.small ? ' is-sm' : '';
    const light = LOGO_DATA[spec.logo.light];
    const dark = LOGO_DATA[spec.logo.dark];
    const text = `<span class="ul-mark-t">${escapeHtml(spec.mark)}</span>`;
    if (!light || !dark) {
        return `<span class="ul-mark${sm}" style="--mark-h:${spec.hue}" aria-hidden="true">${text}</span>`;
    }
    const img = (/** @type {string} */ src, /** @type {string} */ cls) => `<img class="ul-logo${cls}" src="${escapeAttr(src)}" alt="" draggable="false" decoding="async">`;
    const imgs = spec.logo.light === spec.logo.dark ? img(light, '') : img(light, ' is-light') + img(dark, ' is-dark');
    return `<span class="ul-mark has-logo${sm}" data-fit="${spec.logo.fit}" style="--mark-h:${spec.hue}" aria-hidden="true">${imgs}${text}</span>`;
}

/**
 * Capture-phase `error` listener: an image that fails to load turns its mark
 * back to the lettered fallback (error events do not bubble, hence capture).
 * A theme's own image only falls back in that theme, so a broken dark file
 * leaves the light logo showing in the light theme (and the reverse).
 * @param {Event} e
 */
export function onLogoError(e) {
    const el = e.target;
    if (!(el instanceof HTMLImageElement) || !el.classList.contains('ul-logo')) return;
    let cls = 'is-fallback';
    if (el.classList.contains('is-light')) cls = 'is-fallback-light';
    else if (el.classList.contains('is-dark')) cls = 'is-fallback-dark';
    el.closest('.ul-mark')?.classList.add(cls);
}
