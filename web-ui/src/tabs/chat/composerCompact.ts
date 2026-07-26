/**
 * Composer compact mode shrinks chrome when scrolled away from the bottom.
 * Enter/exit must use hysteresis: toggling compact changes the messages
 * viewport `clientHeight` (composer is a flex sibling), which moves
 * `distanceFromBottom` by ~10–40px and would otherwise oscillate forever
 * around a single threshold while the user drags/scrolls.
 */
export const COMPOSER_COMPACT_ENTER_PX = 160;
export const COMPOSER_COMPACT_EXIT_PX = 48;

export function nextComposerCompact(
  currentlyCompact: boolean,
  distanceFromBottom: number,
  enterAt: number = COMPOSER_COMPACT_ENTER_PX,
  exitAt: number = COMPOSER_COMPACT_EXIT_PX,
): boolean {
  if (currentlyCompact) return distanceFromBottom > exitAt;
  return distanceFromBottom > enterAt;
}
