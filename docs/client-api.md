# Use a ZipCI service from the command line

Install `curl` and save a trusted service origin and repository alias in `~/.config/zipci/client.toml`. Use `--config FILE` to choose another trusted configuration.

```toml
server = "https://ci.example.org"
repo = "demo"
token_file = "token"
```

Save the service access token in a separate file owned by you with mode 0600 or 0400. Relative token paths resolve beside the config file. Only literal loopback addresses such as `http://127.0.0.1:8080` may use plain HTTP. The client connects directly and rejects redirects.

`zipci runs` lists the latest 50 runs, newest first. Use `zipci runs --before 418` for older runs or `zipci client runs --json` for the complete page as JSON.

## Read logs

```sh
zipci logs 418
zipci logs 418 --job django --follow
zipci client logs 418 --job django --json --offset 123
```

By default, the command prints available runner diagnostics. Use `--job` for one job’s output. Add `--follow` to poll until that stream finishes. Plain text filters terminal controls except tabs and newlines.

With `--json`, each line contains one page with `text`, `offset` and `done`. To resume the same stream, pass the last `offset` unchanged. The cursor refers to compressed blocks and can differ from the length of the displayed text.

## Control a run

```sh
zipci rerun 418
zipci rerun 418 --failed
zipci cancel 418
```

A rerun requests a new attempt. Add `--failed` to request only failed work. Cancellation may return `cancelling` while the worker stops. Use `--json` for the returned run object. All commands also accept the `zipci client` prefix.

The client sends each request once. If a timeout interrupts a write, check `zipci runs` before repeating it.
