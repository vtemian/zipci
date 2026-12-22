"use strict";

const main = document.querySelector("main");
const nav = document.querySelector("nav");
const notice = document.querySelector("#notice");
const query = new URLSearchParams(location.search);
let session = new AbortController();

// The server returns untrusted repository content, including test names and log text.
function el(tag, attrs, ...items) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value != null) node.setAttribute(key, value);
  }
  node.append(...items.filter(x => x != null));
  return node;
}

function button(label, click, cls) {
  const node = el("button", {type: "button", class: cls}, label);
  node.addEventListener("click", click);
  return node;
}

// Fixed geometry only. Repository and build data always stay in text nodes.
const paths = {
  repo: "M5 3h14v18H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2Zm-2 16a2 2 0 0 1 2-2h14M8 7v5",
  down: "m6 9 6 6 6-6",
  logout: "M10 4H4v16h6m-1-8h12m-5-5 5 5-5 5",
  lock: "M5 10h14v11H5zM8 10V7a4 4 0 1 1 8 0v3m-4 4v3",
  check: "m6.5 12 3.8 3.8L18 8",
  cross: "m7.5 7.5 9 9m-9 0 9-9",
  cache: "m12 3 10 5-10 5L2 8zM2 12l10 5 10-5M2 16l10 5 10-5",
  waiting: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 7v5l3 2",
  active: "M21 12a9 9 0 1 1-9-9",
  minus: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M8 12h8",
  branch: "M6 3v12m0 6a3 3 0 1 0 0-6 3 3 0 1 0 0 6ZM18 3a3 3 0 1 0 0 6 3 3 0 1 0 0-6Zm0 6c0 6-7 3-10 7",
  review: "M6 9v6M6 3a3 3 0 1 0 0 6 3 3 0 1 0 0-6Zm0 18a3 3 0 1 0 0-6 3 3 0 1 0 0 6ZM18 15V9a3 3 0 0 0-3-3h-3m3-3-3 3 3 3m3 12a3 3 0 1 0 0-6 3 3 0 1 0 0 6Z",
  commit: "M2 12h5m10 0h5M7 12a5 5 0 1 0 10 0 5 5 0 1 0-10 0Z",
  search: "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0Zm-2 5 6 6",
  refresh: "M3 11a9 9 0 0 1 16-5l2 3m-6 0h6V3m0 10A9 9 0 0 1 5 18l-2-3m6 0H3v6",
  runs: "M3 12a9 9 0 1 1 18 0 9 9 0 0 1-18 0ZM10 8l6 4-6 4z",
  plus: "M5 12h14M12 5v14",
  filter: "M3 6h18M6 12h12m-9 6h6",
  next: "m9 6 6 6-6 6",
  layers: "m12 3 10 5-10 5L2 8zM2 13l10 5 10-5M2 17l10 5 10-5",
  jobs: "M3 4h18v16H3zM7 9l3 3-3 3m6 0h4",
  tests: "M9 3h6m-5 0v7L4 19q-1 2 2 2h12q3 0 2-2l-6-9V3M8 14h8",
  artifacts: "M3 7l9-5 9 5v10l-9 5-9-5zM3 7l9 5 9-5M12 12v10m-5-17 9 5",
  clock: "M3 12a9 9 0 1 1 18 0 9 9 0 1 1-18 0Zm9-5v5l4 2",
  timer: "M4 14a8 8 0 1 1 16 0 8 8 0 1 1-16 0ZM10 2h4m-2 0v4m6 2 2-2m-8 8 3-4",
  worker: "M3 4h18v6H3zM3 14h18v6H3zM7 7h1m-1 10h1",
  jump: "M12 3v12m-5-5 5 5 5-5M4 20h16",
};

function icon(name) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "icon icon-" + name);
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", paths[name]);
  svg.append(path);
  return svg;
}

function searchField(input) {
  return el("label", {class: "search"}, icon("search"), input);
}

function report(error) {
  if (error.name !== "AbortError") notice.textContent = error.message;
}

async function api(path, body, signal = session.signal) {
  const options = {signal, credentials: "same-origin", mode: "same-origin", cache: "no-store"};
  if (body) Object.assign(options, {
    method: "POST", body: JSON.stringify(body),
    headers: {"Content-Type": "application/json", "X-ZipCI-Request": "1"}
  });
  const response = await fetch(path, options);
  if (response.status === 401 && path.startsWith("/api/")) {
    if (!signal.aborted) signIn().catch(report);
    throw new DOMException("Signed out", "AbortError");
  }
  if (!response.ok) {
    if (response.status === 401) throw Error("That token was rejected. Check it and try again.");
    if (response.status === 403) throw Error("You do not have access to this resource.");
    if (response.status === 404) throw Error("This resource could not be found.");
    if (response.status === 422 && path === "/api/setup/preview") {
      throw Error("No supported pipeline could be imported. Add a zipci.toml to the default branch and try again.");
    }
    if (response.status === 409 && path === "/api/setup/approve") {
      throw Error("The preview expired or the alias is in use. Go back, preview again and check the alias.");
    }
    if (response.status === 409) throw Error("The resource is busy or its state has changed. Check its status and try again.");
    throw Error(`Request failed (HTTP ${response.status}). Please try again.`);
  }
  return response.status === 204 ? null : response.json();
}

async function signIn() {
  session.abort();
  session = new AbortController();
  nav.replaceChildren();
  main.replaceChildren();
  notice.textContent = "";
  document.title = "Sign in · ZipCI";
  const {github, token} = await api("/auth/providers");
  const box = el("section", {class: "signin card"}, el("h1", {}, "Sign in to ZipCI"));
  if (github) {
    const next = location.pathname + location.search + location.hash;
    box.append(el("a", {class: "button primary", href: "/auth/github?next=" + encodeURIComponent(next)}, "Continue with GitHub"));
  }
  if (github && token) box.append(el("span", {class: "divider"}, "or"));
  if (token) {
    const input = el("input", {id: "token", type: "password", required: "", autocomplete: "current-password"});
    const submit = el("button", {type: "submit", class: github ? "" : "primary"}, "Sign in with token");
    const form = el("form", {}, el("label", {for: "token"}, "Access token"), input, submit);
    form.onsubmit = async event => {
      event.preventDefault();
      if (submit.disabled) return;
      submit.disabled = true;
      notice.textContent = "";
      try {
        await api("/auth/token", {token: input.value});
        await start();
      } catch (error) {
        report(error);
        input.focus();
      } finally {
        input.value = "";
        submit.disabled = false;
      }
    };
    box.append(form);
  }
  if (!token && !github) box.append("Ask your administrator to configure a sign-in method.");
  main.append(box);
}

