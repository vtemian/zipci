"use strict";
(() => {
  const scenario = new URLSearchParams(location.search).get("test");
  const $ = sel => document.querySelector(sel);
  const check = (val, msg) => { if (!val) throw Error(msg); };
  const tick = () => new Promise(resolve => setTimeout(resolve, 10));
  const ok = data => Response.json(data);
  const denied = () => new Response(null, {status: 401});
  let signed = scenario !== "auth";
  let issue = "";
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
    if (path === "/api/repos") return ok({repos: []});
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
    } else throw Error("unknown scenario");
    check(!issue, issue);
    check(document.body.scrollWidth <= innerWidth, "horizontal overflow");
    document.body.dataset.test = "passed";
  }
  window.addEventListener("load", () => test().catch(error => {
    document.body.textContent = String(error) + "\n" + error.stack;
  }));
})();
