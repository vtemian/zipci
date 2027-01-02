import {createPipeline} from "/pipeline.mjs";

const demo = document.querySelector(".playground");
const build = demo.querySelector(".build");
const run = demo.querySelector(".run");
const toggle = demo.querySelector(".toggle");
const reset = demo.querySelector(".reset");
const result = demo.querySelector("#result");
const view = demo.querySelector(".view");
const preview = demo.querySelector("#preview");
const frame = preview.querySelector("iframe");
const expand = demo.querySelector(".expand");
const expanded = demo.querySelector("dialog");
const largeFrame = expanded.querySelector("iframe");
const jobs = [...demo.querySelectorAll("[data-job]")];
const runner = createPipeline();
const command = result.textContent;
const edit = demo.querySelector(".edit-source");
const source = demo.querySelector("#source");
const graph = demo.querySelector(".graph");
const markdown = demo.querySelector("#markdown");
const theme = demo.querySelector("#theme");
const tabs = source.querySelectorAll("button");
let original;
let number = 0;
let summary = command;

function clearBuild() {
  view.hidden = true;
  expand.onclick = null;
  for (const target of [frame, largeFrame]) {
    target.contentDocument.body.replaceChildren();
    target.contentDocument.adoptedStyleSheets = [];
  }
  for (const job of jobs) {
    delete job.dataset.state;
    delete job.dataset.log;
    job.querySelector("span").textContent = job.dataset.initial;
    job.setAttribute("aria-pressed", "false");
  }
  summary = result.textContent = command;
}

for (const job of jobs) {
  const name = job.dataset.job;
  job.dataset.initial = job.querySelector("span").textContent;
  job.onclick = () => {
    const active = job.getAttribute("aria-pressed") !== "true";
    jobs.forEach(other => other.setAttribute("aria-pressed", String(active && job === other)));
    result.textContent = active ? job.dataset.log || "node run.mjs " + name : summary;
  };
}

function selectFile(selected) {
  for (const tab of tabs) {
    tab.setAttribute("aria-pressed", String(selected === tab));
    document.getElementById(tab.getAttribute("aria-controls")).hidden = selected !== tab;
  }
}
tabs.forEach(tab => tab.onclick = () => selectFile(tab));

function showPanel(panel) {
  for (const item of [graph, source, preview]) item.hidden = item !== panel;
  edit.setAttribute("aria-expanded", String(panel === source));
  edit.querySelector("span").textContent = panel === source ? "Pipeline" : "Edit source";
  view.setAttribute("aria-expanded", String(panel === preview));
  view.textContent = panel === preview ? "Pipeline" : "Preview";
  const selected = graph.querySelector('[aria-pressed="true"]');
  result.textContent = graph.hidden ? summary : selected?.dataset.log || summary;
}
edit.onclick = () => showPanel(source.hidden ? source : graph);
view.onclick = () => showPanel(preview.hidden ? preview : graph);

function renderPage(target, artifact) {
  // Use only the demo compiler's escaped page and generated CSS. The sandbox
  // blocks scripts and the inherited policy blocks inline style elements.
  const page = new DOMParser().parseFromString(artifact, "text/html");
  const sheet = new target.contentWindow.CSSStyleSheet();
  sheet.replaceSync(page.querySelector("style").textContent);
  target.contentDocument.adoptedStyleSheets = [sheet];
  target.contentDocument.body.replaceChildren(page.querySelector("main"));
}

function showPreview(artifact) {
  renderPage(frame, artifact);
  expand.onclick = () => {
    renderPage(largeFrame, artifact);
    expanded.showModal();
  };
  view.hidden = false;
  // Leave the pipeline visible if someone is inspecting a job.
  if (!graph.querySelector('[aria-pressed="true"], :focus')) showPanel(preview);
}
expanded.querySelector("button").onclick = () => expanded.close();

function clearFault() {
  original = undefined;
  toggle.textContent = "Break test";
}
source.oninput = event => {
  if (event.target === markdown) clearFault();
  clearBuild();
};