async function start() {
  const {repos, onboarding} = await api("/api/repos");
  const logout = button("Sign out", async () => {
    logout.disabled = true;
    try {
      await api("/auth/logout", {});
      await signIn();
    } catch (error) {
      report(error);
      logout.disabled = false;
    }
  });
  logout.prepend(icon("logout"));
  logout.className = "logout";
  nav.replaceChildren(logout);
  main.replaceChildren(el("h1", {}, "Runs"));
  if (onboarding === true && (!repos.length || (location.pathname === "/" && query.get("setup") === "1"))) {
    showSetup(repos.length > 0);
    return;
  }
  if (!repos.length) {
    main.append(el("p", {}, "No repositories are available to this account."));
    return;
  }
  const picker = el("select", {"aria-label": "Repository"},
    ...repos.map(repo => el("option", {value: repo.alias}, repo.repo)));
  const route = /^\/runs\/([^/]+)\/(\d+)$/.exec(location.pathname);
  const alias = route ? decodeURIComponent(route[1]) : query.get("repo");
  const repo = repos.find(r => r.alias === alias) || repos[0];
  const deployments = !route && query.get("view") === "deployments";
  picker.value = repo.alias;
  picker.onchange = () => {
    const next = repos[picker.selectedIndex];
    location.assign(deployments ? deploymentsPath(next) : historyPath(next.alias));
  };
  const project = el("label", {class: "project"}, icon("repo"), picker, icon("down"));
  nav.prepend(project);
  if (!repo.write) project.after(el("span", {class: "readonly", title: "Read only"}, icon("lock"), "Read only"));
  if (alias && alias !== repo.alias || !alias && deployments) {
    main.replaceChildren(el("h1", {}, "Repository unavailable"), el("a", {href: "/"}, "Back to runs"));
    return;
  }
  project.after(el("div", {class: "pages"},
    el("a", {href: historyPath(repo.alias), "aria-current": deployments ? null : route ? "location" : "page"},
      icon("runs"), "Runs"),
    el("a", {href: deploymentsPath(repo), "aria-current": deployments ? "page" : null},
      icon("layers"), "Deployments")));
  if (route) showRun(repo, route[2]);
  else if (deployments) showDeployments(repo);
  else showHistory(repo, onboarding === true);
}

const historyPath = alias => "/?repo=" + encodeURIComponent(alias);
const deploymentsPath = repo => historyPath(repo.alias) + "&view=deployments";
const deployable = run => run.phase === "success" && run.target.review == null && run.job == null;
const runPath = (repo, id) => `/runs/${encodeURIComponent(repo.alias)}/${id}`;
const endpoint = repo => `/api/repos/${encodeURIComponent(repo.alias)}/runs`;
const states = {
  success: ["Passed", "check"], failure: ["Failed", "cross"], error: ["Error", "cross"],
  cancelled: ["Cancelled", "minus"], cancelling: ["Cancelling", "active"], stale: ["Stale", "minus"],
  running: ["Running", "active"], queued: ["Queued", "waiting"]
};

function badge(state) {
  const [text, glyph] = states[state] || jobStates[state] || deploymentStates[state] || [state, "minus"];
  return el("span", {class: "badge", "data-state": state}, icon(glyph), el("span", {}, text));
}

function duration(ms) {
  if (ms == null) return "—";
  if (ms < 1000) return Math.max(0, ms) + " ms";
  if (ms < 60000) return (ms / 1000).toFixed(1) + "s";
  const min = Math.floor(ms / 60000);
  return min < 60 ? min + "m " + Math.floor(ms / 1000 % 60) + "s" :
    Math.floor(min / 60) + "h " + min % 60 + "m";
}

function elapsed(run) {
  if (!run.started) return run.phase === "queued" ? "Waiting" : "—";
  if (!run.finished && !live(run.phase)) return "—";
  return duration(Math.round(((run.finished || Date.now() / 1000) - run.started) * 1000));
}

function timestamp(seconds) {
  const d = new Date(seconds * 1000);
  return el("time", {datetime: d.toISOString(), title: d.toLocaleString()},
    d.toLocaleString(undefined, {dateStyle: "medium", timeStyle: "short"}));
}

function creationLabel(seconds) {
  const minutes = Math.floor((Date.now() / 1000 - seconds) / 60);
  if (minutes < 0 || minutes >= 7 * 1440) {
    return new Date(seconds * 1000).toLocaleDateString(undefined, {dateStyle: "medium"});
  }
  if (!minutes) return "Just now";
  const [value, unit] = minutes < 60 ? [minutes, "minute"] :
    minutes < 1440 ? [Math.floor(minutes / 60), "hour"] : [Math.floor(minutes / 1440), "day"];
  return value + " " + unit + (value === 1 ? "" : "s") + " ago";
}

function runTitle(repo, run) {
  if (run.title) return run.title;
  const target = run.target.review ? "PR #" + run.target.review.number : repo.branch;
  if (run.failed_only) return "Retry failed jobs on " + target;
  if (run.rerun_of) return "Rerun #" + run.rerun_of + " on " + target;
  return run.target.review ? "Review of " + target : "Push to " + target;
}

function refs(repo, run) {
  const url = "https://github.com/" + repo.repo.split("/").map(encodeURIComponent).join("/");
  const {sha, review} = run.target;
  const target = review ? el("a", {href: url + "/pull/" + review.number}, "PR #" + review.number) :
    el("a", {href: url + "/tree/" + encodeURIComponent(repo.branch)}, repo.branch);
  target.prepend(icon(review ? "review" : "branch"));
  return el("div", {class: "refs"}, target,
    el("a", {href: url + "/commit/" + encodeURIComponent(sha), class: "mono", title: sha}, icon("commit"), sha.slice(0, 8)),
    run.attempt > 1 ? el("span", {}, "Attempt " + run.attempt) : null);
}

// Compare the most recent measured outcomes in the loaded page(s). Keep the
// reference sample stable when the user narrows the rows to a single status.
function runSummary(repo, runs) {
  const sample = runs.filter(r => ["success", "failure", "error"].includes(r.phase) &&
    r.started != null && r.finished != null && r.finished >= r.started).slice(0, 30).reverse();
  if (sample.length < 2) return null;
  const times = sample.map(r => (r.finished - r.started) * 1000).sort((a, b) => a - b);
  const half = Math.floor(times.length / 2);
  const median = (times[half] + times[Math.floor((times.length - 1) / 2)]) / 2;
  const passed = sample.filter(r => r.phase === "success").length;
  const metric = (label, value, note) => el("div", {class: "metric"},
    el("span", {}, label), el("strong", {}, value), el("span", {}, note));
  const range = "#" + sample[0].id + " – #" + sample.at(-1).id;
  const caption = el("span", {class: "mono"}, range);
  const plot = el("div", {class: "plot"});
  const bars = sample.map((run, i) => {
    const time = (run.finished - run.started) * 1000;
    const label = "#" + run.id + " · " + states[run.phase][0] + " · " + duration(time);
    const bar = el("span");
    bar.style.height = 100 * time / Math.max(1, times.at(-1)) + "%";
    const link = el("a", {href: runPath(repo, run.id), "aria-label": label,
      "data-state": run.phase, tabindex: i === sample.length - 1 ? 0 : -1}, bar);
    const describe = () => { caption.textContent = label; };
    link.onpointerenter = describe;
    link.onfocus = describe;
    link.onkeydown = event => {
      const positions = {ArrowLeft: i - 1, ArrowRight: i + 1, Home: 0, End: sample.length - 1};
      const next = bars[positions[event.key]];
      if (next) {
        event.preventDefault();
        link.tabIndex = -1;
        next.tabIndex = 0;
        next.focus();
      }
    };
    return link;
  });
  plot.append(...bars);
  plot.onpointerleave = plot.onfocusout = () => {
    caption.textContent = plot.querySelector(":focus")?.getAttribute("aria-label") || range;
  };
  const chart = el("div", {class: "trend"},
    el("div", {class: "row spread"}, "Run duration", caption), plot);
  const rate = Math.round(100 * passed / sample.length) + "%";
  const passRate = metric("Pass rate", rate, passed + " of " + sample.length + " passed");
  passRate.style.setProperty("--pass-rate", rate);
  return el("section", {class: "summary", "aria-label": "Recent completed runs with timings"}, passRate,
    metric("Median duration", duration(median), "Last " + sample.length + " timed runs"), chart);
}

