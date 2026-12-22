import assert from "node:assert/strict";
import test from "node:test";
import {catalog, compare} from "./checks.mjs";

test("each language needs a nonempty JSON dictionary with usable translations", () => {
  for (const source of ["{", "null", "[]", "{}", '{"x": 1}', '{"y":" "}', '{"x":"{name"}']) {
    assert.throws(() => catalog(source));
  }
});

test("keys and placeholder counts must match, even when the words change order", () => {
  const en = catalog('{"hello":"Hello, {first} {last}!"}');
  compare(en, catalog('{"hello":"¡Hola, {last} {first}!"}'));
  assert.throws(() => compare(en, {hello: "{first}"}), /\{last\}/);
  assert.throws(() => compare(en, {hello: "{first} {first} {last}"}), /must use/);
  assert.throws(() => compare(en, {save: "Guardar"}), /es.json/);
  assert.throws(() => compare(en, {...en, toString: "Cadena"}), /en.json/);
});
