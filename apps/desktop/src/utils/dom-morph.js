// @ts-check
/**
 * Patch a container's children in place to match new markup.
 *
 * A page that redraws itself by writing `innerHTML` throws every node away,
 * so anything bound to those nodes is lost with them: a scroll container's
 * running wheel or touchpad momentum, a scrollbar thumb being dragged, the
 * focused control, a CSS transition in progress. `morphChildren()` keeps the
 * existing nodes instead and changes only what differs:
 *
 *   - a child is matched to an existing node by key (`getKey`, by default
 *     `data-key` then `id`); unkeyed children are matched in order to
 *     unkeyed nodes of the same kind (element name, text, comment);
 *   - a matched element keeps its identity: its attributes are synced and
 *     its own children are patched the same way;
 *   - unmatched old nodes are removed and new ones inserted. Nodes are only
 *     moved when children were reordered, and then the fewest elements
 *     possible (a text node moves before an element does);
 *   - a form control's live value, checked or selected state follows the
 *     markup when the markup changes it (a radio group and a select end up
 *     as freshly parsed markup would leave them), and a template's content
 *     is patched.
 *
 * The container's children end up equal to the new markup (same tree, same
 * attributes, same text). Only nodes not needed any more are discarded, so a
 * node that survives where it stands keeps its scroll position, focus and
 * running animations. A node that has to move (keyed siblings swapped
 * places) is detached for the move, which can drop its focus: a caller that
 * reorders focusable nodes restores focus itself.
 *
 * The container is an HTML element: the markup is parsed as HTML content.
 * It is parsed as a template's content rather than in the container's own
 * context, so markup that `innerHTML` would fix up for that context (a bare
 * `<tr>` written into a `<table>` gains a `<tbody>` there) is taken as written.
 *
 * Callers stay responsible for escaping: the markup is parsed with a
 * `<template>`, which runs no script and loads nothing, then moved in.
 *
 * @module utils/dom-morph
 */

/** @typedef {(el: Element) => string | null | undefined} GetKey */
/**
 * A radio group: its tree (a template's content is a tree of its own), its
 * form (null outside one) and its name.
 * @typedef {{ root: Node, form: HTMLFormElement | null, name: string, radio: HTMLInputElement }} RadioGroup
 */
/**
 * One morph's settings and what it collected on the way.
 * @typedef {{ getKey: GetKey, radios: RadioGroup[] }} Ctx
 */

/** @type {GetKey} */
const defaultKey = (el) => el.getAttribute('data-key') || el.id || null;

/** @param {Node} node @param {GetKey} getKey */
function keyOf(node, getKey) {
    return node.nodeType === Node.ELEMENT_NODE ? getKey(/** @type {Element} */ (node)) || null : null;
}

/** Whether `a` can be patched into `b` (same kind of node). @param {Node} a @param {Node} b */
function sameKind(a, b) {
    if (a.nodeType !== b.nodeType) return false;
    if (a.nodeType !== Node.ELEMENT_NODE) return true;
    const ea = /** @type {Element} */ (a);
    const eb = /** @type {Element} */ (b);
    return ea.localName === eb.localName && ea.namespaceURI === eb.namespaceURI;
}

/** The kind `sameKind` compares, as one string. @param {Node} node */
function kindOf(node) {
    if (node.nodeType !== Node.ELEMENT_NODE) return String(node.nodeType);
    const el = /** @type {Element} */ (node);
    return `${el.namespaceURI} ${el.localName}`;
}

/**
 * Sync `from`'s attributes to `to`'s; returns the names of those it changed.
 * @param {Element} from @param {Element} to
 */
function syncAttributes(from, to) {
    /** @type {Set<string>} */
    const changed = new Set();
    const live = liveClasses(from);
    for (const attr of [...from.attributes]) {
        if (to.hasAttributeNS(attr.namespaceURI, attr.localName)) continue;
        if (attr.name === 'class' && !attr.namespaceURI && live.length) {
            if (attr.value !== live.join(' ')) {
                from.setAttribute('class', live.join(' '));
                changed.add(attr.name);
            }
            continue;
        }
        from.removeAttributeNS(attr.namespaceURI, attr.localName);
        changed.add(attr.name);
    }
    for (const attr of to.attributes) {
        let value = attr.value;
        if (attr.name === 'class' && !attr.namespaceURI && live.length) {
            const own = value.split(/\s+/).filter(Boolean);
            value = [...own, ...live.filter((c) => !own.includes(c))].join(' ');
        }
        if (from.getAttributeNS(attr.namespaceURI, attr.localName) === value) continue;
        if (attr.namespaceURI) from.setAttributeNS(attr.namespaceURI, attr.name, value);
        else from.setAttribute(attr.name, value);
        changed.add(attr.name);
    }
    return changed;
}

