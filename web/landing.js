import {catalog, compare} from "/checks.mjs";

const demo = document.querySelector(".playground");
const launcher = demo.querySelector(".launcher");
const run = demo.querySelector(".run");
const tabs = demo.querySelectorAll("[aria-controls]");
const [en, es] = demo.querySelectorAll("textarea");
const toggle = demo.querySelector(".toggle");
const result = demo.querySelector("#result");
const jobs = demo.querySelectorAll(".jobs b");
const cache = new Map();
let number = 0;
let timer;
let original;
const hint = result.textContent;

function select(tab) {
  for (const button of tabs) {
    button.setAttribute("aria-pressed", String(button === tab));
    document.getElementById(button.getAttribute("aria-controls")).hidden = button !== tab;
  }
}
tabs.forEach(tab => tab.onclick = () => select(tab));

function state(job, text) {
  job.className = text;
  job.textContent = text;
}

function edited() {
  for (const job of jobs) state(job, "Ready");
  result.className = "";
  result.textContent = number ? "Run checks to test these edits." : hint;
  toggle.textContent = original === undefined ? "Break a test" : "Undo break";
}

en.oninput = edited;
es.oninput = () => {
  original = undefined;
  edited();
};

toggle.onclick = () => {
  select(tabs[1]);
  if (original === undefined) {
    original = es.value;
    es.value = es.value.includes("{name}") ? es.value.replace("{name}", "") : es.value + "!";
  } else {
    es.value = original;
    original = undefined;
  }
  edited();
  execute();
};

demo.querySelector(".reset").onclick = () => {
  cache.clear();
  number = 0;
  original = undefined;
  en.value = en.defaultValue;
  es.value = es.defaultValue;
  select(tabs[0]);
  edited();
};

function execute() {
  const errors = [];
  function check(index, inputs, action) {
    const key = JSON.stringify([index, ...inputs]);
    if (cache.has(key)) {
      state(jobs[index], "Cached");
      return cache.get(key);
    }
    try {
      const value = action();
      if (cache.size >= 60) cache.delete(cache.keys().next().value);
      cache.set(key, value);
      state(jobs[index], "Passed");
      return value;
    } catch (error) {
      state(jobs[index], "Failed");
      errors.push((["en.json · ", "es.json · ", ""][index] + error.message).slice(0, 144));
    }
  }

  clearTimeout(timer);
  launcher.classList.add("running");
  const english = check(0, [en.value], () => catalog(en.value));
  const spanish = check(1, [es.value], () => catalog(es.value));
  if (english && spanish) check(2, [en.value, es.value], () => compare(english, spanish));
  else state(jobs[2], "Skipped");
  const hits = [...jobs].filter(job => job.className === "Cached").length;
  result.className = errors.length ? "error" : "";
  result.textContent = `#${++number} · ` + (errors.join(" ") || `All checks passed · ${hits} of 3 cached`);
  timer = setTimeout(() => launcher.classList.remove("running"), 550);
}

demo.onkeydown = event => {
  if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
    event.preventDefault();
    execute();
  }
};

// Dragging and tapping use the same button. Cancel a drag released off the worker.
let start;
let cancelled = false;
run.onpointerdown = event => {
  if (event.button !== 0 || !event.isPrimary) return;
  cancelled = false;
  start = event;
  run.setPointerCapture(event.pointerId);
};
run.onpointermove = event => {
  if (event.pointerId !== start?.pointerId) return;
  const x = event.clientX - start.clientX, y = event.clientY - start.clientY;
  if (Math.hypot(x, y) < 6) return;
  launcher.classList.add("dragging");
  run.style.transform = `translate(${x}px, ${y}px)`;
};
run.onpointerup = run.onpointercancel = event => {
  if (event.pointerId !== start?.pointerId) return;
  const box = launcher.querySelector("img").getBoundingClientRect();
  const over = event.clientX >= box.left && event.clientX <= box.right &&
    event.clientY >= box.top && event.clientY <= box.bottom;
  cancelled = launcher.classList.contains("dragging") && !over;
  launcher.classList.remove("dragging");
  start = null;
  run.style.transform = "";
};
run.onclick = event => {
  if (!event.detail || !cancelled) execute();
};
demo.hidden = false;

// Local CLI wall times in milliseconds, in trial order from docs/matched.md.
const trials = document.querySelector(".trials");
const slider = trials.querySelector("input");
const ticks = trials.querySelectorAll("button");
const measure = document.querySelector("#measure");
const timings = {cold: [2089.74, 1968.08, 2548.72], edit: [1499.96, 1489.80, 1539], warm: [5.91, 9.91, 9.17]};
const phases = Object.entries(timings).map(([name, values]) => {
  const output = document.querySelector("fieldset strong." + name);
  return {output, labels: [output.textContent, ...values.map(value => value.toFixed(2) + " ms")]};
});

function inspect(index) {
  slider.value = index;
  ticks.forEach((button, i) => button.setAttribute("aria-pressed", String(i === index)));
  slider.setAttribute("aria-valuetext", ticks[index].textContent);
  measure.textContent = index ? ticks[index].textContent : "Median run time";
  for (const {output, labels} of phases) output.textContent = labels[index];
}
slider.oninput = () => inspect(slider.valueAsNumber);
ticks.forEach((button, i) => button.onclick = () => inspect(i));
inspect(slider.valueAsNumber);
trials.hidden = false;