async function execute() {
  if (run.disabled) return;
  showPanel(graph);
  clearBuild();
  run.disabled = toggle.disabled = edit.disabled = reset.disabled = true;
  build.setAttribute("aria-busy", "true");
  let failure;
  let hits = 0;
  const artifact = await runner.run(markdown.value, theme.value, async (name, state, value) => {
    const job = jobs.find(button => button.dataset.job === name);
    job.dataset.state = job.querySelector("span").textContent = state;
    if (state === "Cached") hits++;
    if (state === "Failed") failure = value;
    const output = {html: "page.html", css: "style.css", test: "2 assertions", bundle: "index.html"};
    const log = state === "Failed" ? value : name + " · " + state + (value ? " · " + output[name] : "");
    job.dataset.log = log;
    summary = failure || log;
    const selected = graph.querySelector('[aria-pressed="true"]');
    if (!selected || selected === job) result.textContent = selected ? log : summary;
    // Leave time to see the dependencies light up, without presenting animation time as build time.
    if (!matchMedia("(prefers-reduced-motion: reduce)").matches) {
      const ms = state === "Running" ? (name === "html" ? 640 : 460)
        : name === "bundle" && value ? 420 : state === "Cached" ? 120 : 0;
      if (ms) await new Promise(resolve => setTimeout(resolve, ms));
    }
  });
  summary = "#" + ++number + " · " + (failure || `Build passed · ${hits}/4 cached`);
  if (!graph.querySelector('[aria-pressed="true"]')) result.textContent = summary;
  if (artifact) showPreview(artifact);
  build.setAttribute("aria-busy", "false");
  run.disabled = toggle.disabled = edit.disabled = reset.disabled = false;
}

run.onclick = execute;
toggle.onclick = () => {
  if (original === undefined) {
    original = markdown.value;
    markdown.value = original.replace(/^# +/gm, "");
    toggle.textContent = "Fix & rerun";
    selectFile(tabs[0]);
  } else {
    markdown.value = original;
    clearFault();
  }
  execute();
};
reset.onclick = () => {
  runner.reset();
  number = 0;
  markdown.value = markdown.defaultValue;
  theme.value = theme.defaultValue;
  selectFile(tabs[0]);
  clearFault();
  showPanel(graph);
  clearBuild();
};

demo.onkeydown = event => {
  if (!expanded.open && (event.ctrlKey || event.metaKey) && event.key === "Enter") {
    event.preventDefault();
    execute();
  }
};

demo.hidden = false;

function bindCopy(button, field) {
  const status = button.querySelector("span");
  const label = status.textContent;
  let timer;
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(field.value ?? field.textContent);
      status.textContent = "Copied";
    } catch {
      if (field instanceof HTMLTextAreaElement) {
        field.closest("details").open = true;
        field.focus();
        field.select();
      } else {
        window.getSelection().selectAllChildren(field);
      }
      status.textContent = "Copy manually";
    }
    clearTimeout(timer);
    timer = setTimeout(() => { status.textContent = label; }, 2000);
  };
}

const copyPrompt = document.querySelector("#copy-prompt");
bindCopy(copyPrompt, document.querySelector("#prompt"));
copyPrompt.hidden = false;

const copyButton = document.querySelector("#copy-command");
for (const snippet of document.querySelectorAll(".snippet")) {
  const button = copyButton.content.firstElementChild.cloneNode(true);
  bindCopy(button, snippet.querySelector("code"));
  snippet.append(button);
}

