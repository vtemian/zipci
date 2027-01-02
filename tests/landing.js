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
  if ($("h1").textContent !== "CI for coding agents.") throw Error("Missing agent headline");
  function checkPhase(ran, median) {
    const jobs = document.querySelectorAll(".wave > g > g");
    if (!$(".wave").getBoundingClientRect().width) throw Error("Missing job diagram");
    if (jobs.length !== 240 || document.querySelectorAll(".wave .executed").length !== ran ||
        $(".readout output").textContent !== ran + " ran " + (240 - ran) + " cached " + median + " median") {
      throw Error("Benchmark differs from the graph workload in docs/lab.md");
    }
  }
  checkPhase(21, "279 ms");
  const playback = $(".playback");
  const tile = $(".wave > g > g");
  const move = () => tile.firstChild.dispatchEvent(new PointerEvent("pointermove", {bubbles: true}));
  move();
  if (matchMedia("(prefers-reduced-motion: no-preference)").matches) {
    const [lift] = tile.getAnimations();
    if (!lift) throw Error("Missing tile lift");
    lift.cancel();
    move();
    if (tile.getAnimations().length) throw Error("Movement inside one tile repeated its lift");
    $(".wave").dispatchEvent(new PointerEvent("pointerleave"));
    move();
    if (!tile.getAnimations().length) throw Error("Returning to the tile did not lift it");
    if (playback.hidden || $(".readout output").getAttribute("aria-live") !== "off") throw Error("Missing playback controls");
    // Let the viewport observer start playback, then skip to the next tick.
    const deadline = performance.now() + 1500;
    while (!$("#benchmark").classList.contains("playing") && performance.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    const [clock] = $(".progress").getAnimations();
    clock.currentTime = clock.effect.getTiming().duration - 50;
    while (!$('input[value="leaf"]').checked && performance.now() < deadline) {
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    checkPhase(1, "73.9 ms");
    playback.click();
    if (playback.ariaLabel !== "Play benchmark" || $("#benchmark").classList.contains("playing")) throw Error("Pause failed");
    playback.click();
    if (playback.ariaLabel !== "Pause benchmark") throw Error("Resume failed");
    $('input[value="leaf"]').click();
    if (playback.ariaLabel !== "Play benchmark") throw Error("Reselecting a run did not stop playback");
  } else if (tile.getAnimations().length || !playback.hidden || $("#benchmark").classList.contains("playing")) {
    throw Error("Unexpected playback with reduced motion");
  }
  for (const [phase, ran, median] of [
    ["cold", 240, "1.998 s"], ["leaf", 1, "73.9 ms"], ["repeat", 0, "39 ms"], ["root", 21, "279 ms"],
  ]) {
    $('input[name="phase"][value="' + phase + '"]').click();
    checkPhase(ran, median);
  }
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
  checkPhase(21, "279 ms");
  checkCleared();
  if ($("[data-state]")) throw Error("Reset did not clear the build");
  for (const step of ["worker", "connect", "local"]) {
    $("#" + step).click();
    const visible = [...document.querySelectorAll(".terminal .snippet")].filter(node => getComputedStyle(node).visibility === "visible");
    if (visible.length !== 1 || !visible[0].closest("." + step)) throw Error("Wrong setup step");
  }
  let copied;
  Object.defineProperty(navigator, "clipboard", {value: {writeText: text => { copied = text; }}});
  const prompt = $("#prompt");
  const copyPrompt = $('button[aria-label="Copy setup prompt"]');
  if (!copyPrompt.offsetWidth) throw Error("Agent setup unavailable");
  copyPrompt.click();
  if (copied !== prompt.value || !copied.includes("zipci client onboard --dry-run --json") ||
      !copied.includes("zipci client skill")) throw Error("Missing agent setup steps");
  $(".actions summary").click();
  if (!prompt.offsetWidth) throw Error("Prompt cannot be previewed");
  prompt.value += " Use four slots.";
  copyPrompt.click();
  if (copied !== prompt.value) throw Error("Prompt edit was lost");
  $(".actions summary").click();
  $(".local .copy").click();
  if (copied !== "brew install vtemian/tap/zipci\nzipci client onboard --dry-run") throw Error("Wrong setup commands");
  navigator.clipboard.writeText = async () => { throw Error("Clipboard unavailable"); };
  $("#connect").click();
  $(".connect .copy").click();
  await Promise.resolve();
  if (getSelection().toString() !== "zipci client onboard --host ci --verify") {
    throw Error("Expected the connection command to be selected for manual copying");
  }
  copyPrompt.click();
  await Promise.resolve();
  if (!prompt.offsetWidth || document.activeElement !== prompt ||
      prompt.selectionStart !== 0 || prompt.selectionEnd !== prompt.value.length) {
    throw Error("Expected the prompt to open and select for manual copying");
  }
  await fetch("/verdict", {method: "POST", body: "passed"});
} catch (error) {
  await fetch("/verdict", {method: "POST", body: String(error)});
}
