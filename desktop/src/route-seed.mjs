/** Combine the user's base value with the random nonce for this run. */
export function routeSeed(base, nonce) {
  return ((Math.trunc(base) >>> 0) ^ (nonce >>> 0)) >>> 0;
}

/** Avoid repeating the preceding run even if the random source repeats. */
export function nextRouteNonce(base, randomWord, previousSeed) {
  let nonce = randomWord >>> 0;
  if (previousSeed !== null && routeSeed(base, nonce) === previousSeed) {
    nonce = (nonce + 1) >>> 0;
  }
  return nonce;
}

export function randomRouteNonce(base, previousSeed) {
  let word;
  try {
    const bytes = new Uint32Array(1);
    globalThis.crypto.getRandomValues(bytes);
    word = bytes[0];
  } catch {
    // Randomness is for route variation, not authentication or secrets.
    word = Math.floor(Math.random() * 0x100000000);
  }
  return nextRouteNonce(base, word, previousSeed);
}
