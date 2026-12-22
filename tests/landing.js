const $ = selector => document.querySelector(selector);
async function build(button, expected) {
  $(button).click();
  const deadline = performance.now() + 4000;
  while ($(".run").disabled && performance.now() < deadline) {
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  const actual = [...document.querySelectorAll("[data-job] span")].map(job => job.textContent).join(" ");
  if (actual !== expected) throw Error(actual + " instead of " + expected);
}

const frame = $("#preview iframe");
function checkPreview(title) {
  if (!frame.offsetWidth || frame.contentDocument.querySelector("h1")?.textContent !== title) {
    throw Error("Expected preview of " + title);
  }
}
function checkCleared() {
  if (!$(".view").hidden || frame.offsetWidth || frame.contentDocument.querySelector("main")) {
    throw Error("Stale preview");
  }
}

try {
  await build(".run", "Passed Passed Passed Passed");
  checkPreview("Orbit");
  $(".expand").click();
  if (!$("dialog").open || $("dialog iframe").contentDocument.querySelector("h1")?.textContent !== "Orbit") {
    throw Error("Expanded preview unavailable");
  }
  $("dialog button").click();
  if ($("dialog").open) throw Error("Preview stayed expanded");
  checkPreview("Orbit");
  $(".view").click();
  if (!$(".graph").offsetWidth || frame.offsetWidth) throw Error("Pipeline unavailable");
  $(".view").click();
  checkPreview("Orbit");
  await build(".run", "Cached Cached Cached Cached");
  checkPreview("Orbit");
  await build(".toggle", "Passed Cached Failed Blocked");
  checkCleared();
  $("[data-job=test]").click();
  if (!$("#result").textContent.includes("# heading")) throw Error("Missing test log");
  await build(".toggle", "Cached Cached Cached Cached");
  checkPreview("Orbit");
  $(".edit-source").click();
  if (!$("#source").offsetWidth || $(".graph").offsetWidth) throw Error("Source view unavailable");
  $('#source [aria-controls="theme"]').click();
  $("#theme").value = ":root{--accent:#aaccee}";
  $("#theme").dispatchEvent(new Event("input", {bubbles: true}));
  checkCleared();
  await build(".run", "Cached Passed Passed Passed");
  checkPreview("Orbit");
  const heading = frame.contentDocument.querySelector("h2");
  if (frame.contentWindow.getComputedStyle(heading).color !== "rgb(170, 204, 238)") throw Error("Missing CSS edit");
  $(".edit-source").click();
  $('#source [aria-controls="markdown"]').click();
  $("#markdown").value = "# <img src=x> & Orbit\n## Online";
  $("#markdown").dispatchEvent(new Event("input", {bubbles: true}));
  checkCleared();
  await build(".run", "Passed Cached Passed Passed");
  checkPreview("<img src=x> & Orbit");
  if (frame.contentDocument.querySelector("img")) throw Error("Source became markup");
  $(".reset").click();
  checkCleared();
  if ($("[data-state]")) throw Error("Reset did not clear the build");
  for (const command of ["python3 -m unittest", "go test ./...", "node --test"]) {
    $(`.languages input[value="${command}"]`).click();
    const [workflow, converted] = document.querySelectorAll(".conversion pre");
    if (!workflow.textContent.endsWith("- run: " + command) ||
        !converted.textContent.includes(`command = "env bash -ec '${command}'"`) ||
        !converted.textContent.includes("cache = false")) throw Error("Incorrect job preview for " + command);
  }
  $(".timings summary").click();
  if (!$(".timings table").offsetWidth || $(".timings tbody").rows.length !== 3) {
    throw Error("Run comparison unavailable");
  }
  // Median wall times in docs/matched.md, in first, changed and cached order.
  const times = selector => [...document.querySelectorAll(selector)].map(cell => cell.textContent).join("|");
  if (times(".elapsed strong") !== "2.09 s|9.2 ms" ||
      times(".timings tbody td") !== "2.09 s|18 s|1.50 s|14 s|9.2 ms|14 s") {
    throw Error("Run comparison differs from the recorded medians");
  }
  $(".timings summary").click();
  if ($(".timings").open) throw Error("Run comparison stayed open");
  for (const step of ["worker", "connect", "local"]) {
    $("#" + step).click();
    const visible = [...document.querySelectorAll(".terminal .snippet")].filter(node => getComputedStyle(node).visibility === "visible");
    if (visible.length !== 1 || !visible[0].closest("." + step)) throw Error("Wrong setup step");
  }
  let copied;
  Object.defineProperty(navigator, "clipboard", {value: {writeText: text => { copied = text; }}});
  $(".local .copy").click();
  if (copied !== "brew install vtemian/tap/zipci\nzipci client onboard --dry-run") throw Error("Wrong setup commands");
  navigator.clipboard.writeText = async () => { throw Error("Clipboard unavailable"); };
  $(".import-foot .copy").click();
  await Promise.resolve();
  if (getSelection().toString() !== "zipci client import .github/workflows/ci.yml") {
    throw Error("Expected the import command to be selected for manual copying");
  }
  await fetch("/verdict", {method: "POST", body: "passed"});
} catch (error) {
  await fetch("/verdict", {method: "POST", body: String(error)});
}
