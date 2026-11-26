// @ts-check

const customTaggedValues = new WeakSet();
/** @param {unknown} value @returns {boolean} */
export function isCustomYamlTag(value) {
    return !!value && typeof value === 'object' && customTaggedValues.has(value);
}

/** Inspect a parser-created tag without mutating its source-preserving wrapper.
 * @param {any} value @returns {any} */
export function unwrapCustomYamlTag(value) {
    return isCustomYamlTag(value) && Object.prototype.hasOwnProperty.call(value, 'value') ? value.value : value;
}

/** Parse Prism metadata without coercing date-like identifiers to Date objects.
 * Merge keys and the remaining default YAML types keep their existing behavior.
 * @param {string} content @param {boolean} [allowCustomTags] source-preserving reads or text validation only; never dump tagged placeholders
 */
export function loadPrismYaml(content, allowCustomTags = false) {
    const tagged = { multi: true, resolve: () => true,
        construct: (/** @type {unknown} */ value, /** @type {string|undefined} */ tag) => {
            // Merge expansion copies enumerable fields, retaining this marker's
            // identity even when it discards the tagged mapping wrapper itself.
            const marker = { tag };
            customTaggedValues.add(marker);
            const result = { __prismCustomTag: marker, value };
            customTaggedValues.add(result);
            return result;
        } };
    const explicit = allowCustomTags ? [
        new jsyaml.Type('', { ...tagged, kind: 'scalar' }),
        new jsyaml.Type('', { ...tagged, kind: 'sequence' }),
        new jsyaml.Type('', { ...tagged, kind: 'mapping' }),
    ] : [];
    const schema = jsyaml.DEFAULT_SCHEMA.extend({ explicit, implicit: [new jsyaml.Type('tag:yaml.org,2002:timestamp', {
        kind: 'scalar', resolve: jsyaml.types.timestamp.resolve, construct: (/** @type {string | null} */ value) => value,
    })] });
    return jsyaml.load(content, { schema });
}

/** @param {unknown} value @param {Set<object>} [seen] @returns {boolean} */
export function containsCustomYamlTag(value, seen = new Set()) {
    if (!value || typeof value !== 'object' || seen.has(value)) return false;
    seen.add(value);
    return isCustomYamlTag(value)
        || Object.values(value).some((child) => containsCustomYamlTag(child, seen));
}
