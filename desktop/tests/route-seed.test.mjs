import test from "node:test";
import assert from "node:assert/strict";
import { nextRouteNonce, routeSeed } from "../src/route-seed.mjs";

test("a new nonce produces a new run seed even when the source repeats", () => {
  for (const base of [0, 42, -7, 0xffffffff]) {
    const first = routeSeed(base, 0xffffffff);
    const next = nextRouteNonce(base, 0xffffffff, first);
    assert.notEqual(routeSeed(base, next), first);
    assert.ok(Number.isSafeInteger(routeSeed(base, next)));
  }
});

test("the base value changes the prepared seed without exceeding IPC integer precision", () => {
  const nonce = nextRouteNonce(42, 123456, null);
  assert.notEqual(routeSeed(42, nonce), routeSeed(43, nonce));
  assert.ok(routeSeed(42, nonce) >= 0 && routeSeed(42, nonce) <= 0xffffffff);
});
