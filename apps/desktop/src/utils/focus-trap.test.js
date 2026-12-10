// @vitest-environment happy-dom
import { describe, it, expect, beforeEach } from 'vitest';
import { createFocusTrap, getInputModality, focusRespectingModality } from './focus-trap.js';

const nextFrame = () => new Promise((r) => requestAnimationFrame(() => r(undefined)));

function dialog() {
    document.body.innerHTML = '<button id="opener">open</button><div id="dlg"><button id="first">A</button><input id="field" type="text"><button id="last">B</button></div>';
    return /** @type {HTMLElement} */ (document.getElementById('dlg'));
}

describe('focus trap modality', () => {
    beforeEach(() => { document.body.innerHTML = ''; });

    it('mouse-opened dialog focuses its first button quietly', async () => {
        const dlg = dialog();
        document.getElementById('opener')?.dispatchEvent(new MouseEvent('mousedown', { bubbles: true }));
        expect(getInputModality()).toBe('pointer');
        const trap = createFocusTrap(dlg);
        trap.activate();
        await nextFrame();
        const first = document.getElementById('first');
        expect(document.activeElement).toBe(first);
        expect(first?.classList.contains('focus-quiet')).toBe(true);

        // A key press brings the ring back.
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true }));
        expect(first?.classList.contains('focus-quiet')).toBe(false);
        expect(getInputModality()).toBe('keyboard');
        trap.destroy();
    });

    it('keyboard-opened dialog keeps the focus ring', async () => {
        const dlg = dialog();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
        const trap = createFocusTrap(dlg);
        trap.activate();
        await nextFrame();
        expect(document.getElementById('first')?.classList.contains('focus-quiet')).toBe(false);
        trap.destroy();
    });

    it('tab with focus outside the dialog pulls focus back inside', async () => {
        const dlg = dialog();
        const trap = createFocusTrap(dlg);
        trap.activate();
        await nextFrame();
        // Simulate focus escaping to the opener (e.g. after a click on
        // non-focusable dialog content dropped focus back to <body>).
        document.getElementById('opener')?.focus();
        expect(document.activeElement?.id).toBe('opener');
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        expect(document.activeElement?.id).toBe('first');
        document.getElementById('opener')?.focus();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true }));
        expect(document.activeElement?.id).toBe('last');
        trap.destroy();
    });

    it('skips controls inside an inert part of the dialog', async () => {
        document.body.innerHTML = '<button id="opener">Open</button><div id="dlg"><div inert><button id="off">Off</button></div><button id="a">A</button><button id="b">B</button></div>';
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('dlg')));
        trap.activate();
        await nextFrame();
        document.getElementById('opener')?.focus();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        expect(document.activeElement?.id).toBe('a');
        trap.destroy();
    });

    it('a nested trap owns tab handling while it is on top', async () => {
        document.body.innerHTML = '<div id="outer"><button id="outer-first">O1</button><button id="outer-last">O2</button></div><div id="inner"><button id="inner-first">I1</button><button id="inner-last">I2</button></div>';
        const outer = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('outer')));
        const inner = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('inner')));
        outer.activate();
        inner.activate();
        await nextFrame();
        // Focus the inner dialog's last control: Tab must wrap inside the
        // inner dialog, not be pulled back into the outer panel.
        document.getElementById('inner-last')?.focus();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        expect(document.activeElement?.id).toBe('inner-first');
        inner.destroy();
        outer.destroy();
    });

    it('a trap on a container hidden after activation stops answering keys', () => {
        const dlg = dialog();
        let escapes = 0;
        const trap = createFocusTrap(dlg, { onEscape: () => { escapes++; } });
        trap.activate();
        dlg.classList.add('hidden');
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(escapes).toBe(0);
        trap.destroy();
    });

    it('deactivating before the initial-focus frame keeps focus out of the dialog', async () => {
        const dlg = dialog();
        const opener = /** @type {HTMLElement} */ (document.getElementById('opener'));
        opener.focus();
        const trap = createFocusTrap(dlg);
        trap.activate();
        trap.deactivate();
        await nextFrame();
        await nextFrame();
        expect(document.activeElement).toBe(opener);
        trap.destroy();
    });

    it('text fields are never quieted', () => {
        dialog();
        document.body.dispatchEvent(new MouseEvent('mousedown', { bubbles: true }));
        const field = /** @type {HTMLElement} */ (document.getElementById('field'));
        focusRespectingModality(field);
        expect(document.activeElement).toBe(field);
        expect(field.classList.contains('focus-quiet')).toBe(false);
    });
});

