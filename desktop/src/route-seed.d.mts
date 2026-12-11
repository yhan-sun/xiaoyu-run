export function routeSeed(base: number, nonce: number): number;
export function nextRouteNonce(base: number, randomWord: number, previousSeed: number | null): number;
export function randomRouteNonce(base: number, previousSeed: number | null): number;
