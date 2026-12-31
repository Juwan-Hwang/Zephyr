import { afterEach, expect, it, vi } from 'vitest';
import { appStore } from '../state.js';
import { inactiveKernelEditor } from './inactive.js';

const submit = vi.hoisted(() => vi.fn());
vi.mock('../../kernel-client.js', () => ({ editInactiveKernel: submit }));
vi.mock('../../i18n.js', () => ({ t: key => key }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn() }));
const run = { session: 'local', instance: 3, apply: 1 };
afterEach(() => {
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.resetAllMocks();
});

it.each([['xray', 'Xray'], ['unknown', 'kernelUnconfirmed']])('labels saved %s without allowing independent selection', (before, label) => {
    appStore.set('kernelInfo', {
        run: null, evidence: { level: 'stopped' }, runtimeUnconfirmed: false, profileOverrideKnown: true,
        families: [
            { kind: 'mihomo', displayName: 'Mihomo', independentDefault: true },
            { kind: 'xray', displayName: 'Xray', independentDefault: false },
        ],
    });
    const editor = inactiveKernelEditor('home.yaml', before, vi.fn());
    expect(editor.querySelector('summary').textContent).toContain(label);
    const select = editor.querySelector('select');
    expect(select.value).toBe(before);
    expect(select.options[select.selectedIndex]).toMatchObject({ textContent: label, disabled: true });
    expect([...select.options].filter(option => !option.disabled).map(option => option.value)).toEqual(['', 'mihomo']);
});

it.each([[null, 'next', run], ['next', null, run], [null, 'next', null], ['next', null, null]])('isolates the editor from activation when changing %s to %s on %o', async (before, after, captured) => {
    appStore.set('kernelInfo', {
        run: captured, evidence: { level: captured ? 'managed_ready' : 'stopped' }, kind: 'here', runtimeUnconfirmed: false, profileOverrideKnown: true,
        families: ['here', 'next', 'locked'].map(kind => ({ kind, displayName: '<b>' + kind, independentDefault: kind !== 'locked' })),
        activationTargets: [], handoffTargets: [],
    });
    const refresh = vi.fn();
    const card = document.createElement('div');
    card.onclick = vi.fn();
    const editor = inactiveKernelEditor('home.yaml', before, refresh);
    card.append(editor);
    document.body.append(card);
    editor.querySelector('summary').click();
    const select = editor.querySelector('select');
    expect(editor.querySelector('b')).toBeNull();
    expect([...select.options].map(item => item.value)).toEqual(['', 'here', 'next']);
    expect(select.value).toBe(before ?? '');
    select.value = after ?? '';
    select.dispatchEvent(new Event('change'));
    expect(submit).not.toHaveBeenCalled();
    editor.querySelector('button').click();
    editor.querySelector('button').click();
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledOnce());
    expect(submit.mock.calls).toEqual([['home.yaml', before, after, captured]]);
    expect(card.onclick).not.toHaveBeenCalled();
});