function showHistory(repo, onboarding) {
  document.title = repo.repo + " · Runs · ZipCI";
  const search = el("input", {type: "search", placeholder: "Search runs or commits", "aria-label": "Search loaded runs"});
  const filter = el("select", {"aria-label": "Filter by status"}, el("option", {value: ""}, "All statuses"),
    ...Object.entries(states).map(([key, [label]]) => el("option", {value: key}, label)));
  const refresh = button("Refresh", () => load(false));
  refresh.prepend(icon("refresh"));
  const clear = button("Clear filters", () => {
    search.value = filter.value = "";
    render();
    search.focus();
  });
  const more = button("Load older runs", () => load(true));
  const list = el("ol", {class: "runs", "aria-label": "Run history"});
  const overview = el("div");
  const columns = el("div", {class: "columns", "aria-hidden": "true"},
    el("span", {}, "Run"), el("span", {}, "Source"), el("span", {}, "Status"),
    el("span", {class: "duration-column"}, "Duration"), el("span", {}, "Created"));
  const count = el("span", {role: "status", class: "muted"}, "Loading…");
  let runs = [];
  // Keep relative times current without re-rendering links or resetting filters.
  const clock = setInterval(() => {
    for (const time of list.querySelectorAll("time")) {
      time.textContent = creationLabel(Date.parse(time.dateTime) / 1000);
    }
  }, 60000);
  session.signal.addEventListener("abort", () => clearInterval(clock));
  function render() {
    const term = search.value.toLowerCase().trim();
    const matches = runs.filter(r => {
      const pr = r.target.review?.number;
      const fields = [runTitle(repo, r), "#" + r.id, r.target.sha, pr ? "PR #" + pr : repo.branch];
      return (!filter.value || r.phase === filter.value) && fields.join(" ").toLowerCase().includes(term);
    });
    const total = runs.length + (!more.hidden ? " loaded" : runs.length === 1 ? " run" : " runs");
    count.textContent = matches.length === runs.length ? total : matches.length + " of " + total;
    columns.hidden = !matches.length;
    list.replaceChildren(...matches.map(run => {
      const label = runTitle(repo, run);
      const created = timestamp(run.created);
      created.textContent = creationLabel(run.created);
      return el("li", {class: "run"},
        el("div", {class: "run-info"},
          el("span", {class: "mono muted"}, "#" + run.id),
          el("a", {href: runPath(repo, run.id), class: "run-link", title: label,
            "aria-label": label + " · Run #" + run.id}, label)),
        refs(repo, run), badge(run.phase),
        el("span", {class: "duration", title: live(run.phase) ? "Duration at last refresh" : "Run duration"}, elapsed(run)),
        created, icon("next"));
    }));
    if (!matches.length) list.append(el("li", {class: "empty"},
      runs.length ? "No loaded runs match these filters." : "This repository has no runs yet.",
      runs.length ? clear : null));
  }
  async function load(append) {
    notice.textContent = "";
    refresh.disabled = more.disabled = true;
    try {
      const suffix = append ? "?before=" + runs.at(-1).id : "";
      const result = await api(endpoint(repo) + suffix);
      runs = append ? runs.concat(result.runs) : result.runs;
      const summary = runSummary(repo, runs);
      overview.replaceChildren(...(summary ? [summary] : []));
      more.hidden = result.runs.length < 50;
      render();
    } catch (error) {
      count.textContent = "Could not load runs";
      report(error);
    } finally {
      refresh.disabled = more.disabled = false;
    }
  }
  more.hidden = true;
  search.oninput = filter.onchange = render;
  main.replaceChildren(
    el("div", {class: "row spread"}, el("h1", {}, "Run history"),
      onboarding ? el("a", {class: "button primary", href: "/?setup=1"}, icon("plus"), "Add repository") : null),
    overview, el("div", {class: "filters run-filters row"}, searchField(search), filter, count, refresh),
    el("div", {class: "history"}, columns, list),
    el("div", {class: "center"}, more));
  load(false);
}

const jobStates = {
  passed: states.success, failed: states.failure, cached: ["Cached", "cache"],
  pending: ["Pending", "waiting"], blocked: ["Blocked", "minus"], skipped: ["Skipped", "minus"]
};
const live = phase => ["running", "queued", "cancelling"].includes(phase);
const jobPath = (repo, id, name) => runPath(repo, id) + "?job=" + encodeURIComponent(name);

function expiredNotice(subject) {
  return el("p", {class: "empty expired"}, subject + " for this run have expired under the repository’s retention policy.");
}

function showRun(repo, id) {
  const signal = session.signal;
  const path = endpoint(repo) + "/" + id;
  const status = el("span", {role: "status"}, "Loading…");
  const title = el("h1");
  const actions = el("div", {class: "row actions"});
  const meta = el("div");
  const content = el("div");
  const identity = el("div", {class: "row muted run-id"},
    el("span", {class: "mono"}, "Run #" + id), status);
  const view = ["tests", "artifacts"].includes(query.get("view")) ? query.get("view") : "jobs";
  const tabs = el("div", {role: "navigation", "aria-label": "Run sections", class: "tabs"});
  for (const section of ["jobs", "tests", "artifacts"]) {
    const href = runPath(repo, id) + (section === "jobs" ? "" : "?view=" + section);
    tabs.append(el("a", {href, "aria-current": section === view ? "page" : null},
      icon(section), section[0].toUpperCase() + section.slice(1)));
  }
  main.replaceChildren(el("div", {class: "run-head"}, identity, title, actions), meta, tabs, content);
  const updateJobs = view === "jobs" ? jobsPanel(repo, id, content) : null;
  let phase, pending = false, timer, version = 0;
  signal.addEventListener("abort", () => clearTimeout(timer));

  async function act(label, operation, failed) {
    if (pending || !confirm(label + " for run #" + id + "?")) return;
    pending = true;
    for (const control of actions.children) control.disabled = true;
    notice.textContent = "";
    try {
      const result = await api(path + "/" + operation, {failed});
      if (operation === "rerun") location.assign(runPath(repo, result.id));
      else {
        clearTimeout(timer);
        actions.replaceChildren();
        phase = null;
        refresh();
      }
    } catch (error) {
      report(error);
    } finally {
      pending = false;
      for (const control of actions.children) control.disabled = false;
    }
  }

  function draw(run) {
    const changed = phase !== run.phase;
    const label = runTitle(repo, run);
    if (title.textContent !== label) title.textContent = label;
    if (changed) {
      phase = run.phase;
      document.title = "#" + id + " · " + repo.repo + " · ZipCI";
      status.replaceChildren(badge(phase));
      actions.replaceChildren();
      if (repo.write) {
        if (phase === "running" || phase === "queued") {
          actions.append(button("Cancel run", () => act("Cancel", "cancel", false), "cancel"));
        } else if (!live(phase)) {
          actions.append(button("Rerun all", () => act("Rerun all jobs", "rerun", false)));
          if (run.jobs.some(j => j.status === "failed")) {
            const retry = button("Retry failed", () => act("Retry failed jobs", "rerun", true), "primary");
            retry.prepend(icon("refresh"));
            actions.append(retry);
          }
        }
      }
      const details = refs(repo, run);
      details.append(el("span", {}, icon("clock"), timestamp(run.created)),
        el("span", {}, icon("timer"), el("span", {class: "duration"})));
      if (run.rerun_of) details.append(el("a", {href: runPath(repo, run.rerun_of)}, "From #" + run.rerun_of));
      if (repo.write && deployable(run)) {
        details.append(el("a", {href: deploymentsPath(repo) + "&run=" + id}, "View deployment options"));
      }
      meta.replaceChildren(details);
    }
    meta.querySelector(".duration").textContent = elapsed(run);
    if (updateJobs) updateJobs(run);
    else if (changed) {
      if (live(phase)) content.replaceChildren(el("p", {class: "empty"}, "Results will appear after the run finishes."));
      else if (run.data_expired) content.replaceChildren(expiredNotice(view === "tests" ? "Test results" : "Artifacts"));
      else showResults(repo, id, view, content);
    }
  }

  async function refresh() {
    if (signal.aborted) return;
    const ticket = ++version;
    if (phase == null) notice.textContent = "";
    try {
      const run = await api(path, null, signal);
      if (signal.aborted || ticket !== version) return;
      draw(run);
      if (live(run.phase)) timer = setTimeout(refresh, 3000);
    } catch (error) {
      if (signal.aborted || ticket !== version) return;
      status.replaceChildren(button("Retry loading", refresh));
      phase = null;
      report(error);
    }
  }
  refresh();
}