// Give the synthetic graph a Python project’s filenames and job names. As in
// perf-lab.py, each job reads its file and the two parents in the preceding layer.
function inspectJobs(figure, layers, motion) {
  const modules = [
    "views", "models", "admin", "auth", "sessions", "tokens", "users", "groups",
    "roles", "permissions", "search", "tags", "posts", "comments", "media", "uploads",
    "orders", "cart", "payments", "invoices", "reports", "metrics", "events", "tasks",
    "mail", "alerts", "webhooks", "exports", "imports", "storage", "cache", "settings",
    "logging", "locale", "timezone", "profiles", "accounts", "forms", "templates", "urls",
  ];
  const stages = ["Build", "Check", "Unit test", "Bundle", "Package", "Test"];
  const jobs = new Map();
  layers.forEach((row, layer) => row.forEach((tile, column) => {
    const module = modules[(column + row.length - 22) % row.length];
    const parents = layer ? [layers[layer - 1][column], layers[layer - 1][(column + 1) % row.length]] : [];
    jobs.set(tile, {name: stages[layer] + " " + module, parents, children: [], layer, column});
    for (const parent of parents) jobs.get(parent).children.push(tile);
  }));

  const wave = figure.querySelector(".wave");
  const tip = figure.querySelector(".job-tip");
  const related = new Set();
  let selected, frame, lastPhase, lastResult;

  // Follow one direction at a time. Turning around at a shared input would
  // bring unrelated sibling jobs into the path.
  function trace(tile, direction) {
    for (const next of jobs.get(tile)[direction]) {
      if (related.has(next)) continue;
      related.add(next);
      next.classList.add(direction === "parents" ? "upstream" : "downstream");
      trace(next, direction);
    }
  }

  function describe() {
    if (!selected) return;
    const {name, parents} = jobs.get(selected);
    const phase = figure.dataset.phase;
    const result = selected.matches(".running") ? "Running" : selected.matches(".queued") ? "Queued"
      : selected.matches(".executed") ? "Ran" : phase ? "Cached" : "Ready";
    if (phase === lastPhase && result === lastResult) return position();
    lastPhase = phase;
    lastResult = result;
    const file = {root: "views.py", leaf: "test_views.py"}[phase];
    let reason;
    if (!phase) reason = "Waiting for the first run.";
    else if (phase === "cold") reason = "First run. The cache was empty.";
    else if (!file) reason = "No changes. All inputs match the last run.";
    else if (result === "Cached") reason = "This job’s inputs are unchanged.";
    else {
      const changed = parents.filter(tile => tile.matches(".queued, .running, .executed"));
      reason = changed.length ? "Depends on " + changed.map(tile => "“" + jobs.get(tile).name + "”").join(" and ") + "."
        : "This job reads the changed file.";
    }
    tip.dataset.result = result;
    tip.querySelector("strong").textContent = name;
    tip.querySelector("span").textContent = result;
    tip.querySelector("code").textContent = file ? file + " changed" : "";
    tip.querySelector("p").textContent = reason;
    position();
  }

  // Inputs climb to the right. Tuck the tooltip to the left when possible,
  // then clear any highlighted blocks still underneath it on narrow screens.
  function position() {
    if (!selected) return;
    cancelAnimationFrame(frame);
    const raised = selected.lastElementChild;
    const face = getComputedStyle(raised).pointerEvents === "none" ? selected.firstElementChild : raised;
    const box = face.getBoundingClientRect();
    if (box.bottom < 0 || box.top >= innerHeight) return select(null);
    const bounds = figure.getBoundingClientRect();
    const center = box.left + box.width / 2 - bounds.left;
    const width = tip.offsetWidth;
    const height = tip.offsetHeight;
    const left = Math.max(0, Math.min(center + 16, bounds.width) - width);
    let above = box.top, under = box.bottom;
    for (const tile of related) {
      const rect = tile.getBoundingClientRect();
      if (rect.left > bounds.left + left + width || rect.right < bounds.left + left) continue;
      above = Math.min(above, rect.top);
      under = Math.max(under, rect.bottom);
    }
    const below = above < height + 18 && innerHeight - under > above;
    const top = Math.max(8, Math.min(below ? under + 10 : above - height - 10, innerHeight - height - 8)) - bounds.top;
    tip.classList.toggle("below", below);
    tip.style.setProperty("--anchor", (center - left) + "px");
    tip.style.transform = "translate(" + left + "px," + top + "px)";
    if ([selected.parentNode, selected, face].some(node => node.getAnimations().some(a => a.playState === "running"))) {
      frame = requestAnimationFrame(position);
    }
  }

  function select(tile) {
    if (selected === tile) return;
    cancelAnimationFrame(frame);
    selected?.classList.remove("inspected");
    for (const job of related) job.classList.remove("upstream", "downstream");
    related.clear();
    selected = tile;
    lastResult = null;
    tip.hidden = !tile;
    if (!tile) {
      wave.removeAttribute("aria-describedby");
      return;
    }
    wave.setAttribute("aria-describedby", tip.id);
    tile.classList.add("inspected");
    trace(tile, "parents");
    trace(tile, "children");
    if (motion.matches && !tile.getAnimations().length) {
      tile.animate({translate: ["none", "0 -14px", "none"]}, {duration: 380, easing: "ease-out"});
    }
    describe();
  }
  window.addEventListener("resize", position);
  window.addEventListener("scroll", position, {passive: true});
  const target = event => event.target.closest(".wave > g > g");
  wave.onpointermove = event => {
    if (event.pointerType !== "touch") select(target(event));
  };
  wave.onpointerleave = event => {
    if (event.pointerType !== "touch") select(null);
  };
  wave.onpointerup = event => {
    if (event.pointerType === "touch") {
      const tile = target(event);
      select(tile === selected ? null : tile);
    }
  };
  document.addEventListener("pointerdown", event => {
    if (!wave.contains(event.target)) select(null);
  });
  document.addEventListener("keydown", event => {
    if (event.key === "Escape") select(null);
  });

  // Keep the entire graph one Tab stop. Start with the file used in the example.
  const start = () => layers[figure.dataset.phase === "leaf" ? layers.length - 1 : 0][22];
  wave.onfocus = () => {
    if (wave.matches(":focus-visible")) select(start());
  };
  wave.onblur = () => select(null);
  wave.onkeydown = event => {
    const {layer, column} = jobs.get(selected || start());
    const neighbor = {
      ArrowLeft: layers[layer][column - 1], ArrowRight: layers[layer][column + 1],
      ArrowUp: layers[layer - 1]?.[column], ArrowDown: layers[layer + 1]?.[column],
    };
    if (!Object.hasOwn(neighbor, event.key)) return;
    event.preventDefault();
    select(neighbor[event.key] || selected || start());
  };
  return describe;
}

