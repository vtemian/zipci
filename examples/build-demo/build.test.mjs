import assert from "node:assert/strict";
import {test} from "node:test";
import {readFileSync} from "node:fs";
import {html, css, test as validate, bundle} from "./build.mjs";

const read = name => readFileSync(new URL(name, import.meta.url), "utf8");
const style = css(read("theme.css"));

test("builds a standalone page from the sample", () => {
  const page = bundle(validate(html(read("index.md")), style));
  assert.match(page, /<title>Orbit<\/title>/);
  assert.match(page, /<style>.*#ff581e.*<\/style>/s);
  assert.match(page, /<h2>Systems online<\/h2>/);
});

test("rejects a missing, empty or duplicate title", () => {
  for (const text of ["", "## Subtitle", "#   ", "# A\n# B"]) {
    assert.throws(() => validate(html(text), style), /one # heading/);
  }
});

test("source is text, and the theme accepts only a color", () => {
  const page = bundle(validate(html("# </title><script>1</script> &"), style));
  assert.doesNotMatch(page, /<script>/);
  assert.match(page, /&lt;script&gt;1&lt;\/script&gt; &amp;/);
  assert.throws(() => css(":root{--accent:#123456}</style>"));
  assert.throws(() => css("@import 'anything'"));
});
