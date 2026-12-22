const $ = selector => document.querySelector(selector);
function check(expected) {
  $(".run").click();
  const actual = [...document.querySelectorAll(".jobs b")].map(job => job.textContent).join(" ");
  if (actual !== expected) throw Error(actual + " instead of " + expected);
}

function editSpanish(source) {
  $("#es").value = source;
  $("#es").dispatchEvent(new Event("input", {bubbles: true}));
  if ($(".toggle").textContent !== "Break a test" || [...document.querySelectorAll(".jobs b")].some(job => job.textContent !== "Ready")) {
    throw Error("Editing should clear the example undo action and stale results");
  }
}

try {
  check("Passed Passed Passed");
  check("Cached Cached Cached");
  $(".toggle").click();
  if (!$("#result").textContent.includes("{name}")) throw Error("Expected a placeholder error");
  check("Cached Cached Failed");
  editSpanish("{");
  check("Cached Failed Skipped");
  editSpanish($("#es").defaultValue.replace("Hola", "Buenos días"));
  check("Cached Passed Passed");
  $(".reset").click();
  check("Passed Passed Passed");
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
