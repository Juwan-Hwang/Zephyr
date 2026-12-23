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
 *     markup when the markup changes it, and a template's content is patched.
 *
 * The container's children end up equal to the new markup (same tree, same
 * attributes, same text). Only nodes not needed any more are discarded, so a
 * node that survives where it stands keeps its scroll position, focus and
 * running animations. A node that has to move (keyed siblings swapped
 * places) is detached for the move, which can drop its focus: a caller that
 * reorders focusable nodes restores focus itself.
 *
 * The container is an HTML element: the markup is parsed as HTML content.
 *
 * Callers stay responsible for escaping: the markup is parsed with a
 * `<template>`, which runs no script and loads nothing, then moved in.
 *
 * @module utils/dom-morph
 */

/** @typedef {(el: Element) => string | null | undefined} GetKey */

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
    for (const attr of [...from.attributes]) {
        if (to.hasAttributeNS(attr.namespaceURI, attr.localName)) continue;
        from.removeAttributeNS(attr.namespaceURI, attr.localName);
        changed.add(attr.name);
    }
    for (const attr of to.attributes) {
        if (from.getAttributeNS(attr.namespaceURI, attr.localName) === attr.value) continue;
        if (attr.namespaceURI) from.setAttributeNS(attr.namespaceURI, attr.name, attr.value);
        else from.setAttribute(attr.name, attr.value);
        changed.add(attr.name);
    }
    return changed;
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
 */
function syncFormState(from, to, changed, textBefore) {
    const name = from.localName;
    if (name === 'input') {
        const input = /** @type {HTMLInputElement} */ (from);
        // A file input's value cannot be set (only cleared, by the user), and
        // the controls whose value is the attribute itself (a checkbox, a
        // radio, a hidden or button input) already follow the attribute sync.
        if (changed.has('value') && VALUE_MODE.has(input.type)) input.value = to.getAttribute('value') ?? '';
        if (changed.has('checked')) input.checked = to.hasAttribute('checked');
    } else if (name === 'textarea') {
        const area = /** @type {HTMLTextAreaElement} */ (from);
        if (area.defaultValue !== textBefore) area.value = area.defaultValue;
    }
}

/** The options a select's markup selects, in order. @param {Element} el */
function markedOptions(el) {
    return [.../** @type {HTMLSelectElement} */ (el).options].filter((o) => o.hasAttribute('selected'));
}

/**
 * Reset a select whose markup changed which options it selects, as a form
 * reset does: each option takes its markup state, so an option the user
 * picked does not stay picked when the markup now selects nothing. A
 * single-line single select with nothing marked shows its first usable
 * option, as when freshly parsed.
 * @param {HTMLSelectElement} select @param {HTMLOptionElement[]} before
 */
function syncSelect(select, before) {
    const now = markedOptions(select);
    if (now.length === before.length && now.every((o, i) => o === before[i])) return;
    for (const option of select.options) option.selected = option.hasAttribute('selected');
    if (!select.multiple && !(select.size > 1) && !now.length) {
        const first = [...select.options].find((o) => !o.disabled);
        if (first) first.selected = true;
    }
}

/** Where an element's children live: a template's are in its `.content`. @param {Element} el */
function contentOf(el) {
    return el.localName === 'template' && 'content' in el ? /** @type {HTMLTemplateElement} */ (el).content : el;
}

/**
 * Patch `from` (live) to match `to` (new); both are the same kind of node.
 * @param {Node} from @param {Node} to @param {GetKey} getKey
 */
function morphNode(from, to, getKey) {
    if (from.nodeType === Node.ELEMENT_NODE) {
        const el = /** @type {Element} */ (from);
        const next = /** @type {Element} */ (to);
        const textBefore = el.localName === 'textarea' ? /** @type {HTMLTextAreaElement} */ (el).defaultValue : null;
        const marked = el.localName === 'select' ? markedOptions(el) : null;
        const changed = syncAttributes(el, next);
        patchChildren(contentOf(el), contentOf(next), getKey);
        syncFormState(el, next, changed, textBefore);
        if (marked) syncSelect(/** @type {HTMLSelectElement} */ (el), marked);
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
 * @param {Node} parent @param {Node} next @param {GetKey} getKey
 */
function patchChildren(parent, next, getKey) {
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
            morphNode(match, node, getKey);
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
    patchChildren(contentOf(container), tpl.content, options.getKey ?? defaultKey);
}
