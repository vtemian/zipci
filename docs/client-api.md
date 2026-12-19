# Use a ZipCI service from the command line

Install `curl` and save a trusted service origin and repository alias in `~/.config/zipci/client.toml`. Use `--config FILE` to choose another trusted configuration.

```toml
server = "https://ci.example.org"
repo = "demo"
token_file = "token"
```

Save the service access token in a separate file owned by you with mode 0600 or 0400. Relative token paths resolve beside the config file. Only literal loopback addresses such as `http://127.0.0.1:8080` may use plain HTTP. The client connects directly and rejects redirects.

`zipci runs` lists the latest 50 runs, newest first. Use `zipci runs --before 418` for older runs or `zipci client runs --json` for the complete page as JSON.
