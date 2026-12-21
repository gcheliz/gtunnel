# Troubleshooting

[Home](../README.md) / [Usage](usage.md) / [Commands](commands.md) / [Configuration](configuration.md) / [Architecture](architecture.md) / Troubleshooting

Contents:

- [Installation](#installation)
- [What the log says, and what it means](#what-the-log-says-and-what-it-means)
- [Local port collisions](#local-port-collisions)
- [gtunnel needs a logged-in Google account](#gtunnel-needs-a-logged-in-google-account)
- [credential_file must be an absolute path](#credential_file-must-be-an-absolute-path)
- [Failed to parse .../config.toml](#failed-to-parse-configtoml)
- [Connections drop after an hour](#connections-drop-after-an-hour)
- [Restarts after the laptop wakes](#restarts-after-the-laptop-wakes)
- [What a network outage does](#what-a-network-outage-does)
- [no zone for account](#no-zone-for-account)
- [Could not list projects](#could-not-list-projects)
- [IAP firewall](#iap-firewall)
- [IAM](#iam)
- [Cloud DNS managed zones](#cloud-dns-managed-zones)
- [NumPy](#numpy)
- [Services](#services)
- [Cost](#cost)
- [Leftovers](#leftovers)

Run `gtunnel doctor` first: it finds most of what follows and prints the exact fix. It needs
a working install, so installation problems come first.

## Installation

### `cargo install gtunnel` installed something else

The crates.io `gtunnel` is another author's crate ([Install gtunnel](usage.md#4-install-gtunnel)).
Installing it is harmless but leaves two foreign binaries behind:

```
$ ls ~/.cargo/bin
gtunnel  gtunnel-client  gtunnel-server
```

`gtunnel-client` and `gtunnel-server` are the other crate's; your own `gtunnel` is untouched,
because that crate ships no binary under that name. With a real gtunnel installed too, cargo
has two packages under one name and refuses to guess:

```
$ cargo uninstall gtunnel
error: specification `gtunnel` is ambiguous
help: re-run this command with one of the following specifications
  path+file:///Users/you/workspace/gtunnel#0.1.0
  registry+https://github.com/rust-lang/crates.io-index#gtunnel@0.1.0
```

Remove the `registry+` line, verbatim and quoted, because it contains a `#`:

```
$ cargo uninstall 'registry+https://github.com/rust-lang/crates.io-index#gtunnel@0.1.0'
    Removing /Users/you/.cargo/bin/gtunnel-client
    Removing /Users/you/.cargo/bin/gtunnel-server
```

With no real gtunnel installed, a bare `cargo uninstall gtunnel` works. Then install the right
one:

```
cargo install --git https://github.com/gcheliz/gtunnel --force
```

`cargo install --list` shows what is left. The entry you want names a `git+` or `path+`
source, never `registry+https://github.com/rust-lang/crates.io-index`.

### `gtunnel --version` reports an older version than the latest release

A binary reports the version of the source it was compiled from. A `cargo install --path .`
from a checkout behind `main` does this, and nothing is broken.

| Check | Command | What it means |
|---|---|---|
| Which binary is running | `which gtunnel` | `~/.cargo/bin` means cargo installed it, `/usr/local/bin` a download |
| Where cargo got it | `cargo install --list` | the source in parentheses is the truth |
| What is published | `gh release list --repo gcheliz/gtunnel --limit 1` | compare the tag against `--version` |

`gtunnel update` brings a downloaded or cargo-installed binary to the latest release, and
`brew upgrade gtunnel` a Homebrew one. To stay on a source build instead:
`git pull && cargo install --path .` from a clone, or
`cargo install --git https://github.com/gcheliz/gtunnel --force` from the repository.

### A service or `gtunnel_run_tunnel` fails after an update, with `(deleted)` in the program path

On Linux a process that outlives an update still runs the replaced file under a suffixed
name. gtunnel writes a stable path instead ([update](commands.md#update)). A unit written by
an older version still carries the bad path:
`gtunnel restart <name>` rewrites it, and a restart of the TUI or MCP server clears the rest.

### `gtunnel: command not found` right after installing

The directory holding the binary is not on `PATH`. Cargo installs to `~/.cargo/bin`, which
some shells do not add; the download instructions move the binary to `/usr/local/bin`,
which can be absent on a fresh machine.

```
$ echo "$PATH" | tr ':' '\n' | grep -c -e "$HOME/.cargo/bin" -e /usr/local/bin
0
```

A zero means neither is there. Add the one that holds your binary to `PATH` in
`~/.zshrc`, then open a new shell.

### The checksum or the attestation fails

| Symptom | Cause | Fix |
|---|---|---|
| `shasum: WARNING: 1 computed checksum did NOT match` | truncated or corrupted download | delete both files and fetch them again |
| `gh attestation verify` exits 1 with `HTTP 404: Not Found` | no attestation exists for that exact file | check the file is a release asset and not rebuilt or re-compressed locally; v0.1.0 predates attestations entirely |
| `gh: To get started with GitHub CLI, please run: gh auth login` | `gh` is not authenticated | `gh auth login`, or skip the attestation and rely on the checksum |

A verification that succeeds says nothing at all and exits 0. Silence is the pass.

### macOS refuses to run the downloaded binary

Gatekeeper quarantines anything fetched by a browser. `curl` does not set the quarantine
attribute, so the download block in [usage.md](usage.md#4-install-gtunnel) avoids this
entirely — it appears when the tarball came from the releases page in a browser.

```
xattr -d com.apple.quarantine /usr/local/bin/gtunnel
```

## Tunnels stopped on an expired login

An expired login stops every tunnel of the account, and each shows `auth expired`. After
`gcloud auth login` they come back by themselves when the [watchdog](commands.md#watch) is
installed: each pass asks gcloud for one token per account that has a tunnel stopped on an
expired login (one fetch, however many tunnels wait). If it answers, the markers are cleared
and the tunnels start. If it does not, nothing changes and the next pass asks again.

| Stopped on | Comes back after a new login |
|---|---|
| `login-expired` (`Reauthentication required`) | Yes |
| `impersonation-denied`, `key-invalid`, `configuration-missing` | No: a login does not change them, so they wait for `gtunnel start <name>` once fixed |

Without the watchdog, or to not wait for a pass:

```console,ignore
$ gtunnel start --auth-expired
started dev.db
started dev.kubernetes
left dev.cache stopped: impersonation-denied needs fixing first, a new login does not help
```

An expired login found by the first client after a quick restart parks the same way. A restart
the service manager makes within 10 minutes of a run that was listening skips gcloud's
connection check, so gcloud does not fail at start; the first client that meets the expired
login does, and the supervisor stops the tunnel with the same `auth expired` and the same exit
([Restarts that skip the connection check](configuration.md#restarts-that-skip-the-connection-check)).

`--account <name>` limits it to one account; without it every account is tried. The command
exits 1 when a login still does not work or a start failed. The watchdog says it once per
account, `dev: login expired, 4 tunnels stopped`, instead of one notification per tunnel.

## What the log says, and what it means

gtunnel annotates these lines in `gtunnel logs <name>` and in the TUI's log pane. A log is
emptied when its tunnel starts, so a line in it was written by the process running now.

| Log line contains | Cause | Fix |
|---|---|---|
| `4003` | IAP cannot reach the target port | Allow `35.235.240.0/20` to that port, see below |
| `4033` | Not authorized to tunnel through IAP | Grant `roles/iap.tunnelResourceAccessor` |
| A public URL answers `503` (nothing in the log) | The tunnel's backend, host rule, named port or DNS record is missing | `gtunnel restart <name>` re-creates them, see [the log](commands.md#start-stop-restart-autostart-logs-list-delete) |
| `Reauthentication required` | gcloud credentials expired. The supervisor stops the job instead of restarting it every few seconds, and `list` shows `auth expired`. The watchdog notices the new login and starts the tunnel again within one `watch.interval`, see [Tunnels stopped on an expired login](#tunnels-stopped-on-an-expired-login) | `gcloud auth login`. Without the watchdog, `gtunnel start --auth-expired`, or `gtunnel start <name>` for one. An account with a `credential_file` is not told to log in: its hint names the key file |
| `Failed to impersonate` | The signed-in identity may not impersonate the account's service account. The supervisor stops the job on the first failure and `list` shows `[credentials refused]` | Grant `roles/iam.serviceAccountTokenCreator` on that service account, or remove `impersonate_service_account`, then `gtunnel start <name>` |
| `Invalid JWT` | gcloud rejected the service-account key. Same stop and `[credentials refused]` | Replace the key (or the account's `credential_file`), then `gtunnel start <name>` |
| `The configuration [...] does not exist` | The account's `gcloud_configuration` was renamed or deleted. Same stop and `[credentials refused]` | `gcloud config configurations list`, correct `gcloud_configuration` on the account, then `gtunnel start <name>` |
| `list` shows `[restart budget spent: ...]` | gcloud died more than `max_restarts` times, each before `min_uptime`, for a reason gtunnel does not recognise. The supervisor stopped the job, and the log says why | Read the log, fix the cause, then `gtunnel start <name>`. To tune or disable the budget see [The restart budget](configuration.md#the-restart-budget) |
| A tunnel keeps restarting and never shows `[restart budget spent: ...]` | Its definition has no `--crash-marker` | Run any gtunnel command: it reinstalls the definition and prints `gtunnel: reinstalled ...` on stderr. If it prints `could not reinstall`, the reason follows; fix it and run a command again |
| `gtunnel: reinstalled N services to match this version` on every other command, and a tunnel just started is restarted seconds later | Two callers find gcloud in different directories (a terminal with `google-cloud-sdk/bin` first on `PATH`, a GUI tool or poller with `/opt/homebrew/bin` first), and a gtunnel older than 0.3.38 wrote each one's gcloud path into the service and judged the other's out of date | Upgrade. On an older version, give every caller a `PATH` that lists gcloud's directory in the same order |
| `gtunnel: services were written by gtunnel X; this is Y` | Two gtunnel versions are on the machine (a second install on `PATH`, or a downgrade), and the older one will not rewrite what the newer one wrote | Run the newer one, or upgrade this one; `command -v gtunnel` shows which runs. Printed once per version |
| `gtunnel: <name> was rewritten but not restarted, it has N open connections` | The upgrade changed the service definition and a client was connected, so the running tunnel was not cut | `gtunnel restart <name>` when it is idle; until then it runs on the old definition |
| `gtunnel: reinstalled <label> but could not restart it: ...` | The definition was rewritten and the job did not start again, so the tunnel is down. `run/<label>.restart-pending` records it | Run any gtunnel command to retry, or `gtunnel restart <name>` now. Fix the reason first if it names a missing binary or a service manager that is not running |
| `watch status` says installed, and the watchdog log shows nothing every interval | The watchdog definition names a binary that no longer exists (a versioned path after an upgrade) | Run any gtunnel command: it rewrites the watchdog and prints `gtunnel: reinstalled com.gtunnel.watchdog` (`gtunnel-watchdog` on Linux). `gtunnel watch install` does the same by hand |
| `gtunnel doctor`: `The watchdog watches the tunnels in <dir>, not the ones in <dir>` | The one watchdog on the machine was installed from another `GTUNNEL_CONFIG_DIR`, often a throwaway directory, so the tunnels in this one have no wedge recovery. A watchdog with no `GTUNNEL_CONFIG_DIR` watches the default directory | `gtunnel watch install` from the shell whose tunnels should be watched. doctor only reports it: reinstalling moves the watchdog off the directory it watches now |
| `4004` | IAP asked gcloud to reauthenticate; gcloud resumes the session on its own | Nothing, unless it repeats: then check the account's credentials with `gtunnel doctor` |
| `4010` | IAP's "connection closed by destination": the target ended the session, and the connection's close line says `closed by the target`. On an SSH port it is almost always sshd dropping a client that stopped answering its keepalives, a client that froze or crashed. The tunnel is fine and is not restarted | Look at the client, and at the instance's `auth.log` (`Timeout, client not responding`). A client that can use a SOCKS proxy keeps its session in gtunnel's ssh instead |
| `4047` | The instance does not exist or is stopped | Start it, or correct the tunnel's instance and zone |
| `4077` | IAP refused to take over the old session when gcloud reconnected after a network change, and gcloud keeps retrying for up to 15 minutes (the `Reconnecting with URL` lines). Reported by Google-client authors; Google does not document the code | `gtunnel restart <name>` starts a fresh session at once; the connections that were open are lost either way. `restart.takeover_failed = true` (`GTUNNEL_RESTART_TAKEOVER_FAILED`) does it for you 30 seconds after the first refusal, outside the restart budget; it is off by default because a refusal gcloud would have recovered from on its own is then restarted too |
| `Unable to reconnect within` | gcloud gave up reconnecting to IAP after 15 minutes and the clients on the tunnel were cut | Restart the tunnel; see [Limits](architecture.md#limits) |
| `reset by the client ..., the tunnel is still up` | The program on the local port closed its socket abruptly, usually because it crashed or was killed mid-transfer. The tunnel did not fail and was not restarted. At `debug` the log also shows gcloud's own `Connection reset by peer` traceback | Look at the client, not the tunnel. A MongoDB Compass renderer that runs out of memory on a large schema sample or diagram does this: sample fewer documents or fewer collections, and reconnect |
| `Address already in use` | Another process holds the local port | `gtunnel doctor`, or set `--local-port` |
| `remote port forwarding failed` | The relay still holds the listener of a session that is gone, usually after the laptop slept or changed network. The supervisor retries for a bounded time without spending the [restart budget](configuration.md#the-restart-budget); an updated relay drops the dead session in about 30 seconds | Wait. If it lasts minutes, run `gtunnel relay up`: a relay created before the keepalive settings existed gets them from it. `gtunnel restart` does not help |
| `skipping gcloud's connection check: the last run was listening` | The service manager restarted a direct tunnel whose previous run was listening, so gcloud starts without the IAP WebSocket it opens to check the target. A closed port or missing permission then shows as `4003` or `4033` on the first client rather than at start, and the watchdog's restart checks again | Nothing. To check on every start, `restart.skip_connection_check = false` (`GTUNNEL_RESTART_SKIP_CONNECTION_CHECK`), see [the setting](configuration.md#restarts-that-skip-the-connection-check) |
| `gcloud exited 0 on its own, restarting` | gcloud ended without being asked to, so the tunnel was down. The supervisor reports it as a failure (exit 1) so the service manager starts it again, and it does not spend the restart budget | Nothing, unless it repeats: then read the lines above it in the log for why gcloud keeps quitting |
| `Too many open files` | The tunnel ran out of file descriptors | `gtunnel doctor` names the process holding them, see below |
| `consider installing NumPy` | gcloud's Python has no NumPy | See NumPy below |
| `timed out after` (in the TUI status line or a command's error) | A subprocess did not answer within its bound: 30s for `gcloud`, 10s for `launchctl` and `systemctl`. Usually `gcloud` waiting on a browser login or a dead network, or a wedged launchd | Run the named command by hand to see what it waits on, then `gcloud auth login` or `gtunnel doctor`. `delete` that times out stopping the job keeps the record, so retry it once the job answers |

### What a token or API failure means

A failure that comes back from gcloud or from a GCP API is named once, and the name decides the
exit code and the advice. Only an expired login is told to log in.

| Failure | Typical text | Kind (exit) | Advice |
|---|---|---|---|
| Login expired | `Reauthentication required`, `invalid_grant`, a 401 | `auth` (4) | `gcloud auth login --configuration=<name>`; a `credential_file` account is pointed at its key instead |
| Configuration missing | `The configuration [x] does not exist` | `usage` (2) | List them with `gcloud config configurations list` and correct `gcloud_configuration` |
| Impersonation denied | `Failed to impersonate` | `auth` (4) | Grant `roles/iam.serviceAccountTokenCreator` on the service account |
| Key invalid | `Invalid JWT` | `auth` (4) | Replace the key file |
| Permission denied | a 403 with no reason | `auth` (4) | Check the account's IAM roles in the project; `gtunnel doctor` |
| Service disabled | a 403 with `SERVICE_DISABLED` | `usage` (2) | `gcloud services enable <api> --project=<project>`: the message names the API |
| Quota or rate limited | a 429, `RATE_LIMIT_EXCEEDED`, `RESOURCE_EXHAUSTED` | `unavailable` (6) | Wait and retry. gtunnel has already retried reads and deletes 4 times over a few seconds, so this is a sustained limit |
| Network | `Could not resolve host`, `Network is unreachable`, a 502 to 504 | `unavailable` (6) | Check the connection and retry. A reset, a 500, 502, 503, 504 or 429 on a read or a delete is retried 4 times first, with a growing, jittered wait that honours `Retry-After`; a create or update is repeated only when the connection was never made |
| Timeout | `timed out after` | `unavailable` (6) | Retry; do not log in again |
| Not found | a 404 | `not_found` (3) | Check the name, project and zone |

The stop-class failures (login expired, impersonation denied, key invalid, configuration
missing) are the ones a restart cannot fix, so a supervisor stops the job on the first. It
writes the failure's name into `run/<label>.auth`, which `list` reads. A marker written by an
older gtunnel holds `1` and reads as login expired. The kinds and their exit codes are in
[Errors and exit codes](commands.md#errors-and-exit-codes).

### A start that says `failed to start`

The service exited with an error, or an Access tunnel was not listening within the start
deadline (20 seconds by default). The line under it matches a row of the table above, or reads
`not listening after 20s`; `gtunnel logs <name>` shows the rest. For a tunnel that is only slow,
raise `start_deadline` or `GTUNNEL_START_DEADLINE`. How a start is judged:
[start](commands.md#start-stop-restart-autostart-logs-list-delete).

### One level, two scales

How much a tunnel says is one setting, `info` by default. gcloud and ssh scale verbosity
differently and the same word means different things to each, so gtunnel maps the level
to both rather than making you set two:

| gtunnel level | gcloud `--verbosity` | ssh `-o LogLevel` | What you get |
|---|---|---|---|
| `quiet` | `warning` | `INFO` | Failures, including a jump target that refuses a connection, plus gcloud's own `Listening on port` line |
| `info` (default) | `info` | `DEBUG` | The listener or forward coming up, and one line per client connecting |
| `debug` | `debug` | `DEBUG3` | The above plus gcloud's and ssh's own internals, for a tunnel that will not carry traffic |

`info` maps to ssh `DEBUG` because ssh's forward-up and per-connection lines are `debug()` calls.
`quiet` maps to `INFO`, not `QUIET` or `ERROR`: `QUIET` hides the failures, and `ERROR` hides the
`channel N: open failed: connect failed: Connection refused` line that a jump tunnel writes when its
target refuses, which is also what marks the row unhealthy.

`quiet` is not silence: an Access tunnel still writes gcloud's `Listening on port [N].` and
`Testing if tunnel connection works.` at every start, which `--verbosity` does not govern.
`quiet` removes the per-connection line.

Where to set it, and when a running tunnel picks up a new level, is in
[The log level](configuration.md#the-log-level).

### Who writes what

Three writers append to the same file. The service and its supervisor write for as long as
the tunnel runs; a gtunnel command or the TUI adds the few facts only it knows.

| Writer | Lines | When |
|---|---|---|
| The service's child | gcloud's own output at the configured `--verbosity`, and, for the kinds that run ssh (`--via` and Expose), ssh's at the matching `LogLevel` (see the table above) | Always, from start to exit |
| The tunnel's supervisor | `gtunnel: conn ...` lines, prefixed and timestamped | Always, from start to exit |
| gtunnel | every other `gtunnel: <message>` line, prefixed and timestamped | Only while the TUI or a gtunnel command is running |

Shapes, not a transcript:

| Kind | Looks like | Written by |
|---|---|---|
| Access, listener up | `Listening on port [15432].` | gcloud |
| Jump (`--via`), forward up | `Local forwarding listening on 127.0.0.1 port 8443.` | ssh |
| Access, a client connects | `gtunnel: conn 4 open` (or `conn 4 open from 127.0.0.1:54321` when the tool names the client at once) | gtunnel, from the tool's own line |
| Access, a client leaves | `gtunnel: conn 4 from 127.0.0.1:54321 closed after 12.4s` | gtunnel, from the tool's own line |
| SOCKS, a client leaves | `gtunnel: conn 4 from 127.0.0.1:54321 to db.internal:27017 closed after 12.4s` | gtunnel, from ssh's channel lines |
| Access, a client aborts | `gtunnel: conn 4 from 127.0.0.1:54321 reset by the client after 360.2s, the tunnel is still up` | gtunnel, from gcloud's `Connection reset by peer` |
| Access, a burst | `gtunnel: conn ... 240 more in the last minute` | gtunnel |
| Expose, forward up | `debug1: Remote connections from 0.0.0.0:30001 forwarded to local address 127.0.0.1:3000` | ssh |
| Expose, a visitor arrives | `debug1: client_request_forwarded_tcpip: listen 0.0.0.0 port 30001, originator ...` | ssh |

How the `conn` lines are made, what they leave out and how to find the client from one:
[Connections in the log](commands.md#connections-in-the-log).

A `--via` tunnel never prints `Listening on port`: it runs `gcloud compute ssh
--tunnel-through-iap`, which has no listener inside gcloud. Its equivalent is ssh's forwarding
line. Every ssh line above is a debug one ([One level, two scales](#one-level-two-scales)).

### How large a log gets

The level sets how fast a log grows:

| Level | Per ssh handshake | Per client connection |
|---|---|---|
| `quiet` | a few lines; failures included | nothing |
| `info` (default) | around 90 lines | a line or two |
| `debug` | substantially more, gcloud's and ssh's internals included | several |

The bound is the same at all three: a log is emptied when its tunnel starts, and past 8 MiB
(`logs.max_size`) gtunnel keeps the last 2 MiB (`logs.keep_size`) behind a first line saying so.
At `debug` a busy tunnel reaches 8 MiB in minutes rather than weeks.

A log that cannot be written, on a full disk for example, stops growing but does not stop the
tunnel: the supervisor keeps reading gcloud's output, so it still stops the job on expired
credentials.

The trim runs only when a gtunnel process writes to the log (the TUI open or a command
running), so an unattended tunnel grows until someone looks. `du -sh` over the logs directory
is worth a look; `gtunnel restart <name>` empties one.

### A tunnel that stops accepting connections

The service is `Running`, the process is alive, and every new client is refused. Nothing
exits, so nothing restarts it, and `gtunnel list` says it is up. The usual cause is file
descriptors: each client costs one, and a service that runs out writes `Too many open files`
and refuses everything while staying up.

| | |
|---|---|
| The ceiling a tunnel gets | 4096, written into the unit by gtunnel; a launchd job left alone inherits 256 on macOS |
| Where it comes from | `SoftResourceLimits`/`NumberOfFiles` in the plist, `LimitNOFILE` in the systemd unit |
| Applied when | The service is installed; an older unit is rewritten by the next gtunnel command |

4096 is more than a tunnel needs, so hitting it means something holds connections open.
`gtunnel doctor` finds the line in the log and names the process holding them:

```console,ignore
$ gtunnel doctor
account dev:
  ! Tunnel 'k8s' ran out of file descriptors: my-client (pid 4471) is holding 3804 of its connections right now. Deal with that, then `gtunnel restart k8s`
```

Example numbers; the shape is real. gtunnel names the client, not the listener, which is only
the victim. The check runs before the credentials check, because a wedged tunnel and an
expired login tend to arrive together.

By hand, run `lsof` on the local port, with `+c 0` for the whole command name (lsof otherwise
cuts it to nine characters). Both ends of each loopback connection are listed, so the two
counts match:

```
$ lsof -nP +c 0 -iTCP:8443 -sTCP:ESTABLISHED | awk 'NR>1{print $1, $2}' | sort | uniq -c | sort -rn
3804 my-client 4471
3804 ssh 1545
```

The watchdog restarts a tunnel in this state and stops one that will not come back:
[watch](commands.md#watch).

## Local port collisions

Before writing a tunnel record, gtunnel checks the local port against its own tunnels and
the machine's listening sockets.

When another gtunnel tunnel already uses the port:

```console,ignore
$ gtunnel add db postgres:5432 --local-port 5432
Error: Local port 5432 is already used by another gtunnel tunnel
```

When an outside process holds the port:

```console,ignore
$ gtunnel add db postgres:5432 --local-port 5432
Error: Local port 5432 is already in use on this machine
```

To see which process holds it:

```
$ lsof -nP -iTCP:5432 -sTCP:LISTEN
```

Pass a different port with `--local-port <port>`, or stop the conflicting service.

## Every tunnel fails as `auth expired` though gcloud works in the shell

`start` passed the login check, so your shell's gcloud is fine, and then each tunnel's own
gcloud fails with `auth expired` or a TLS error. A service does not inherit your shell, so it
may be using another gcloud home, no proxy or another CA.

| Cause | Fix |
|---|---|
| `CLOUDSDK_CONFIG`, a proxy or a CA bundle is set in the shell but not in the service | Run `gtunnel doctor`: it names each such variable. `gtunnel restart <name>` writes the shell's values into the service. The list is under [Variables a service takes from your shell](configuration.md#variables-a-service-takes-from-your-shell) |
| The variable is set in a profile only some shells read | Set it where the shell you run gtunnel from reads it, then `restart` |

## gtunnel needs a logged-in Google account

```
Error: gtunnel needs a logged-in Google account for 'prod'. Run `gcloud auth login`
```

gtunnel could not get an access token at startup, and the login did not finish or could not
start.

| Cause | Fix |
|---|---|
| No terminal: stdin or stdout is redirected, as under cron, a pipe or CI | A browser login cannot finish there. Run `gcloud auth login --configuration=<configuration>` once in a terminal, or use a credential that needs no login |
| The login was cancelled or failed | Run it again; `gcloud auth list` shows who is logged in |
| The login exited 0 but the probe still fails | The configuration gtunnel uses is not the one that was logged in. Check `gcloud config configurations list` against the account's `gcloud_configuration` |
| The account runs on a CI runner with an attached service account | There is no login to run. Give the runner's service account `roles/iap.tunnelResourceAccessor`; see [Running in CI](usage.md#running-in-ci) |
| The account names a `credential_file` | gtunnel never offers a login for it. The error names the file and ends with gcloud's own reason (`; gcloud said: ERROR: ...`): check that it exists, is a service-account key or a workload identity federation file, and that its identity is not disabled. `gtunnel doctor` names the file and repeats the reason |
| The account impersonates a service account | `gcloud auth login` is run without `--impersonate-service-account`, because it rejects that flag. It logs in the user whose credentials mint the impersonation token, so that user needs `roles/iam.serviceAccountTokenCreator` on the service account |

Which commands run the check, for which account, and what the prompt does: [Startup](usage.md#startup).

## `credential_file must be an absolute path`

A relative or `~` `credential_file` stops that account's tunnels with exit 2, naming the
account. Other accounts, and the commands that edit or list accounts, keep working:

```
gtunnel doctor                                   # names the account and the value
gtunnel account edit ci --credential-file /secrets/ci-key.json
gtunnel account edit ci --credential-file ""     # or clear it
```

`doctor --fix` leaves it alone: the right path is yours to choose.

## `Failed to parse .../config.toml`

A `config.toml` that cannot be read (a TOML error, or a value such as `log_level` that is not
one of the choices) stops every command, and `account add` and `init` refuse to write over it:
the error names the file and the line, and the file is left byte for byte as it was. Fix that
line, or move the file aside to start again with `gtunnel init`.

## A file written by a newer gtunnel

An older gtunnel reads a file a newer one wrote, and refuses to change it.

```console,ignore
$ gtunnel account add prod
Error: ~/.gtunnel/config.toml was written by a newer gtunnel (v3); upgrade this one
```

| You see | It means | Do |
|---|---|---|
| `written by a newer gtunnel (vN); upgrade this one` on `config.toml` or `tunnels.toml` | A second install, an open TUI or a downgrade is older than the file. Writing would drop what it cannot see | Upgrade that binary; `command -v gtunnel` shows which one runs |
| `  mesh  unsupported by this version (mesh_relay)` under `gtunnel list` | `tunnels.toml` holds a tunnel of a kind this version does not know. It is kept as written and cannot be started or edited here | Upgrade, or remove the entry by hand if it is stale |
| `run record <file> cannot be read by this version` under `gtunnel list`, and a `doctor` finding | A run started by another version, or a damaged file. Its ports stay reserved | Upgrade; if it is damaged, stop its process and delete the file |

## Connections drop after an hour

A pooled connection that sat idle comes back dead, or a client stalls and then recovers.

| Cause | Fix |
|---|---|
| IAP drops a session after one hour of inactivity, and a direct tunnel gives every connection its own session | Set the pool's idle lifetime under 60 minutes, or tunnel through a GCP instance with `--via`, which keeps one stream busy |
| gcloud is reconnecting: the log shows `Reconnecting with URL`, or a `4004` close | It retries from 1.5 s to 20 s apart for up to 15 minutes and resumes the session. The stall ends when it does |
| The log shows `Unable to reconnect within` | The 15 minutes ran out. Restart the tunnel |

The numbers and their sources are in [Limits](architecture.md#limits).

## Restarts after the laptop wakes

After the machine sleeps, a tunnel's restart count goes up by one and the tunnel is back shortly after. This is expected, not instability.

| Step | What happens |
|---|---|
| Asleep | ssh keepalive timers do not run, and gcloud's IAP websocket to the GCP instance is reset |
| Wake | gcloud notices the dead socket, ssh exits with 255, and the service manager restarts the tunnel |
| Recovered | The listener is back about 40 seconds after the wake |

The log shows the sequence (placeholder names; the shape, not a transcript):

```
Connection to bastion closed by remote host.
gcloud compute ssh exited with return code [255].
Local forwarding listening on 127.0.0.1 port 8443.
```

| You see | Meaning |
|---|---|
| One restart after each wake | Expected. The crash-loop state in the [health table](usage.md#the-tui) needs three restarts inside two minutes |
| A count that rises while the machine stays awake | Not the wake case. Read the log with `gtunnel logs <name>` and look for the cause |
| `Unable to reconnect within [900000] ms` | The network stayed down for gcloud's 15 minute window. The restart is the same one; see [Limits](architecture.md#limits) |

## A tunnel that is reconnecting

After a network change gcloud resumes its IAP session on its own and logs `Reconnecting with URL`
for each attempt. A probe that runs meanwhile fails, and a few failures in a row make the
watchdog call the tunnel degraded, restart it, or notify, although gcloud is already doing what a
restart would do.

`watch.reconnect_grace = true` (or `GTUNNEL_WATCH_RECONNECT_GRACE=true`) stops counting such a
probe. It is off by default, so nothing changes until you turn it on. With it on:

| Situation | What the watchdog does |
|---|---|
| A probe fails and the newest `Reconnecting with URL` is at most 60 seconds old | Does not count it, and writes `probe failed, not counted: gcloud has been reconnecting since <time>` to the tunnel's log |
| The reconnect attempts have gone on for five minutes | Counts the failure again, so a tunnel that cannot reconnect is still reported |
| Attempts more than 60 seconds apart | Are separate streaks: the five minutes start again |
| A probe passes | Is a pass; the grace only ever excuses a failure |

The times come from the log's own timestamps, so a log read late does not make an old attempt look
recent. Only a tunnel whose service is running is excused; a stopped one is judged as before.
The TUI applies the same grace to the notifications it sends while no watchdog is running.

## A partial outage

The watchdog already stops judging when this machine cannot reach IAP at all. A flaky Wi-Fi or a
captive portal is worse: IAP still connects, but some tunnels stop answering and others carry on,
so nothing looks like an outage and the tunnels that failed are counted, restarted and notified
one by one.

`watch.partial_outage = true` (or `GTUNNEL_WATCH_PARTIAL_OUTAGE=true`) adds a check to every pass.
It is off by default, so nothing changes until you turn it on. With it on, the pass first probes
every running tunnel once, together.

| What the pass finds | What it does |
|---|---|
| More than half of three or more tunnels failed | Counts nothing this pass, restarts nothing, and says once `N of M tunnels stopped answering at once, which reads as this machine's network` (the `degraded` switch) |
| Half or fewer, or fewer than three tunnels | Judges each tunnel as before. One or two tunnels are never read as a network, because a tunnel failing on its own looks the same |
| The next pass is back under the line | Says once `tunnels are answering again` (the `recovered` switch) and judges as before |

The first notification is written down in `run/watch.partial-outage`, so a long outage is one
alert and not one per pass. A refusal counts as a failure here: the check cannot tell a tunnel IAP
refused from one that went quiet, which is why a tunnel the supervisor parked for credentials is
left out. The cost is one more probe per running tunnel per pass, each an IAP connection.

The TUI, notifying while no watchdog is running, reads its own health round the same way: nothing
is counted that round, and it sends no outage notification of its own.

## What a network outage does

With the machine awake and the network gone (a flight, a VPN flap, a captive portal), watched
tunnels are kept, not stopped. They come back by themselves when the network does.

| Layer | During the outage | When the network returns |
|---|---|---|
| Watchdog | Each pass first connects to `tunnel.cloudproxy.app:443`. If that fails, no tunnel is judged and no breaker moves | The next pass judges tunnels as usual |
| Supervisor | gcloud exits on a network or timeout line. The job waits a random time from zero up to 10 s, then up to 20, 40, and up to 5 minutes, and starts again. None of it counts toward the restart budget. While it waits, it watches for a route or address change | Within seconds of a network change: after a 2 s settle, if `tunnel.cloudproxy.app:443` answers, it starts again after a random 0-5 s, never later than the wait would have ended. Without a change, the current wait ends as before, 5 minutes at the latest. After an early start that failed within `min_uptime`, the next wait runs in full. The first start that lives past `min_uptime` clears the wait |
| Notifications | The watchdog sends no "unhealthy" or "stopped" notification for the outage | A tunnel that stays down afterwards is reported as before |

`gtunnel list` may show a tunnel as down or unhealthy while the wait runs. A tunnel is
usually back seconds after the network, when joining it changed the default route or an
address; otherwise within 5 minutes at the latest, and sooner when the outage was short. On
macOS, launchd starts a job no sooner than 10 s after its previous start, so a wait that ends
early can still take up to 10 s. `restart.network_change = false`
(`GTUNNEL_RESTART_NETWORK_CHANGE`) keeps the full wait.

| You see | Meaning |
|---|---|
| `gtunnel watch --verbose` prints `the network is unreachable: no tunnel is judged this pass` | The gate is closed. The check is the same connect gcloud needs: `nc -zv tunnel.cloudproxy.app 443` |
| The log shows `Could not resolve host` or `No route to host` over and over | The supervisor is retrying, as intended |
| The log shows `the network changed and IAP is reachable: retrying now` | A route or address changed during the wait and the IAP connect succeeded, so the wait ended early |
| The log shows `the network changed but IAP is not reachable yet: still waiting` | Something changed, but the connect failed; the wait keeps its end, and only another change ends it early |
| The log shows `the last early retry did not hold: waiting the full time` | The previous wait ended early on a network change, and the tunnel failed again within `min_uptime`. This wait ignores network changes, so a captive portal or a noisy link cannot keep the retries fast. A run that lasts `min_uptime` clears it |
| The log shows `cannot watch for network changes (<error>): waiting the full time` | The routing socket could not be opened; the wait runs its whole length, as it did before |
| The network is up, `nc` connects, and a tunnel still does not come back | Not an outage. Read `gtunnel logs <name>`; a login problem still stops the job at once (see [What a token or API failure means](#what-a-token-or-api-failure-means)) |
| A captive portal is open | The connect succeeds, so the gate reads the network as up and tunnels are judged normally. Joining it can end one supervisor wait early; if the tunnel then fails within `min_uptime`, the next wait runs in full, so the waits still grow |

The design is in [decision 20](decisions.md#20-restarts-belong-to-launchd-and-systemd-and-readiness-is-a-file).

## A tunnel the watchdog restarted came back, or did not

The watchdog restarts a wedged tunnel as a stop and a start. A `gtunnel stop` or `gtunnel start` of yours in the seconds between them wins, and a watch pass that was killed in between is finished by the next one.

| You see | Meaning | Do |
|---|---|---|
| The tunnel stayed stopped after you stopped it during a restart | Expected. The log says `not restarting it: it was stopped or started by a person while the watch pass was restarting it` | `gtunnel start <name>` when you want it |
| The tunnel is up after a watch pass was killed (logout, `watch uninstall`) | The next pass found it stopped with a restart unfinished and started it once. The log says `restarting it: an earlier watch pass stopped it and ended before starting it` | Nothing |
| The tunnel is down after a killed pass and you stopped it afterwards | Expected: your stop is newer than the unfinished restart, so it is dropped, not obeyed | `gtunnel start <name>` |
| A tunnel the watchdog gave up on (`stopped after 4 restarts that did not hold`) was started by you and wedges again | It is watched again from your start: the breaker closes when the tunnel is found running, so a later wedge is restarted | Read the log for the cause |

The design is in [A restart and a person](architecture.md#a-restart-and-a-person).

## `no zone for account`

```
Error: no zone for account 'work': pass --zone, or set a default with gtunnel account edit work --zone <zone>
```

Exit code 2, before any request. An account saved without a default zone cannot run the
commands that reach an instance by zone: `add --via`, `add` and `run` to an instance, and
`relay up`.

| Fix | Command |
|---|---|
| For one command | pass `--zone europe-west1-b` |
| For the account | `gtunnel account edit work --zone europe-west1-b` |
| Find a zone | `gtunnel zones` lists the project's zones |

A tunnel through a destination group takes `--region` and needs no zone.

## Could not list projects

```
Could not list projects: GCP API error 403: ...
```

`init` and the TUI's account edit dialog list projects before asking for one. A failure
never blocks the account: the prompt falls back to a typed project id.

| Cause | Fix |
|---|---|
| The list is empty, or `403`, and the account lacks `resourcemanager.projects.get` | The search returns only projects the caller holds that permission on. Ask for a role that carries it (`roles/browser` does), or type the project id: the list is a convenience, and the project id is all gtunnel stores |
| `403` naming the Cloud Resource Manager API as disabled | `gcloud services enable cloudresourcemanager.googleapis.com --project <project>`, where `<project>` is the one the error names, then run `init` again |
| The login expired | `gcloud auth login`, see [above](#gtunnel-needs-a-logged-in-google-account) |
| No network | The line names the connection error; the typed field still works once the project id is known |
| The list is empty | The account sees no active project; type the id of one it can use |
| `did not end after 50 pages` | The server kept handing out page tokens; gtunnel stops rather than show a partial list. Type the project id |

## IAP firewall

The rule for a tunnel's port, and the relay's two rules, are listed in
[What GCP needs](gcp.md#access); `doctor` prints the exact command for the port it checks.

When `doctor` cannot list the project's firewall rules (the identity lacks
`compute.firewalls.list`, or the call failed), it prints one line per account, `could not read
firewall rules: <reason>; the IAP firewall check was skipped`, and judges no tunnel. Grant the
permission or run `doctor` again; the rule is not reported missing, because it was never looked for.

An Expose tunnel that returns 502 with no error in the log is usually the relay's
`gt-<acct>-lb-hc` rule: the load balancer's health check cannot reach the relay port
(`tcp:30000-30999` from `130.211.0.0/22` and `35.191.0.0/16`), so the backend has no healthy
instance.

## IAM

Every role, and what each is needed for, is in [What GCP needs](gcp.md#expose).

`doctor` checks `roles/iap.tunnelResourceAccessor` for every tunnel, for instances and destination groups alike.
The rest surface as a permission error at the moment the command runs.

## Cloud DNS managed zones

`gtunnel expose` and `gtunnel relay up` require a Cloud DNS managed zone in the GCP
project to publish public hostnames. If the project has none configured:

```
Error: No Cloud DNS managed zones in project 'example-dev-1a2b'. Create one with `gcloud dns managed-zones create`, then run `gtunnel domains add`
```

The command to create one, and the role it needs, are in [What GCP needs](gcp.md#expose).
Once created, register it with gtunnel:

```
gtunnel domains add my-zone
```

## A list that does not end

```
The list at https://compute.googleapis.com/... did not end after 50 pages; stopped so a partial list is not mistaken for the whole
```

gtunnel follows every page of a GCP list call (instances, zones, firewall rules, backend
services, DNS records, projects) and stops at 50. A server that never stops handing out page
tokens is reported as an error, not read as a short list, so a rule or instance that sits on a
later page is never reported missing. In `doctor` the line reads `could not read firewall rules`
and the IAP firewall check is skipped. Run the command again; if it repeats, the API is
faulty, and the same call through `gcloud` shows what it returns.

## NumPy

Without NumPy, gcloud's IAP tunnel falls back to a pure-Python socket loop and runs several
times slower. gcloud bundles its own Python, so the system's NumPy does not count.

```
$(gcloud info --format="value(basic.python_location)") -m pip install --user numpy
```

`--user` is for an SDK installed from a package (`/usr/lib/google-cloud-sdk` on Debian and
Ubuntu), whose Python is owned by root; drop it if pip can write to that Python's own
site-packages. gcloud's bundled Python reads your user site-packages by itself. A Python that
gcloud runs without site packages does not, and needs the variable too:

```
gcloud info --format="value(basic.site_packages)"   # False: the variable is needed
export CLOUDSDK_PYTHON_SITEPACKAGES=1
```

A service takes the variable from your shell when it is written, so `gtunnel restart <name>`
after exporting it.

`doctor` asks gcloud which Python it runs and whether with site packages, then imports NumPy
the same way, and its advice says whether `--user` and the variable apply. gcloud before 591
also printed `consider installing NumPy` in a tunnel's log, and `doctor` still reports a tunnel
whose log carries it; gcloud 591 prints nothing, so a log without that line proves nothing.

To see what `doctor` sees:

```
PY=$(gcloud info --format="value(basic.python_location)")
"$PY" -c "import numpy; print(numpy.__version__)"   # add -S if site_packages is False
```

## Services

gtunnel manages these for you. These are the commands to inspect one by hand.

### macOS, launchd

```
launchctl list | grep gtunnel
launchctl print gui/$(id -u)/com.gtunnel.<account>.<name>
launchctl kickstart -k gui/$(id -u)/com.gtunnel.<account>.<name>
launchctl bootout gui/$(id -u)/com.gtunnel.<account>.<name>
cat "$HOME/.gtunnel/agents/com.gtunnel.<account>.<name>.plist"
```

A plist in `~/Library/LaunchAgents` means auto-start is on for that tunnel, nothing more; a
stopped tunnel is a label launchd does not have. Turn it off with `gtunnel autostart <name> --off`
or `A` ([why the file is the flag](architecture.md#service-lifecycle)).

### Linux, systemd user units

```
systemctl --user status gtunnel-<account>-<name>.service
systemctl --user restart gtunnel-<account>-<name>.service
journalctl --user -u gtunnel-<account>-<name>.service -f
cat ~/.config/systemd/user/gtunnel-<account>-<name>.service
```

A user unit stops when the last session of the user ends. For tunnels that must survive a
logout:

```
loginctl enable-linger $USER
```

A service that starts and dies at once is almost always PATH: gtunnel writes gcloud's
directory into the unit, and `gtunnel restart <name>` rewrites it after gcloud moves.

## Notifications do not appear

Notifications are off until turned on (`N` in the TUI). With them on, only the watchdog notifies
while the TUI is closed, so `gtunnel watch install` must have run.

| Platform | What delivery needs | Check |
|---|---|---|
| macOS | `osascript`, part of macOS. Notifications for Script Editor (or `terminal-notifier`) allowed in System Settings, Notifications | `osascript -e 'display notification "test"'` |
| Linux | A session D-Bus and a notification service on it: every desktop environment runs one; a bare window manager needs one such as `dunst` or `mako`. No package is needed for gtunnel itself | `busctl --user list \| grep org.freedesktop.Notifications` |

### Blocked by endpoint security software

On macOS `osascript` is a script interpreter started with an inline script by an unsigned program,
which security products watch for. A notification that could not be delivered then reads
`osascript: killed by signal 9, which is how endpoint security software ends a program it blocks`,
and the product's own console shows the detection. Two ways out, the first one better:

| What | How |
|---|---|
| Ask the security team to allow it | By path (`command -v gtunnel`, or the Homebrew `bin` it links to) or by the release's SHA-256, which is in the `.sha256` file beside the download and changes every release. gtunnel is not code-signed with an Apple Developer ID, so there is no signing identity to allow |
| Stop using `osascript` | `brew install terminal-notifier`, then `notifications.osascript = false` in `config.toml` (or `GTUNNEL_NOTIFICATION_OSASCRIPT=false`). Without `terminal-notifier` nothing is shown, and `doctor` says so |

With `osascript` switched off, `doctor` checks that `terminal-notifier` is on `PATH` and does not
start `osascript`.

`gtunnel doctor` runs these checks while notifications are on (see [doctor](commands.md#doctor)).
A notification that could not be delivered leaves one line on stderr when the command ends,
naming each notifier tried; for the watchdog that is its log, `<config>/logs/watchdog.log`
(`gtunnel watch status` prints the path). Captured in a Linux container with no session bus:

```console,ignore
notification not delivered: session bus: failed to connect to `unix:path=/run/user/0/bus`: No such file or directory (os error 2); notify-send: not installed
```

A session bus started by the X session rather than by systemd (`dbus-launch`) is invisible to
the watchdog's user unit. `doctor` names it; the fix is
`systemctl --user import-environment DBUS_SESSION_BUS_ADDRESS`, run once per login.

## Cost

Access mode creates nothing and costs nothing beyond egress.

| Item | Scope | Approximate cost |
|---|---|---|
| Global forwarding rule | Per account | USD 18/month |
| e2-micro relay instance | Per account | USD 7/month, free tier in some US regions |
| Managed certificate | Per domain | Free |
| Backend service, named port, DNS record | Per tunnel | Free, DNS queries billed per million |

So a relay is about USD 25/month per account, and a tunnel on top of it is free.
`gtunnel relay down` removes all of it; `gtunnel reset` does not.

## Leftovers

`gtunnel doctor --fix` removes, after asking:

| Finding | What it removes |
|---|---|
| Stale local record | A tunnel in `tunnels.toml` with no service installed |
| Stale reservation | An `expose` that claimed a name and relay port in `tunnels.toml` ten minutes ago and never finished, so the port stays held. A reservation is not a tunnel: `list`, `status` and the TUI do not show it |
| Dead ephemeral | A `run` record whose process is gone |
| Auto-start drift | Nothing: the service manager is brought to the `auto_start` in `tunnels.toml` |
| Missing watchdog | Nothing: the watchdog agent is installed |
| Unreadable run directory | Nothing: it is reported, and the checks that need the live runs are skipped. Fix the directory's permissions, then run `doctor` again |
| Relay out of date | Nothing: it is reported, and `gtunnel relay up` updates the relay's startup script and health check in place |
| Orphan service | A `com.gtunnel.*` plist (macOS) or `gtunnel-*.service` unit (Linux) that no record in `tunnels.toml` produces a label for, which would otherwise keep its port at login. Only a service that belongs to this config directory counts: the plist in `<config dir>/agents`, or a `LaunchAgents` plist or systemd unit whose log path is under `<config dir>/logs/`. A file whose log path cannot be read is left alone, and so is a loaded job that came from another config directory. The watchdog is never reported |
| Orphan backend | A backend service whose description is `gtunnel:<account>` and that no tunnel in `tunnels.toml` claims |
| Orphan host rule | A host rule on the relay's URL map for a hostname no tunnel claims |
| Orphan named port | A named port starting `gt-` on the relay's instance group that no tunnel claims |
| Orphan DNS record | An A record aimed at the relay that one of the above still ties to the tunnel |

Each claim is re-checked against `tunnels.toml` and the live runs right before removal, so a
tunnel created during the scan is never removed. Only backend services carry the
`gtunnel:<account>` tag, so a hand-made backend is left alone even when its name matches.
Host rules and named ports live on the relay's own URL map and instance group.

A DNS record set has no description, so aiming at the relay is not proof of ownership.
gtunnel removes one only while a tagged backend, host rule or named port ties it to the same
tunnel; any other record aimed at the relay is reported with its
`gcloud dns record-sets delete` command and left in place.

`<config>/tunnels.lock is held by another gtunnel process` (or `config.lock`) means the
command waited 5 seconds (`gcp.lock_deadline`) for another gtunnel to finish saving. The usual
holder is a `gtunnel` waiting on a prompt or in a stopped terminal: find it with
`pgrep -fl gtunnel` and end it. A leftover `.lock` file is harmless, because the process holds
the lock, not the file; delete it only when no gtunnel runs.

To confirm nothing is left in GCP after `relay down`:

```
gcloud compute forwarding-rules list --filter="name~^gt-"
gcloud compute backend-services list --filter="name~^gt-"
gcloud compute instances list --filter="name~^gt-"
```

### A row tagged `[not managed by gtunnel]`

| Symptom | Meaning |
|---|---|
| The row is listed from the first refresh | It is real: an IAP process forwarding a port no tunnel in `tunnels.toml` and no run record owns. Find it with `lsof -nP -iTCP:<port> -sTCP:LISTEN`, then stop it or take it over with `m` in the TUI |
| A tunnel you started a moment ago shows as a stranger briefly | Not expected: a process on a port one of your tunnels owns is never listed, whichever account started it. If you see this, report it with the `ps` line |