function jobReason(job) {
  const sources = new Map([
    ["local", "Reused a local cache entry"], ["shared", "Reused a shared cache entry"],
    ["observed", "Reused a result with unchanged observed inputs"],
    ["observed-content", "Reused a result with unchanged input contents"],
    ["previous attempt", "Reused verified outputs"]
  ]);
  if (job.status === "cached") return sources.get(job.reason) || "Reused a cached result";
  if (!job.reason) return "";
  const decisions = new Map([
    ["disabled", "Caching is off for this job"], ["retry_failed_job", "Retrying a failed job with the cache bypassed"],
    ["first_run", "First run of this job"], ["history_unavailable", "No previous run available for comparison"],
    ["result_missing", "The previous cache entry is missing"], ["runtime_changed", "Runtime changed"],
    ["command_changed", "Command changed"], ["timeout_changed", "Timeout changed"],
    ["bundles_changed", "Bundle versions changed"], ["fixture_changed", "Fixture changed"],
    ["observer_changed", "Input observer changed"], ["inputs_changed", "Input files changed"],
    ["selection_changed", "Input selection changed"], ["upstream_changed", "Dependency outputs changed"],
    ["key_changed", "Cache key changed"]
  ]);
  return job.reason.split(", ").map(reason => decisions.get(reason) || reason).join(" · ");
}

// Reflow can hide the selection on rotation. Stop tracking if the reader
// has scrolled away, and never move the surrounding page.
function keepInView(viewport, signal, failure = false) {
  let target, top;
  function reveal() {
    const area = viewport.getBoundingClientRect();
    const bounds = target.getBoundingClientRect();
    if (failure || bounds.top < area.top || bounds.bottom > area.bottom) {
      // On phones the job list sits above the log. Leave a line of context
      // when space is tight, and show more on larger screens.
      const room = Math.max(0, area.height - bounds.height);
      const context = Math.max(24, innerHeight - area.top - bounds.height - 16);
      const offset = failure ? Math.min(room / 4, context) : room < 2 * bounds.height ? 0 : room / 2;
      viewport.scrollTop += bounds.top - area.top - offset;
    }
    top = viewport.scrollTop;
  }
  window.addEventListener("resize", () => {
    if (!target || !viewport.contains(target)) return;
    const limit = viewport.scrollHeight - viewport.clientHeight;
    if (Math.abs(viewport.scrollTop - Math.min(top, limit)) < 1) reveal();
    else target = null;
  }, {signal});
  return node => {
    target = node;
    if (node) reveal();
  };
}

function jobsPanel(repo, id, host) {
  const jobs = el("div", {class: "job-list"});
  const revealJob = keepInView(jobs, session.signal);
  const count = el("h2");
  const cached = el("span", {class: "muted"});
  const failedCount = el("span");
  const failures = el("button", {type: "button", class: "failures"}, icon("filter"), failedCount);
  function setFailedOnly(enabled) {
    failures.setAttribute("aria-pressed", String(enabled));
    failures.title = enabled ? "Show all jobs" : "Show only failed jobs";
  }
  setFailedOnly(false);
  const search = el("input", {type: "search", placeholder: "Find a job", "aria-label": "Find a job or status"});
  const empty = el("p", {class: "muted", role: "status"});
  const sidebar = el("section", {class: "jobs", "aria-label": "Jobs"},
    el("div", {class: "row"}, count, cached, failures), searchField(search), empty, jobs);
  const heading = el("div", {class: "job-heading"});
  const log = el("div", {class: "log"});
  const pane = el("section", {class: "pane", "aria-label": "Job details"}, heading, log);
  let stream;
  session.signal.addEventListener("abort", () => stream?.close());
  host.append(el("div", {class: "workspace"}, sidebar, pane));
  let selected = query.get("job");
  let visible, headingKey, expired;
  // Avoid replacing a log that someone is reading when a different job starts.
  for (const event of ["pointerdown", "focusin", "wheel"]) {
    log.addEventListener(event, () => { selected = visible; }, {passive: true});
  }
  let all = [];
  const controls = new Map();
  function filter() {
    const term = search.value.trim().toLowerCase();
    const failedOnly = failures.getAttribute("aria-pressed") === "true";
    let any = false;
    for (const job of all) {
      const node = controls.get(job.name);
      node.hidden = (failedOnly && job.status !== "failed") || !node.textContent.toLowerCase().includes(term);
      if (!node.hidden) any = true;
    }
    empty.textContent = any ? "" : "No matching jobs.";
  }
  function applyFilters() {
    filter();
    const current = controls.get(visible);
    if (current && !current.hidden) revealJob(current);
  }
  failures.onclick = () => {
    setFailedOnly(failures.getAttribute("aria-pressed") !== "true");
    applyFilters();
  };
  search.oninput = applyFilters;
  function select(name) {
    selected = name;
    const target = controls.get(name);
    if (target.hidden) {
      search.value = "";
      setFailedOnly(false);
      filter();
    }
    history.replaceState(null, "", jobPath(repo, id, name));
    show(all.find(j => j.name === name));
    target.focus({preventScroll: true});
  }
  function show(job) {
    const target = controls.get(job.name);
    const changed = visible !== job.name;
    visible = job.name;
    for (const [name, node] of controls) node.setAttribute("aria-pressed", String(visible === name));
    if (changed && !target.hidden) revealJob(target);
    const key = JSON.stringify([job, expired]);
    if (headingKey === key) return;
    headingKey = key;
    const label = job.name === "@runner" ? "Runner diagnostics" : job.name;
    const info = el("div", {class: "row job-summary"}, el("h2", {}, label), badge(job.status),
      job.worker ? el("span", {class: "worker"}, icon("worker"), job.worker) : null,
      job.elapsed_ms != null ? el("span", {class: "duration"}, duration(job.elapsed_ms)) : null);
    heading.replaceChildren(info);
    if (expired || ["blocked", "cached", "pending"].includes(job.status)) {
      stream?.close();
      stream = null;
      const hints = {blocked: "This job did not start.", cached: "No new log was generated.", pending: "Waiting for a worker."};
      log.replaceChildren(expired ? expiredNotice("Logs") : el("p", {class: "empty"}, hints[job.status]));
    } else {
      if (stream?.name !== job.name) {
        stream?.close();
        stream = jobLog(log, endpoint(repo) + "/" + id, job.name);
      }
      stream.update(job.status);
    }
    const reason = jobReason(job);
    if (reason) {
      heading.append(el("p", {class: "reason"}, reason,
        job.status === "cached" && job.source_run ? el("a", {href: jobPath(repo, job.source_run, job.name)}, " from run #" + job.source_run) : null));
    }
    if (job.needs?.length) {
      const needs = el("div", {class: "row needs"}, "Depends on");
      for (const name of job.needs) {
        const parent = all.find(j => j.name === name);
        needs.append(parent ? button(name, () => select(name), "link") : name);
      }
      heading.append(needs);
    }
  }

  return run => {
    expired = run.data_expired;
    const runner = {name: "@runner", status: run.phase};
    all = [...run.jobs, runner];
    sidebar.hidden = !run.jobs.length;
    count.textContent = run.jobs.length + (run.jobs.length === 1 ? " job" : " jobs");
    const hits = run.jobs.filter(j => j.status === "cached").length;
    cached.textContent = hits ? hits + " cached" : "";
    const failed = run.jobs.filter(j => j.status === "failed").length;
    failures.hidden = !failed;
    if (!failed) setFailedOnly(false);
    failedCount.textContent = failed + " failed";
    for (const job of all) {
      if (!controls.has(job.name)) {
        const node = button("", () => select(job.name), job === runner ? "job diagnostics" : "job");
        jobs.insertBefore(node, controls.get("@runner") || null);
        controls.set(job.name, node);
      }
      const node = controls.get(job.name);
      const label = job === runner ? "Runner diagnostics" : job.name;
      const key = JSON.stringify([job.status, job.elapsed_ms]);
      if (node.dataset.summary !== key) {
        node.dataset.summary = key;
        node.replaceChildren(el("strong", {}, label), job === runner ? icon("worker") : badge(job.status),
          job.elapsed_ms != null ? el("span", {class: "duration"}, duration(job.elapsed_ms)) : "");
      }
    }
    filter();
    show(all.find(j => j.name === selected) || all.find(j => j.status === "failed") ||
      all.find(j => j.status === "running") || (run.phase === "error" ? runner : all[0]));
  };
}

