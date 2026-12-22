"use strict";
(() => {
  const scenario = new URLSearchParams(location.search).get("test");
  const $ = sel => document.querySelector(sel);
  const check = (val, msg) => { if (!val) throw Error(msg); };
  const tick = () => new Promise(resolve => setTimeout(resolve, 10));
  async function until(predicate) {
    for (let i = 0; i < 100; i++) {
      if (predicate()) return;
      await tick();
    }
    throw Error("Page not ready. " + document.body.textContent.slice(0, 320));
  }
  const ok = data => Response.json(data);
  const denied = () => new Response(null, {status: 401});
  let signed = scenario !== "auth";
  const jobs = [
    {name: "build", status: "cached", source_run: 88, needs: [], reason: "previous attempt"},
    {name: "unit", status: "failed", elapsed_ms: 1150, needs: ["build"], worker: "worker-1", reason: "Tests failed"},
    {name: "release", status: "blocked", needs: ["unit"], reason: "Dependency failed"}
  ];
  if (scenario === "detail") jobs[1].reason = "inputs_changed, upstream_changed";
  if (scenario === "many") jobs.unshift(...Array.from({length: 60}, (_, i) =>
    ({name: "setup-" + i, status: "passed", needs: []})));
  let issue = "", operation, stream, polls = 0;
  window.EventSource = class {
    constructor(url) {
      this.url = url;
      stream = this;
    }
    close() { this.closed = true; }
    send(text, offset, done) { this.onmessage({data: JSON.stringify({text, offset, done})}); }
  };
  window.confirm = () => true;
  const sample = {id: 101, phase: "failure", created: 1710000000, started: 1710000001, finished: 1710000071,
    title: "Validate <img src=x> markup", target: {sha: "01020304abcd", review: {number: 12}}, attempt: 2};
  if (scenario === "history") Date.now = () => (sample.created + 180) * 1000;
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
    if (path === "/api/repos") return ok({
      repos: ["auth", "setup"].includes(scenario) ? [] : [repo],
      onboarding: ["admin", "setup", "setup-errors"].includes(scenario)
    });
    if (path.startsWith("/api/setup")) {
      check(["setup", "setup-errors"].includes(scenario), "setup not permitted");
      const data = opts.body && JSON.parse(opts.body);
      if (path === "/api/setup") {
        if (data) check(data.token === "synthetic", "token");
        return ok({connected: scenario === "setup-errors" || !!data, public_url: null});
      }
      if (path.startsWith("/api/setup/repos?page=")) {
        return ok({repos: [{repo: "example/web.app", branch: "stable"}], more: path.endsWith("=1")});
      }
      check(data.repo === "example/web.app" && data.branch === "stable", "default branch");
      if (path.endsWith("preview")) {
        if (scenario === "setup-errors" && polls++ === 0) return new Response(null, {status: 422});
        return ok({source: "zipci.toml", digest: "123abc", pipeline: "<img src=x>"});
      }
      check(path.endsWith("approve") && data.digest === "123abc" && !data.pipeline, "review digest");
      operation = data;
      if (scenario === "setup-errors") return new Response(null, {status: 409});
      return ok({webhook: "/github/site", secret: "one-time", alias: data.alias});
    }
    if (path === "/api/repos/app/runs") return ok({runs: Array.from({length: 50}, (_, i) =>
      ({...sample, id: 101 - i, phase: i === 1 ? "cancelled" : i ? "success" : "failure",
        finished: i === 2 ? null : i === 3 ? sample.started : sample.finished}))});
    if (path === "/api/repos/app/runs?before=52") return ok({runs: [
      {...sample, id: 51, target: {sha: "98765432abcd"}, title: null, phase: "success", finished: null}]});
    if (scenario === "expired" && (path.includes("/logs?") || path.endsWith("/results"))) {
      issue = "requested expired data";
    }
    if (path.includes("/logs?")) {
      if (scenario === "early") {
        check(path.includes("job=%40runner"), "diagnostic stream");
        return ok({text: "Failed to start worker", offset: 22, done: true});
      }
      if (scenario === "detail") return ok({text: "x\n".repeat(12) + "job unit: guest exited with 1", offset: 53, done: true});
      if (scenario === "parts") {
        if (path.endsWith("offset=200")) return ok({text: "last", offset: 211, done: true});
        check(path.endsWith("offset=0"), "part cursor");
        return ok({text: "first\n" + "\n".repeat(99999), offset: 100, done: false});
      }
      if (scenario === "live") return ok({text: "π started\npar", offset: 122, done: false});
      if (scenario === "logs") {
        const lines = Array.from({length: 300}, (_, i) => "Line " + i);
        lines[37] = "A wrapping line of output ".repeat(120);
        lines[38] = "ERROR <img src=x>";
        return ok({text: lines.join("\n"), offset: 4096, done: true});
      }
      return ok({text: "", offset: 0, done: true});
    }
    if (path === "/api/repos/app/runs/101/results") {
      const file = {job: "unit", path: "unit/report #1.xml", bytes: 98, downloadable: true};
      const cases = Array.from({length: 101}, (_, i) => ({
        job: file.job, path: file.path, suite: "example", class: "Network", name: "test " + i,
        status: i === 100 ? "failed" : "passed", duration_ms: 101 - i,
        flaky: i === 100, history: i === 100 ? ["passed", "failed"] : []
      }));
      return ok({
        tests: {total: 101, passed: 100, failed: 1, skipped: 0, flaky: 1, duration_ms: 5151, cases},
        artifacts: [file, {...file, path: "unit/large.zip", bytes: 40000000, downloadable: false}],
        warnings: ["<img src=x>"]
      });
    }
    if (path.startsWith("/api/repos/app/deployments")) {
      const deployment = {id: 4, run_id: 100, environment: "production", sha: "01020304abcd", ref: "main",
        status: "success", previous_id: 2, rollback_of: null, created: 1710000000, can_rollback: true};
      if (opts.method === "POST") {
        operation = {path, ...JSON.parse(opts.body)};
        if (path.endsWith("approve")) return new Response(null, {status: 409});
        return ok(deployment);
      }
      if (scenario.startsWith("recover-")) {
        const applied = operation?.path.endsWith("confirm-applied");
        const item = {...deployment, id: 8, sha: "ab".repeat(20), previous_id: 4, can_rollback: false,
          can_reconcile: scenario !== "recover-requester", status: "uncertain"};
        if (operation) Object.assign(item, {status: applied ? "success" : "unchanged", reconciled: 1710000400});
        return ok({environments: [{name: "production", approval: true,
          current: operation ? (applied ? 8 : 4) : null, uncertain: operation ? null : item}],
          deployments: [item, {...deployment, can_rollback: false}]});
      }
      if (scenario === "deploy-pages") {
        const deployments = path.endsWith("?before=51") ? [deployment] :
          Array.from({length: 50}, (_, i) => ({...deployment, id: 100 - i, can_rollback: false}));
        return ok({environments: [{name: "production", current: 4, approval: true}], deployments});
      }
      return ok({
        environments: [{name: "production", current: 4, approval: true, can_deploy: true}],
        deployments: [{...deployment, id: 5, can_approve: true, can_reject: true, can_rollback: false,
          status: "pending"}, deployment]
      });
    }
    if (path === "/api/repos/app/runs/101") {
      if (scenario === "title") return ok({...sample, phase: "running", title: polls++ ? "Fetched title" : null, jobs});
      if (scenario === "deploy") return ok({...sample, phase: "success", target: {sha: "01020304abcd"}, jobs: []});
      if (scenario === "selected-job") return ok({...sample, phase: "success", target: {sha: "01020304abcd"},
        job: "unit", rerun_of: 100, jobs: [{name: "unit", status: "passed", needs: []}]});
      const phase = scenario === "cancel" ? (operation ? "cancelled" : "running") : "failure";
      return ok({...sample, phase, jobs: scenario === "early" ? [] : jobs, data_expired: scenario === "expired"});
    }
    if (path.endsWith("/rerun") || path.endsWith("/cancel")) {
      operation = {path, ...JSON.parse(opts.body)};
      return path.endsWith("cancel") ? ok(sample) : new Response(null, {status: 403});
    }
    throw Error("Unexpected request " + path);
  };
  async function test() {
    await until(() => $("#token") || $(".run-link") || $(".pane h2") || $(".result") || $(".deployment") || $("#github-token") || $("#source") || $(".expired"));
    if (scenario === "reader") check($("nav .readonly").offsetWidth >= 13, "read-only indicator visible");
    if ($(".run-link") || $(".pane h2") || $(".deployment")) {
      const links = document.querySelectorAll("nav .pages a");
      check(links.length === 2 && links[0].search === "?repo=app" &&
        links[1].search === "?repo=app&view=deployments", "repository navigation");
      check($("nav [aria-current]") === links[$(".deployment") ? 1 : 0], "active workspace section");
    }
    if (scenario === "auth") {
      check($(".signin a").getAttribute("href") === "/auth/github?next=%2F%3Ftest%3Dauth", "return URL");
      $("#token").value = "bad";
      $("form").requestSubmit();
      await until(() => $("#notice").textContent);
      check(!$("#token").value && $("#notice").textContent, "rejected token");
      $("#token").value = "example";
      $("form").requestSubmit();
      await until(() => $("nav button"));
      check(signed && $("main").textContent.includes("No repositories"), "empty account");
      $("nav button").click();
      await until(() => $("#token"));
      check(!signed && $("#token"), "logout");
    } else if (scenario === "admin" || scenario === "no-admin") {
      check(!!$('a[href="/?setup=1"]') === (scenario === "admin") && !$(".setup"), "admin access");
    } else if (scenario.startsWith("setup")) {
      const submit = () => $(".setup").requestSubmit();
      if (scenario === "setup") {
        const input = $("#github-token");
        input.value = "synthetic";
        submit();
        await until(() => $("#source"));
        check(!input.value && !location.href.includes("synthetic"), "clear token");
        $(".setup .row button").click();
        await until(() => $(".setup .row").textContent.includes("Page 2"));
      }
      $("#source").value = "0";
      submit();
      if (scenario === "setup-errors") {
        await until(() => $(".setup [role=alert]").textContent.includes("supported"));
        submit();
      }
      await until(() => $("#trust"));
      check($("#alias").value === "example-web-app" && !$(".setup img") && $(".setup pre"), "preview");
      submit();
      check(!operation && !$("#trust").validity.valid, "explicit trust");
      $("#trust").checked = true;
      $("#alias").value = "site";
      submit();
      if (scenario === "setup-errors") {
        await until(() => $(".setup [role=alert]").textContent.includes("expired"));
      } else {
        await until(() => $("#webhook"));
        check(operation.alias === "site" && $("#webhook").value === "/github/site", "approved alias");
        check($(".setup").textContent.includes("HTTPS") && $("#webhook-secret").value === "one-time", "secret");
        check(!location.href.includes("one-time") && $(".setup a").search === "?repo=site", "history");
        window.dispatchEvent(new Event("pagehide"));
        check(!$("#webhook-secret").value, "clear secret");
      }
    } else if (scenario === "history") {
      check(!$("nav .readonly") && $("nav select").getAttribute("aria-label") === "Repository", "writer workspace");
      check($("nav select").value === "app" && document.querySelectorAll(".run").length === 50, "load first page");
      check($(".run-filters [role=status]").textContent === "50 loaded", "partial count");
      check($(".run-link").pathname === "/runs/app/101" && !$(".run img"), "escaped title and run link");
      check($(".refs a").href.endsWith("/org/application/pull/12"), "review target");
      check($(".refs a.mono").href.endsWith("/commit/01020304abcd"), "commit reference");
      check($(".run .badge").textContent === "Failed" && $(".run-link").title === sample.title, "readable result and title");
      check($(".run-info .mono").textContent === "#101" && $(".run-link").ariaLabel.includes("#101"), "run identity");
      check($(".refs").textContent.includes("Attempt 2") && $(".columns").textContent.includes("Source"), "run source");
      const title = $(".run-link").getBoundingClientRect();
      const source = $(".run .refs").getBoundingClientRect();
      check(innerWidth > 960 ? source.left >= title.right : source.top >= title.bottom, "responsive run layout");
      const commit = $(".refs a.mono").getBoundingClientRect();
      check(document.elementFromPoint(commit.left + 5, commit.top + 5).closest("a") === $(".refs a.mono"),
        "commit link is reachable inside the row");
      check($(".columns").textContent.includes("Created") && $(".run time").textContent === "3 minutes ago" &&
        $(".run time").title && Date.parse($(".run time").dateTime) === sample.created * 1000, "relative and exact creation times");
      const filters = $(".filters select").getBoundingClientRect();
      const refresh = $(".filters button").getBoundingClientRect();
      check(refresh.top < filters.bottom && filters.top < refresh.bottom, "filter and refresh share a row");
      check($("nav button svg").getBoundingClientRect().width === 16, "logout icon keeps its size");
      check($(".duration").textContent === "1m 10s", "elapsed");
      const bars = document.querySelectorAll(".plot a");
      check(bars.length === 30 && bars[0].pathname === "/runs/app/70", "recent measured runs, oldest first");
      check($(".metric strong").textContent === "97%" && $(".summary").textContent.includes("1m 10s"), "summary");
      const ring = getComputedStyle($(".metric strong"), "::before");
      check(ring.content !== "none" && ring.backgroundImage.includes("conic-gradient") &&
        ring.backgroundImage.includes($(".metric strong").textContent), "ring shows the displayed pass rate");
      check(bars[28].getAttribute("aria-label").includes("0 ms") && bars[29].dataset.state === "failure", "zero duration");
      bars[29].focus();
      bars[29].dispatchEvent(new KeyboardEvent("keydown", {key: "ArrowLeft"}));
      check(document.activeElement === bars[28] && $(".trend").textContent.includes("#98"), "keyboard history");
      $(".filters select").value = "failure";
      $(".filters select").dispatchEvent(new Event("change"));
      check(document.querySelectorAll(".run").length === 1, "failed filter");
      check($(".metric strong").textContent === "97%", "filters do not bias the sample");
      $(".center button").click();
      await until(() => $(".center button").hidden);
      $(".filters select").value = "";
      $(".filters input").value = "main";
      $(".filters input").dispatchEvent(new Event("input"));
      check($(".run-link").pathname === "/runs/app/51" && $(".center button").hidden, "search older runs");
      check($(".run-link").textContent.includes("Push to main") && $(".duration").textContent === "—", "missing metadata");
      $(".filters select").value = "failure";
      $(".filters select").dispatchEvent(new Event("change"));
      check(!$(".run-link") && $(".runs .empty button"), "offer to reset empty search");
      $(".runs .empty button").click();
      check(document.querySelectorAll(".run").length === 51 && document.activeElement === $(".filters input") &&
        !$(".filters input").value && !$(".filters select").value, "restore loaded runs and search focus");
    } else if (scenario === "early") {
      await until(() => $(".line"));
      check($(".jobs").hidden && $(".pane h2").textContent === "Runner diagnostics", "no empty job list");
      check($(".pane").offsetWidth === $(".workspace").clientWidth, "full width diagnostics");
    } else if (scenario === "many") {
      const list = $(".job-list");
      const current = $(".job[aria-pressed=true]").getBoundingClientRect();
      check(!$(".jobs").hidden && current.height > 0, "job list is visible");
      const bounds = list.getBoundingClientRect();
      check(current.top >= bounds.top && current.bottom <= bounds.bottom && scrollY === 0, "selection visible");
      list.style.maxHeight = "64px";
      window.dispatchEvent(new Event("resize"));
      const selected = $(".job[aria-pressed=true]").getBoundingClientRect();
      check(selected.top >= bounds.top && selected.bottom <= list.getBoundingClientRect().bottom, "visible after resizing");
      $(".jobs input").value = "missing";
      $(".jobs input").dispatchEvent(new Event("input"));
      check($(".jobs p").textContent === "No matching jobs.", "empty search");
      $(".needs button").click();
      check(!$(".jobs input").value && document.activeElement === $(".job[aria-pressed=true]"), "reveal dependency");
    } else if (scenario === "expired") {
      const section = $(".tabs [aria-current]").textContent;
      const subject = {Jobs: "Logs", Tests: "Test results", Artifacts: "Artifacts"}[section];
      check($(".expired").textContent.startsWith(subject + " for this run have expired"), "retention notice");
      if (section === "Jobs") {
        check($(".reason").textContent === "Tests failed" && $(".actions button"), "preserve job details");
        $(".needs button").click();
        check($(".reason a") && $(".expired") && !stream, "cached job provenance");
      }
    } else if (scenario === "detail") {
      const choose = name => [...document.querySelectorAll(".job")].find(n => n.querySelector("strong").textContent === name).click();
      check($(".pane h2").textContent === "unit" && $(".reason").textContent === "Input files changed · Dependency outputs changed", "cache reasons");
      const failures = $(".jobs .failures");
      check(failures.textContent === "1 failed" && $(".jobs h2").textContent === "3 jobs" &&
        $(".jobs").textContent.includes("1 cached"), "count pipeline jobs only");
      failures.click();
      check(failures.title === "Show all jobs" && failures.getAttribute("aria-pressed") === "true", "active filter hint");
      check(document.querySelectorAll(".job:not([hidden])").length === 1 &&
        !$(".job[aria-pressed=true]").hidden && $(".diagnostics").hidden, "isolate failures");
      await until(() => $(".line.error"));
      check($(".line.error").textContent.includes("guest exited with 1"), "guest exit marker");
      check($(".number").textContent === "1" && $(".log-foot .row").hidden, "short failure uses one page");
      $(".needs button").click();
      check(failures.title === "Show only failed jobs" && failures.getAttribute("aria-pressed") === "false", "reset filter hint");
      check($(".pane h2").textContent === "build" &&
        !$(".diagnostics").hidden, "reveal a dependency outside the failed jobs");
      choose("release");
      check($(".reason").textContent === "Dependency failed", "blocked");
      $(".needs button").click();
      check(location.search === "?job=unit", "parent job");
      choose("build");
      check($(".reason").textContent.includes("Reused verified outputs"), "retry origin");
      check($(".reason a").getAttribute("href") === "/runs/app/88?job=build", "source");
      $(".actions .primary").click();
      await tick();
      check(operation?.path.endsWith("/rerun") && operation.failed && $("#notice").textContent, "retry failed");
      $(".actions button").click();
      await tick();
      check(operation?.failed === false, "full rerun");
    } else if (scenario === "selected-job" && !$(".deployment")) {
      check(!$(".refs a[href*='view=deployments']"), "single-job rerun has no deployment link");
    } else if (scenario === "title") {
      check($("h1").textContent === "Review of PR #12", "fallback");
      await new Promise(resolve => setTimeout(resolve, 3200));
      check($("h1").textContent === "Fetched title", "title received during run");
    } else if (scenario === "cancel") {
      $(".cancel").click();
      await until(() => !$(".cancel"));
      check(operation?.path.endsWith("/cancel") && !$("button.cancel"), "cancel");
    } else if (scenario === "reader" && !$(".deployment")) {
      check($(".pane h2").textContent === "Runner diagnostics" && !$(".actions button"), "reader");
      check($("nav .readonly").textContent === "Read only" && $("nav button").textContent === "Sign out", "reader workspace");
    } else if (scenario.startsWith("recover-")) {
      const card = $(".environment");
      check(card.textContent.includes("Current deployment unknown") && card.textContent.includes("#8"),
        "unknown release");
      check(card.textContent.includes("ab".repeat(20)) && card.textContent.includes("#4"), "full SHA and predecessor");
      check(!$(".deployment button"), "rollback blocked");
      if (scenario === "recover-requester") {
        check(!$(".environment button") && card.textContent.includes("approver"), "independent approver required");
      } else {
        const applied = scenario === "recover-applied";
        const decision = document.querySelectorAll(".environment button")[applied ? 0 : 1];
        let prompt;
        window.confirm = text => { prompt = text; return false; };
        decision.click();
        check(!operation && prompt.includes("#8") && prompt.includes("production") &&
          prompt.includes(applied ? "took effect" : "unchanged"), "explicit confirmation");
        window.confirm = () => true;
        decision.click();
        await until(() => $(".deployment").textContent.includes("Outcome confirmed"));
        check(operation.path.endsWith(applied ? "/8/confirm-applied" : "/8/confirm-unchanged"), "record outcome");
        check($(".environment").textContent.includes("Current deployment #" + (applied ? 8 : 4)), "release restored");
      }
    } else if (scenario === "deploy-pages") {
      check(document.querySelectorAll(".deployment").length === 50 && !$(".deployment button"), "latest deployments");
      $(".paging button:last-child").click();
      await until(() => $(".deployment button"));
      check($(".deployment button").textContent === "Roll back to #2" && $(".paging button:last-child").hidden, "older page");
      $(".paging button").click();
      await until(() => $(".paging button").hidden);
      check(document.querySelectorAll(".deployment").length === 50, "newer page");
    } else if ($(".deployment")) {
      check($(".environment").textContent.includes("#4") && $(".deployment .badge").dataset.state === "approval", "environment");
      if (scenario === "reader") {
        check(!$(".candidate") && !$(".environment button") && !$(".deployment button"), "reader");
      } else if (scenario === "deploy") {
        check($(".candidate") && $(".environment .primary").textContent === "Request approval", "eligible");
        $(".environment .primary").click();
        await until(() => !$(".candidate"));
        check(operation.path.endsWith("/deployments") && operation.environment === "production" && operation.run_id === 101, "start");
      } else {
        check(!$(".candidate") && !$(".environment button"), "ineligible");
        $(".deployment .primary").click();
        await until(() => $("#notice").textContent);
        check(operation.path.endsWith("/5/approve") && $("#notice").textContent.includes("busy"), "conflict");
        $(".deployment .cancel").click();
        await tick();
        check(operation.path.endsWith("/5/reject"), "reject");
        $(".deployment:last-child button").click();
        await tick();
        check(operation.path.endsWith("/4/rollback"), "rollback");
      }
    } else if (scenario === "tests") {
      check($(".tabs [aria-current]").textContent === "Tests" && !$(".warning img"), "active view and warnings");
      check($(".result strong").textContent === "test 100", "failure first");
      check($(".case-history .badge").dataset.state === "passed", "prior outcome");
      check(document.querySelectorAll(".result").length === 100, "page limit");
      $(".center button").click();
      check(document.querySelectorAll(".result").length === 101 && $(".center button").hidden, "more cases");
      const sort = $(".filters select:last-of-type");
      sort.value = "size";
      sort.dispatchEvent(new Event("change"));
      check($(".result strong").textContent === "test 0", "longest first");
      $(".filters select").value = "flaky";
      $(".filters select").dispatchEvent(new Event("change"));
      check(document.querySelectorAll(".result").length === 1 && $(".case-history"), "flaky filter");
      check($(".result a").getAttribute("href") === "/runs/app/101?job=unit", "test log link");
    } else if (scenario === "artifacts") {
      check(document.querySelectorAll("a[download]").length === 1 && $(".result").textContent.includes("Too large"), "limited downloads");
      check($("a[download]").download === "report #1.xml", "artifact basename");
      check($("a[download]").getAttribute("href") === "/api/repos/app/runs/101/artifacts?path=unit%2Freport%20%231.xml", "download");
      $(".filters input").value = "report";
      $(".filters input").dispatchEvent(new Event("input"));
      check(document.querySelectorAll(".artifact").length === 1 && $("a[download]"), "artifact search");
    } else if (scenario === "logs") {
      await until(() => $(".line.error"));
      check($(".line.error").textContent.includes("ERROR") && !$(".line img"), "failure context escaped");
      const error = $(".line.error").getBoundingClientRect();
      const log = $(".output").getBoundingClientRect();
      check(error.top >= log.top && error.bottom <= log.bottom && scrollY === 0, "wrapped error in log viewport");
      $(".log").style.marginTop = innerHeight + "px";
      check($(".line.error").getBoundingClientRect().top > innerHeight, "failure starts below the screen");
      $(".jump").click();
      const revealed = $(".line.error").getBoundingClientRect();
      check(revealed.top >= 0 && revealed.bottom <= innerHeight + 1, "jump reveals error on a short screen");
      $(".log").style.marginTop = "";
      window.scrollTo(0, 0);
      $(".output").style.width = "240px";
      window.dispatchEvent(new Event("resize"));
      const wrapped = $(".line.error").getBoundingClientRect();
      check(wrapped.top >= log.top && wrapped.bottom <= log.top + log.height / 2, "keep failure near top after reflow");
      $(".output").scrollTop = 0;
      window.dispatchEvent(new Event("resize"));
      check($(".output").scrollTop === 0, "keep manual scroll position");
      check(document.querySelectorAll(".line").length === 200, "bounded rows");
      $(".log-foot button:last-child").click();
      check($(".output").textContent.includes("Line 299"), "paginate");
      $(".log-tools input").value = "error";
      $(".log-tools input").dispatchEvent(new Event("input"));
      check($(".output mark").textContent === "ERROR" && document.querySelectorAll(".line").length === 1, "log search");
    } else if (scenario === "parts") {
      await until(() => stream);
      const first = stream;
      first.send("\n".repeat(100000), 200, false);
      await until(() => $(".output").textContent.includes("last"));
      check(first.closed && $(".number").textContent === "200001" && $(".log-parts").textContent.includes("Part 2"), "follow across parts");
      check($(".number").offsetHeight <= Math.ceil(parseFloat(getComputedStyle($(".line")).lineHeight)), "line number fits in gutter");
      $(".log-parts button").click();
      await until(() => stream !== first);
      stream.send("\n".repeat(100000) + "last", 211, true);
      await until(() => $(".output").textContent.includes("first"));
      $(".log-tools input").value = "last";
      $(".log-tools input").dispatchEvent(new Event("input"));
      check(!$(".line") && $(".output").textContent.includes("No matching"), "consistent replay boundary");
      $(".log-parts button:last-child").click();
      await until(() => $(".output").textContent.includes("last"));
    } else if (scenario === "live") {
      await until(() => stream);
      check(stream.url.endsWith("/events?job=unit&offset=122"), "server cursor");
      stream.send("tial\n", 150, false);
      stream.send("end", 180, true);
      check(stream.closed && $(".output").textContent.includes("partial"), "complete");
      document.querySelectorAll(".job")[3].click();
      await until(() => stream.url.includes("job=%40runner"));
      check(stream.url.includes("job=%40runner"), "diagnostics");
      document.querySelectorAll(".job")[0].click();
      check(stream.closed && !$(".output"), "close stream when switching jobs");
    } else throw Error("unknown scenario");
    check(!issue, issue);
    check(document.body.scrollWidth <= innerWidth, "horizontal overflow");
    navigator.sendBeacon("/verdict", "passed");
  }
  window.addEventListener("load", () => test().catch(error => {
    navigator.sendBeacon("/verdict", String(error) + "\n" + error.stack);
  }));
})();
