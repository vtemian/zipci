# Publish the ZipCI landing page

The public site shares its demo with the self-hosted server. It serves static
files and never needs access to a worker, GitHub credentials or the console.

From a clean checkout of the reviewed revision, create a fresh directory.

```sh
out=$(mktemp -d)
python3 scripts/landing.py "$out/public"
python3 tests/test_console.py Console.test_public_site
git rev-parse HEAD
echo "$out/public"
```

In Cloudflare Workers & Pages, open the `zipci` Worker.
Create a new deployment with the contents of `public`,
including `_headers` and `_redirects`. Check the file list before deploying.
The `web/` directory contains the separate sign-in application.

Keep the custom domain `tryzipci.com` under **Settings → Domains & Routes**.
Check the page with a query string, run the demo twice and confirm all four
jobs hit the cache on the second run. Check that `/about` redirects to `/`,
`/app.js` returns 404 and the HTML response includes the content security
policy. Use **Deployments** to roll back to the previous version if needed.
