import {html, css, test, bundle} from "./build.mjs";

// A small in-memory build graph for the playground. The caller controls playback.
export function createPipeline() {
  const cache = new Map();

  async function run(markdown, theme, update) {
    async function job(name, inputs, action) {
      if (inputs.includes(undefined)) {
        await update(name, "Blocked");
        return;
      }

      const key = JSON.stringify([name, ...inputs]);
      if (cache.has(key)) {
        const output = cache.get(key);
        await update(name, "Cached", output);
        return output;
      }

      await update(name, "Running");
      let output;
      try {
        output = action(...inputs);
      } catch (error) {
        await update(name, "Failed", error.message);
        return;
      }
      if (cache.size >= 48) cache.delete(cache.keys().next().value);
      cache.set(key, output);
      await update(name, "Passed", output);
      return output;
    }

    const [page, sheet] = await Promise.all([
      job("html", [markdown], html),
      job("css", [theme], css),
    ]);
    const checked = await job("test", [page, sheet], test);
    return job("bundle", [checked], bundle);
  }

  return {run, reset: () => cache.clear()};
}
