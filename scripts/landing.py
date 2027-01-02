"""Export the public ZipCI site into a new directory without the server console."""

import argparse
import hashlib
from pathlib import Path
import shutil


ROOT = Path(__file__).resolve().parents[1]
ASSETS = (
    "web/landing.css",
    "web/landing.js",
    "web/stack.svg",
    "examples/build-demo/build.mjs",
    "examples/build-demo/pipeline.mjs",
    ".github/mark.svg",
    ".github/console.png",
    "site/_headers",
    "site/_redirects",
)

HEAD = """  <link rel="icon" href="/mark.svg" type="image/svg+xml">
  <link rel="canonical" href="https://tryzipci.com/">
  <meta property="og:url" content="https://tryzipci.com/">
  <meta property="og:type" content="website">
  <meta property="og:title" content="ZipCI · CI for coding agents">
  <meta property="og:description" content="Verify faster with parallel tests and cached results. Your agent can install and configure ZipCI.">
  <meta property="og:image" content="https://tryzipci.com/console.png">
  <meta property="og:image:alt" content="ZipCI catches a missing translation placeholder in a sample build">
  <meta name="twitter:card" content="summary_large_image">
"""


def export(destination):
    page = (ROOT / "web/landing.html").read_text(encoding="utf-8")
    console = 'href="/?signin=1">Open console'
    if page.count(console) != 2 or page.count("</head>") != 1:
        raise ValueError("Check the landing page header and console links before publishing")
    page = page.replace(console, 'href="#get-started">Install ZipCI')
    page = page.replace("</head>", HEAD + "</head>")

    # Never deploy leftover files or the account-specific console in web/index.html.
    destination.mkdir()
    for asset in ASSETS:
        target = destination / Path(asset).name
        shutil.copyfile(ROOT / asset, target)
        if target.name in ("landing.js", "landing.css"):
            version = hashlib.sha256(target.read_bytes()).hexdigest()[:12]
            page = page.replace(f'"/{target.name}"', f'"/{target.name}?v={version}"')
    (destination / "index.html").write_text(page, encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    export(parser.parse_args().destination)