/**
 * Classes that runtime helpers toggle on a kept scroll container (the edge
 * fades of utils/edge-fade.js, the scroll state of ui/smooth-scroll.js'
 * Lenis). Markup never writes them, so a morph keeps them where they are
 * instead of resetting the container to its markup's class list.
 */
const LIVE_CLASS = /^(?:fade-(?:top|bottom)|lenis(?:-[a-z]+)?)$/i;

/** @param {Element} el @returns {string[]} */
function liveClasses(el) {
    if (!el.classList || el.classList.length === 0) return [];
    return [...el.classList].filter((c) => LIVE_CLASS.test(c));
}

/** Input types whose live value detaches from the `value` attribute once
 * edited. */
const VALUE_MODE = new Set([
    'text', 'search', 'url', 'tel', 'email', 'password', 'number', 'range', 'color',
    'date', 'month', 'week', 'time', 'datetime-local',
]);

/**
 * A form control shows its live state (`value`, `checked`, `selected`), and
 * once the user has touched it that state no longer follows the markup
 * attributes. When the new markup changes one of them, the live state is set
 * to it too; a repaint that leaves them alone leaves what the user typed.
 * @param {Element} from @param {Element} to @param {Set<string>} changed
 * @param {string | null} textBefore  A textarea's default text before patching.
 * @param {Ctx} ctx
 */
function syncFormState(from, to, changed, textBefore, ctx) {
    const name = from.localName;
    if (name === 'input') {
        const input = /** @type {HTMLInputElement} */ (from);
        // A file input's value cannot be set (only cleared, by the user), and
        // the controls whose value is the attribute itself (a checkbox, a
        // radio, a hidden or button input) already follow the attribute sync.
        if (changed.has('value') && VALUE_MODE.has(input.type)) input.value = to.getAttribute('value') ?? '';
        if (changed.has('checked')) {
            input.checked = to.hasAttribute('checked');
            // Checking one radio unchecks the rest of its group, and the
            // group's radios are patched one by one: which one ends up
            // checked is settled once the whole tree is patched.
            if (input.type === 'radio') ctx.radios.push(groupOf(input));
        } else if (input.type === 'radio' && input.checked && (changed.has('name') || changed.has('form'))) {
            // A checked radio that joins another group unchecks the rest of
            // it; parsed afresh it would be unchecked, as its markup says.
            ctx.radios.push(groupOf(input));
        }
    } else if (name === 'textarea') {
        const area = /** @type {HTMLTextAreaElement} */ (from);
        if (area.defaultValue !== textBefore) area.value = area.defaultValue;
    }
}

/** The options a select's markup selects. @param {Element} el */
function markedOptions(el) {
    return new Set([.../** @type {HTMLSelectElement} */ (el).options].filter((o) => o.hasAttribute('selected')));
}

/**
 * Reset a select whose markup changed which options it selects, as a form
 * reset does: each option takes its markup state, so an option the user
 * picked does not stay picked when the markup now selects nothing. A
 * single-line single select with nothing marked shows its first usable
 * option, as when freshly parsed; it shows the last marked one, so marked
 * options trading places there reset it too. Switching between a single and a
 * multiple select, or changing its size, resets it the same way.
 * @param {HTMLSelectElement} select @param {Set<HTMLOptionElement>} before
 * @param {Set<string>} changed  The select's attributes the patch changed.
 */
function syncSelect(select, before, changed) {
    const now = markedOptions(select);
    // A single select shows the last marked option, so there their order counts.
    const same = now.size === before.size && [...now].every((o) => before.has(o))
        && (select.multiple || [...now].at(-1) === [...before].at(-1));
    if (same && !changed.has('multiple') && !changed.has('size')) return;
    for (const option of select.options) option.selected = option.hasAttribute('selected');
    if (!select.multiple && !(select.size > 1) && !now.size) {
        const first = [...select.options].find((o) => !disabledOption(o));
        if (first) first.selected = true;
    }
}

/** Whether an option can be picked: neither it nor its optgroup is disabled.
 * @param {HTMLOptionElement} option */
function disabledOption(option) {
    if (option.hasAttribute('disabled')) return true;
    const group = option.parentElement;
    return group?.localName === 'optgroup' && group.hasAttribute('disabled');
}

/** Where an element's children live: a template's are in its `.content`. @param {Element} el */
function contentOf(el) {
    return el.localName === 'template' && 'content' in el ? /** @type {HTMLTemplateElement} */ (el).content : el;
}

