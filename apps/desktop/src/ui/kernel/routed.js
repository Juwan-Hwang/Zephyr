// @ts-check
import { reviewSwitch } from './review.js';
import { currentKernelSession, kernelBalancer, preflightStaticChoice } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';

/** @param {string} text @param {number} index */
function option(text, index) {
    const item = document.createElement('option');
    item.value = String(index);
    item.dir = 'auto';
    item.textContent = text;
    return item;
}

/** Only one group at a time needs a live read, even on large subscriptions. */
export function initRoutedGroups() {
    const root = document.getElementById('kernel-routed');
    if (!root) return () => {};
    let epoch = 0;
    /** @type {(() => void) | undefined} */
    let discard;
    const render = () => {
        const generation = ++epoch;
        discard?.();
        root.replaceChildren();
        root.hidden = true;
        const session = currentKernelSession();
        const menu = session?.routedMenu;
        if (!session || !menu || session.info !== appStore.get('kernelInfo')) return;
        const { names, groups } = menu;
        const run = session.info.run;
        const current = () => generation === epoch && session === currentKernelSession();
        const group = document.createElement('select');
        const member = document.createElement('select');
        const refresh = document.createElement('button');
        const status = document.createElement('span');
        status.className = 'text-xs text-[var(--text-secondary)]';
        status.setAttribute('role', 'status');
        refresh.type = 'button';
        refresh.className = 'btn btn-secondary';
        refresh.textContent = t('refresh');
        group.setAttribute('aria-label', t('connRulePolicy'));
        for (const select of [group, member]) {
            select.className = 'min-w-0 max-w-full rounded-lg bg-[var(--zephyr-bg-muted)] px-3 py-2 text-sm';
            select.dir = 'auto';
        }
        groups.forEach((entry, index) => group.append(option(names[entry.name], index)));
        const review = document.createElement('div');
        review.className = 'w-full';
        root.append(group, member, refresh, status, review);
        root.hidden = false;
        let busy = false;
        /** @param {boolean} write */
        const observe = async write => {
            if (!current() || busy) return;
            const entry = groups[group.selectedIndex];
            if (!entry) return;
            const { slot, members } = entry;
            const index = Number(member.value);
            if (write && (member.disabled || !Number.isSafeInteger(index) || index < -1 || index >= members.length)) return;
            discard?.();
            if (write && entry.kind === 'static' && index !== entry.selected && index >= 0) {
                group.disabled = member.disabled = true;
                discard = reviewSwitch(review, current, signal => preflightStaticChoice(run, slot, index, signal), () => {
                    if (!current()) return;
                    group.disabled = member.disabled = false;
                    member.value = String(entry.selected);
                });
                return;
            }
            member.setAttribute('aria-label', names[entry.name]);
            member.disabled = true;
            member.replaceChildren();
            refresh.hidden = entry.kind === 'static';
            if (entry.kind === 'static') {
                status.textContent = t('updCoreHint');
                members.forEach((name, i) => member.append(option(names[name], i)));
                member.value = String(entry.selected);
                member.disabled = members.length < 2;
                return;
            }
            group.disabled = refresh.disabled = busy = true;
            status.textContent = t('kernelUnconfirmed');
            try {
                const result = await kernelBalancer(run, !write ? { action: 'read', group: slot }
                    : index === -1 ? { action: 'automatic', group: slot }
                        : { action: 'pin', group: slot, member: index });
                if (!current() || (result !== null && !(result >= 0 && result < members.length))) return;
                member.append(option(t('auto'), -1));
                members.forEach((name, i) => member.append(option(names[name], i)));
                member.value = String(result ?? -1);
                member.disabled = false;
                status.textContent = t('groupKindLoadBalance');
            } catch {
                // Unknown write outcome. A fresh independent read is required.
                if (current()) status.textContent = t('kernelUnconfirmed');
            } finally {
                if (current()) group.disabled = refresh.disabled = busy = false;
            }
        };
        group.addEventListener('change', () => void observe(false));
        member.addEventListener('change', () => void observe(true));
        refresh.addEventListener('click', () => void observe(false));
        void observe(false);
    };
    const unwatch = appStore.watchEach('kernelInfo', render);
    const offLocale = Bus.on(Events.I18N_APPLIED, render);
    render();
    return () => {
        ++epoch;
        discard?.();
        unwatch();
        offLocale();
        root.replaceChildren();
        root.hidden = true;
    };
}
