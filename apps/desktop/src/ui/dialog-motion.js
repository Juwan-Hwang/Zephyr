// @ts-check
/**
 * One entrance and one exit for every dialog card (`.dialog-card`).
 *
 * The entrance is CSS (`dialog-in` in styles.css): it plays whenever the card
 * starts rendering, i.e. when its overlay loses `hidden` or the card is
 * inserted. The exit is the `.is-leaving` class (fade + scale .96, fast).
 * A dialog that is reopened must drop `.is-leaving` (and any inline styles an
 * older exit left behind), and one reopened before its close finished needs
 * its entrance restarted: `dialogEnter` does both.
 *
 * @module ui/dialog-motion
 */

/**
 * Show a dialog card: clear a previous exit and (re)play the entrance.
 * @param {Element | null | undefined} card
 */
export function dialogEnter(card) {
    if (!(card instanceof HTMLElement)) return;
    const wasLeaving = card.classList.contains('is-leaving');
    card.classList.remove('is-leaving');
    card.inert = false;
    card.style.removeProperty('opacity');
    card.style.removeProperty('transform');
    card.style.removeProperty('transition');
    if (wasLeaving) {
        // Still rendered (reopened inside the close): restart the entrance.
        card.style.animation = 'none';
        void card.offsetWidth;
        card.style.removeProperty('animation');
    }
}

/**
 * Start a dialog card's exit and take it out of reach (`inert`) until it is
 * shown again. The caller hides or removes the overlay after its own timer,
 * as before.
 * @param {Element | null | undefined} card
 */
export function dialogLeave(card) {
    if (!(card instanceof HTMLElement)) return;
    card.classList.add('is-leaving');
    // Closing: its buttons and fields take no click or key while it fades
    // (a Save pressed then would run on a dialog that was cancelled).
    card.inert = true;
}
