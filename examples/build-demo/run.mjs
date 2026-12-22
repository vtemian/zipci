import {readFileSync, writeFileSync} from "node:fs";
import {join} from "node:path";
import {html, css, test, bundle} from "./build.mjs";

const source = name => readFileSync(new URL(name, import.meta.url), "utf8");
const read = path => readFileSync(join(process.env.ZIPCI_DEPS, path), "utf8");
const write = (name, data) => writeFileSync(join(process.env.ZIPCI_OUT, name), data);

switch (process.argv[2]) {
  case "html":
    write("page.html", html(source("index.md")));
    break;
  case "css":
    write("style.css", css(source("theme.css")));
    break;
  case "test": {
    const {markup, style} = test(read("html/page.html"), read("css/style.css"));
    write("page.html", markup);
    write("style.css", style);
    break;
  }
  case "bundle":
    write("index.html", bundle({markup: read("test/page.html"), style: read("test/style.css")}));
    break;
  default:
    throw Error("Expected html, css, test or bundle");
}
