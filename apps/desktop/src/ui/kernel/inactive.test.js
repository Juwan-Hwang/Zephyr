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

it.each([[null, 'next'], ['next', null]])('isolates the editor from profile activation when changing %s to %s', async (before, after) => {
    appStore.set('kernelInfo', {
        run, kind: 'here', runtimeUnconfirmed: false, profileOverrideKnown: true,
        families: ['here', 'next', 'locked'].map(kind => ({ kind, displayName: '<b>' + kind, independentDefault: kind !== 'locked' })),
        activationTargets: ['next', 'locked'],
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
    expect(submit.mock.calls).toEqual([['home.yaml', before, after, run]]);
    expect(card.onclick).not.toHaveBeenCalled();
});
