// @ts-check
// Startup language detection is shared by the store and i18n. Neither needs
// to initialize the controller bridge to read the browser's preference.
export const locales = Object.freeze(['en', 'zh', 'ja', 'ko', 'ru', 'es', 'fa', 'tk', 'my', 'ar', 'ur', 'sw', 'tr', 'vi']);

export function detectSystemLanguage() {
    const lang = (globalThis.navigator?.language || 'en').split('-')[0].toLowerCase();
    return locales.includes(lang) ? lang : 'en';
}
