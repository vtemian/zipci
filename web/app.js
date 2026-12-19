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
  const {repos} = await api("/api/repos");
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
  nav.replaceChildren(logout);
  main.replaceChildren(el("h1", {}, "Runs"));
  if (!repos.length) {
    main.append(el("p", {}, "No repositories are available to this account."));
    return;
  }
  const picker = el("select", {"aria-label": "Repository"},
    ...repos.map(repo => el("option", {value: repo.alias}, repo.repo)));
  const repo = repos.find(r => r.alias === query.get("repo")) || repos[0];
  picker.value = repo.alias;
  picker.onchange = () => location.assign(historyPath(picker.value));
  nav.prepend(picker);
  showHistory(repo);
}

const historyPath = alias => "/?repo=" + encodeURIComponent(alias);
const runPath = (repo, id) => `/runs/${encodeURIComponent(repo.alias)}/${id}`;
const endpoint = repo => `/api/repos/${encodeURIComponent(repo.alias)}/runs`;
const states = {
  success: ["Passed", "✓"], failure: ["Failed", "×"], error: ["Error", "!"],
  cancelled: ["Cancelled", "−"], cancelling: ["Cancelling", "…"], stale: ["Stale", "−"],
  running: ["Running", "▶"], queued: ["Queued", "◷"]
};

function badge(state) {
  const [text, icon] = states[state] || [state, "·"];
  return el("span", {class: "badge", "data-state": state},
    el("span", {"aria-hidden": "true"}, icon), text);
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
  return duration(Math.round(((run.finished || Date.now() / 1000) - run.started) * 1000));
}

function timestamp(seconds) {
  const d = new Date(seconds * 1000);
  return el("time", {datetime: d.toISOString(), title: d.toLocaleString()},
    d.toLocaleString(undefined, {dateStyle: "medium", timeStyle: "short"}));
}

function refs(repo, run) {
  const url = "https://github.com/" + repo.repo.split("/").map(encodeURIComponent).join("/");
  const {sha, review} = run.target;
  const target = review ? el("a", {href: url + "/pull/" + review.number}, "PR #" + review.number) :
    el("a", {href: url + "/tree/" + encodeURIComponent(repo.branch)}, repo.branch);
  return el("div", {class: "refs"}, target,
    el("a", {href: url + "/commit/" + encodeURIComponent(sha), class: "mono", title: sha}, sha.slice(0, 8)),
    run.attempt > 1 ? el("span", {}, "Attempt " + run.attempt) : null);
}

function showHistory(repo) {
  document.title = repo.repo + " · Runs · ZipCI";
  const search = el("input", {type: "search", placeholder: "Search loaded runs", "aria-label": "Search loaded runs"});
  const filter = el("select", {"aria-label": "Filter by status"}, el("option", {value: ""}, "All statuses"),
    ...Object.entries(states).map(([key, [label]]) => el("option", {value: key}, label)));
  const refresh = button("Refresh", () => load(false));
  const more = button("Load older runs", () => load(true));
  const list = el("ol", {class: "card runs", "aria-label": "Run history"});
  const count = el("span", {role: "status", class: "muted"}, "Loading…");
  let runs = [];
  function render() {
    const term = search.value.toLowerCase().trim();
    const matches = runs.filter(r => {
      const pr = r.target.review?.number;
      const fields = [r.title, "#" + r.id, r.target.sha, pr ? "PR #" + pr : repo.branch];
      return (!filter.value || r.phase === filter.value) && fields.join(" ").toLowerCase().includes(term);
    });
    count.textContent = matches.length === runs.length ? runs.length + " loaded" :
      matches.length + " of " + runs.length;
    list.replaceChildren(...matches.map(run => el("li", {class: "run"},
      badge(run.phase),
      el("div", {},
        el("a", {href: runPath(repo, run.id), class: "run-link"},
          el("span", {class: "mono"}, "#" + run.id), " ", run.title || "Untitled run"),
        refs(repo, run)),
      el("span", {class: "duration", title: "Run duration"}, elapsed(run)),
      timestamp(run.created))));
    if (!matches.length) list.append(el("li", {class: "empty"},
      runs.length ? "No loaded runs match these filters." : "This repository has no runs yet."));
  }
  async function load(append) {
    notice.textContent = "";
    refresh.disabled = more.disabled = true;
    try {
      const suffix = append ? "?before=" + runs.at(-1).id : "";
      const result = await api(endpoint(repo) + suffix);
      runs = append ? runs.concat(result.runs) : result.runs;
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
    el("div", {class: "row spread"}, el("h1", {}, "Runs"), refresh),
    el("div", {class: "filters row"}, search, filter, count), list,
    el("div", {class: "center"}, more));
  load(false);
}

start().catch(report);
