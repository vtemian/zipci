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

## Plan a remotely managed tunnel

Create or select a tunnel in Cloudflare and run its connector on the host. Keep the connector token in your service's secret store. Set `TUNNEL_ID` to the tunnel UUID. Run the planner as the viewer user.

```sh
zipci server cloudflare plan --config /etc/zipci/viewer.toml \
  --tunnel "$TUNNEL_ID" --validate --json > plan.json
```

The planner reads only the server config and makes no account changes. Optional `--validate` runs the installed `cloudflared` ingress validator. It cannot verify DNS, Access policies, application credentials or service health.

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
