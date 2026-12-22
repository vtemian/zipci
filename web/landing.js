import {createPipeline} from "/pipeline.mjs";

const demo = document.querySelector(".playground");
const launcher = demo.querySelector(".launcher");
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
  delete launcher.dataset.run;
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
  replay(launcher, failure ? "error" : hits === jobs.length ? "cached" : "fresh");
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

function replay(element, outcome) {
  delete element.dataset.run;
  // Flush the old animation so consecutive runs with the same result replay it.
  void element.offsetWidth;
  element.dataset.run = outcome;
}

const machine = demo.querySelector(".machine");
machine.onpointermove = event => {
  const box = machine.getBoundingClientRect();
  const shift = (event.clientX - box.left) / box.width - 0.5;
  machine.style.setProperty("--shift", shift * 42 + "px");
};
demo.hidden = false;

// These single-job examples differ only in the command preserved by client import.
const languages = document.querySelector(".languages");
const conversion = document.querySelector(".conversion");
function selectExample() {
  const command = languages.querySelector(":checked").value;
  for (const mark of conversion.querySelectorAll("mark")) mark.textContent = command;
}
languages.onchange = () => {
  selectExample();
  replay(conversion, "import");
};
selectExample();
languages.hidden = false;

const copyButton = document.querySelector("#copy-command");
for (const snippet of document.querySelectorAll(".snippet")) {
  const command = snippet.querySelector("code");
  const button = copyButton.content.firstElementChild.cloneNode(true);
  const status = button.querySelector("span");
  let timer;
  button.onclick = async () => {
    try {
      await navigator.clipboard.writeText(command.textContent);
      status.textContent = "Copied";
    } catch {
      window.getSelection().selectAllChildren(command);
      status.textContent = "Copy manually";
    }
    clearTimeout(timer);
    timer = setTimeout(() => { status.textContent = ""; }, 1600);
  };
  snippet.append(button);
}
