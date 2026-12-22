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
  $(".trials button:last-child").click();
  if ($("strong.edit").textContent !== "1664.53 ms") throw Error("Trial selection failed");
  for (const [phase, expected] of [["cold", "Ran Ran"], ["edit", "Ran Cached"], ["warm", "Cached Cached"]]) {
    $("#" + phase).click();
    const visible = [...document.querySelectorAll(".suite span")].filter(node => node.offsetWidth);
    if (visible.map(node => node.textContent.trim()).join(" ") !== expected) {
      throw Error("Incorrect suite results for " + phase);
    }
  }
  $(".trials button").click();
  if ($("strong.warm").textContent !== "9.2 ms") throw Error("Could not return to median");
  await fetch("/verdict", {method: "POST", body: "passed"});
} catch (error) {
  await fetch("/verdict", {method: "POST", body: String(error)});
}
