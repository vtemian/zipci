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

try {
  let artifact;
  const create = URL.createObjectURL;
  URL.createObjectURL = blob => {
    artifact = blob;
    return create(blob);
  };
  await build(".run", "Passed Passed Passed Passed");
  if ($("[download]").hidden || !(await artifact.text()).includes("<title>Orbit</title>")) {
    throw Error("Missing build artifact");
  }
  await build(".run", "Cached Cached Cached Cached");
  await build(".toggle", "Passed Cached Failed Blocked");
  if (!$("[download]").hidden || $("[download]").hasAttribute("href")) throw Error("Stale download");
  $("[data-job=test]").click();
  if (!$("#result").textContent.includes("# heading")) throw Error("Missing test log");
  await build(".toggle", "Cached Cached Cached Cached");
  $(".edit-source").click();
  if (!$("#source").offsetWidth || $(".graph").offsetWidth) throw Error("Source view unavailable");
  $('#source [aria-controls="theme"]').click();
  $("#theme").value = ":root{--accent:#aaccee}";
  $("#theme").dispatchEvent(new Event("input", {bubbles: true}));
  if (!$("[download]").hidden) throw Error("Editing must invalidate the download");
  await build(".run", "Cached Passed Passed Passed");
  if (!(await artifact.text()).includes("#aaccee")) throw Error("Missing CSS edit");
  $(".reset").click();
  if ($("[data-state]") || !$("[download]").hidden) throw Error("Reset did not clear the build");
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
