import {readFileSync} from "node:fs";
import {catalog, compare} from "./checks.mjs";

const inputs = process.argv.slice(2).map(file => catalog(readFileSync(new URL(file, import.meta.url), "utf8")));
if (inputs.length === 2) compare(...inputs);
else if (inputs.length !== 1) throw new Error("Provide one or two translation files.");
