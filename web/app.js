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
  if (!repos.length) main.append(el("p", {}, "No repositories are available to this account."));
}

start().catch(report);
