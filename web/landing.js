import {catalog, compare} from "/checks.mjs";

const demo = document.querySelector(".playground");
const launcher = demo.querySelector(".launcher");
const run = demo.querySelector(".run");
const tabs = demo.querySelectorAll(".tabs [aria-controls]");
const [en, es] = demo.querySelectorAll("textarea");
const toggle = demo.querySelector(".toggle");
const result = demo.querySelector("#result");
const jobs = demo.querySelectorAll(".jobs b");
const cache = new Map();
let number = 0;
let original;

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
  delete launcher.dataset.run;
  result.className = "";
  result.textContent = "";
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

  const english = check(0, [en.value], () => catalog(en.value));
  const spanish = check(1, [es.value], () => catalog(es.value));
  if (english && spanish) check(2, [en.value, es.value], () => compare(english, spanish));
  else state(jobs[2], "Skipped");
  const hits = [...jobs].filter(job => job.className === "Cached").length;
  result.className = errors.length ? "error" : "";
  result.textContent = `#${++number} · ` + (errors.join(" ") || `${3 - hits} passed · ${hits} cached`);
  const outcome = errors.length ? "error" : hits === jobs.length ? "cached" : "fresh";
  replay(launcher, outcome);
}

demo.onkeydown = event => {
  if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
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
run.onclick = execute;
demo.hidden = false;

// Local CLI wall times in milliseconds, in trial order from docs/matched.md.
const trials = document.querySelector(".trials");
const slider = trials.querySelector("input");
const ticks = trials.querySelectorAll("button");
const pipeline = document.querySelector(".pipeline");
document.querySelector(".columns").onchange = () => {
  replay(pipeline, "trace");
};
const timings = {cold: [2089.74, 1968.08, 2548.72], edit: [1499.96, 1489.80, 1664.53], warm: [5.91, 9.91, 9.17]};
const phases = Object.entries(timings).map(([name, values]) => {
  const output = document.querySelector("fieldset strong." + name);
  return {output, median: output.textContent, values};
});

function inspect(index) {
  slider.value = index;
  ticks.forEach((button, i) => button.setAttribute("aria-pressed", String(i === index)));
  slider.setAttribute("aria-valuetext", ticks[index].textContent);
  for (const {output, median, values} of phases) {
    const ms = values[index - 1];
    output.textContent = index ? ms.toFixed(2) + " ms" : median;
    output.parentElement.style.height = index ? ms / 3000 * 78 + "%" : "";
  }
}
slider.oninput = () => inspect(slider.valueAsNumber);
ticks.forEach((button, i) => button.onclick = () => inspect(i));
inspect(slider.valueAsNumber);
trials.hidden = false;
