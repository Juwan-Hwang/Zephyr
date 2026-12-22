// @ts-check
/**
 * Windows: the choice offered when TUN needs administrator rights.
 *
 * The TUN service is the recommended way: Windows asks once to install it,
 * and from then on the core runs with administrator rights without restarting
 * Zephyr or asking again. Restarting Zephyr as administrator stays available
 * (for a declined or failed install, or by choice).
 */

import { showModalWhenFree } from './notifications.js';

/**
 * Start of an install or removal error after which the core that ran in the
 * service is stopped (`CORE_STOPPED_PREFIX` in service_mode.rs).
 */
export const CORE_STOPPED_PREFIX = 'core_stopped: ';

/** Service states the install (or reinstall) can fix. */
export const INSTALLABLE_SERVICE_STATES = new Set(['not_installed', 'not_authorized', 'outdated', 'unavailable']);

/**
 * Ask how to get administrator rights for TUN.
 *
 * @param {Record<string, string>} t
 * @param {{ outdated?: boolean }} [options] outdated: the installed service
 *   speaks another protocol version and the install replaces it.
 * @returns {Promise<'service' | 'relaunch' | null>} null when dismissed (or
 *   when the dialog could not be shown).
 */
export async function chooseWindowsTunPrivilege(t, options = {}) {
    // Waits for a dialog already open (the TUN switch can be used from the
    // tray or a shortcut while one is up), as the confirmation it replaced did.
    const choice = await showModalWhenFree(t.tunWindowsChoiceTitle || 'TUN mode', '', '', true, '', (contentArea, close) => {
        const message = document.createElement('p');
        message.className = 'text-sm leading-6 text-[var(--text-primary)]';
        message.textContent = t.tunWindowsChoicePrompt || 'TUN mode needs administrator rights.';
        const hint = document.createElement('p');
        hint.className = 'mt-2 text-xs leading-5 text-[var(--text-muted)]';
        hint.textContent = options.outdated
            ? (t.tunServiceUpdateHint || 'The Zephyr TUN service needs an update. Windows asks for permission once, then TUN turns on without restarting Zephyr.')
            : (t.tunServiceInstallHint || 'Recommended: Windows asks for permission once to install the Zephyr TUN service. After that TUN turns on without restarting Zephyr or asking again.');

        const actions = document.createElement('div');
        actions.className = 'flex flex-wrap gap-3 justify-end pt-5';
        /** @param {string} id @param {string} className @param {string} label @param {'service' | 'relaunch' | null} value */
        const button = (id, className, label, value) => {
            const el = document.createElement('button');
            el.type = 'button';
            el.id = id;
            el.className = className;
            el.textContent = label;
            el.addEventListener('click', () => close(value));
            return el;
        };
        const install = button(
            'tun-choice-service',
            'btn-primary',
            options.outdated ? (t.tunServiceUpdate || 'Update TUN service') : (t.tunServiceInstall || 'Install TUN service'),
            'service',
        );
        actions.append(
            button('tun-choice-cancel', 'btn-ghost', t.cancel || 'Cancel', null),
            button('tun-choice-relaunch', 'btn-ghost', t.tunRestartAsAdmin || 'Restart as administrator', 'relaunch'),
            install,
        );
        contentArea.append(message, hint, actions);
        install.focus();
    });
    return choice === 'service' || choice === 'relaunch' ? choice : null;
}