// Compressed output can expand far beyond the size stored by the runner.
// Retain one part in memory. Keep only the server cursors for earlier parts.
function jobLog(host, path, name) {
  const parts = [{offset: 0, line: 1}];
  let active, state;
  function open(index, follow) {
    active?.close();
    const previous = index ? () => open(index - 1, false) : null;
    const advance = (cursor, length, following) => {
      if (!parts[index + 1]) {
        parts[index].length = length;
        parts.push(cursor);
      }
      open(index + 1, following);
    };
    active = logPart(host, path, name, index, parts[index], previous, advance, follow);
    active.update(state);
  }
  open(0, true);
  return {
    name,
    update(status) {
      state = status;
      active.update(status);
    },
    close: () => active.close()
  };
}

function logPart(host, path, name, index, part, previous, advance, following) {
  const request = new AbortController();
  const search = el("input", {type: "search", placeholder: "Search log", "aria-label": "Search log"});
  const section = el("span", {class: "muted"}, "Part " + (index + 1) + " · Lines can span parts");
  const next = button("Next part", () => advance(cursor(), received, false));
  const parts = el("div", {class: "row log-parts"}, section,
    previous ? button("Previous part", previous) : null, next);
  parts.hidden = !index && !part.length;
  next.hidden = true;
  const viewport = el("div", {class: "output", role: "region", "aria-label": "Log output", tabindex: "0"});
  const revealFailure = keepInView(viewport, request.signal, true);
  const state = el("span", {role: "status", class: "muted"}, "Loading log…");
  const count = el("span", {class: "muted"});
  const earlier = button("Earlier", () => page(-1));
  const later = button("Later", () => page(1));
  const jump = button("Jump to error", () => {
    search.value = "";
    render(errorLine);
    viewport.querySelector(".line.error")?.scrollIntoView({block: "nearest"});
  }, "jump");
  jump.prepend(icon("jump"));
  const follow = button("Follow", () => {
    following = !following;
    render();
  });
  const retry = button("Reconnect", () => {
    failures = 0;
    connect();
  });
  const size = 200;
  let lines = [], offset = part.offset, received = 0, first = 0, errorLine = -1;
  let source, timer, failures = 0, done = false, failed = false;
  const cursor = () => ({offset, line: part.line + Math.max(0, lines.length - 1)});
  jump.hidden = retry.hidden = true;
  follow.hidden = !!part.length;
  const pages = el("div", {class: "row"}, earlier, later);
  host.replaceChildren(parts,
    el("div", {class: "row log-tools"}, searchField(search), jump, follow),
    viewport,
    el("div", {class: "row log-foot"}, state, retry, count, pages));

  function page(step) {
    following = false;
    first = Math.max(0, first + step * size);
    render();
    viewport.scrollTop = 0;
  }
  function render(focus = -1) {
    const term = search.value.toLowerCase();
    const matches = [];
    const lineCount = lines.length - (lines.at(-1) === "" ? 1 : 0);
    if (term) {
      for (let i = 0; i < lineCount; i++) if (lines[i].toLowerCase().includes(term)) matches.push(i);
    }
    const total = term ? matches.length : lineCount;
    if (following) first = Math.max(0, total - size);
    if (focus !== -1) {
      following = false;
      first = Math.max(0, Math.min(focus - 8, total - size));
    }
    const visible = term ? matches.slice(first, first + size) :
      Array.from({length: Math.min(size, total - first)}, (_, i) => first + i);
    const scroll = viewport.scrollTop;
    viewport.replaceChildren(...visible.map(i => {
      const row = el("div", {class: i === errorLine && failed ? "line error" : "line"},
        el("span", {class: "number", "aria-hidden": "true"}, String(part.line + i)));
      const text = lines[i];
      if (!term) row.append(el("span", {}, text));
      else {
        const pos = text.toLowerCase().indexOf(term);
        row.append(el("span", {}, text.slice(0, pos), el("mark", {}, text.slice(pos, pos + term.length)),
          text.slice(pos + term.length)));
      }
      return row;
    }));
    if (!total) viewport.append(el("p", {class: "empty"}, term ? "No matching lines." :
      done ? "No output was recorded." : "Waiting for output…"));
    count.textContent = total ? `${first + 1}–${first + visible.length} of ${total} ${term ? "matches" : "lines"}` : "";
    earlier.disabled = first === 0;
    later.disabled = first + size >= total;
    pages.hidden = earlier.disabled && later.disabled;
    follow.hidden = done || !!part.length;
    if (!parts.hidden) {
      search.placeholder = "Search this part";
      search.setAttribute("aria-label", search.placeholder);
    }
    follow.setAttribute("aria-pressed", String(following));
    jump.hidden = !failed || errorLine === -1;
    if (focus !== -1) {
      // Wrapped lines can push the failure below the fold even with eight
      // preceding rows. Position it within the log without moving the page.
      revealFailure(viewport.querySelector(".line.error"));
    } else viewport.scrollTop = following ? viewport.scrollHeight : scroll;
  }
  search.oninput = () => {
    following = false;
    first = 0;
    render();
    viewport.scrollTop = 0;
  };
  viewport.onscroll = () => {
    if (following && viewport.scrollTop + viewport.clientHeight < viewport.scrollHeight - 4) {
      following = false;
      follow.setAttribute("aria-pressed", "false");
    }
  };

  function showFailure() {
    errorLine = lines.findIndex(line => /^\s*(error\b|fail(?:ed|ure)?\b|fatal\b|panic\b|traceback\b|not ok\b|job [\w-]+: guest exited with -?[1-9]\d*\b)|\bpanicked at\b/i.test(line));
    render(following && failed && !search.value ? errorLine : -1);
  }
  function receive(data) {
    if (request.signal.aborted || done) return;
    if (data.offset < offset) throw Error("Log cursor moved backwards");
    if (data.offset > offset) failures = 0;
    offset = data.offset;
    // A replay can receive a larger final page if new output was appended.
    const text = part.length ? data.text.slice(0, part.length - received) : data.text;
    received += text.length;
    if (text) {
      const rows = ((lines.pop() || "") + text).split(/\r?\n/);
      for (const line of rows) lines.push(line.replace(/\x1b\[[0-9;]*m/g, ""));
    }
    const more = part.length ? received === part.length :
      !data.done && (received >= 8 * 1024 * 1024 || lines.length >= 200000);
    done = more || data.done;
    if (done) {
      source?.close();
      clearTimeout(timer);
      if (more && following && !search.value) {
        advance(cursor(), received, true);
        return;
      }
      if (more) parts.hidden = next.hidden = false;
      state.textContent = more ? "End of part" : "Log complete";
      showFailure();
    } else {
      state.textContent = "Live";
      // Render at most ten times per second while a burst of output arrives.
      if (!timer) timer = setTimeout(() => {
        timer = null;
        render();
      }, 100);
    }
  }
  function disconnected() {
    source?.close();
    if (request.signal.aborted || done) return;
    clearTimeout(timer);
    timer = null;
    render();
    state.textContent = "Log disconnected";
    if (++failures <= 3) {
      state.textContent += " · Reconnecting…";
      timer = setTimeout(connect, 1000 * failures);
    } else retry.hidden = false;
  }
  async function connect() {
    retry.hidden = true;
    timer = null;
    const url = kind => `${path}/${kind}?job=${encodeURIComponent(name)}&offset=${offset}`;
    try {
      receive(await api(url("logs"), null, request.signal));
      if (request.signal.aborted || done) return;
      source = new EventSource(url("events"));
      source.onmessage = event => {
        try {
          receive(JSON.parse(event.data));
        } catch {
          disconnected();
        }
      };
      source.onerror = disconnected;
    } catch {
      disconnected();
    }
  }
  connect();
  return {
    update(status) {
      const previous = failed;
      failed = ["failed", "failure", "error"].includes(status);
      if (failed !== previous && done) showFailure();
    },
    close() {
      request.abort();
      source?.close();
      clearTimeout(timer);
    }
  };
}

async function showResults(repo, id, view, host) {
  host.replaceChildren(el("p", {class: "empty", role: "status"}, "Loading results…"));
  try {
    const {tests, artifacts, warnings} = await api(endpoint(repo) + "/" + id + "/results");
    host.replaceChildren();
    if (warnings.length) {
      host.append(el("details", {class: "card warning"},
        el("summary", {}, "Report warnings (" + warnings.length + ")"),
        el("ul", {}, ...warnings.map(text => el("li", {}, text)))));
    }
    const isTests = view === "tests";
    const records = isTests ? tests.cases : artifacts;
    if (!records.length) {
      host.append(el("p", {class: "empty"}, isTests ? "No JUnit test cases were reported." : "No artifacts were saved."));
      return;
    }
    if (isTests) {
      host.append(el("div", {class: "row totals"},
        el("strong", {}, tests.total + " tests"), badgeCount("passed", tests.passed),
        badgeCount("failed", tests.failed), badgeCount("skipped", tests.skipped),
        el("span", {class: "muted"}, tests.flaky + " flaky"),
        el("span", {class: "muted"}, duration(tests.duration_ms) + " total test time")));
      if (tests.flaky) host.append(el("p", {class: "muted"},
        "Flaky tests have both passed and failed in recent runs. Code changes can also cause mixed results."));
    }
    const search = el("input", {type: "search", placeholder: "Search " + view, "aria-label": "Search " + view});
    const filter = el("select", {"aria-label": "Filter tests"}, el("option", {value: ""}, "All outcomes"),
      ...["failed", "passed", "skipped", "flaky"].map(key =>
        el("option", {value: key}, key[0].toUpperCase() + key.slice(1))));
    const count = el("span", {class: "muted", role: "status"});
    const sort = el("select", {"aria-label": "Sort results"},
      el("option", {value: "default"}, isTests ? "Failures first" : "By path"),
      el("option", {value: "size"}, isTests ? "Slowest first" : "Largest first"));
    const list = el("ul", {class: "card runs results"});
    const more = button("Show more", () => render(true));
    host.append(el("div", {class: "row filters"}, search, isTests ? filter : null, sort, count),
      list, el("div", {class: "center"}, more));

    function render(append) {
      const term = search.value.toLowerCase().trim();
      const matches = records.filter(record => {
        if (filter.value === "flaky" ? !record.flaky : filter.value && record.status !== filter.value) return false;
        return [record.job, record.path, record.name, record.class, record.suite].join(" ").toLowerCase().includes(term);
      });
      matches.sort((a, b) => {
        if (sort.value === "size") return isTests ? b.duration_ms - a.duration_ms : b.bytes - a.bytes;
        if (isTests) return Number(b.status === "failed") - Number(a.status === "failed");
        return a.path.localeCompare(b.path);
      });
      if (!append) list.replaceChildren();
      for (const record of matches.slice(list.childElementCount, list.childElementCount + 100)) {
        const job = el("a", {href: jobPath(repo, id, record.job)}, record.job);
        const row = isTests ? testRow(job, record) : artifactRow(repo, id, job, record);
        list.append(row);
      }
      more.hidden = list.childElementCount >= matches.length;
      count.textContent = list.childElementCount + " of " + matches.length;
      if (!matches.length) list.append(el("li", {class: "empty"}, "No matching " + view + "."));
    }
    search.oninput = sort.onchange = filter.onchange = () => render(false);
    render(false);
  } catch (error) {
    if (error.name === "AbortError") return;
    host.replaceChildren(el("div", {class: "row empty"}, error.message,
      button("Reload results", () => showResults(repo, id, view, host))));
  }
}

function badgeCount(state, number) {
  return el("span", {class: "row"}, badge(state), String(number));
}

function testRow(job, record) {
  const name = el("div", {}, el("strong", {}, record.name),
    el("div", {class: "refs"}, job, [record.suite, record.class].filter(Boolean).join(" / ")));
  const history = el("details", {class: "case-history"},
    el("summary", {}, record.flaky ? "Flaky · History" : "History"),
    el("div", {class: "row"}, "Newest first", ...record.history.map(badge)));
  if (record.history.length) name.append(history);
  name.append(el("small", {class: "muted"}, record.path));
  return el("li", {class: "result"}, badge(record.status), name,
    el("span", {class: "duration"}, duration(record.duration_ms)));
}

function artifactRow(repo, id, job, record) {
  const href = endpoint(repo) + "/" + id + "/artifacts?path=" + encodeURIComponent(record.path);
  const bytes = record.bytes.toLocaleString() + " bytes";
  return el("li", {class: "result artifact"},
    el("div", {}, el("strong", {class: "mono"}, record.path), el("div", {class: "refs"}, job, bytes)),
    record.downloadable ?
      el("a", {class: "button", href, download: record.path.split("/").at(-1), "aria-label": "Download " + record.path}, "Download") :
      el("span", {class: "muted"}, "Too large to download"));
}

const deploymentStates = {
  rejected: ["Rejected", "minus"], interrupted: ["Never started", "minus"],
  uncertain: ["Needs verification", "cross"], unchanged: ["Unchanged", "minus"],
  approval: ["Awaiting approval", "waiting"], deployed: ["Deployed", "check"]
};

function showDeployments(repo) {
  const signal = session.signal;
  const path = `/api/repos/${encodeURIComponent(repo.alias)}/deployments`;
  const runID = query.get("run");
  const refresh = button("Refresh", () => load());
  const selection = el("div");
  const content = el("div");
  const message = el("p", {role: "status", class: "muted"}, "Loading environments…");
  refresh.prepend(icon("refresh"));
  document.title = repo.repo + " · Deployments · ZipCI";
  main.replaceChildren(
    el("div", {class: "row spread"}, el("h1", {}, "Deployments"), refresh), message, selection, content);

  let timer, busy = false, snapshot, candidate, revision = 0;
  let pages = [], lastID;
  const newer = button("Newer", () => load(false, false, pages.slice(0, -1)));
  const older = button("Older", () => load(false, false, [...pages, lastID]));
  const page = el("span", {role: "status", class: "muted"});
  const paging = el("div", {class: "row paging"}, page, newer, older);
  signal.addEventListener("abort", () => clearTimeout(timer));
  function lock(value) {
    busy = value;
    refresh.disabled = value;
    for (const control of content.querySelectorAll("button")) control.disabled = value;
  }

  async function submit(prompt, suffix, values) {
    if (busy || !confirm(prompt)) return;
    clearTimeout(timer);
    revision++;
    lock(true);
    notice.textContent = "";
    try {
      const result = await api(path + suffix, values);
      message.textContent = "Deployment #" + result.id + " updated.";
      if (candidate && !suffix) {
        candidate = null;
        selection.replaceChildren();
        history.replaceState(null, "", deploymentsPath(repo));
      }
      snapshot = null;
      pages = [];
    } catch (error) {
      report(error);
    } finally {
      lock(false);
      load(true);
    }
  }

  function recovery(card, env) {
    const item = env.uncertain;
    card.append(badge("uncertain"),
      el("strong", {}, "Current deployment unknown"),
      el("p", {}, "Deployments and rollbacks are paused. Check deployment #" + item.id +
        " against the live environment and release history."),
      source(item, true),
      el("p", {class: "muted"}, item.previous_id ?
        "Previous confirmed deployment #" + item.previous_id : "No earlier confirmed deployment"));
    if (!repo.write || !item.can_reconcile) {
      card.append(el("p", {}, "An approver other than the requester must confirm the outcome."));
      return;
    }
    function decision(applied) {
      const outcome = applied ? "took effect" : "left the environment unchanged";
      const prompt = "Have you verified that deployment #" + item.id + " (" + item.sha + ") on " +
        env.name + " " + outcome + "? This records your decision without running a command.";
      const suffix = "/" + item.id + (applied ? "/confirm-applied" : "/confirm-unchanged");
      return button(applied ? "Confirm applied" : "Confirm unchanged", () => submit(prompt, suffix, {}));
    }
    card.append(el("p", {}, "Confirm only a verified outcome. If in doubt, leave the environment paused."),
      el("div", {class: "row"}, decision(true), decision(false)));
  }

  function draw({environments, deployments}) {
    const cards = el("div", {class: "environments"});
    const available = repo.write && environments.some(e => e.can_deploy);
    selection.replaceChildren();
    if (candidate) {
      selection.replaceChildren(el("div", {class: "card candidate"},
        el("h2", {}, "Selected run #" + candidate.id),
        el("a", {href: runPath(repo, candidate.id)}, runTitle(repo, candidate)),
        refs(repo, candidate), el("p", {class: "mono"}, candidate.target.sha),
        available ? null : "No deployment targets are available to you for this run.",
        el("a", {href: deploymentsPath(repo)}, "Clear selection")));
    } else if (available) {
      selection.replaceChildren(el("p", {class: "muted"},
        "To start a deployment, open a successful full branch run and select “View deployment options”."));
    }
    for (const env of environments) {
      const active = deployments.find(d => d.id === env.current);
      const card = el("section", {class: "card environment"}, el("h2", {}, env.name));
      cards.append(card);
      if (env.uncertain) {
        recovery(card, env);
        continue;
      }
      card.append(
        el("p", {class: "muted"}, env.approval ? "Requires a second person’s approval" : "No approval required"),
        el("p", {}, env.current ? "Current deployment #" + env.current : "No current deployment"));
      if (active) card.append(source(active));
      if (repo.write && env.can_deploy && candidate) {
        const label = env.approval ? "Request approval" : "Deploy";
        const prompt = label + " for run #" + candidate.id + " (" + candidate.target.sha + ") to " + env.name + "?";
        card.append(button(label, () => submit(prompt, "", {environment: env.name, run_id: candidate.id}), "primary"));
      }
    }
    if (!environments.length) cards.append(el("p", {class: "muted"}, "No environments are configured."));
    const list = el("ol", {class: "card runs"});
    for (const item of deployments) {
      const actions = el("div", {class: "row"});
      const control = (key, label, cls) => {
        if (!repo.write || !item["can_" + key]) return;
        const prompt = key === "rollback" ?
          "Roll back " + item.environment + " from deployment #" + item.id + " to #" + item.previous_id + "?" :
          label + " deployment #" + item.id + " on " + item.environment + " (run #" + item.run_id + ", " + item.sha + ")?";
        const action = button(label, () => submit(prompt, "/" + item.id + "/" + key, {}), cls);
        action.setAttribute("aria-label", label + " · " + item.environment + " #" + item.id);
        actions.append(action);
      };
      control("approve", "Approve", "primary");
      control("reject", "Reject", "cancel");
      control("rollback", "Roll back to #" + item.previous_id);
      const state = {pending: "approval", success: "deployed"}[item.status] || item.status;
      list.append(el("li", {class: "deployment"},
        el("div", {}, el("div", {class: "row"},
          badge(state), el("strong", {}, "#" + item.id + " · " + item.environment),
          item.rollback_of ? "Rollback of #" + item.rollback_of : null),
        source(item), timestamp(item.created),
        item.reconciled ? el("div", {class: "refs"}, "Outcome confirmed", timestamp(item.reconciled)) : null),
      actions));
    }
    if (!deployments.length) list.append(el("li", {class: "empty"},
      pages.length ? "No older deployments." : "No deployments yet."));
    page.textContent = "Page " + (pages.length + 1);
    lastID = deployments.at(-1)?.id;
    newer.hidden = !pages.length;
    older.hidden = deployments.length < 50;
    paging.hidden = newer.hidden && older.hidden;
    const history = el("div", {class: "row heading spread"}, el("h2", {}, "Deployment history"), paging);
    content.replaceChildren(cards, history, list);
  }

  function source(item, full = false) {
    return el("div", {class: "refs"},
      el("a", {href: runPath(repo, item.run_id)}, "Run #" + item.run_id), item.ref,
      el("span", {class: "mono", title: item.sha}, full ? item.sha : item.sha.slice(0, 8)));
  }

  async function load(keepMessage = false, background = false, cursors = pages) {
    if (signal.aborted || busy) return;
    clearTimeout(timer);
    const ticket = ++revision;
    if (!background) lock(true);
    if (!keepMessage) {
      notice.textContent = "";
      message.textContent = "";
    }
    try {
      const suffix = cursors.length ? "?before=" + cursors.at(-1) : "";
      const data = await api(path + suffix);
      if (ticket !== revision) return;
      const key = JSON.stringify(data);
      if (key !== snapshot || cursors !== pages) {
        pages = cursors;
        draw(data);
        snapshot = key;
      }
      if (data.deployments.some(d => ["pending", "running"].includes(d.status))) {
        timer = setTimeout(() => load(true, true), 5000);
      }
    } catch (error) {
      if (ticket === revision) report(error);
    } finally {
      if (!background) lock(false);
    }
  }

  async function init() {
    lock(true);
    let hint = "";
    try {
      if (repo.write && /^\d+$/.test(runID)) {
        const run = await api(endpoint(repo) + "/" + runID);
        if (deployable(run)) candidate = run;
        else hint = "Only successful full branch runs can be deployed.";
      }
    } catch (error) {
      report(error);
    }
    message.textContent = hint;
    lock(false);
    load(true);
  }
  init();
}

function showSetup(existing) {
  const signal = session.signal;
  document.title = "Add repository · ZipCI";
  const progress = el("span", {class: "muted"});
  const title = el("h2", {id: "setup-heading", tabindex: "-1"});
  const panel = el("fieldset", {"aria-labelledby": title.id});
  const issue = el("div", {role: "alert"});
  const status = el("span", {role: "status"});
  const form = el("form", {class: "card setup"}, progress, title, panel, status, issue);
  const close = existing ? el("a", {href: "/"}, "Back to runs") : null;
  main.replaceChildren(el("div", {class: "row spread"}, el("h1", {}, "Add repository"), close), form);

  async function perform(task) {
    if (signal.aborted || panel.disabled) return;
    panel.disabled = true;
    issue.textContent = "";
    status.textContent = "Working…";
    try {
      await task();
    } catch (error) {
      if (!signal.aborted) issue.textContent = error.message;
    } finally {
      panel.disabled = false;
      status.textContent = "";
    }
  }

  function step(number, heading, submit, ...nodes) {
    progress.textContent = "Step " + number + " of 4";
    title.textContent = heading;
    panel.replaceChildren(...nodes.filter(node => node != null));
    form.onsubmit = event => {
      event.preventDefault();
      if (submit) perform(submit);
    };
    title.focus();
  }
  const action = text => el("button", {type: "submit", class: "primary"}, text);
  const back = page => button("Back to repositories", () => perform(() => choose(page)));

  async function begin() {
    const setup = await api("/api/setup");
    if (setup.connected) return choose(1);
    const input = el("input", {id: "github-token", required: "", type: "password", autocomplete: "off"});
    step(1, "Connect GitHub", async () => {
      const token = input.value.trim();
      input.value = "";
      await api("/api/setup", {token});
      step(2, "Choose a repository", () => choose(1), action("Load repositories"));
      await choose(1);
    }, el("p", {}, "Restrict the token to the repositories you want ZipCI to build. Grant read access to metadata and contents and write access to commit statuses."),
    el("label", {for: input.id}, "Fine-grained GitHub access token"), input, action("Connect GitHub"));
  }

  async function choose(page) {
    const {repos, more} = await api("/api/setup/repos?page=" + page);
    const list = el("select", {id: "source", required: ""},
      el("option", {value: ""}, "Select a repository"),
      ...repos.map((repo, i) => el("option", {value: i}, repo.repo + " · " + repo.branch)));
    const pagination = el("div", {class: "row"},
      page > 1 ? button("Previous", () => perform(() => choose(page - 1))) : null,
      "Page " + page, more ? button("Next", () => perform(() => choose(page + 1))) : null);
    step(2, "Choose a repository", () => preview(repos[Number(list.value)], page),
      el("p", {}, "Preview the pipeline on the default branch. This does not start a build or deployment."),
      repos.length ? el("label", {for: list.id}, "Repository and branch") : "No repositories found. Check the token’s repository access.",
      repos.length ? list : null, page > 1 || more ? pagination : null,
      repos.length ? action("Preview pipeline") : button("Refresh", () => perform(() => choose(page))));
  }

  async function preview({repo, branch}, page) {
    const {pipeline, source, digest} = await api("/api/setup/preview", {repo, branch});
    const alias = el("input", {id: "alias", required: "", maxlength: 64, pattern: "[A-Za-z0-9_\\-]+",
      title: "Use up to 64 letters, numbers, underscores or hyphens.", autocomplete: "off"});
    alias.value = repo.replace(/[^A-Za-z0-9_-]/g, "-").slice(0, 64);
    const trust = el("input", {type: "checkbox", required: "", id: "trust"});
    step(3, "Review " + repo + " · " + branch, async () => {
      const result = await api("/api/setup/approve", {alias: alias.value, repo, branch, digest});
      finish(repo, result);
    }, el("strong", {}, source),
    el("pre", {class: "output", tabindex: "0", "aria-label": "Pipeline preview"}, pipeline),
    el("small", {class: "mono muted"}, "Preview digest " + digest),
    el("label", {for: alias.id}, "Repository alias"), alias, el("small", {class: "muted"}, alias.title),
    el("label", {class: "trust", for: trust.id}, trust, "I trust this pipeline and future pushes to this branch to run code on my worker."),
    el("div", {class: "row spread"}, back(page), action("Approve and add repository")));
  }

  function finish(repo, {webhook, secret, alias}) {
    const url = el("input", {class: "mono", readonly: "", id: "webhook"});
    url.value = webhook;
    const field = el("input", {type: "password", class: "mono", id: "webhook-secret", readonly: "", autocomplete: "off"});
    field.value = secret;
    const reveal = button("Show secret", () => {
      field.type = field.type === "password" ? "text" : "password";
      reveal.textContent = field.type === "password" ? "Show secret" : "Hide secret";
    });
    const clear = () => { field.value = ""; };
    window.addEventListener("pagehide", clear, {once: true, signal});
    signal.addEventListener("abort", clear, {once: true});
    history.replaceState(null, "", historyPath(alias));
    step(4, "Add the webhook in GitHub", null,
      el("p", {}, "In " + repo + ", open Settings → Webhooks → Add webhook. Copy the payload URL and secret below. The secret is shown only once."),
      el("label", {for: url.id}, "Payload URL"), url,
      webhook.startsWith("https://") ? null : "Expose this path through an HTTPS reverse proxy. Prefix it with your public HTTPS origin in GitHub.",
      el("label", {for: field.id}, "Webhook secret"), el("div", {class: "row"}, field, reveal),
      el("p", {}, "Set the content type to application/json. Select just the push event, leave Active checked and click Add webhook."),
      el("a", {class: "button primary", href: historyPath(alias)}, "Open runs"));
  }

  step(1, "Connect GitHub", begin, action("Check connection"));
  perform(begin);
}

start().catch(report);
