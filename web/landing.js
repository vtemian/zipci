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

// The graph workload in scripts/perf-lab.py, rotated so column zero is near the center.
// Each job uses the two inputs directly above it, so a root edit fans out by one per layer.
function showBenchmark() {
  const figure = document.querySelector("#benchmark");
  const wave = figure.querySelector(".wave");
  const controls = figure.querySelector("fieldset");
  const motion = matchMedia("(prefers-reduced-motion: no-preference)");
  const playback = figure.querySelector(".playback");
  const phases = [...controls.querySelectorAll("input")];
  const cells = [];
  let paused = false;
  let visible = false;

  // Move whole columns together. A delayed half-cosine carries the crest across
  // the graph while the smaller, stationary ridges keep each layer distinct.
  for (let column = 0; column < 40; column++) {
    const strip = document.createElementNS(wave.namespaceURI, "g");
    const angle = (column - 4.2) * 0.218;
    strip.style.setProperty("--phase", angle / (2 * Math.PI) - 2);
    strip.style.setProperty("--still", -42 * Math.cos(angle) + "px");
    wave.append(strip);
    for (let layer = 0; layer < 6; layer++) {
      const tile = document.createElementNS(wave.namespaceURI, "g");
      const ridge = 12 * Math.cos((column + 0.72 * layer - 6) * 0.218);
      const ripple = 13 * Math.sin(column * 0.54 + layer * 0.6);
      const x = 154 + column * 28 - 22 * layer;
      const y = Math.round(101 + layer * 21 - ridge + ripple);
      tile.setAttribute("transform", `translate(${x} ${y})`);
      tile.style.setProperty("--delay", (layer * 72 + Math.abs(22 - column) * 18) + "ms");
      for (const shape of ["#cached", "#ran"]) {
        const face = document.createElementNS(wave.namespaceURI, "use");
        face.setAttribute("href", shape);
        tile.append(face);
      }
      strip.append(tile);
      cells.push({tile, layer, column});
    }
  }

  // Follow the pointer, not the columns moving under a stationary cursor.
  let hovered;
  wave.onpointerleave = () => { hovered = null; };
  wave.onpointermove = event => {
    if (!motion.matches) return;
    const tile = event.target.closest(".wave > g > g");
    if (tile === hovered) return;
    hovered = tile;
    if (tile && !tile.getAnimations().length) {
      tile.animate({translate: ["none", "0 -14px", "none"]}, {duration: 380, easing: "ease-out"});
    }
  };

  // Median wall times for the 901136d build, five trials on one worker (docs/lab.md).
  const times = {cold: "1.998 s", root: "279 ms", leaf: "73.9 ms", repeat: "39 ms"};
  function draw() {
    const phase = controls.querySelector(":checked").value;
    let ran = 0;
    for (const {tile, layer, column} of cells) {
      const runs = phase === "cold" ||
        (phase === "root" && column >= 22 - layer && column <= 22) ||
        (phase === "leaf" && layer === 5 && column === 22);
      if (runs) ran++;
      tile.classList.toggle("executed", runs);
    }
    figure.querySelector(".ran").textContent = ran + " ran";
    figure.querySelector(".cached").textContent = (cells.length - ran) + " cached";
    figure.querySelector(".median").textContent = times[phase] + " median";
  }

  function syncPlayback() {
    const auto = !paused && motion.matches;
    figure.classList.toggle("playing", auto && visible && !document.hidden);
    figure.querySelector("output").setAttribute("aria-live", auto ? "off" : "polite");
    playback.hidden = !motion.matches;
    playback.setAttribute("aria-label", paused ? "Play benchmark" : "Pause benchmark");
  }

  // The progress ring is the clock. Pausing it also freezes the time left in this phase.
  playback.onanimationiteration = () => {
    if (!figure.classList.contains("playing")) return;
    const index = phases.findIndex(input => input.checked);
    phases[(index + 1) % phases.length].checked = true;
    draw();
  };
  playback.onclick = () => {
    paused = !paused;
    syncPlayback();
  };
  function pause() {
    paused = true;
    syncPlayback();
  }
  controls.addEventListener("focusin", pause);
  controls.onclick = pause;
  controls.onchange = () => {
    pause();
    for (const ring of playback.querySelector(".progress").getAnimations()) ring.currentTime = 0;
    draw();
  };
  motion.onchange = syncPlayback;
  document.addEventListener("visibilitychange", syncPlayback);
  new IntersectionObserver(([entry]) => {
    visible = entry.isIntersecting;
    syncPlayback();
  }).observe(figure);

  syncPlayback();
  draw();
  figure.hidden = false;
}

showBenchmark();