describe('focus trap restore', () => {
    beforeEach(() => { document.body.innerHTML = ''; });

    it('falls back to the dialog underneath when the element it came from was replaced', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old" class="btn-ghost">Close</button></div></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        // The dialog underneath re-renders its footer while the top one is open.
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<button id="done" class="btn-primary">Done</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('done');
    });

    it('skips a hidden primary button in the dialog underneath', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old">Close</button></div></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<button id="hid" class="btn-primary hidden">Install</button><button id="back">Back</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('back');
    });

    it('skips a primary button inside a disabled fieldset in the dialog underneath', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old">Close</button></div></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<fieldset disabled><button id="off" class="btn-primary">Install</button></fieldset><button id="back">Back</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('back');
    });

    it('skips a primary element that cannot take focus', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old">Close</button></div></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<span id="badge" class="btn-primary">New</span><button id="back">Back</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('back');
    });

    it('skips a primary button hidden with an inline display:none', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old">Close</button></div></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<span style="display:none"><button id="hid" class="btn-primary">Save</button></span><button id="back">Back</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('back');
    });

    it('skips a dialog underneath that is hidden with an inline display:none', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><div id="foot"><button id="old">Close</button></div></div>'
            + '<div role="dialog" aria-modal="true" style="display:none"><button class="btn-primary">Stale</button></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        const foot = /** @type {HTMLElement} */ (document.getElementById('foot'));
        foot.innerHTML = '<button id="done" class="btn-primary">Done</button>';
        trap.deactivate();
        expect(document.activeElement?.id).toBe('done');
    });

    it('falls back when the element it came from is still there but hidden', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><button id="old">Install</button><button id="done" class="btn-primary">Done</button></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        document.getElementById('old')?.classList.add('hidden');
        trap.deactivate();
        expect(document.activeElement?.id).toBe('done');
    });

    it('falls back when the element it came from is now disabled', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><button id="old">Install</button><button id="done" class="btn-primary">Done</button></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        /** @type {HTMLButtonElement} */ (document.getElementById('old')).disabled = true;
        trap.deactivate();
        expect(document.activeElement?.id).toBe('done');
    });

    it('returns focus to an element that overrides a hidden ancestor with visibility:visible', async () => {
        document.body.innerHTML = '<div role="dialog" aria-modal="true"><div style="visibility:hidden"><button id="old" style="visibility:visible">Close</button></div><button class="btn-primary">Done</button></div><div id="top"><button>OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        trap.deactivate();
        expect(document.activeElement?.id).toBe('old');
    });

    it('falls back when the element it came from is inside a now-disabled fieldset', async () => {
        document.body.innerHTML = '<div id="under" role="dialog" aria-modal="true"><fieldset id="fs"><button id="old">Install</button></fieldset><button id="done" class="btn-primary">Done</button></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        document.getElementById('fs')?.setAttribute('disabled', '');
        trap.deactivate();
        expect(document.activeElement?.id).toBe('done');
    });

    it('closing a dialog underneath leaves focus in the dialog still open over it', async () => {
        document.body.innerHTML = '<button id="opener">open</button><div id="outer"><button id="o1">O1</button></div><div id="inner"><button id="i1">I1</button></div>';
        document.getElementById('opener')?.focus();
        const outer = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('outer')));
        outer.activate();
        await nextFrame();
        const inner = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('inner')));
        inner.activate();
        await nextFrame();
        expect(document.activeElement?.id).toBe('i1');
        outer.deactivate();
        expect(document.activeElement?.id).toBe('i1');
        inner.destroy();
    });

    it('a dialog closing under the one it opened hands its opener to that dialog', async () => {
        document.body.innerHTML = '<button id="opener">open</button><div id="outer"><button id="o1">O1</button></div><div id="inner"><button id="i1">I1</button></div>';
        document.getElementById('opener')?.focus();
        const outer = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('outer')));
        outer.activate();
        await nextFrame();
        document.getElementById('o1')?.focus();
        const inner = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('inner')));
        inner.activate();
        await nextFrame();
        outer.deactivate();
        document.getElementById('outer')?.classList.add('hidden');
        expect(document.activeElement?.id).toBe('i1');
        inner.destroy();
        expect(document.activeElement?.id).toBe('opener');
    });

    it('returns focus to a control in the legend of a disabled fieldset', async () => {
        document.body.innerHTML = '<div role="dialog" aria-modal="true"><fieldset id="fs" disabled><legend><button id="old">Toggle</button></legend><button id="in">In</button></fieldset><button id="done" class="btn-primary">Done</button></div>'
            + '<div id="top"><button id="ok">OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        trap.deactivate();
        expect(document.activeElement?.id).toBe('old');
    });

    it('a stale trap above whose container is gone does not keep focus from returning', async () => {
        document.body.innerHTML = '<button id="opener">open</button><div id="outer"><button id="o1">O1</button></div><div id="inner"><button id="i1">I1</button></div>';
        document.getElementById('opener')?.focus();
        const outer = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('outer')));
        outer.activate();
        await nextFrame();
        const inner = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('inner')));
        inner.activate();
        await nextFrame();
        document.getElementById('inner')?.classList.add('hidden');
        document.getElementById('o1')?.focus();
        outer.deactivate();
        expect(document.activeElement?.id).toBe('opener');
        inner.destroy();
    });

    it('a trap nested inside the closing dialog does not keep focus from returning', async () => {
        document.body.innerHTML = '<button id="opener">open</button><div id="outer"><button id="o1">O1</button><div id="inner"><button id="i1">I1</button></div></div>';
        document.getElementById('opener')?.focus();
        const outer = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('outer')));
        outer.activate();
        await nextFrame();
        const inner = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('inner')));
        inner.activate();
        await nextFrame();
        outer.deactivate();
        expect(document.activeElement?.id).toBe('opener');
        inner.destroy();
    });

    it('still returns focus to the original element when it is there', async () => {
        document.body.innerHTML = '<div role="dialog" aria-modal="true"><button id="old">Close</button><button class="btn-primary">Done</button></div><div id="top"><button>OK</button></div>';
        document.getElementById('old')?.focus();
        const trap = createFocusTrap(/** @type {HTMLElement} */ (document.getElementById('top')));
        trap.activate();
        await nextFrame();
        trap.deactivate();
        expect(document.activeElement?.id).toBe('old');
    });
});

