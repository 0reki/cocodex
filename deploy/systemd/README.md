# CoCodex systemd units

- `cocodex.service` runs the release binary built from `crates/proxy`
- `cocodex.target`

## Install

Build the binary first:

```bash
cargo build --release --manifest-path crates/proxy/Cargo.toml
```

```bash
sudo cp deploy/systemd/cocodex.service /etc/systemd/system/
sudo cp deploy/systemd/cocodex.target /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now cocodex.target
```

## Operate

```bash
sudo systemctl status cocodex.service
sudo journalctl -u cocodex.service -f
sudo systemctl restart cocodex.service
```

After editing the unit: `sudo systemctl daemon-reload && sudo systemctl restart cocodex.target`.

## Release & deploy from GitHub Actions

`.github/workflows/deploy.yml` (**Release & Deploy**) is started by hand only.
In parallel it runs fmt / clippy / tests and builds the x86_64 Linux gateway
binary, and checks out the console (input *frontend_ref*, default
`refactor/react-router-vite`), runs lint / typecheck and builds it. Both go into
one GitHub release `build-<run>-<sha>`: the binary, `cocodex-frontend.tar.gz`
(`dist/` + `server.mjs`), a `.sha256` for each and `cocodex-frontend.commit`
(the console commit). It then connects to the server with a deploy key whose
forced command is `cocodex-deploy.sh`.

Production runs the gateway with docker compose in `/opt/cocodex` (services
`db`, `backend`, `frontend`), not with the systemd units above. The script
downloads the release, checks the SHA-256s and wraps each part in a thin image
with the same runtime as its Dockerfile: the gateway as
`cocodex-backend:<tag>` (`debian:bookworm-slim`), the console as
`cocodex-frontend:<12-char console commit>` (`node:24-alpine`). The console is
skipped entirely when the compose file already runs that commit, so it is only
restarted when it changed. For each service, backend first, it rewrites that
service's `image:` line in `docker-compose.yml` (the old file is kept as
`docker-compose.yml.bak-<tag>`), runs `docker compose up -d --no-deps
<service>` and waits for its `/health` (53141 directly, 53332 through the
console's proxy); if it does not turn healthy it puts that service's previous
image back and stops. Nothing is compiled on the server.

Only the repository owner can get past the workflow's first job, and only
from `feat/chatgpt-subscription-client-auth`. GitHub only offers **Run
workflow** for a workflow that is also on the default branch (`main`).

### On the server (once)

Deploys run as `root`, which owns `/opt/cocodex` and talks to Docker.

```bash
# 1. The deploy script, outside any checkout so a pull cannot change what the key runs.
#    From a machine with the repository:
scp deploy/systemd/cocodex-deploy.sh root@<host>:/usr/local/bin/cocodex-deploy
ssh root@<host> chmod 0755 /usr/local/bin/cocodex-deploy

# 2. On the server: a key used only for deploys; its private half goes to GitHub.
ssh-keygen -t ed25519 -N '' -C cocodex-deploy -f ~/cocodex-deploy-key
echo "restrict,command=\"/usr/local/bin/cocodex-deploy\" $(cat ~/cocodex-deploy-key.pub)" \
  >> ~/.ssh/authorized_keys
cat ~/cocodex-deploy-key   # copy into the DEPLOY_SSH_KEY secret, then:
rm ~/cocodex-deploy-key ~/cocodex-deploy-key.pub
```

`restrict` turns off shells, port / agent / X11 forwarding and PTYs for this
key: it can only run `cocodex-deploy` with a tag. The script expects
`/opt/cocodex/docker-compose.yml` with `backend` on 127.0.0.1:53141 and
`frontend` on 127.0.0.1:53332; change the defaults at its top if yours differ.
It needs `docker compose`, `curl`, `sha256sum`, `flock` and outbound HTTPS to
github.com and Docker Hub (the first deploy pulls `debian:bookworm-slim` and
`node:24-alpine`). It shares `/opt/cocodex/deploy.lock` with manual
deploys, so two deploys never overlap.

### On GitHub (once)

Settings → Environments → **New environment** `production`:

- Deployment branches: *Selected branches* → `feat/chatgpt-subscription-client-auth`
- Required reviewers: yourself (each deploy waits for your approval)
- Environment secrets:
  - `DEPLOY_SSH_KEY`: the private key printed above
  - `DEPLOY_HOST`: the server's address
  - `DEPLOY_USER`: `root`
  - `DEPLOY_PORT`: optional, defaults to 22
  - `DEPLOY_KNOWN_HOSTS`: the server's host key, from a machine you trust:
    `ssh-keyscan -p 22 <host>` (check it against
    `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the server)

Settings → Actions → General → *Fork pull request workflows*: require
approval for all external contributors.

### Deploy, roll back

Actions → **Release & Deploy** → Run workflow → branch
`feat/chatgpt-subscription-client-auth`. Untick *deploy* to only publish a
release. To roll back, run `cocodex-deploy build-<n>-<sha>` on the server with
an earlier release's tag: its images are reused if still present, otherwise the
release is downloaded again. `docker compose -f /opt/cocodex/docker-compose.yml ps`
shows the running images, and
`docker-compose.yml.bak-<tag>` the file each deploy replaced.

## Notes

- Paths use systemd `%h`, so they follow the `User=` home directory. The default
  checkout is `%h/cocodex`; adjust `WorkingDirectory`, `EnvironmentFile` and
  `ExecStart` if yours differs.
- `.env` is loaded from `%h/cocodex/.env`; relative paths such as
  `COCODEX_CONFIG_PATH=./data/config.json` resolve against `WorkingDirectory`.
- Stopping sends `SIGTERM`; queued settlements are written before exit.
