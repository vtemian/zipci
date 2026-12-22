# Build a static site

The [interactive demo](https://ci.sisif.ai/about) runs these same four functions in your browser.
The HTML and CSS jobs read independent inputs. The test job checks their outputs.
Only a passing build reaches the bundle job, which produces a standalone `index.html`.

From the repository root, use Node.js 18 or later to test the build and
[configure a ZipCI worker](../../docs/install.md) with Node.js to run the full pipeline.

```sh
node --test examples/build-demo/build.test.mjs
zipci client run --connection NAME --pipeline examples/build-demo/zipci.toml --jobs 2 --artifacts results
```

Open `results/bundle/index.html`. Change the accent color in `theme.css` and commit it.
Rerun with a fresh artifact directory. The HTML job can reuse its previous output.
To see the test fail, remove the first heading from `index.md` before committing a new revision.