/**
 * Patch `from` (live) to match `to` (new); both are the same kind of node.
 * @param {Node} from @param {Node} to @param {Ctx} ctx
 */
function morphNode(from, to, ctx) {
    if (from.nodeType === Node.ELEMENT_NODE) {
        const el = /** @type {Element} */ (from);
        const next = /** @type {Element} */ (to);
        const textBefore = el.localName === 'textarea' ? /** @type {HTMLTextAreaElement} */ (el).defaultValue : null;
        const marked = el.localName === 'select' ? markedOptions(el) : null;
        const changed = syncAttributes(el, next);
        patchChildren(contentOf(el), contentOf(next), ctx);
        syncFormState(el, next, changed, textBefore, ctx);
        if (marked) syncSelect(/** @type {HTMLSelectElement} */ (el), marked, changed);
    } else if (from.nodeValue !== to.nodeValue) {
        from.nodeValue = to.nodeValue;
    }
}

/**
 * The kept nodes that can stay where they stand: the heaviest run of them
 * already in the new order, a keyed element outweighing any number of
 * unkeyed ones and an element any number of text and comment nodes. Moving a node detaches it, which resets a scroll container
 * and can drop focus, so an element is never moved to make room for
 * whitespace (`ws, A, ws, B` becoming `ws, B`: B stays, a space moves).
 * @param {(Node | null)[]} pairs @param {Node[]} oldKids @param {GetKey} getKey
 * @returns {Set<Node>}
 */
function staying(pairs, oldKids, getKey) {
    const index = new Map(oldKids.map((node, i) => [node, i]));
    /** @type {Node[]} */
    const kept = pairs.filter((node) => node !== null);
    const at = kept.map((node) => /** @type {number} */ (index.get(node)));
    // Already in order (the usual repaint): everything stays.
    if (at.every((v, i) => i === 0 || at[i - 1] < v)) return new Set(kept);
    // A keyed element (it carries state: a scroll container, a focused
    // control) outweighs any number of unkeyed ones, which outweigh text.
    const unit = kept.length + 1;
    const weight = kept.map((node) => {
        if (node.nodeType !== Node.ELEMENT_NODE) return 1;
        return keyOf(node, getKey) === null ? unit : unit * unit;
    });
    /** @type {number[]} */
    const best = [];
    /** @type {number[]} */
    const prev = [];
    let top = -1;
    for (let i = 0; i < kept.length; i++) {
        best[i] = weight[i];
        prev[i] = -1;
        for (let j = 0; j < i; j++) {
            if (at[j] < at[i] && best[j] + weight[i] > best[i]) {
                best[i] = best[j] + weight[i];
                prev[i] = j;
            }
        }
        if (top < 0 || best[i] > best[top]) top = i;
    }
    /** @type {Set<Node>} */
    const stay = new Set();
    for (let i = top; i >= 0; i = prev[i]) stay.add(kept[i]);
    return stay;
}

/**
 * Patch `parent`'s children to match `next`'s children (which are consumed:
 * new nodes are moved out of `next`).
 * @param {Node} parent @param {Node} next @param {Ctx} ctx
 */
function patchChildren(parent, next, ctx) {
    const { getKey } = ctx;
    const oldKids = [...parent.childNodes];
    const newKids = [...next.childNodes];
    // Old keyed nodes by key. A key used twice is ambiguous: its later
    // nodes are left unmatched and replaced.
    /** @type {Map<string, Node>} */
    const keyed = new Map();
    for (const node of oldKids) {
        const key = keyOf(node, getKey);
        if (key !== null && !keyed.has(key)) keyed.set(key, node);
    }
    // Pair each new child with the old node it becomes (or null: insert it).
    /** @type {Set<Node>} */
    const used = new Set();
    // Where the in-order search for each kind of unkeyed node goes on from:
    // one cursor per kind, so a node of one kind moving ahead of another
    // does not skip the other's match.
    /** @type {Map<string, number>} */
    const scan = new Map();
    const pairs = newKids.map((node) => {
        const key = keyOf(node, getKey);
        if (key !== null) {
            const match = keyed.get(key);
            if (match && !used.has(match) && sameKind(match, node)) {
                used.add(match);
                return match;
            }
            return null;
        }
        // Unkeyed: the next unused unkeyed old node of the same kind, in order.
        const kind = kindOf(node);
        for (let i = scan.get(kind) ?? 0; i < oldKids.length; i++) {
            const cand = oldKids[i];
            if (used.has(cand) || keyOf(cand, getKey) !== null || !sameKind(cand, node)) continue;
            used.add(cand);
            scan.set(kind, i + 1);
            return cand;
        }
        scan.set(kind, oldKids.length);
        return null;
    });
    // Lay the children out in order. Old nodes nobody wants are dropped where
    // they stand; of the kept ones, those in `stay` keep their place and only
    // the others are moved.
    const stay = staying(pairs, oldKids, getKey);
    let ref = parent.firstChild;
    newKids.forEach((node, i) => {
        const match = pairs[i];
        while (ref && ref !== match && !stay.has(ref)) {
            const skip = ref;
            ref = ref.nextSibling;
            // A kept node that moves is put in place when its turn comes.
            if (!used.has(skip)) parent.removeChild(skip);
        }
        if (match) {
            if (match === ref) ref = ref.nextSibling;
            else parent.insertBefore(match, ref);
            morphNode(match, node, ctx);
        } else {
            parent.insertBefore(node, ref);
        }
    });
    while (ref) {
        const drop = ref;
        ref = ref.nextSibling;
        parent.removeChild(drop);
    }
}

