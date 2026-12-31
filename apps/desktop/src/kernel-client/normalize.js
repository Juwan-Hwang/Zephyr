// @ts-check
/** Keep the same contract as ClashDialect::proxy_now. An automatic GLOBAL
 * presented as a fallback does not represent the user's manual selection.
 * @param {any} group
 */
export function hasGlobalSelector(group) {
    return group?.type === 'Selector' && typeof group.now === 'string' && group.now.length > 0
        && Array.isArray(group.all) && group.all.includes(group.now);
}

/**
 * Only configs, proxy lists and provider lists pass here. A controller that
 * cannot observe ports or TUN must leave those facts to the host session.
 * @template T
 * @param {T} response
 * @param {string} [dialect]
 * @param {'configs'|'proxies'|'providers'} [resource]
 * @returns {T}
 */
export function normalize(response, dialect = 'ClashMihomo', resource = 'configs') {
    if (dialect === 'ClashMihomo') return response;
    if (dialect !== 'ClashSingBox') throw new Error('Unsupported controller dialect');
    const data = /** @type {any} */ (response);
    if (resource === 'providers') return /** @type {T} */ ({ providers: {} });
    if (resource === 'proxies') {
        const global = data?.proxies?.GLOBAL;
        if (!global || hasGlobalSelector(global)) return response;
        const proxies = { ...data.proxies };
        delete proxies.GLOBAL;
        return { ...data, proxies };
    }
    const configs = { ...data };
    const mode = typeof configs.mode === 'string' ? configs.mode.toLowerCase() : '';
    if (['rule', 'global', 'direct'].includes(mode)) configs.mode = mode;
    else delete configs.mode;
    for (const key of ['port', 'mixed-port', 'socks-port', 'redir-port', 'tproxy-port', 'tun', 'allow-lan', 'bind-address']) {
        delete configs[key];
    }
    return configs;
}
