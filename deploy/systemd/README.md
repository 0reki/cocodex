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
It runs fmt / clippy / tests, builds the x86_64 Linux binary once, publishes it
as a GitHub release `build-<run>-<sha>` (binary + `.sha256`), then connects to
the server with a deploy key whose forced command is `cocodex-deploy.sh`. The
server downloads that release, checks its SHA-256, swaps the binary, restarts
the service and waits for `/health`; if it does not turn healthy it puts the
previous binary back. Nothing is compiled on the server.

Only the repository owner can get past the workflow's first job, and only
from `feat/chatgpt-subscription-client-auth`. GitHub only offers **Run
workflow** for a workflow that is also on the default branch (`main`).

### On the server (once)

```bash
# 1. The deploy script, outside the checkout so a pull cannot change what the key runs.
git -C ~/cocodex pull
mkdir -p ~/bin
install -m 0755 ~/cocodex/deploy/systemd/cocodex-deploy.sh ~/bin/cocodex-deploy

# 2. Let the deploy user restart the service, and nothing else, without a password.
echo "$USER ALL=(root) NOPASSWD: /usr/bin/systemctl restart cocodex.service" \
  | sudo tee /etc/sudoers.d/cocodex-deploy
sudo chmod 0440 /etc/sudoers.d/cocodex-deploy && sudo visudo -c

# 3. A key used only for deploys; its private half goes to GitHub, not this server.
ssh-keygen -t ed25519 -N '' -C cocodex-deploy -f ~/cocodex-deploy-key
echo "restrict,command=\"$HOME/bin/cocodex-deploy\" $(cat ~/cocodex-deploy-key.pub)" \
  >> ~/.ssh/authorized_keys
cat ~/cocodex-deploy-key   # copy into the DEPLOY_SSH_KEY secret, then:
rm ~/cocodex-deploy-key ~/cocodex-deploy-key.pub
```

`restrict` turns off shells, port / agent / X11 forwarding and PTYs for this
key: it can only run `cocodex-deploy` with a tag. The script expects the
service's `ExecStart` path, port 53141 and the unit name above; change the
defaults at its top if yours differ. It needs `curl`, `sha256sum` and outbound
HTTPS to github.com.

### On GitHub (once)

Settings → Environments → **New environment** `production`:

- Deployment branches: *Selected branches* → `feat/chatgpt-subscription-client-auth`
- Required reviewers: yourself (each deploy waits for your approval)
- Environment secrets:
  - `DEPLOY_SSH_KEY`: the private key printed above
  - `DEPLOY_HOST`: the server's address
  - `DEPLOY_USER`: the user that runs the service (`ubuntu`)
  - `DEPLOY_PORT`: optional, defaults to 22
  - `DEPLOY_KNOWN_HOSTS`: the server's host key, from a machine you trust:
    `ssh-keyscan -p 22 <host>` (check it against
    `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the server)

Settings → Actions → General → *Fork pull request workflows*: require
approval for all external contributors.

### Deploy, roll back

Actions → **Release & Deploy** → Run workflow → branch
`feat/chatgpt-subscription-client-auth`. Untick *deploy* to only publish a
release. To roll back, run `~/bin/cocodex-deploy build-<n>-<sha>` on the
server with an earlier release's tag; the installed tag is in
`cocodex.release` next to the binary, the binary it replaced in
`cocodex.previous`.

## Notes

- Paths use systemd `%h`, so they follow the `User=` home directory. The default
  checkout is `%h/cocodex`; adjust `WorkingDirectory`, `EnvironmentFile` and
  `ExecStart` if yours differs.
- `.env` is loaded from `%h/cocodex/.env`; relative paths such as
  `COCODEX_CONFIG_PATH=./data/config.json` resolve against `WorkingDirectory`.
- Stopping sends `SIGTERM`; queued settlements are written before exit.
