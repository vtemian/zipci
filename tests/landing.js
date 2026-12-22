const $ = selector => document.querySelector(selector);
function check(expected) {
  $(".run").click();
  const actual = [...document.querySelectorAll(".jobs b")].map(job => job.textContent).join(" ");
  if (actual !== expected) throw Error(actual + " instead of " + expected);
}

try {
  check("Passed Passed Passed");
  check("Cached Cached Cached");
  $(".toggle").click();
  if (!$("#result").textContent.includes("{name}")) throw Error("Expected a placeholder error");
  check("Cached Cached Failed");
  $("#es").value = "{";
  check("Cached Failed Skipped");
  $("#es").value = $("#es").defaultValue.replace("Hola", "Buenos días");
  check("Cached Passed Passed");
  $(".reset").click();
  check("Passed Passed Passed");
  $(".trials button:last-child").click();
  if ($("strong.edit").textContent !== "1664.53 ms") throw Error("Trial selection failed");
  $("#warm").click();
  if (!$("strong.warm").offsetWidth || $("strong.edit").offsetWidth) throw Error("Wrong phase");
  $(".trials button").click();
  if ($("strong.warm").textContent !== "9.2 ms") throw Error("Could not return to median");
  await fetch("/verdict", {method: "POST", body: "passed"});
} catch (error) {
  await fetch("/verdict", {method: "POST", body: String(error)});
}