/**
 * Make `container`'s children match `markup`, keeping every node that can be
 * kept. The container itself (its attributes included) is left alone.
 *
 * @param {Element} container
 * @param {string} markup  Already escaped HTML.
 * @param {{ getKey?: GetKey }} [options]
 */
export function morphChildren(container, markup, options = {}) {
    const tpl = container.ownerDocument.createElement('template');
    // eslint-disable-next-line no-unsanitized/property -- the caller escapes every dynamic value; a template is inert
    tpl.innerHTML = markup; // nosemgrep: js-innerhtml-assignment
    /** @type {Ctx} */
    const ctx = { getKey: options.getKey ?? defaultKey, radios: [] };
    // The container's own live state follows its children's markup when it
    // is a select or a textarea, as it does for one patched as a child.
    const textBefore = container.localName === 'textarea' ? /** @type {HTMLTextAreaElement} */ (container).defaultValue : null;
    const selectBefore = container.localName === 'select' ? markedOptions(container) : null;
    const markedBefore = markedRadios(container);
    patchChildren(contentOf(container), tpl.content, ctx);
    syncFormState(container, container, new Set(), textBefore, ctx);
    if (selectBefore) syncSelect(/** @type {HTMLSelectElement} */ (container), selectBefore, new Set());
    // A group also changes when a radio marked checked comes, goes, changes
    // places with another marked one, or moves to another group (a new name
    // or form): which of them is last, and so checked, may differ.
    const markedAfter = markedRadios(container);
    for (const group of [...markedBefore, ...markedAfter]) {
        const was = markedBefore.filter((g) => sameGroup(group, g)).map((g) => g.radio);
        const now = markedAfter.filter((g) => sameGroup(group, g)).map((g) => g.radio);
        if (was.length !== now.length || was.some((r, i) => r !== now[i])) ctx.radios.push(group);
    }
    settleRadios(container, ctx.radios);
}

/** @param {HTMLInputElement} radio @returns {RadioGroup} */
function groupOf(radio) {
    return { root: radio.getRootNode(), form: radio.form, name: radio.name, radio };
}

/** The radios in `container` its markup marks checked, with their groups,
 * in document order. @param {Element} container */
function markedRadios(container) {
    return [...contentOf(container).querySelectorAll('input[type="radio"][checked]')]
        .map((el) => groupOf(/** @type {HTMLInputElement} */ (el)));
}

/** Whether `b` (a radio as recorded) is in group `a`; a radio with no name is
 * a group of its own. @param {RadioGroup} a @param {RadioGroup} b */
function sameGroup(a, b) {
    if (b.root !== a.root) return false;
    return a.name === '' ? b.radio === a.radio && b.name === '' : b.name === a.name && b.form === a.form;
}

/**
 * Give each radio group whose markup changed which radio is checked the
 * state freshly parsed markup has: of the radios marked `checked`, the last
 * in document order wins, and with none marked none is checked (a radio the
 * user picked included). A group reaches past the container (its form, or
 * the whole document), so all of it is settled.
 * @param {Element} container @param {RadioGroup[]} touched
 */
function settleRadios(container, touched) {
    // Each tree is settled on its own: the container's, and that of any
    // template content patched along the way.
    for (const root of new Set(touched.map((t) => t.root))) {
        const scope = 'querySelectorAll' in root ? /** @type {ParentNode} */ (root) : container;
        for (const el of scope.querySelectorAll('input[type="radio"]')) {
            const input = /** @type {HTMLInputElement} */ (el);
            const now = groupOf(input);
            // In document order: checking a later marked radio unchecks the rest.
            if (touched.some((t) => sameGroup(t, now))) input.checked = input.hasAttribute('checked');
        }
    }
}
