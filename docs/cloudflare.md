# Publish the log viewer through Cloudflare

Use one [Cloudflare Tunnel](https://developers.cloudflare.com/tunnel/get-started/) to reach services on the host. The connector opens an outbound connection. You can keep inbound ports closed. No Worker is required.

| Hostname | Service on the host | Who gets in |
| --- | --- | --- |
| `ci.example.org` | ZipCI viewer on `127.0.0.1:18744` | GitHub users with repository grants, optionally behind Access |
| `app.example.org` | Your app on `127.0.0.1:3000` | Public, subject to your app's own controls |
| Everything else | HTTP 404 | No matching service |

Keep the operator console, dispatch and deployment endpoints private. For [GitHub webhook delivery](github-integration.md#connect-events), use a separate endpoint limited to signed POST requests for the intended repositories. GitHub cannot complete interactive browser login.

## Start the viewer

Run the viewer as the service user with access to the existing repository state. Register a GitHub OAuth app with callback `https://ci.example.org/auth/github/callback`. Replace the hostname, client ID, user ID and paths below. Keep the config and secret files private to the service user (mode 0600).

```toml
listen = "127.0.0.1:18744"
public_url = "https://ci.example.org"
dispatch = false

[repos]
app = "/etc/zipci/app.toml"

[github]
client_id = "YOUR_OAUTH_CLIENT_ID"
secret_file = "/etc/zipci/oauth.secret"

[[github.users]]
id = 123456
read = ["app"]
```

```sh
zipci server start --config /etc/zipci/viewer.toml --viewer-only
```

Check `http://127.0.0.1:18744/auth/providers` from the connector's network namespace. Expect GitHub enabled and token login disabled. The viewer must start successfully before publishing. Use a fixed loopback port. In containers, share the viewer's network namespace with the connector.

Keep Cloudflare's [X-Forwarded-Proto](https://developers.cloudflare.com/fundamentals/reference/http-headers/#x-forwarded-proto) header intact. The read-only viewer requires a single `https` value on forwarded requests and sends a one-year HSTS policy for that hostname. A proxy in front of the viewer must overwrite client-supplied scheme headers. Direct loopback probes can omit both `X-Forwarded-Proto` and `CF-Ray`.

## Connect an existing tunnel

Run setup as the viewer user, on a host where the connector can reach the same loopback ports. Check **every replica** of a shared tunnel. A route to `127.0.0.1:18744` goes to that port on whichever connector receives the request. Use a separate tunnel if replicas serve different applications.

Set `CF_ACCOUNT_ID` and `CF_ZONE_ID` to the Cloudflare IDs. Put a scoped Cloudflare API token in `/etc/zipci/cloudflare.token`, owned by the viewer user, mode 0600. A connector token only runs a connector. Setup needs API permissions for the following operations.

| Scope | Permissions |
| --- | --- |
| Account | Cloudflare Tunnel Write |
| Target zone | Zone Read and DNS Write |
| Optional `--access-email` | Access Apps and Policies Write, plus Access Organizations Read |

Use the [narrow organization read permission](https://developers.cloudflare.com/fundamentals/api/reference/permissions/) where available. Some tokens expose the [organization lookup](https://developers.cloudflare.com/api/zero-trust/organization/methods/get/) under the combined organization, identity provider and group read permission.

The CLI uses `curl` and reads the API token from the file. Keep that file outside repositories, job environments and images. For read-only previews you can use the corresponding read permissions.

For a remotely managed tunnel called `homelab`, run this command after starting the viewer. You can also use its UUID. Add `--dry-run --json` to preview changes using only API reads.

```sh
zipci server cloudflare setup --config /etc/zipci/viewer.toml \
  --account "$CF_ACCOUNT_ID" --zone "$CF_ZONE_ID" \
  --api-token-file /etc/zipci/cloudflare.token --tunnel homelab
```

ZipCI checks the zone, tunnel and DNS, merges the requested routes before the existing catch-all, verifies the result, then creates missing proxied CNAMEs. It reuses matching routes and records. An unknown tunnel, conflicting record, overlapping wildcard or path rule stops setup. Keep existing connectors running. Check for Worker routes on the same hosts separately.

* Add `--public-app app.example.org=127.0.0.1:3000` for an explicitly public app in the same zone. Repeat the flag for additional apps. Inspect each destination first. The viewer's GitHub and Access protections apply only to the viewer.
* Add `--access-email alice@example.org` to create a self-hosted Access app and a reusable Allow policy for the viewer. Repeat for more people. Configure a [Zero Trust identity provider](https://developers.cloudflare.com/cloudflare-one/integrations/identity-providers/) first. The connector also checks the application's audience. GitHub sign-in still controls repository access.
* For an existing Access app, supply `--access-team SLUG --access-aud AUD` instead. Keep its existing policy. ZipCI never edits a shared policy. An email list that differs from one ZipCI already provisioned stops setup.
* For an existing **locally managed** tunnel, include `--local-config /etc/cloudflared/config.yml` alongside `--tunnel`. Use an owned YAML file with a tunnel UUID, block-style ingress list, final catch-all and writable parent directory. ZipCI validates with the installed `cloudflared`, saves a private backup, and atomically inserts new rules while preserving the original text. Existing local rules must already match. Restart each connector that uses the file to pick up new rules. Setup leaves running services alone.

If the local catch-all forwards requests to another service, ZipCI stages the new rules and defers missing DNS records. Reload the updated file on every connector, verify the routes, then repeat setup with `--confirm-reloaded`. This flag requires an unchanged local configuration. A catch-all that returns a fixed HTTP status can publish DNS immediately.

## Start a new tunnel

Use `--create` to create a remotely managed tunnel or reuse an exact name. Include `--run` to start the installed connector in the foreground on the viewer host. This command can run under a supervisor. It obtains a connector token from Cloudflare and passes it to the child process through `TUNNEL_TOKEN`. Use a dedicated service account.

```sh
zipci server cloudflare setup --config /etc/zipci/viewer.toml \
  --account "$CF_ACCOUNT_ID" --zone "$CF_ZONE_ID" \
  --api-token-file /etc/zipci/cloudflare.token --create zipci-home \
  --access-email alice@example.org --run
```

Omit `--run` if you manage the connector separately. The route becomes usable when the connector and viewer are running. The CLI verifies configuration. Follow [Verify the route](#verify-the-route) to check browser access.

### Recovery and concurrent edits

Cloudflare [replaces the full tunnel configuration](https://developers.cloudflare.com/api/tunnels/config/methods/update/). ZipCI rechecks the version immediately before updating and reads back the result. Avoid simultaneous dashboard or Terraform edits because the API cannot make that check and write atomic.

Before applying, save the existing viewer route and its origin settings. An interrupted run may leave resources in place. Inspect `--dry-run --json` and rerun after resolving the error.

1. To roll back, remove only the DNS records and ingress rules created by this invocation. For an existing remote viewer route, restore its previous Access settings and preserve other changes made since setup.
2. For a local tunnel, review the backup at the path printed by setup. Restore its contents if no other edits have been made, or merge the previous rules back by hand. Restart each connector.
3. Confirm the new route is no longer in use before removing a new Access app or policy. Keep shared tunnels and policies intact.

## Generate a plan offline

Create or select a tunnel in Cloudflare and run its connector on the host. Keep the connector token in your service's secret store. Set `TUNNEL_ID` to the tunnel UUID. Run the planner as the viewer user.

```sh
zipci server cloudflare plan --config /etc/zipci/viewer.toml \
  --tunnel "$TUNNEL_ID" --validate --json > plan.json
```

The offline `plan` command reads only the server config and makes no account changes. Optional `--validate` runs the installed `cloudflared` ingress validator. It cannot verify DNS, Access policies, application credentials or service health.

* Review `config.ingress` and add the viewer's published application route in Cloudflare. For an existing tunnel, preserve other routes and origin settings. Place specific hosts before overlapping wildcard rules and keep one final catch-all.
* Review `dns` for the expected proxied CNAME records. The dashboard may create these when you add a route. Check for an existing record or Worker on the same hostname before switching traffic.
* Compare `oauth_callback` with the GitHub OAuth app setting. Set the [dispatch server's public URL](server.md#enable-github-links-and-sign-in) to the viewer origin for GitHub run links.

To include a **public** app, add `--public-app app.example.org=127.0.0.1:3000` to the plan command. Repeat for more apps. Confirm what actually listens on every port before publishing. These routes get no viewer authentication or Access validation. Never use this option for an operator console or other private service.

### Require Cloudflare Access

Before publishing a restricted viewer, create a [self-hosted Access application](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/) covering the entire viewer hostname. Attach an Allow policy for your team. Set `ACCESS_TEAM` to the team slug and `ACCESS_AUD` to that application's audience tag.

```sh
zipci server cloudflare plan --config /etc/zipci/viewer.toml \
  --tunnel "$TUNNEL_ID" --access-team "$ACCESS_TEAM" --access-aud "$ACCESS_AUD" \
  --validate --json > restricted-plan.json
```

Apply the viewer route's [Access validation settings](https://developers.cloudflare.com/tunnel/reference/origin-parameters/#access) as well as the hostname and service. The connector checks the Access token before forwarding. GitHub sign-in and ZipCI repository grants still apply. An identity header alone never authorizes log access.

## Use a locally managed tunnel

Omit `--json` for [cloudflared YAML](https://developers.cloudflare.com/tunnel/features/locally-managed-tunnels/configuration-file/). With `--tunnel`, the file assumes existing credentials at `/etc/cloudflared/UUID.json`. Without it, you get ingress rules only. Include the same Access flags if required.

```sh
zipci server cloudflare plan --config /etc/zipci/viewer.toml \
  --tunnel "$TUNNEL_ID" --validate > proposed.yml
cloudflared tunnel --config proposed.yml ingress rule https://ci.example.org/runs/app/1
cloudflared tunnel --config proposed.yml ingress rule https://unmatched.example.org/
```

Review and merge the rules into the active config, configure the proxied DNS record and restart the connector. Keep the previous config and DNS values for rollback.

## Verify the route

Open a real GitHub run link in a fresh browser. Check that an allowed user returns to the selected job after login and can follow its logs. Verify a denied user cannot read the same logs. If Access is enabled, verify its denial before GitHub sign-in. Keep authenticated responses out of cache. To roll back, restore the previous route and DNS, then recheck the run link before removing any Access policy.
