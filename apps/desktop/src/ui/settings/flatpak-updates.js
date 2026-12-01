// @ts-check
/**
 * Settings > About in a Flatpak build (#1449).
 *
 * Flatpak (Flathub / the software centre) updates a Flatpak build, so the app
 * never updates itself there: the backend refuses the client update commands,
 * and this page says where updates come from instead of offering its own.
 *
 * - "Check for Updates" gives way to a quiet "Updated by Flathub" pill.
 * - "Auto-check client updates" stays in place, off and disabled, its line
 *   pointing to the software centre. The stored preference is left alone.
 *
 * The core's own auto-check is untouched: the core still updates itself.
 *
 * @module ui/settings/flatpak-updates
 */

import { t } from '../../i18n.js';

/**
 * Switch the About section's update controls over to the Flatpak wording.
 * Idempotent; elements that are missing are skipped.
 * @param {Document} [doc]
 */
export function applyFlatpakUpdateUi(doc = document) {
    const checkBtn = doc.getElementById('check-update-btn');
    const pill = doc.getElementById('flatpak-update-pill');
    if (checkBtn) checkBtn.hidden = true;
    if (pill) pill.hidden = false;

    const toggle = /** @type {HTMLInputElement|null} */ (doc.getElementById('setting-auto-update-client'));
    if (toggle) {
        toggle.checked = false;
        toggle.disabled = true;
    }
    doc.getElementById('row-client-update')?.classList.add('is-disabled');

    const desc = doc.getElementById('setting-auto-update-client-desc');
    if (desc) {
        // Through data-i18n, so a later language switch keeps the new line.
        desc.dataset.i18n = 'autoUpdateClientFlatpakDesc';
        desc.textContent = t('autoUpdateClientFlatpakDesc');
    }
}
