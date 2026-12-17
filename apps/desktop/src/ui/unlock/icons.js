// @ts-check
/**
 * Glyphs for the unlock check. Every outcome has its own shape as well as its
 * own colour, so the state reads without colour (and in high contrast).
 * Static markup only.
 * @module ui/unlock/icons
 */

const svg = (/** @type {string} */ body, cls = 'ul-ico') =>
    `<svg class="${cls}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${body}</svg>`;

export const ICONS = Object.freeze({
    /** Open padlock: the feature's own mark. */
    lock: svg('<rect x="4.5" y="10.5" width="15" height="10" rx="2.5"/><path d="M8 10.5V7a4 4 0 0 1 7.4-2.1"/><path d="M12 14.5v2"/>'),
    ok: svg('<circle cx="12" cy="12" r="9"/><path d="m8.2 12.2 2.6 2.6 5-5.4"/>'),
    denied: svg('<circle cx="12" cy="12" r="9"/><path d="m5.8 5.8 12.4 12.4"/>'),
    originals: svg('<circle cx="12" cy="12" r="9"/><path d="M12 3a9 9 0 0 1 0 18z" fill="currentColor" stroke="none"/>'),
    pending: svg('<circle cx="12" cy="12" r="9" stroke-dasharray="2.6 3.1"/><path d="M9.8 9.6a2.3 2.3 0 1 1 3.2 2.1c-.6.3-1 .8-1 1.4v.4"/><path d="M12 16.6h.01" stroke-width="2.6"/>'),
    failed: svg('<path d="M10.3 3.9 2.4 17.6A2 2 0 0 0 4.1 20.6h15.8a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z"/><path d="M12 9.5v4"/><path d="M12 17h.01" stroke-width="2.6"/>'),
    queued: svg('<circle cx="12" cy="12" r="3" fill="currentColor" stroke="none" opacity=".55"/>'),
    cancelled: svg('<circle cx="12" cy="12" r="9" opacity=".6"/><path d="M8.5 12h7"/>'),
    spin: svg('<path d="M21 12a9 9 0 1 1-6.22-8.56"/>', 'ul-ico ul-spin'),
    chevron: svg('<path d="m9 6 6 6-6 6"/>', 'ul-ico ul-chev'),
    chevronDown: svg('<path d="m6 9 6 6 6-6"/>', 'ul-ico'),
    /** Clock: a rule not re-checked for a while. */
    clock: svg('<circle cx="12" cy="12" r="8.5"/><path d="M12 7.5V12l3 2"/>'),
    back: svg('<path d="M19 12H5"/><path d="m12 19-7-7 7-7"/>', 'w-4 h-4'),
    retry: svg('<path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/>'),
    stop: svg('<rect x="7" y="7" width="10" height="10" rx="2"/>'),
    play: svg('<path d="M8 5.5v13a1 1 0 0 0 1.5.86l10.5-6.5a1 1 0 0 0 0-1.72L9.5 4.64A1 1 0 0 0 8 5.5z"/>'),
    copy: svg('<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1"/>'),
    globe: svg('<circle cx="12" cy="12" r="9"/><path d="M3 12h18"/><path d="M12 3a14 14 0 0 1 0 18a14 14 0 0 1 0-18z"/>'),
    route: svg('<circle cx="6" cy="19" r="2"/><circle cx="18" cy="5" r="2"/><path d="M8 19h7a3.5 3.5 0 0 0 0-7H9a3.5 3.5 0 0 1 0-7h7"/>'),
    check: svg('<path d="m5 12.5 4.5 4.5L19 7.5"/>'),
    signal: svg('<path d="M4 20v-3"/><path d="M9 20v-7"/><path d="M14 20V9"/><path d="M19 20V4"/>'),
    list: svg('<path d="M9 6h11"/><path d="M9 12h11"/><path d="M9 18h11"/><path d="M4.5 6h.01M4.5 12h.01M4.5 18h.01" stroke-width="2.6"/>'),
    infer: svg('<path d="M4 18 10 6l4 8 2-4 4 8"/>'),
    // No basis: an empty dashed ring, unlike the stopped mark.
    nobasis: svg('<circle cx="12" cy="12" r="8" stroke-dasharray="2.2 3" opacity=".6"/>'),
});

/** @param {'ok' | 'denied' | 'originals' | 'pending'} outcome */
export function outcomeIcon(outcome) {
    return ICONS[outcome];
}

/** @param {'service_response' | 'official_list' | 'inferred' | 'none'} basis */
export function basisIcon(basis) {
    return basis === 'service_response' ? ICONS.signal : basis === 'official_list' ? ICONS.list : basis === 'inferred' ? ICONS.infer : ICONS.nobasis;
}
