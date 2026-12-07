# casebmc-server

casebmc-server runs the stacks of a small home server through systemd. A
stack is one directory with a `stack.toml`:

- a **Docker Compose** project,
- a **local** program, kept running,
- a **schedule**: a program run at set times,
- or a **unit** that is already there (Tailscale, say), which the stack only
  sets up and watches.

Every stack has a monitor. It checks the stack, runs `on_up` / `on_down`
when the stack goes up or down (and `on_down` when it stops), and writes the
state where [casebmc](https://github.com/n3dypop/casebmc) shows it: on the
case's OLED, in `casebmc status` and in its metrics.

Stacks are written on another machine and sent to the server with
`stack-push`, which packs one, copies it over ssh and installs it there.
The copy on your machine is the original; nothing on the server is edited
by hand.

A [dashboard](#dashboard) shows the stacks and casebmc in a browser, and
starts, stops and restarts them.

casebmc-server is an independent project.

## Install

On the server (Debian 12 or newer, or Raspberry Pi OS, arm64):

```sh
curl -fsSLO https://github.com/n3dypop/casebmc-server/releases/latest/download/casebmc-server-update
sudo sh casebmc-server-update
```

`casebmc-server-update` checks the package against the release's
`SHA256SUMS` and installs it with apt; installed, it updates the package
the same way (`sudo casebmc-server-update`). Each package also has a build
attestation: `gh attestation verify casebmc-server_*.deb --repo n3dypop/casebmc-server`.

Compose stacks need Docker Engine and its Compose plugin. `casebmc-server
doctor` checks what the stacks rely on, Docker's settings among them
(`/usr/share/casebmc-server/docker-daemon.json.example`).

## Stacks

On your machine, in a clone of this repository:

```
stacks/
  _template-compose/   a Compose stack to copy
  _template-local/     a local stack to copy
  os-update/           the daily apt upgrade (bundled)
  web/                 your stacks: not tracked by this repository
```

Copy a template to `stacks/<name>/` (1-32 of `a-z`, `0-9`, `_`, `-`), change
it, then send it:

```sh
scripts/stack-push myserver web
```

`stack-push` runs `sudo casebmc-server install web` on the server, which
checks the stack, puts it in `/etc/casebmc-server/stacks/web/`, writes its
systemd units and says what changed. (`STACKS_DIR` points `stack-push` at
stacks elsewhere.) A new stack runs its `setup` and starts. A stack already
there keeps running: a change of its monitor's settings applies at once
(the monitor restarts, without `on_down`), and `install` says whether
`restart` or `reload` applies the rest; a schedule's next run uses it.

The server's copy becomes the copy sent: files the stack sent no longer
has are removed. Files are updated in place and directories keep their
identity, so a container that mounts a directory of the stack sees the new
files. Mount directories, not single files: a changed file is a new file,
which a single-file mount does not see until the container is created
again.

Everything a stack needs is in its directory: `compose.yaml`, scripts in
`bin/` (made executable), configuration files. Secrets are not: they live
only on the server (see below).

### stack.toml

```toml
kind = "compose"             # or "local"
description = "AdGuard Home"
label = "dns"                # on the OLED (default: the name)

# kind = "local": one of
exec = "bin/run"             # kept running, restarted when it fails ...
schedule = "04:00"           # ... or, with exec, run at these times
unit = "tailscaled.service"  # a unit that is already there
user = "pi"                  # exec runs as this user; with unit, a user's unit

after = ["tailscaled.service"]  # start after these units; at shutdown, stop before them
setup = "bin/setup"          # once, when the stack is first installed
before_start = "bin/env"     # before starting (not with unit); failing stops the start
reload = "bin/reload"        # casebmc-server reload <name>
check = "bin/probe"          # the monitor's check: exit 0 is healthy
on_up = "bin/announce"       # when the monitor finds it up
on_down = "bin/withdraw"     # when it finds it down, and when it stops
info = "bin/info"            # after each check: values for casebmc's OLED (below)
info_interval = 60           # ... but at most this often (seconds; 0: every check)
interval = 10                # seconds between checks
up_after = 3                 # passing checks in a row to be up
down_after = 2               # failing checks in a row to be down
restart_after = 0            # restart after this many failing checks (0: never)
critical = false             # stop and remove need --force
links = { "Admin" = "http://dns.{host}/" }  # pages the dashboard links to ({host}: this machine's short name)
```

Commands run with `sh -c` in the stack's directory, as root (`exec` as
`user`), with the stack's `bin/` first in `PATH` and:

| Variable | |
| --- | --- |
| `STACK`, `STACK_DIR` | the name and `/etc/casebmc-server/stacks/<name>` |
| `STACK_USER` | `user` (default `root`) |
| `SECRETS_DIR` | `/etc/casebmc-server/secrets/<name>` (root only) |
| `STATE_DIR` | `/var/lib/casebmc-server/<name>/data`, kept across reboots, owned by `user` |
| `ENV_FILE` | `/run/casebmc-server/env/<name>.env`: written by `before_start`, given to Compose as `--env-file` |

`SECRETS_DIR` and `ENV_FILE` are root's: an `exec` run as `user` cannot
read them (give it what it needs in `STATE_DIR` from `before_start`).
`user` must exist on the server; `install` refuses the stack otherwise.

`schedule` is `HH:MM` (every day) or a systemd calendar event (`Mon 03:00`).
A scheduled run is a background job: it runs at `Nice=10` with idle I/O, so
the other stacks go first.

`after` orders the stack (and its monitor) after units it uses, such as a
VPN whose address it listens on, not after targets. It only orders them:
it does not start them. With `unit`, only the monitor is ordered.

Without `check`, the monitor checks by kind: every container of the
project's services running (and healthy, if it has a health check); the
unit active; the last scheduled run succeeded. Compose stacks also go down
at once when a container stops, so a stack with a container that is meant
to end (an init or one-shot service) needs a `check` of its own. A start
or a stop that fails (a program that ends with an error when stopped)
shows as down until the next start.

At start the monitor runs `on_down` once and counts the stack as down until
`up_after` checks pass, so `on_up` / `on_down` can switch something that
must only be on while the stack works (a DNS server announced to a network,
say). A restart of the monitor alone (a package upgrade) while the stack is
up hands over without `on_down`.

### Values for the OLED

`info` tells casebmc about the stack, for OLED pages of its own. The
monitor runs it after each check, or at most every `info_interval` seconds
when that is set (as root, like `check`, at most 15 s), and reads one
`key=value` per line:

```sh
#!/bin/sh
echo "queries=$(get-count)"
echo "version=1.2.3"
```

Keys are 1-32 of `a-z`, `0-9`, `_`; a value written the way a number is
(`12`, `-3.5`) is a number, for bars and formats, and anything else text
(`007`, `1.10`, `1.2.3`; at most 64 characters); at most 16 values. Other lines are passed over and logged
once. When `info` fails, the stack has no values until it works again;
a stopped stack has none.

The values go in the monitor's state, which casebmc reads, as the
variables `services.list.<name>.values.<key>` of custom pages:

```toml
[oled.custom.dns]
items = [
  { kind = "text", x = 0, y = 0, text = "DNS {services.list.adguardhome.state:upper}" },
  { kind = "text", x = 0, y = 16, text = "{services.list.adguardhome.values.queries} queries" },
  { kind = "bar", x = 0, y = 34, w = 128, h = 8, value = "services.list.adguardhome.values.blocked_percent" },
]
```

`casebmc-server status <name>` shows the values of the last check, and
`casebmc oled vars <name>` what casebmc has. The state file can be read by
every user of the server: values are not for secrets.

### Secrets

Passwords and API keys live only on the server, one file per secret in
`/etc/casebmc-server/secrets/<name>/` (root, 0600), which the stack's
commands get as `SECRETS_DIR`. Nothing else keeps them: not the stack,
not the state casebmc shows, not the logs. Keep your own copy in a
password manager.

Stacks carry a `secrets.example` with the names of what they read, one
per line (`a-z`, `A-Z`, `0-9`, `.`, `_`, `-`), never the values. `?`
after a name marks one the stack works without. Keys after the name make
the file `KEY=value` lines; without keys it holds the value alone. A line
beginning with `#` is a comment:

```
api-token
stats-login? STATS_USER STATS_PASSWORD
```

`secret` asks for each value without showing it and writes the file:

```sh
sudo casebmc-server secret web                # which are set, and when
sudo casebmc-server secret web api-token      # asks for the token
sudo casebmc-server secret web stats-login    # asks for STATS_USER, then STATS_PASSWORD
ssh -t pi sudo casebmc-server secret web api-token   # from another machine
```

It also reads standard input when that is not a terminal (the value, or
the `KEY=value` lines), so a password manager's command line can feed it.
`--remove` removes one. The stack's commands read the file when they next
run; one that reads it only at start needs `restart`.

`install` never touches secrets, but says which are missing; `doctor` (as
root) warns about a missing one that is not marked `?`. `remove` keeps
them unless `--purge`.

## Commands

```
casebmc-server list                    every stack: mode, running, the monitor's state
casebmc-server status <name>
casebmc-server start|stop|restart|reload <name>   (stop a critical stack with --force)
casebmc-server logs <name> [--monitor] [-f ...]
casebmc-server run <name>              run a schedule now
casebmc-server setup <name>            run setup again
casebmc-server install <name> [--file <tar> | --dir <dir>]
casebmc-server remove <name> [--force] [--purge]
casebmc-server check [<dir>]           check a stack directory, or every installed stack
casebmc-server doctor                  check the host; changes nothing
casebmc-server web [--listen <addr>]   the dashboard (casebmc-server-web.service runs it)
casebmc-server web-token               a new token for the dashboard, printed once
```

`start` and `stop` also decide whether the stack starts at boot. A unit
stack's `stop` stops (and disables) its unit; `remove` leaves the unit
running and only stops watching it. A stack whose `stack.toml` no longer
loads is removed with `--force`.

## Dashboard

`casebmc-server-web.service` serves a page on `http://127.0.0.1:8470/`:

- the stacks: whether they run, the monitor's state, its values, the last
  scheduled run, their `links` (an admin page, say); start, stop, restart,
  reload, run now, and their logs;
- casebmc: the readings (temperature, fan, memory, disks, network, UPS),
  their history, its settings and actions (fans, LEDs, OLED, reboot).

It runs as the user `casebmc-server-web`, which is in the casebmc group to
use casebmcd's socket. Starting, stopping and logs are done by a helper
that runs as root, started by systemd for each request on a socket only
that user may use (`casebmc-server-web-helper.socket`). Installing stacks,
secrets and removing stay with the command.

Reading is open to whoever reaches the page, casebmc's readings included
(whatever casebmc's own `http` settings say). Changes and logs need the
dashboard's token: `sudo casebmc-server web-token` makes one and prints it
(running it again replaces it). Enter it on the page; it stays in that
browser tab. It goes in a header, not a cookie, so no other site can use
it. The token is kept in `/etc/casebmc-server/web-token`, readable by root
and the dashboard only: it is not casebmc's API token, which the casebmc
group may read. With it, the page also changes casebmc's settings and runs
its actions (reboot among them), as `casebmc` does. A critical stack is
stopped with the command (`--force`) only.

To open it from other machines, put it behind a reverse proxy that only
the tailnet (or your LAN) reaches. With Caddy:

```
http://bmc.example.ts.net {
	reverse_proxy 127.0.0.1:8470
}
```

To listen elsewhere, `sudo systemctl edit casebmc-server-web` and set
`ExecStart=` then `ExecStart=/usr/sbin/casebmc-server web --listen ADDRESS:PORT`.
`sudo systemctl disable --now casebmc-server-web` turns it off (its
helper's socket is started with it).

Other dashboards (Glance, Homepage) can show the stacks from
`GET /api/v1/summary`: `{"ok": true, "data": {"version", "up", "total",
"stacks": [...], "casebmc": {...}}}`.

## The daily upgrade

`stacks/os-update` runs `apt-get update` and `upgrade` every day at 04:00,
keeping changed configuration files; upgrades that would remove packages
are held back and shown, and nothing reboots. The OLED shows it down when
the last run failed, a reboot is needed, or no run succeeded for 3 days.
Its `setup` turns Debian's unattended-upgrades off, leaving one way of
upgrading. It is in the package too:

```sh
sudo casebmc-server install os-update --dir /usr/share/casebmc-server/stacks/os-update
```

Removing the stack leaves unattended-upgrades off: delete
`/etc/apt/apt.conf.d/52casebmc-server-os-update` to have it back.

## Files

| Path | |
| --- | --- |
| `/etc/casebmc-server/stacks/<name>/` | the stacks |
| `/etc/casebmc-server/secrets/<name>/` | their secrets |
| `/etc/systemd/system/casebmc-server-stack@<name>.service`, `.timer` | written by `install` |
| `/etc/systemd/system/casebmc-server-monitor@<name>.service` | the monitor |
| `/run/casebmc-server/<name>.json` | the monitor's state (casebmc reads it) |
| `/var/lib/casebmc-server/<name>/` | `STATE_DIR` (`data/`) and the last scheduled run |
| `/etc/casebmc-server/web-token` | the dashboard's token |
| `/run/casebmc-server/web-helper.sock` | the dashboard's helper |

Purging the package removes the units, the states and the last runs. The
stacks, their secrets and their `STATE_DIR` stay.

## From casebmc-server 0.x

0.x ran Compose stacks from `server.stacks_dir` of casebmc's configuration
(`casebmc-stack@<name>`). After the upgrade they keep running; `install`
of a stack of the same name takes it over: the old units stop without
`compose down` or `ON_DOWN`, and the new monitor goes on `up` when the old
one was. `hooks/pre-start` becomes `before_start`, `hooks/reload`
`reload`, and `monitor.conf`'s keys the same keys in `stack.toml`. The
daily upgrade (`host.upgrade`) is the `os-update` stack.

## Development

casebmc-server builds and runs on Linux only. `cargo test` needs nothing
more; `sudo sh tests/integration.sh` runs a stack of each kind through
systemd and Docker, with the program installed in `/usr/sbin` (CI does
both). `stack-push` needs a POSIX shell, ssh and tar.

The code, in `src/`: `cli` (the commands), `stack` (`stack.toml`),
`install`, `units` (the systemd units), `commands`, `steps` (what the
units run), `monitor`, `state` (the file casebmc reads), `doctor`, and
`docker`, `systemd` and `util` underneath. The monitor talks to Docker's
API on its socket; systemd, Docker Compose and the stacks' commands are
run as programs.

## License

MIT
