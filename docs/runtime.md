# Runtime snapshots

Run `zipci server setup` once on a dedicated x86-64 Ubuntu KVM worker. From the project root on your client, use your SSH alias in place of `ci`.

```sh
zipci client onboard --host ci --verify
```

ZipCI detects tools from the pipeline, workflow and committed filenames. It requests a matching profile from the worker over SSH. A worker account can reuse a matching prebuilt profile without sudo. It checks every parent directory, the sealed files, the fixed disk link and the full snapshot fingerprint with `zipci doctor --server`. A missing profile requires a build. The packaged worker uses noninteractive sudo for that step. An invalid profile stops onboarding. Verification exercises a built-in example. Review the generated pipeline before running project code.

Use `zipci client onboard --host ci --dry-run --json` to inspect the tools and resolved versions locally. The preview checks the tool catalog and lockfile paths and sizes. The worker validates the contents and availability of dependencies during provisioning. Use `--no-provision` for the default minimal guest. To warm a toolchain ahead of time, run this optional command on the worker.

```sh
zipci server environment --tools python,node@22,postgres,redis --json
```

## Available runtimes

| Tool | Versions | In the guest |
| --- | --- | --- |
| Python | 3.12 | `python`, `pip` and a writable virtual environment at `/opt/venv` |
| Node.js | 18.20.8, 20.19.5, **22.23.4**, 24.11.1 | `node`, bundled `npm` and `npx` |
| uv | **0.8.22**, 0.9.9, 0.10.2 | Includes Python. Use `uv pip install` in the active environment |
| Rust | 1.91 | `rustc` and `cargo` |
| Go | 1.22 | `go` and `gofmt` |
| PostgreSQL | 16 | `127.0.0.1:5432`, user and database `postgres`, local trust authentication |
| Redis | 7 | `127.0.0.1:6379`, no password |

Bold versions are defaults. A numeric prefix must identify one available version. One profile serves the entire pipeline. Use a reviewed custom snapshot for conflicting versions, custom database initialization or other system packages.

## Public dependencies

Opt in only after checking that the committed lockfiles contain public dependencies and no credentials. The worker receives the supported files from Git, including nested projects. Package names and versions go to public registries. A dry run lists file hashes.

```sh
zipci client onboard --host ci --dependencies --verify
```

Keep the installation step in your pipeline. ZipCI places verified archives on the guest disk. Package installation and any build scripts run in the VM. The guest has loopback networking only.

| Committed input | Requirements | Example job step |
| --- | --- | --- |
| `package-lock.json` | npm v2 or v3 lock format, registry.npmjs.org tarballs with SHA-512 integrity | `npm ci` |
| `requirements*.txt` | Every package and transitive dependency uses `name==version --hash=sha256:…` and has a matching Python 3.12 Linux x86-64 or universal wheel | `python -m pip install -r requirements.txt` |
| `Cargo.lock` | crates.io checksums, worker Python 3.11+ | `cargo test --locked --offline` |
| `go.sum` | Public Go proxy modules with h1 checksums for required archives and go.mod files | `go test ./...` |

The guest uses a local npm mirror, a wheel directory, vendored crates and a file-based Go module proxy. No private registries, unpinned requirements, package URLs, Git dependencies or source distributions. Detection of `uv.lock`, pnpm or Yarn files selects a runtime only. Incomplete dependency sets can still fail when a job runs. Use a custom snapshot for unsupported installers.

A request allows 64 lockfiles within 8 MiB of JSON, up to 2,048 archives, 128 MiB per archive and 512 MiB total. Rerun onboarding when tool selection or lockfiles change.

## Trust and cache boundaries

Use trusted repositories and operators on a dedicated worker. Do not grant sudo or access to the worker to untrusted pull requests. The builder restricts tools, registry origins and versions. It uses signed Ubuntu Noble package indexes in an isolated APT directory and pinned release hashes for Node and uv. Ubuntu package patches follow the signed archive on the first build. The profile records the actual package filenames and digests in `bundle/inputs.json`. Independent cold builds may resolve different patches or produce different snapshot bytes.

The runtime includes the worker’s ZipCI executable as its guest agent. Its SHA-256 digest participates in the layer key, so a worker upgrade selects a fresh layer. Previously created profiles stay on disk and remain selectable with `--profile`. For a dynamically linked worker, the signed Ubuntu Noble guest packages must provide compatible libraries. Use the static worker build if the guest cannot load the program.

`/srv/zipci/runtime-cache` stores reusable toolchain layers and verified public package archives. A changed lockfile reuses the toolchain layer and unchanged archives. `/srv/zipci/environments` holds complete profiles by normalized tools, recipe, base inputs and lockfile contents. An exact hit verifies the existing profile and skips VM creation. These worker caches are shared within the worker trust boundary. Keep private or mutually untrusted projects on separate workers with separate client cache scopes.