// The graph workload in scripts/perf-lab.py, rotated so column zero is near the center.
// Each job uses the two inputs directly above it, so a root edit fans out by one per layer.
function showBenchmark() {
  const figure = document.querySelector("#benchmark");
  const wave = figure.querySelector(".wave");
  const controls = figure.querySelector("fieldset");
  const motion = matchMedia("(prefers-reduced-motion: no-preference)");
  const actions = [...controls.querySelectorAll("button")];
  const layers = Array.from({length: 6}, () => []);
  const output = figure.querySelector("output");
  const ran = figure.querySelector(".ran");
  const cached = figure.querySelector(".cached");
  const status = figure.querySelector(".median");

  // A short swell on arrival leaves the graph still while jobs are running.
  for (let column = 0; column < 40; column++) {
    const strip = document.createElementNS(wave.namespaceURI, "g");
    const angle = (column - 4.2) * 0.218;
    strip.style.setProperty("--start", 42 * Math.sin(angle) + "px");
    strip.style.setProperty("--still", -42 * Math.cos(angle) + "px");
    wave.append(strip);
    for (let layer = 0; layer < layers.length; layer++) {
      const tile = document.createElementNS(wave.namespaceURI, "g");
      const ridge = 12 * Math.cos((column + 0.72 * layer - 6) * 0.218);
      const ripple = 13 * Math.sin(column * 0.54 + layer * 0.6);
      const x = 154 + column * 28 - 22 * layer;
      const y = Math.round(101 + layer * 21 - ridge + ripple);
      tile.setAttribute("transform", `translate(${x} ${y})`);
      tile.style.setProperty("--sweep", (column * 10 + layer * 24) + "ms");
      for (const shape of ["#cached", "#ran"]) {
        const face = document.createElementNS(wave.namespaceURI, "use");
        face.setAttribute("href", shape);
        tile.append(face);
      }
      strip.append(tile);
      layers[layer].push(tile);
    }
  }

  const refreshInspector = inspectJobs(figure, layers, motion);

  // The measured graph uses four slots. Spread the cold run across four
  // fronts and finish each layer before starting jobs that depend on it.
  function batches(phase) {
    const queue = [];
    for (const [layer, tiles] of layers.entries()) {
      if (phase === "cold") {
        for (let i = 0; i < 10; i++) queue.push([tiles[i], tiles[i + 10], tiles[i + 20], tiles[i + 30]]);
      } else if (phase === "root") {
        // views.py illustrates one shared input. Its fan-out grows by one per layer.
        const affected = tiles.slice(22 - layer, 23);
        while (affected.length) queue.push(affected.splice(0, 4));
      } else if (phase === "leaf" && layer === layers.length - 1) {
        queue.push([tiles[22]]);
      }
    }
    return queue;
  }

  // Show measured medians (901136d, docs/lab.md) only after the illustrative replay.
  const times = {cold: "1.998 s", root: "279 ms", leaf: "73.9 ms", repeat: "39 ms"};
  const durations = {cold: 4500, root: 2600, leaf: 1000, repeat: 750};

  function runPhase(button) {
    observer.disconnect();
    document.removeEventListener("visibilitychange", startFirstRun);
    let clock, frame;
    const phase = button.value;
    const queue = batches(phase);
    figure.dataset.phase = phase;
    // Let the inspector announce selected jobs while the totals are changing.
    output.setAttribute("aria-busy", "true");
    for (const action of actions) {
      action.disabled = action !== button;
      action.classList.remove("next");
      action.removeAttribute("aria-current");
    }
    for (const tiles of layers) {
      for (const tile of tiles) tile.classList.remove("executed");
    }
    const jobs = queue.flat();
    for (const tile of jobs) tile.classList.add("queued");
    cached.textContent = (240 - jobs.length) + " cached";
    let step = 0;
    let done = 0;

    function advance(target) {
      while (step < target) {
        for (const tile of queue[step]) {
          tile.classList.remove("queued", "running");
          tile.classList.add("executed");
          done++;
        }
        step++;
      }
      ran.textContent = done + " ran";
      if (step < queue.length) {
        for (const tile of queue[step]) tile.classList.add("running");
        status.textContent = queue[step].length + " running";
      } else if (!queue.length) {
        status.textContent = "Checking cache";
      }
      refreshInspector();
    }

    function finish() {
      cancelAnimationFrame(frame);
      clock?.cancel();
      motion.onchange = null;
      advance(queue.length);
      status.textContent = times[phase] + " median";
      button.onclick = () => runPhase(button);
      output.removeAttribute("aria-busy");
      button.removeAttribute("aria-label");
      button.classList.remove("active", "paused");
      button.setAttribute("aria-current", "step");
      for (const action of actions) action.disabled = false;
      actions[(actions.indexOf(button) + 1) % actions.length].classList.add("next");
    }
    if (!motion.matches) return finish();

    const duration = durations[phase];
    button.classList.add("active");
    clock = button.animate({backgroundSize: ["0% 3px", "100% 3px"]}, {duration, fill: "forwards"});
    function tick() {
      if (clock.playState === "finished") return;
      const target = Math.floor(clock.currentTime / duration * queue.length);
      if (step !== target) advance(target);
      frame = requestAnimationFrame(tick);
    }
    clock.onfinish = finish;
    motion.onchange = () => { if (!motion.matches) clock.finish(); };
    button.setAttribute("aria-label", "Pause " + button.textContent);
    button.onclick = () => {
      if (clock.playState === "finished") return;
      const pause = clock.playState !== "paused";
      if (pause) {
        clock.pause();
        cancelAnimationFrame(frame);
      } else {
        clock.play();
        tick();
      }
      button.classList.toggle("paused", pause);
      button.setAttribute("aria-label", (pause ? "Resume " : "Pause ") + button.textContent);
    };
    advance(0);
    tick();
  }

  // Don't spend the first run below the fold or in a background tab.
  let inView = false;
  function startFirstRun() {
    if (inView && !document.hidden && !figure.dataset.phase) runPhase(actions[0]);
  }
  const observer = new IntersectionObserver(([entry]) => {
    inView = entry.intersectionRatio >= 0.5;
    startFirstRun();
  }, {threshold: 0.5});
  document.addEventListener("visibilitychange", startFirstRun);
  for (const button of actions) button.onclick = () => runPhase(button);
  figure.hidden = false;
  observer.observe(wave);
}

showBenchmark();
