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
      throw Error("Unexpected graph result for " + ran + " jobs: " + $(".readout output").textContent);
    }
  }
  const action = phase => $('#benchmark button[value="' + phase + '"]');
  const deadline = performance.now() + 2500;
  while (!$("#benchmark").dataset.phase && performance.now() < deadline) {
    await new Promise(requestAnimationFrame);
  }
  if ($("#benchmark").dataset.phase !== "cold") throw Error("First run did not start in view");
  const tile = $(".wave > g > g");
  const tip = $(".job-tip");
  const wave = $(".wave");
  const arrow = key => wave.dispatchEvent(new KeyboardEvent("keydown", {key, bubbles: true}));
  const move = (target = tile) => target.firstChild.dispatchEvent(new PointerEvent("pointermove", {bubbles: true}));
  const at = (column, layer) => $(".wave > g:nth-of-type(" + (column + 1) + ") > g:nth-child(" + (layer + 1) + ")");
  function checkPath(upstream, downstream) {
    if (wave.querySelectorAll(".upstream").length !== upstream ||
        wave.querySelectorAll(".downstream").length !== downstream ||
        wave.querySelector(".upstream.downstream, .inspected:is(.upstream, .downstream)")) {
      throw Error("Unexpected dependency path for " + tip.querySelector("strong").textContent);
    }
  }
  function checkTip(job, result, file, reason) {
    if (tip.hidden || tip.querySelector("strong").textContent !== job || tip.dataset.result !== result ||
        tip.querySelector("code").textContent !== file || !tip.querySelector("p").textContent.includes(reason)) {
      throw Error("Unexpected inspector for " + job + " " + tip.textContent);
    }
    const box = tip.getBoundingClientRect();
    if (box.left < 0 || box.right > innerWidth) throw Error("Inspector clipped at " + job);
  }
  move();
  const animate = matchMedia("(prefers-reduced-motion: no-preference)").matches;
  if (animate) {
    const [automatic] = action("cold").getAnimations();
    if (!automatic || !action("root").disabled || $(".cached").textContent !== "0 cached") {
      throw Error("Expected an automatic first run with an empty cache");
    }
    automatic.finish();
    await new Promise(resolve => automatic.addEventListener("finish", resolve, {once: true}));
    const [lift] = tile.getAnimations();
    if (!lift) throw Error("Missing tile lift");
    lift.cancel();
    move();
    if (tile.getAnimations().length) throw Error("Movement inside one tile repeated its lift");
    $(".wave").dispatchEvent(new PointerEvent("pointerleave"));
    if (!tip.hidden || $(".inspected")) throw Error("Inspector remained open");
    move();
    if (!tile.getAnimations().length) throw Error("Returning to the tile did not lift it");
  } else if (tile.getAnimations().length) {
    throw Error("Unexpected tile lift with reduced motion");
  }
  checkPhase(240, "1.998 s");
  checkTip("Build payments", "Ran", "", "cache was empty");
  checkPath(0, 20);
  if (!at(35, 5).matches(".downstream") || at(34, 5).matches(".downstream")) {
    throw Error("Dependencies did not wrap across the edge of the graph");
  }
  if (action("root").disabled || !action("root").classList.contains("next")) throw Error("Missing shared edit");
  // Manual replay and the three edits must remain available after the automatic run.
  for (const [phase, ran, median, next] of [
    ["cold", 240, "1.998 s", "root"], ["root", 21, "279 ms", "leaf"],
    ["leaf", 1, "73.9 ms", "repeat"], ["repeat", 0, "39 ms", "cold"],
  ]) {
    const button = action(phase);
    button.click();
    if (animate) {
      const [clock] = button.getAnimations();
      const count = selector => document.querySelectorAll(".wave " + selector).length;
      if (!clock || !action(next).disabled || count(".queued") !== ran ||
          count(".running") !== (phase === "cold" ? 4 : Math.min(ran, 1))) {
        throw Error("Unexpected initial batch for " + phase);
      }
      if (phase === "cold") {
        checkTip("Build payments", "Running", "", "cache was empty");
        move($(".wave > g:last-child > g:last-child"));
        checkTip("Test cart", "Queued", "", "cache was empty");
        button.click();
        if (clock.playState !== "paused") throw Error("Cannot pause a run");
        button.click();
        clock.currentTime = clock.effect.getTiming().duration / 2;
        await new Promise(requestAnimationFrame);
        if (count(".executed") < 120 || count(".running") !== 4) throw Error("Missing parallel jobs");
      }
      if (phase === "root" && (!$(".wave > g:nth-of-type(23) > g:first-child.running") ||
          $(".cached").textContent !== "219 cached")) throw Error("Shared file did not invalidate its dependents");
      if (phase === "root") {
        wave.dispatchEvent(new PointerEvent("pointerleave"));
        wave.focus();
        arrow("ArrowDown");
        checkTip("Check views", "Queued", "views.py changed", "Depends on “Build views”.");
        checkPath(2, 14);
        if (tip.ariaLive !== "polite" || tip.ariaAtomic !== "true" || tip.closest("[aria-busy=true]")) {
          throw Error("Inspector announcements blocked during a run");
        }
        wave.blur();
      }
      clock.finish();
      await new Promise(resolve => clock.addEventListener("finish", resolve, {once: true}));
    }
    if ($(".wave .running, .wave .queued, #benchmark [aria-busy=true]")) throw Error("Run stayed busy");
    checkPhase(ran, median);
    if (phase === "root") {
      move(at(22, 0));
      checkTip("Build views", "Ran", "views.py changed", "reads the changed file");
      checkPath(0, 20);
      if (wave.querySelector(".executed:not(.inspected, .downstream)")) throw Error("Missing affected jobs");
      move(at(21, 1));
      checkTip("Check urls", "Ran", "views.py changed", "Depends on “Build views”.");
      if (!at(21, 0).matches(".upstream:not(.executed)") || !at(22, 0).matches(".upstream.executed") ||
          getComputedStyle(at(21, 0).lastElementChild).pointerEvents === "none") {
        throw Error("Expected both the cached and rerun inputs to be inspectable");
      }
      move(at(21, 2));
      checkTip("Unit test urls", "Ran", "views.py changed", "Depends on “Check urls” and “Check views”.");
      checkPath(5, 9);
      if (!at(23, 0).matches(".upstream") || !at(18, 5).matches(".downstream") ||
          at(22, 2).matches(".upstream, .downstream") || !getComputedStyle(at(22, 2)).getPropertyValue("--front")) {
        throw Error("Expected a complete path with the neighboring job dimmed");
      }
      move(tile);
      checkTip("Build payments", "Cached", "views.py changed", "inputs are unchanged");
    } else if (phase === "leaf") {
      checkTip("Build payments", "Cached", "test_views.py changed", "inputs are unchanged");
      move(at(22, 5));
      checkTip("Test views", "Ran", "test_views.py changed", "reads the changed file");
      checkPath(20, 0);
    } else if (phase === "repeat") {
      checkTip("Test views", "Cached", "", "No changes");
    }
    if (Boolean($(".changed-file").offsetWidth) !== (phase === "root")) throw Error("Wrong shared-file marker");
    if (!action(next).classList.contains("next") || action(phase).ariaCurrent !== "step") {
      throw Error("Wrong next run after " + phase);
    }
  }
  wave.dispatchEvent(new PointerEvent("pointerleave"));
  checkPath(0, 0);
  if (getComputedStyle(tile).getPropertyValue("--front")) throw Error("Graph stayed dimmed after leaving");
  const tap = () => tile.firstChild.dispatchEvent(new PointerEvent("pointerup", {pointerType: "touch", bubbles: true}));
  tap();
  wave.dispatchEvent(new PointerEvent("pointerleave", {pointerType: "touch"}));
  checkTip("Build payments", "Cached", "", "No changes");
  checkPath(0, 20);
  tap();
  checkPath(0, 0);
  if (!tip.hidden) throw Error("Second tap did not dismiss the inspector");
  wave.focus();
  arrow("ArrowDown");
  arrow("ArrowLeft");
  checkTip("Check urls", "Cached", "", "No changes");
  checkPath(2, 14);
  if (wave.getAttribute("aria-describedby") !== tip.id) throw Error("Missing job description");
  arrow("Escape");
  checkPath(0, 0);
  if (!tip.hidden || wave.hasAttribute("aria-describedby")) throw Error("Escape left a stale inspector");
  wave.blur();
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
  checkPhase(0, "39 ms");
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