The builder stages files under a non-root identity. The final disk and snapshot files are root-owned and read-only. Keep the disk at its original path and all parent directories protected. Never edit a live profile in place. Allow several GiB of free space per profile plus temporary build space. This builder has no automatic eviction. If a build stops before publishing its bundle, the next build can remove an empty staging directory or the sealed, root-owned disk and input record left there. Unexpected files or links require operator inspection.

Each cold job restores an isolated VM with two vCPUs and 2 GiB of memory. Writes to temporary storage, virtual environments and service data disappear with the VM. A deterministic job-result cache hit skips restoration entirely.

## Verify onboarding on a test worker

From a source checkout with the matching CLI in your PATH, run the disposable smoke test against an authorized worker.

```sh
python3 scripts/onboard-smoke.py --host ci
```

This creates a temporary Git repository, converts a four-toolchain GitHub workflow, checks the converted jobs and dependencies, verifies cache reuse and runs the projects in fresh microVMs. The web job installs a pinned Python wheel and npm package, checks PostgreSQL, runs Node and verifies Redis isolation. The other job compiles Rust and Go programs with pinned dependencies and independently checks Redis. The worker must be able to download the public packages and use Python 3.11 or later for Cargo.lock. The worker retains the environment and downloads. The client removes the temporary project, connections and result cache on exit. Use `--preview` for a local check without SSH.

## Refresh local environments on every run

A trusted local runner can select an environment at the exact commit before it
looks up cached task results. Choose one mode in the worker command.

```sh
zipci run --repo /srv/git/project --rev HEAD --provision tools
zipci run --repo /srv/git/project --rev HEAD --provision dependencies
zipci run --repo /srv/git/project --rev HEAD --provision unix:/run/zipci-project.sock
```

- `tools` resolves the committed environment and supported version files
  against the stock catalog above. It leaves project installation to the tasks.
- `dependencies` additionally opts in to baking the supported public locks
  described above. A missing lock or unsupported pin fails the run.
- A Unix socket lets an operator supply a different catalog, browser, services
  or named profiles. Only the runner chooses the endpoint. Keep it private to
  the worker. Never expose it to guests.

These modes require a committed workflow. They cannot be combined with
`--pipeline`, manual profiles, a worker pool or a remote connection.
Checks and plans never provision. A failed provision stops the run before jobs
start. The runner never falls back to a previous environment.

### Configure a site recipe

[environment_pool.py](../scripts/environment_pool.py) is an optional Linux
provider for Python 3.11+. Install the helper, configuration, recipe and empty
pool under trusted, operator-owned paths. Give the worker traverse access to
the pool and read access to published snapshots only. Use one socket per
trusted repository. For example, save this configuration outside the recipe.

```json
{
  "repo": "/srv/git/project",
  "reader": "zipci",
  "pool": "/srv/zipci/project-pool",
  "recipe": "/opt/zipci/project-recipe",
  "inputs": [".python-version", "requirements*.txt", "requirements/*", "package*.json", "*/package*.json"],
  "versions": {"python": ["3.12", "3.13"], "node": ["22.23.4"]},
  "profiles": ["default", "browser"]
}
```

Use a systemd socket with `ListenStream=/run/zipci-project.sock`, `Accept=yes`,
`SocketGroup=zipci` and `SocketMode=0660`. Set the matching template service's
`StandardInput=socket`, `StandardOutput=socket` and `StandardError=journal`.
Run `/usr/bin/python3 -IB /opt/zipci/environment_pool.py /etc/zipci/project.json`.
Set a service timeout long enough for a cold build. The CLI allows one hour.

The runner sends one JSON object with `schema` 1, `commit` and `environment`,
then closes its write side. The provider checks the tracked HEAD and reads
matching regular blobs through the unprivileged reader. Input patterns use
Python fnmatch, where * also matches slashes. The limit is 256 files and
32 MiB total. The recursive Git tree listing is also capped at 32 MiB.
Send requests within ten seconds. Include all transitive locks, constraints and version files.
The key covers these files, declared versions, profile names and every recipe
file. Pin external tools and base images by digest in the recipe directory.

On a miss the helper runs the operator's executable `recipe/build OUTPUT`.
The directory contains `request.json` and the selected files under `source/`.
Treat them as untrusted data. Validate required inputs, pin consistency and
download integrity. Isolate package installation. Never run repository code
on the host. Create sealed `guest/NAME/profile.toml` bundles in place, verify
each with `zipci server doctor`, and exit successfully only after all pass.
The first profile is the default. Keep the output directory operator-owned,
and grant the worker traversal before verification.

A file lock serializes publishers. A successful build writes an atomic marker.
Reuse checks profile metadata and returns schema 1 with the matching commit,
absolute `profile` filename and `profiles` directory. Code-only changes reuse
the bundle. A new lock or runtime creates a separate bundle. Monitor disk usage
and retire unused snapshots only when no runner references them.