describe('focus trap Escape', () => {
    beforeEach(() => { document.body.innerHTML = ''; });

    it('lets passEscape see the key event, so Shift+Esc can reach a key recorder', () => {
        document.body.innerHTML = '<div id="top"><input id="rec"></div>';
        let escapes = 0;
        /** @type {string[]} */
        const reached = [];
        const top = /** @type {HTMLElement} */ (document.getElementById('top'));
        const trap = createFocusTrap(top, {
            passEscape: (e) => e.shiftKey,
            onEscape: () => { escapes += 1; },
        });
        trap.activate();
        const rec = /** @type {HTMLInputElement} */ (document.getElementById('rec'));
        rec.addEventListener('keydown', (e) => reached.push(`${e.shiftKey ? 'Shift+' : ''}${e.key}`));
        rec.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', shiftKey: true, bubbles: true }));
        rec.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        expect(reached).toEqual(['Shift+Escape']);
        expect(escapes).toBe(1);
        trap.deactivate();
    });
    it('steps back once for a held Escape: its auto-repeat is swallowed', () => {
        document.body.innerHTML = '<div id="top"><button>x</button></div>';
        let escapes = 0;
        const top = /** @type {HTMLElement} */ (document.getElementById('top'));
        const trap = createFocusTrap(top, { onEscape: () => { escapes += 1; } });
        trap.activate();
        const held = new KeyboardEvent('keydown', { key: 'Escape', repeat: true, bubbles: true, cancelable: true });
        document.dispatchEvent(held);
        expect(escapes).toBe(0);
        expect(held.defaultPrevented).toBe(true);
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(escapes).toBe(1);
        trap.deactivate();
    });
});
