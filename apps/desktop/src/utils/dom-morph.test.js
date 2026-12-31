import { describe, it, expect, beforeEach } from 'vitest';
import { morphChildren } from './dom-morph.js';

/** @type {HTMLElement} */
let box;

/** What plain innerHTML would have produced from the same markup. @param {string} markup */
function expected(markup) {
    const ref = document.createElement('div');
    // eslint-disable-next-line no-unsanitized/property -- test fixture
    ref.innerHTML = markup;
    return ref.innerHTML;
}

/** @param {string} markup */
function morph(markup) {
    morphChildren(box, markup);
    expect(box.innerHTML).toBe(expected(markup));
}

beforeEach(() => {
    document.body.innerHTML = '<div id="box" class="keep"></div>';
    box = /** @type {HTMLElement} */ (document.getElementById('box'));
});

describe('morphChildren', () => {
    it('fills an empty container and leaves the container itself alone', () => {
        morph('<p class="a">one</p> <span>two</span>');
        expect(box.id).toBe('box');
        expect(box.className).toBe('keep');
    });

    it('keeps unchanged and patched nodes, updating text and attributes in place', () => {
        morph('<header><h2>T</h2></header><div class="body"><p data-n="1">a</p></div>');
        const body = box.querySelector('.body');
        const p = box.querySelector('p');
        morph('<header><h2>T</h2></header><div class="body" data-x="y"><p data-n="2" title="t">b</p></div>');
        expect(box.querySelector('.body')).toBe(body);
        expect(box.querySelector('p')).toBe(p);
        expect(p?.getAttribute('data-n')).toBe('2');
        expect(p?.textContent).toBe('b');
        // An attribute the new markup drops is removed.
        morph('<header><h2>T</h2></header><div class="body"><p>b</p></div>');
        expect(box.querySelector('p')).toBe(p);
        expect(p?.hasAttribute('data-n')).toBe(false);
        expect(body?.hasAttribute('data-x')).toBe(false);
    });

    it('replaces a node whose element type changed', () => {
        morph('<div><span class="c">x</span></div>');
        const span = box.querySelector('.c');
        morph('<div><button class="c">x</button></div>');
        expect(box.querySelector('.c')).not.toBe(span);
        expect(box.querySelector('.c')?.tagName).toBe('BUTTON');
    });

    it('matches keyed children across insertions, removals and reorders', () => {
        morph('<ul><li data-key="a">A</li><li data-key="b">B</li><li data-key="c">C</li></ul>');
        const [a, b, c] = [...box.querySelectorAll('li')];
        morph('<ul><li data-key="z">Z</li><li data-key="c">C2</li><li data-key="a">A</li></ul>');
        const lis = [...box.querySelectorAll('li')];
        expect(lis[1]).toBe(c);
        expect(lis[2]).toBe(a);
        expect(lis).not.toContain(b);
        expect(c.textContent).toBe('C2');
    });

    it('keeps a scroll container when siblings before it appear and disappear', () => {
        morph('<div class="body"><div class="wrap" data-key="wrap"><table><tbody><tr><td>1</td></tr></tbody></table></div></div>');
        const wrap = box.querySelector('.wrap');
        morph('<div class="body"><div class="banner">!</div><div class="wrap" data-key="wrap"><table><tbody><tr><td>2</td></tr></tbody></table></div></div>');
        expect(box.querySelector('.wrap')).toBe(wrap);
        morph('<div class="body"><div class="wrap" data-key="wrap"><table><tbody><tr><td>3</td></tr></tbody></table></div></div>');
        expect(box.querySelector('.wrap')).toBe(wrap);
        expect(box.querySelector('td')?.textContent).toBe('3');
    });

    it('treats ids as keys and does not mix up elements with different keys', () => {
        morph('<div id="one">1</div><div id="two">2</div>');
        const two = box.querySelector('#two');
        morph('<div id="two">2</div>');
        expect(box.querySelector('#two')).toBe(two);
        expect(box.children).toHaveLength(1);
    });

    it('uses a custom key', () => {
        morph('<button data-focus-key="x">x</button><button data-focus-key="y">y</button>');
        const y = box.querySelector('[data-focus-key="y"]');
        morphChildren(box, '<button data-focus-key="y">y</button>', { getKey: (el) => el.getAttribute('data-focus-key') });
        expect(box.querySelector('[data-focus-key="y"]')).toBe(y);
        expect(box.children).toHaveLength(1);
    });

    it('keeps the focused element focused when it survives', () => {
        morph('<div><button data-key="b">go</button><p>1</p></div>');
        const btn = /** @type {HTMLElement} */ (box.querySelector('button'));
        btn.focus();
        morph('<div><p>0</p><button data-key="b" class="on">go!</button><p>2</p></div>');
        expect(box.querySelector('button')).toBe(btn);
        expect(document.activeElement).toBe(btn);
    });

    it('handles SVG children and comments', () => {
        morph('<span><svg viewBox="0 0 2 2"><path d="M0 0"></path></svg><!--x--></span>');
        const svg = box.querySelector('svg');
        morph('<span><svg viewBox="0 0 4 4"><path d="M1 1"></path></svg><!--y--></span>');
        expect(box.querySelector('svg')).toBe(svg);
        expect(svg?.getAttribute('viewBox')).toBe('0 0 4 4');
    });

    it('keeps unkeyed nodes of different kinds that swap places', () => {
        morph('<p>keep</p><span>s</span>');
        const p = box.querySelector('p');
        const span = box.querySelector('span');
        morph('<span>s</span><p>keep</p>');
        expect(box.querySelector('p')).toBe(p);
        expect(box.querySelector('span')).toBe(span);
    });

    it('patches a kept template\'s content', () => {
        morph('<template data-key="t"><b>old</b></template>');
        const tpl = /** @type {HTMLTemplateElement} */ (box.querySelector('template'));
        morph('<template data-key="t"><b>new</b></template>');
        expect(box.querySelector('template')).toBe(tpl);
        expect(tpl.content.textContent).toBe('new');
    });

    it('sets a touched control\'s live state when the markup changes it, and only then', () => {
        morph('<input id="i" value="a"><input id="c" type="checkbox"><textarea id="t">x</textarea><select id="s"><option value="1" selected>1</option><option value="2">2</option></select>');
        const input = /** @type {HTMLInputElement} */ (box.querySelector('#i'));
        const check = /** @type {HTMLInputElement} */ (box.querySelector('#c'));
        const area = /** @type {HTMLTextAreaElement} */ (box.querySelector('#t'));
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        // The user types, ticks and picks.
        input.value = 'typed';
        check.checked = true;
        area.value = 'typed';
        select.value = '2';
        // A repaint that does not touch them keeps what the user did…
        morph('<input id="i" value="a"><input id="c" type="checkbox"><textarea id="t">x</textarea><select id="s"><option value="1" selected>1</option><option value="2">2</option></select><p>more</p>');
        expect(input.value).toBe('typed');
        expect(check.checked).toBe(true);
        expect(area.value).toBe('typed');
        expect(select.value).toBe('2');
        // …and one that changes them shows the new state.
        morph('<input id="i" value="b"><input id="c" type="checkbox" checked><textarea id="t">y</textarea><select id="s"><option value="1">1</option><option value="2" selected>2</option></select>');
        expect(box.querySelector('#i')).toBe(input);
        expect(input.value).toBe('b');
        expect(check.checked).toBe(true);
        expect(area.value).toBe('y');
        expect(select.value).toBe('2');
        morph('<input id="i" value="b"><input id="c" type="checkbox"><textarea id="t">y</textarea><select id="s"><option value="1" selected>1</option><option value="2">2</option></select>');
        expect(check.checked).toBe(false);
        expect(select.value).toBe('1');
    });

    it('shows a select\'s default again when the markup stops selecting an option', () => {
        morph('<select id="s"><option value="1" selected>1</option><option value="2">2</option></select>');
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        select.value = '2';
        // An option added without touching which one is marked keeps the pick.
        morph('<select id="s"><option value="1" selected>1</option><option value="2">2</option><option value="3">3</option></select>');
        expect(select.value).toBe('2');
        morph('<select id="s"><option value="1">1</option><option value="2">2</option><option value="3">3</option></select>');
        expect(box.querySelector('#s')).toBe(select);
        expect(select.value).toBe('1');
    });

    it('keeps a select\'s pick when its marked options only change places', () => {
        morph('<select id="s" multiple><option id="a" selected>a</option><option id="b" selected>b</option><option id="c">c</option></select>');
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        const c = /** @type {HTMLOptionElement} */ (box.querySelector('#c'));
        c.selected = true;
        morph('<select id="s" multiple><option id="b" selected>b</option><option id="a" selected>a</option><option id="c">c</option></select>');
        expect(box.querySelector('#s')).toBe(select);
        expect(c.selected).toBe(true);
    });

    it('shows the new last marked option when a single select\'s marked options trade places', () => {
        morph('<select id="s"><option id="a" value="a" selected>a</option><option id="b" value="b" selected>b</option></select>');
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        expect(select.value).toBe('b');
        morph('<select id="s"><option id="b" value="b" selected>b</option><option id="a" value="a" selected>a</option></select>');
        expect(box.querySelector('#s')).toBe(select);
        expect(select.value).toBe('a');
    });

    it('resets a select to its markup when it turns multiple', () => {
        morph('<select id="s"><option value="1" selected>1</option><option value="2">2</option></select>');
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        select.value = '2';
        morph('<select id="s" multiple><option value="1" selected>1</option><option value="2">2</option></select>');
        expect(box.querySelector('#s')).toBe(select);
        expect([...select.options].map((o) => o.selected)).toEqual([true, false]);
    });

    it('checks the last marked radio of a group, as parsing does', () => {
        morph('<input id="a" type="radio" name="g" checked><input id="b" type="radio" name="g">');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        const b = /** @type {HTMLInputElement} */ (box.querySelector('#b'));
        morph('<input id="b" type="radio" name="g" checked><input id="a" type="radio" name="g" checked>');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(true);
        expect(b.checked).toBe(false);
    });

    it('checks a group\'s remaining marked radio when the live-checked one goes away', () => {
        morph('<input id="a" type="radio" name="g" checked><input id="b" type="radio" name="g" checked>');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        expect(a.checked).toBe(false);
        morph('<input id="a" type="radio" name="g" checked>');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(true);
    });

    it('follows marked radios that only trade places', () => {
        morph('<input id="a" type="radio" name="g" checked><input id="b" type="radio" name="g" checked>');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        const b = /** @type {HTMLInputElement} */ (box.querySelector('#b'));
        expect(b.checked).toBe(true);
        morph('<input id="b" type="radio" name="g" checked><input id="a" type="radio" name="g" checked>');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(true);
        expect(b.checked).toBe(false);
    });

    it('clears a picked radio when its group loses its marked one', () => {
        morph('<input id="a" type="radio" name="g" checked><input id="b" type="radio" name="g">');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        const b = /** @type {HTMLInputElement} */ (box.querySelector('#b'));
        b.checked = true;
        morph('<input id="a" type="radio" name="g"><input id="b" type="radio" name="g">');
        expect(box.querySelector('#b')).toBe(b);
        expect(a.checked).toBe(false);
        expect(b.checked).toBe(false);
    });

    it('checks a marked radio that moves to another group', () => {
        morph('<input id="a" type="radio" name="g" checked><input id="b" type="radio" name="g">');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        const b = /** @type {HTMLInputElement} */ (box.querySelector('#b'));
        b.checked = true;
        expect(a.checked).toBe(false);
        morph('<input id="a" type="radio" name="h" checked><input id="b" type="radio" name="g">');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(true);
        expect(b.checked).toBe(false);
    });

    it('unchecks a picked radio that moves into a group with a marked one', () => {
        morph('<input id="a" type="radio" name="g"><input id="b" type="radio" name="h" checked>');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        const b = /** @type {HTMLInputElement} */ (box.querySelector('#b'));
        a.checked = true;
        morph('<input id="a" type="radio" name="h"><input id="b" type="radio" name="h" checked>');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(false);
        expect(b.checked).toBe(true);
    });

    it('leaves a live radio alone when a template radio of its name is marked', () => {
        morph('<input id="a" type="radio" name="g"><template data-key="t"><input id="c" type="radio" name="g"></template>');
        const a = /** @type {HTMLInputElement} */ (box.querySelector('#a'));
        a.checked = true;
        morph('<input id="a" type="radio" name="g"><template data-key="t"><input id="c" type="radio" name="g" checked></template>');
        expect(box.querySelector('#a')).toBe(a);
        expect(a.checked).toBe(true);
    });

    it('settles a radio group that reaches past the container', () => {
        const outer = document.createElement('input');
        outer.type = 'radio';
        outer.name = 'g';
        outer.setAttribute('checked', '');
        morph('<input id="a" type="radio" name="g">');
        document.body.append(outer);
        expect(outer.checked).toBe(true);
        // Marking the inner radio checks it (and unchecks the outer one), but
        // the outer one comes later in the document, so it is the group's pick.
        morph('<input id="a" type="radio" name="g" checked>');
        expect(outer.checked).toBe(true);
        expect(/** @type {HTMLInputElement} */ (box.querySelector('#a')).checked).toBe(false);
    });

    it('falls back past options in a disabled optgroup', () => {
        morph('<select id="s"><optgroup disabled><option value="x">x</option></optgroup><option value="y" selected>y</option></select>');
        const select = /** @type {HTMLSelectElement} */ (box.querySelector('#s'));
        morph('<select id="s"><optgroup disabled><option value="x">x</option></optgroup><option value="y">y</option></select>');
        expect(box.querySelector('#s')).toBe(select);
        expect(select.value).toBe('y');
    });

    it('syncs a select patched as the container itself', () => {
        document.body.innerHTML = '<select id="s"><option value="1" selected>1</option><option value="2">2</option></select>';
        const select = /** @type {HTMLSelectElement} */ (document.getElementById('s'));
        select.value = '2';
        morphChildren(select, '<option value="1">1</option><option value="2">2</option>');
        expect(select.value).toBe('1');
    });

    it('moves whitespace rather than an element when a keyed sibling goes away', () => {
        morph('<div>\n  <section data-key="a">A</section>\n  <section data-key="b"><ol>x</ol></section>\n  <section data-key="c">C</section>\n</div>');
        const b = box.querySelector('[data-key="b"]');
        const c = box.querySelector('[data-key="c"]');
        const seen = /** @type {Node[]} */ ([]);
        const watch = new MutationObserver(() => {});
        watch.observe(/** @type {Node} */ (box.firstChild), { childList: true });
        morph('<div>\n  <section data-key="b"><ol>x</ol></section>\n  <section data-key="c">C</section>\n</div>');
        watch.takeRecords().forEach((m) => seen.push(...m.removedNodes));
        watch.disconnect();
        expect(box.querySelector('[data-key="b"]')).toBe(b);
        expect(box.querySelector('[data-key="c"]')).toBe(c);
        // Only A and text were taken out; no kept element was detached to move.
        expect(seen.filter((n) => n.nodeType === Node.ELEMENT_NODE).map((n) => /** @type {Element} */ (n).getAttribute('data-key'))).toEqual(['a']);
    });

    it('leaves a checkbox\'s value to the attribute and never writes a file input\'s', () => {
        morph('<input id="c" type="checkbox" value="yes"><input id="f" type="file" value="a">');
        const check = /** @type {HTMLInputElement} */ (box.querySelector('#c'));
        const file = /** @type {HTMLInputElement} */ (box.querySelector('#f'));
        morph('<input id="c" type="checkbox"><input id="f" type="file" value="b">');
        expect(box.querySelector('#c')).toBe(check);
        expect(check.hasAttribute('value')).toBe(false);
        expect(check.value).toBe('on');
        expect(box.querySelector('#f')).toBe(file);
    });

    it('ends equal to the markup for many random edits', () => {
        // Deterministic pseudo-random sequence.
        let seed = 7;
        // 32-bit integer steps (a plain multiply loses the low bits past 2^53),
        // and the choice taken from the high bits, which vary the most.
        const rnd = (/** @type {number} */ n) => {
            seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
            return Math.floor(seed / 2147483648 * n);
        };
        const piece = () => {
            const kind = rnd(5);
            if (kind === 0) return `<li data-key="k${rnd(6)}">${rnd(9)}</li>`;
            if (kind === 1) return `<p class="c${rnd(3)}">${rnd(9)}</p>`;
            if (kind === 2) return ` t${rnd(4)} `;
            if (kind === 3) return `<!--c${rnd(3)}-->`;
            return `<div>${rnd(2) ? `<span>${rnd(9)}</span>` : ''}<b>${rnd(9)}</b></div>`;
        };
        for (let round = 0; round < 200; round++) {
            const used = new Set();
            const parts = Array.from({ length: rnd(8) }, piece).filter((p) => {
                // Unique keys per parent, as the page renders them.
                const k = p.match(/data-key="(k\d)"/)?.[1];
                if (!k) return true;
                if (used.has(k)) return false;
                used.add(k);
                return true;
            });
            morph(`<ul>${parts.join('')}</ul>`);
        }
    });
});

describe('runtime classes on kept containers', () => {
    it('keeps edge-fade and Lenis classes a morph would otherwise reset', () => {
        morphChildren(box, '<div class="list" data-edge-fade><p>a</p></div>');
        const list = /** @type {HTMLElement} */ (box.querySelector('.list'));
        list.classList.add('fade-bottom', 'lenis', 'lenis-scrolling');
        morphChildren(box, '<div class="list wide" data-edge-fade><p>b</p></div>');
        expect(box.querySelector('.list')).toBe(list);
        expect([...list.classList].sort()).toEqual(['fade-bottom', 'lenis', 'lenis-scrolling', 'list', 'wide']);
        // Markup classes still come and go as written.
        morphChildren(box, '<div data-edge-fade><p>c</p></div>');
        expect([...list.classList].sort()).toEqual(['fade-bottom', 'lenis', 'lenis-scrolling']);
        expect(list.textContent).toBe('c');
    });

    it('drops other classes the markup no longer has', () => {
        morphChildren(box, '<div class="a b"></div>');
        const el = /** @type {HTMLElement} */ (box.firstElementChild);
        el.classList.add('stray');
        morphChildren(box, '<div class="a"></div>');
        expect(el.className).toBe('a');
    });
});
