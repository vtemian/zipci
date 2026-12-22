import assert from "node:assert/strict";
import {test} from "node:test";
import {createPipeline} from "./pipeline.mjs";

const theme = ":root { --accent: #ff581e; }";

test("starts both branches, joins them for tests and builds a new artifact on change", async () => {
  const pipeline = createPipeline();
  const events = [];
  const record = (job, status) => events.push(job + " " + status);
  const first = await pipeline.run("# Orbit", theme, record);
  assert.match(first, /<title>Orbit<\/title>/);
  assert.deepEqual(events, ["html Running", "css Running", "html Passed", "css Passed",
    "test Running", "test Passed", "bundle Running", "bundle Passed"]);
  events.length = 0;
  assert.equal(await pipeline.run("# Orbit", theme, record), first);
  assert.deepEqual(events, ["html Cached", "css Cached", "test Cached", "bundle Cached"]);
  events.length = 0;
  assert.match(await pipeline.run("# Air", theme, record), /<title>Air<\/title>/);
  assert.deepEqual(events, ["html Running", "css Cached", "html Passed", "test Running",
    "test Passed", "bundle Running", "bundle Passed"]);
});

test("never caches failures or publishes a blocked artifact", async () => {
  const pipeline = createPipeline();
  const status = {};
  const record = (job, state) => { status[job] = state; };
  assert.equal(await pipeline.run("Broken", theme, record), undefined);
  assert.equal(await pipeline.run("Broken", theme, record), undefined);
  assert.deepEqual(status, {html: "Cached", css: "Cached", test: "Failed", bundle: "Blocked"});
  pipeline.reset();
  assert.equal(await pipeline.run("Broken", "", record), undefined);
  assert.deepEqual(status, {html: "Passed", css: "Failed", test: "Blocked", bundle: "Blocked"});
});
