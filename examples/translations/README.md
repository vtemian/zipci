# Check translations

The ZipCI landing page runs these checks locally in your browser. The pipeline
runs the same functions on a worker with Node.js 18 or later. Each language
gets an independent validation job. If both pass, a third job compares the keys
and named placeholders, including repeated placeholders.

From the root of this checkout, try the checks locally.

```sh
node --test examples/translations/checks.test.mjs
node examples/translations/run.mjs en.json es.json
```

With a [configured worker](../../docs/install.md) that includes Node.js, run
the committed version of the files.

```sh
zipci client run --connection NAME --pipeline examples/translations/zipci.toml --jobs 2
```

Remove `{name}` from the Spanish greeting, commit the change on a test branch
and rerun. The English check can reuse its result. Both languages still parse,
but the comparison fails. Restore the placeholder and run again after committing.
