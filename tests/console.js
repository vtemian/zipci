"use strict";
(() => {
  const scenario = new URLSearchParams(location.search).get("test");
  const $ = sel => document.querySelector(sel);
  const check = (val, msg) => { if (!val) throw Error(msg); };
  const tick = () => new Promise(resolve => setTimeout(resolve, 10));
  const ok = data => Response.json(data);
  const denied = () => new Response(null, {status: 401});
  let signed = scenario !== "auth";
  const jobs = [
    {name: "build", status: "cached", source_run: 88, needs: []},
    {name: "unit", status: "failed", elapsed_ms: 1150, needs: ["build"], worker: "worker-1", reason: "Tests failed"},
    {name: "release", status: "blocked", needs: ["unit"], reason: "Dependency failed"}
  ];
  let issue = "", operation;
  window.confirm = () => true;
  const sample = {id: 101, phase: "failure", created: 1710000000, started: 1710000001, finished: 1710000071,
    title: "Validate <img src=x> markup", target: {sha: "01020304abcd", review: {number: 12}}, attempt: 2};
  const repo = {alias: "app", repo: "org/application", branch: "main", write: scenario !== "reader"};
  window.addEventListener("error", event => { issue = event.message; });
  window.addEventListener("unhandledrejection", event => { issue = String(event.reason); });
  document.addEventListener("securitypolicyviolation", () => { issue = "CSP violation"; });
  window.fetch = async (path, opts) => {
    check(opts.credentials === "same-origin", "no cookies");
    if (opts.method === "POST") check(opts.headers["X-ZipCI-Request"] === "1", "missing CSRF header");
    if (path === "/auth/providers") return ok({github: true, token: true});
    if (path === "/auth/token") signed = JSON.parse(opts.body).token === "example";
    if (path === "/auth/logout") { signed = false; return new Response(null, {status: 204}); }
    if (!signed) return denied();
    if (path === "/auth/token") return ok({});
    if (path === "/api/repos") return ok({repos: scenario === "auth" ? [] : [repo]});
    if (path === "/api/repos/app/runs") return ok({runs: Array.from({length: 50}, (_, i) =>
      ({...sample, id: 101 - i, phase: i ? "success" : "failure"}))});
    if (path === "/api/repos/app/runs?before=52") return ok({runs: [
      {...sample, id: 51, target: {sha: "98765432abcd"}, title: "Earlier run", phase: "running", finished: null}]});
    if (path === "/api/repos/app/runs/101") {
      const phase = scenario === "cancel" ? (operation ? "cancelled" : "running") : "failure";
      return ok({...sample, phase, jobs});
    }
    if (path.endsWith("/rerun") || path.endsWith("/cancel")) {
      operation = {path, ...JSON.parse(opts.body)};
      return path.endsWith("cancel") ? ok(sample) : new Response(null, {status: 403});
    }
    throw Error("Unexpected request " + path);
  };
  async function test() {
    await tick();
    if (scenario === "auth") {
      check($(".signin a").getAttribute("href") === "/auth/github?next=%2F%3Ftest%3Dauth", "return URL");
      $("#token").value = "bad";
      $("form").requestSubmit();
      await tick();
      check(!$("#token").value && $("#notice").textContent, "rejected token");
      $("#token").value = "example";
      $("form").requestSubmit();
      await tick();
      check(signed && $("main").textContent.includes("No repositories"), "empty account");
      $("nav button").click();
      await tick();
      check(!signed && $("#token"), "logout");
    } else if (scenario === "history") {
      check($("nav select").value === "app" && document.querySelectorAll(".run").length === 50, "load first page");
      check($(".run-link").pathname === "/runs/app/101" && !$(".run img"), "escaped title and run link");
      check($(".refs a").href.endsWith("/org/application/pull/12"), "review target");
      check($(".duration").textContent === "1m 10s", "elapsed");
      $(".filters select").value = "failure";
      $(".filters select").dispatchEvent(new Event("change"));
      check(document.querySelectorAll(".run").length === 1, "failed filter");
      $(".center button").click();
      await tick();
      $(".filters select").value = "";
      $(".filters input").value = "main";
      $(".filters input").dispatchEvent(new Event("input"));
      check($(".run-link").pathname === "/runs/app/51" && $(".center button").hidden, "search older runs");
    } else if (scenario === "detail") {
      const choose = name => [...document.querySelectorAll(".job")].find(n => n.querySelector("strong").textContent === name).click();
      check($(".pane h2").textContent === "unit" && $(".reason").textContent === "Tests failed", "failure selected");
      choose("release");
      check($(".reason").textContent === "Dependency failed", "blocked");
      $(".needs button").click();
      check(location.search === "?job=unit", "parent job");
      choose("build");
      check($(".reason a").getAttribute("href") === "/runs/app/88?job=build", "source");
      $(".actions .primary").click();
      await tick();
      check(operation?.path.endsWith("/rerun") && operation.failed && $("#notice").textContent, "retry failed");
      $(".actions button").click();
      await tick();
      check(operation?.failed === false, "full rerun");
    } else if (scenario === "cancel") {
      $(".cancel").click();
      await tick();
      check(operation?.path.endsWith("/cancel") && !$("button.cancel"), "cancel");
    } else if (scenario === "reader") {
      check($(".pane h2").textContent === "Runner diagnostics" && !$(".actions button"), "reader");
    } else throw Error("unknown scenario");
    check(!issue, issue);
    check(document.body.scrollWidth <= innerWidth, "horizontal overflow");
    navigator.sendBeacon("/verdict", "passed");
  }
  window.addEventListener("load", () => test().catch(error => {
    navigator.sendBeacon("/verdict", String(error) + "\n" + error.stack);
  }));
})();
