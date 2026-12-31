# Architecture

[Home](../README.md) / [Usage](usage.md) / [Commands](commands.md) / [Configuration](configuration.md) / Architecture / [Troubleshooting](troubleshooting.md)

What runs on your laptop, what lands in GCP and under which name, so you can audit every
resource gtunnel touches.

## Access mode

A local port forwarded to a port inside the VPC. Nothing is created in GCP: IAP already
accepts the connection, and the only requirement is a firewall rule that lets IAP's range
reach the target port. The TUI's instance picker reads the project's VPC firewall rules once
to mark the instances such a rule reaches (`iap`) and lists them first; it hides stopped
instances and GKE nodes until `Tab`.

Both inward paths, in one picture: the upper one is access mode, the lower one is the jump
tunnel described in the next section.

![Access and jump tunnels: a client on localhost reaching a GCP instance through IAP, and a second client reaching a host behind a bastion](images/architecture/gtunnel-access-jump.png)

The `<zone>` is saved with the tunnel. `add` reads it from the project (one compute
`aggregated/instances` list filtered by the instance name) unless `--zone` is given, so the
record always holds the instance's own zone.

The service runs:

```
gcloud compute start-iap-tunnel <instance> <remote-port> \
  --local-host-port=localhost:<local-port> --zone=<zone> \
  --configuration=<configuration> --project=<project> --verbosity=info \
  [--impersonate-service-account ...]
```

`--verbosity=info` makes a working tunnel say so, because gcloud's per-connection lines are
`log.info` and its default is `warning`. It and ssh's `LogLevel` below follow the configured
level ([One level, two scales](troubleshooting.md#one-level-two-scales)). The service also sets
`PYTHONUNBUFFERED=1`: Python block-buffers a stdout that is not a terminal, so a line would
wait for 4 KiB or the process exit.

Before it listens, gcloud opens and closes one IAP WebSocket to check the target (local-port
mode only). A restart the service manager makes on its own, within 10 minutes of a run that
listened, adds `--iap-tunnel-disable-connection-check` and saves that handshake; a start a
person or the watchdog asked for keeps it. The supervisor of such a run ends gcloud itself on a
credential failure a client meets, since gcloud no longer exits on one. See [Restarts that
skip the connection check](configuration.md#restarts-that-skip-the-connection-check).

With `--dest-group` the target is an IAP destination group instead of an instance, which
reaches a host that is not a compute instance.

## Jump tunnels

`--via <instance>` reaches a host only that instance can reach: a private GKE control plane, a
managed database on a private address, anything in the VPC with no IAP endpoint. In the
diagram's lower path IAP stops at the bastion, and the hop to `db.internal` is an `ssh -L`
forward from the far side. It is a different gcloud command, not a flag:

```
gcloud compute ssh <instance> --zone=<zone> --tunnel-through-iap --quiet \
  --configuration=<configuration> --project=<project> --verbosity=info \
  [--impersonate-service-account ...] -- \
  -N -o ConnectTimeout=30 -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
  -o ServerAliveCountMax=3 \
  -o LogLevel=DEBUG -L <local-port>:<host>:<remote-port>
```

`--verbosity` governs gcloud, not the `ssh` it execs, so the forward carries its own
`LogLevel`; one setting drives both, mapped in
[One level, two scales](troubleshooting.md#one-level-two-scales).

Because the command is `ssh`, not `start-iap-tunnel`, gcloud has no local listener, so nothing
prints `Listening on port`; the keepalive options are what notice a dead bastion, which
SSH would otherwise hold a forward open against, and `ConnectTimeout=30` ends a handshake
that stalls behind IAP, which the keepalives cannot because they start after login.

## Expose mode

A relay instance holds a reverse SSH tunnel back to your laptop. A global HTTPS load balancer
terminates TLS and sends each hostname to the relay port that belongs to that tunnel.

![Expose mode: a visitor reaching a global HTTPS load balancer, which forwards to a relay instance holding a reverse SSH tunnel back to the laptop, with IAP sign-in in front for a gated tunnel](images/architecture/gtunnel-expose-mode.png)

The load balancer is drawn as one card. A request crosses forwarding rule, HTTPS proxy and
cert map, URL map (one host rule per tunnel), the tunnel's backend service, and the instance
group, whose named port selects the relay port; the DNS A record resolves to the global
address. Names are in [What belongs to whom](#what-belongs-to-whom).

A gated tunnel, `expose --private`, also turns on IAP for its backend service, so a visitor
signs in with Google before a request reaches the relay. `list` and the TUI show its mode
as `gated` rather than `public`.

Every backend service is created with a `timeoutSec` of 3600 (`expose.backend_timeout`, see
[configuration](configuration.md)), a 30 second connection-draining timeout and request logging
stated as off. The load balancer's own default is 30 seconds, which for a websocket is the
longest it may stay idle, so without the longer value hot reload and server-sent events
reconnect in a loop and a slow upload fails with a 502 or 504. GCP closes every websocket at
24 hours regardless.

The tunnel process runs:

```
gcloud compute ssh <relay-instance> --zone=<zone> --tunnel-through-iap --quiet \
  --configuration=<configuration> --project=<project> --verbosity=info \
  [--impersonate-service-account ...] -- \
  -N -o ConnectTimeout=30 -o ExitOnForwardFailure=yes -o ServerAliveInterval=30 \
  -o ServerAliveCountMax=3 \
  -o LogLevel=DEBUG -R 0.0.0.0:<relay-port>:localhost:<local-port>
```

Without `ExitOnForwardFailure=yes`, SSH stays up after the remote bind fails and the tunnel
looks healthy while serving nothing. The relay's startup script sets
`GatewayPorts clientspecified` so the `0.0.0.0` bind is accepted and the load balancer's
health check can reach the port.

It writes these as a drop-in, `/etc/ssh/sshd_config.d/gtunnel.conf`, together with
`ClientAliveInterval 15` and `ClientAliveCountMax 2`. sshd's default never probes a client, so
after a laptop sleeps or changes network the relay keeps the dead session's listener for about
two hours, and the reconnect fails with `remote port forwarding failed`. With the probes sshd
drops a silent session in about 30 seconds and the port is free again.

Until then the supervisor retries without spending the restart budget, for a bounded time
([The restart budget](configuration.md#the-restart-budget) has the wait). `relay up` waits for the startup script to print `gtunnel-relay-ready` on the serial
console before it returns, so an `expose` straight after it never binds on loopback only.

The bind is on every interface because the load balancer connects to the relay's internal
address, so the VPC firewall alone decides who else can. The startup script therefore also
installs an `nftables` table, `gtunnel_relay`, that drops `30000-30999` from every source but
the load balancer's ranges (`130.211.0.0/22`, `35.191.0.0/16`). It is what keeps `--private`
meaningful: a VM in the same VPC cannot reach a tunnel's relay port directly, even under a
rule such as `default-allow-internal`, so IAP sign-in is not skipped. The table is rewritten
on every run of the script, which `relay up` applies to an existing relay too. It does not
cover SSH on port 22, which only IAP reaches. It protects the relay VM only and does not replace
reviewing the network's other rules.

Every relay resource that has a wanted shape is converged, not only created: `relay up` reads
the health check, each backend service and the relay's startup script, and writes only what
differs. `expose`, `start` and `restart` converge the tunnel's backend the same way.

## What belongs to whom

| Scope | Resource | Name | Created by |
|---|---|---|---|
| Per account | Relay instance | `gt-<acct>-relay` | `relay up` |
| Per account | Instance group | `gt-<acct>-ig` | `relay up` |
| Per account | Health check | `gt-<acct>-hc` | `relay up` |
| Per account | Default backend | `gt-<acct>-default` | `relay up` |
| Per account | URL map | `gt-<acct>-urlmap` | `relay up` |
| Per account | HTTPS proxy | `gt-<acct>-https` | `relay up` |
| Per account | Global address | `gt-<acct>-ip` | `relay up` |
| Per account | Forwarding rule | `gt-<acct>-fr` | `relay up` |
| Per account | Firewall, IAP to SSH | `gt-<acct>-iap-ssh` | `relay up` |
| Per account | Firewall, health check to 30000-30999 | `gt-<acct>-lb-hc` | `relay up` |
| Per account | Certificate map | `gt-<acct>-certs` | `relay up` |
| Per domain | Certificate and DNS authorization | `gt-<acct>-<domain-slug>`, `...-auth` | `domains add` |
| Per tunnel | Backend service | `gt-<acct>-<tunnel>` | `expose`, `run --public` |
| Per tunnel | Instance-group named port | `gt-<tunnel>` | `expose`, `run --public` |
| Per tunnel | URL-map host rule | the hostname | `expose`, `run --public` |
| Per tunnel | Cloud DNS A record, TTL 60 | `<tunnel>.<domain>.` | `expose`, `run --public` |

Both firewall rules target the tag `gt-relay`, which only the relay instance carries. Every
backend service gtunnel creates carries `description: gtunnel:<account>`; how `doctor --fix`
uses that tag, and when it counts a host rule, named port or DNS record as its own, is in
[Leftovers](troubleshooting.md#leftovers).

Port ranges: local ports 15000-15999, relay ports 30000-30998. Relay port 30999 is the
default backend, which has no listener, so an unknown hostname gets a 503 instead of
reaching another tunnel.

### What `relay up` creates and `relay down` removes

![What relay up creates: on your laptop, gtunnel relay up creates the per-account resources once (HTTPS front end with global address, forwarding rule and HTTPS proxy; URL map with default backend and health check; relay instance and its instance group; firewall rules gt-ACCT-iap-ssh and gt-ACCT-lb-hc; certificate map gt-ACCT-certs), gtunnel domains add creates the per-domain certificate, DNS authorization and apex and wildcard certificate-map entries, and gtunnel expose or run --public creates the per-tunnel backend service and named port, URL-map host rule and Cloud DNS A record with TTL 60, all in GCP example-prod-3c4d; the certificate-map entries are added to the certificate map and the host rule to the URL map](images/architecture/gtunnel-relay-resources.png)

![Several services, one relay: web, api and docs on your laptop are each a supervised ssh -R session over IAP to one relay instance in the VPC; a global HTTPS load balancer with a host rule and Cloud DNS A record per service fronts the relay for visitors; the 30 second machine watchdog probes the supervisors and the TUI polls the load balancer every 5 seconds, both dashed](images/architecture/gtunnel-multi-service-relay.png)

Every published service is its own supervised session to the same relay, on its own relay port.

`relay down` removes the per-account and per-domain halves, in dependency order: forwarding
rule, HTTPS proxy, global address, URL map, default backend, health check, each domain's
certificate-map entries, certificate and DNS authorization, the certificate map, the instance
group, the relay instance, then both firewall rules. It **refuses** while any expose tunnel or live
`gtunnel run --public` still holds a route — `--force` deletes those tunnels' routes and
services first. Before it deletes anything it looks for backend services that still point at the
relay's instance group: one that gtunnel tagged (an orphan left by a `run --public` killed before
its cleanup) is deleted after the URL map, and one that gtunnel did not create stops the teardown
by name, with the relay untouched. A per-account lock held for the whole teardown makes `expose`,
`run --public` and `relay up` refuse meanwhile instead of building a route into a group that is
about to be deleted. It never touches the Cloud DNS managed zone, which is yours.

## Process model

![Process model: on your laptop the gtunnel CLI / TUI reads and writes tunnels.toml and config.toml, installs one per-tunnel service (launchd plist / systemd unit) that runs gtunnel __supervise, which runs the gcloud child process and writes the tunnel log logs/&lt;account&gt;-&lt;name&gt;.log; the CLI reads that log and polls the Compute, Cloud DNS, Certificate Manager, IAP and Monitoring REST APIs in GCP; one machine watchdog (launchd StartInterval / systemd timer) runs gtunnel watch --once, which probes each service, writes breakers.toml and writes the log](images/architecture/gtunnel-process-model.png)

| Concern | Decision |
|---|---|
| Supervision | launchd on macOS, systemd `--user` on Linux. Both restart on failure. The supervisor answers a stop at once, during its restart backoff too. When gcloud exits it stops the rest of gcloud's process group (ssh, the IAP proxy), and a supervisor that was killed leaves its group's id beside the ready file for the next one to end, so nothing is left holding the port |
| Retries after a wake or a login | A wake, a login or the end of an outage fails every tunnel at the same moment, and a fixed doubling would keep them failing together, each retry a `gcloud` start that reads the credential store and asks Google for a token. So nothing waits a fixed time. The supervisor's restart and network waits and the breaker's restart schedule are each drawn from zero up to their doubling (`src/daemon/backoff.rs`, one function for all three); the network wait's numbers are in [What a network outage does](troubleshooting.md#what-a-network-outage-does). The network wait also ends early when the routing socket reports a route or address change and IAP answers, after a draw of its own from 0-5 s, because every supervisor sees the same change at the same instant. A supervisor that launchd or systemd started on its own waits a random 0-3 s before its first `gcloud`; one started by `gtunnel start` or the watchdog skips that wait, told apart by `run/<label>.asked`, which `start` writes and the supervisor deletes. The watchdog pauses a random 0-2 s before each restart in a pass, ahead of the stop so the tunnel is not down for it, and before each tunnel it starts after a renewed login; `gtunnel start --auth-expired` and the MCP tool have a person waiting and do not pause. The TUI keeps one client per account for the session, so a round over several public tunnels fetches one token |
| Reboot | Auto-start is per tunnel; off by default, toggled with `A` in the TUI or `autostart`. How each platform holds it is under [Service lifecycle](#service-lifecycle) |
| Wedged tunnels | Supervision only catches a process that exits. A tunnel that stays up and refuses connections is caught instead by one watchdog job for the whole machine, which wakes every 30s by default (`watch.interval`), makes one pass over every tunnel and exits. It is an interval job rather than a supervised one precisely because it is supposed to exit every time |
| PATH and environment | A daemon does not inherit a shell, so gcloud's directory is written into the unit. Without it the service dies at every start. The gcloud, proxy and CA variables and every `GTUNNEL_RESTART_*` variable the shell sets go with it, because the supervisor reads its restart settings from its own environment; a test holds that list to the `[restart]` keys. The rewrite after an upgrade keeps the values the definition already holds, restart settings included, so a shell without the export cannot undo it. A `GTUNNEL_CONFIG_DIR` set at install time is written in too, into the tunnel's service and the watchdog's, resolved to an absolute path, so the supervisor and the watchdog read the `config.toml` they were installed from; the service manager starts them from its own directory, where a relative path would point elsewhere. See [Variables a service takes from your shell](configuration.md#variables-a-service-takes-from-your-shell) |
| Credentials | None stored ([decision 1](decisions.md#1-gtunnel-stores-no-credential)). Each API call takes its token from `gcloud auth print-access-token --format=json` for the account's configuration, reusing it until 5 minutes before the expiry gcloud reports (`gcp.token_ttl` caps that), and a `401` fetches a new one once. An account with a `credential_file` adds `--credential-file-override=<path>` to every gcloud call. The Google API base URLs are fixed in a release build; a debug build lets `GTUNNEL_TEST_GCP_ENDPOINT` point them at one test server, which is how the binary-level tests fake GCP |
| Lists | A GCP list call is read to its last page, bounded at 50 pages and an error beyond that, so an entry on a later page is never read as absent. Looking up one Cloud DNS record asks for it by name and type and never lists the zone. See [A list that does not end](troubleshooting.md#a-list-that-does-not-end) |
| Ephemeral runs | `run` writes a record with gcloud's pid and that pid's start time, so `list`, the TUI and `doctor` see it and a recycled pid reads as gone, as does an exited process its parent has not reaped yet. A pid the system cannot inspect is unknown, never gone, so `reset` waits on it rather than delete under it. Nothing on a run's way out, and no command after `reset`, creates the config directory again. Every exit path stops gcloud's process group and tears the route down, including signals. A run and a saved tunnel never share a name in one account: `run` refuses a saved name, and `add`, `expose`, `rename` and `move` refuse a live run's |
| TUI polling | Discovery, metrics and health are three pollers (health reuses the metrics probe where one ran), each with at most one round in flight: a round slower than its period is waited for, never started again on top of itself. A result carries the generation its round began under and is dropped when that is no longer current, which is what an account switch does to every round begun for the old account. Every `gcloud`, `launchctl` and `systemctl` call is bounded (30s and 10s; the 10s is `service_call_timeout`, see [Settings the environment can override](configuration.md#settings-the-environment-can-override)) and fails with `<command> timed out after <n>s`; the child is killed on timeout. The `lsof` and `ps` reads run on the blocking pool. `delete` treats a timed-out stop as a failure and keeps the record, because removing it would orphan a job that may still be running |
| Strangers | A `[not managed by gtunnel]` row is an IAP process nothing here accounts for. One `ps` snapshot is read, then a process is gtunnel's if it forwards a port that any account's `tunnels.toml` entry or any run record owns, or if it sits below a pid launchd or a run record names. The port is tried first because launchd reports a supervisor's pid before the supervisor has spawned its gcloud child, and a verdict that depends on that gap is a verdict that depends on timing |
| Concurrent writes | Read-modify-write against a fingerprinted resource (URL map, named ports) retries `gcp.fingerprint_attempts` (5) times on HTTP 412 |
| Metrics | Latency every 5s, and health every 5s from the same probe: the health round skips a tunnel the metrics round probes that tick, because each probe is one IAP connection to the instance, and keeps the tunnels the metrics round does not cover. A direct tunnel (`instance`, `dest_group`) is not probed at all while clients are connected (they are its health signal; the last latency and verdict stand), and while idle it is probed every 5s only as the selected row, otherwise every 30s (`IDLE_PROBE_EVERY`, the watchdog's interval). At 5s that is 720 IAP connections an hour per tunnel, and on a bastion's port 22 a pre-auth sshd line each. A SOCKS tunnel's probe (a CONNECT to the instance's own sshd over the tunnel's session) opens no IAP connection but is a session on that sshd, so it follows the same rule; a jump tunnel's probe opens neither and keeps every round. The first verdict is always taken. Load-balancer request counts every 60s over a 10-minute window. Connections are sampled every 500ms from one `lsof` listing covering every tunnel, and the 5s figure is the peak of that window: a request shorter than the window would otherwise be missed entirely |
| What counts as healthy | The probe half-closes and reads the far end. Bytes are an answer; silence for the whole budget is not. A close with no bytes is ambiguous, because gcloud closes after IAP refuses and a Postgres, Redis or HTTP server closes when it sees no request, so the tunnel's own log decides: the close is healthy unless the log gained a refusal line (`4003`, `4033`, `Reauthentication required`, `gcloud auth login`, `Error while connecting`, or an ssh `open failed`) while the probe was open. The log is read 250 ms after the close, and a log that cannot be read counts the close as healthy |

### Service lifecycle

One diagram for both platforms: the shape is the same and only the manager differs.

![Service lifecycle: gtunnel add records the tunnel in tunnels.toml (name, account, target, local port), gtunnel start or s in the TUI writes the definition labelled com.gtunnel.ACCOUNT.NAME, then on macOS launchctl bootstrap loads CONFIG/agents/LABEL.plist and on Linux systemctl --user start loads ~/.config/systemd/user/LABEL.service; both run the gcloud child process, which on any other non-zero exit is restarted by KeepAlive or Restart=on-failure RestartSec=5, while credentials expired leaves it Stays down with run/LABEL.auth and auth expired until gtunnel start clears it; A toggles auto-start, which on macOS is ~/Library/LaunchAgents/LABEL.plist starting at login and on Linux is systemctl --user enable plus loginctl enable-linger](images/architecture/gtunnel-service-lifecycle.png)

A restart cannot renew a login, so a supervisor that sees gcloud die of `Reauthentication required` (or of a denied impersonation, an invalid key or a missing configuration) stops the loop and leaves `run/<label>.auth` behind, holding the failure's name (`login-expired`, `impersonation-denied`, ...), which keeps `list` on `auth expired` or `credentials refused` after the log goes quiet. It exits 0 on macOS, where `KeepAlive` restarts every non-zero exit, and 78 on Linux, which the unit lists in `RestartPreventExitStatus`. `gtunnel start`, and the supervisor itself, clear the marker. A supervisor that spends its [restart budget](configuration.md#the-restart-budget) writes `run/<label>.crash` instead and exits the same way.

The opposite case is a gcloud that exits 0 without being asked to stop. `launchd` (`SuccessfulExit:false`) and `systemd` (`Restart=on-failure`) read 0 as finished, and on macOS 0 is also the park code above, so the tunnel would stay down with nothing in the log. The supervisor logs `gcloud exited 0 on its own, restarting` and exits 1, which is outside `RestartPreventExitStatus` and does not spend the restart budget. A stop that `stop`, `delete` or a signal asked for still ends the job. So does a stop the supervisor made itself after a client found the login refused: that exit parks with the marker whatever gcloud answered the stop with, 0 included.

Nothing in the supervisor notices the login being renewed, so the watchdog does. Once per pass, for each account with at least one `login-expired` marker, it fetches a token for that account (one fetch per account, bounded like every gcloud call, and only when the network gate says IAP is reachable). A token that works clears each of the account's `login-expired` markers and starts those tunnels; one that fails changes nothing. The other stopping failures are never resumed, because a new login does not change them. `gtunnel start --auth-expired` and the MCP `gtunnel_start_tunnel` with `auth_expired: true` run the same step on demand. The diagram's `Stays down` box ends at `gtunnel start`, which remains true; the watchdog is a second way out of it.

#### A restart and a person

The watchdog restarts a wedged tunnel as a stop and a start, with seconds between them, and the service manager reports a tunnel the watchdog stopped and one a person stopped as the same stopped tunnel. Three rules keep the two from undoing each other. All three read what is already there: the pass lock, the breaker file and the lifecycle ledger that `start` and `stop` write.

| Race | What decides it |
|---|---|
| A person starts a tunnel the watchdog parked in `Stopped` before the next pass | A pass that finds the tunnel running closes the breaker: nothing but a person brings a parked tunnel back. A later wedge counts and is restarted as for any other tunnel |
| A person stops (or starts) a tunnel between the watchdog's stop and its start | After the stop, the watchdog reads the lifecycle ledger, where `stop` and `start` record a person's row before they act, and the supervisor's crash marker. A row at or after the pass's first look, or a marker, means the start is not sent. The ledger is read in whole seconds and a tie goes to the person |
| The pass dies between its stop and its start (logout, `watch uninstall`, a kill) | The row in `breakers.toml` gets a `restarting` entry, written before the stop and cleared after the start. A later pass that finds the entry and the tunnel not running starts it once, unless a person acted since the entry was written. A tunnel that runs just clears it, and a service manager that does not answer leaves it for the next pass |

A start the watchdog sends from an entry is logged in the tunnel's log as `restarting it: an earlier watch pass stopped it and ended before starting it`. A restart given up for a person is logged as `not restarting it: it was stopped or started by a person ...`.

The two auto-start mechanisms are not symmetric, and the asymmetry is deliberate. On macOS
the flag *is* the file: launchd loads everything in `~/Library/LaunchAgents` at login, and a
`KeepAlive` job runs the moment it is loaded, so a definition left there would start whether
or not anyone asked. That is why the copy gtunnel loads and unloads itself lives in
`<config>/agents/` instead. On Linux the unit always lives in one place and `enable` is a
separate switch, with `loginctl enable-linger` deciding whether it survives a logout.

## Limits

An IAP tunnel is a WebSocket to Google, and Google publishes few numbers about it. Each row
names where it comes from.

| Fact | Source |
|---|---|
| No published quota on connections, bandwidth or tunnels. IAP "isn't intended for bulk transfer of data" and may rate-limit abuse | Google Cloud, IAP "Using TCP forwarding" |
| A session is dropped after one hour of inactivity | Same page |
| `start-iap-tunnel` opens one WebSocket and one thread per local TCP connection, with no cap; the listen backlog is 128 | gcloud 590, `command_lib/compute/iap_tunnel.py` |
| A dropped WebSocket is retried from 1.5 s up to 20 s apart, for up to 15 minutes | gcloud 590, `api_lib/compute/iap_tunnel_websocket.py` |
| Close code `4004` means IAP wants reauthentication; the session resumes. Every other close ends it: `4010` is the target hanging up (IAP FAQ: "connection closed by destination") | gcloud 591, `api_lib/compute/iap_tunnel_websocket_helper.py`; Google Cloud, IAP FAQ |
| A client that does its own SSH over a direct tunnel to port 22 keeps its session only while it answers the server's keepalives: a client that freezes or crashes loses it (IAP `4010`). A `socks` tunnel moves the session into gtunnel's ssh | sshd `ClientAliveInterval`/`ClientAliveCountMax`; Google Cloud, IAP FAQ |
| A tunnel through a GCP instance carries every connection over one WebSocket, kept busy by `ServerAliveInterval=30` | gtunnel, `src/tunnel.rs` (the command shown under [Jump tunnels](#jump-tunnels)) |
| Every tunable setting resolves in one place: a variable beats `config.toml`, which beats the default | gtunnel, `src/settings.rs`; [Settings the environment can override](configuration.md#settings-the-environment-can-override) |
| A gcloud that keeps dying before `min_uptime` stops its job after `max_restarts` fast failures | gtunnel, `src/restart_budget.rs`; [The restart budget](configuration.md#the-restart-budget) |
| The relay VM boots from an image family once and is never patched. With no external IP it reaches no package mirror unless the VPC has Cloud NAT, and a kernel update still needs a reboot. `relay up --recreate` rebuilds the VM and drops every exposed URL while it runs; `doctor` flags a relay older than 90 days | gtunnel, `src/gcp/compute.rs`, `src/doctor.rs`; [relay](commands.md#relay) |

The two shapes pay differently.

| | Direct tunnel (`instance`, `dest_group`) | Through a GCP instance (`jump`) |
|---|---|---|
| Cost of a connection | One WebSocket and one TLS handshake each | A channel on the one WebSocket |
| One hour idle | Cuts that connection. An application's TCP keepalive does not help: it never leaves the local socket | Does not apply: ssh's keepalive keeps the one stream busy |
| Shared fate | None | Every connection rides one stream |

A relay serves one laptop per account. The relay ports are handed out from the laptop's own
`tunnels.toml`, so a second laptop on the same account would hand out ports the first already
holds, and `relay down` from either would remove the shared load balancer under the other's
URLs. A second laptop on the same account is not supported.

Measuring a machine's own cost is one command, `scripts/measure-tunnels.py PORT [PORT ...]`. It
reports, per local port, the processes a tunnel runs and their resident memory, and the time to
the local accept (loopback, not IAP). `--first-byte` times a connect to the far end's first byte
instead, `--start NAME PORT` the time from `gtunnel start` to a listening port, and
`--time-listening -- CMD` the time until gcloud prints `Listening on port`. It measures what this
machine runs, not what IAP allows. One run is recorded under [Measured baseline](#measured-baseline).

Capacity is unmeasured. No test has recorded how many concurrent visitor connections one exposed
URL carries, or what a large transfer does to the rest: every connection of a tunnel shares one
ssh connection over one IAP WebSocket into the relay, which is an `e2-micro` unless
[`relay.machine_type`](configuration.md#the-relays-machine-type) says otherwise. Do not read
the absence of a limit above as headroom.

gcloud's WebSocket path is pure Python and slow without NumPy. When its Python lacks it, gcloud
logs `consider installing NumPy` and `gtunnel doctor` reports the tunnel. Google's fix is two
steps, both needed:

```
$(gcloud info --format="value(basic.python_location)") -m pip install numpy
export CLOUDSDK_PYTHON_SITEPACKAGES=1
```

Then `gtunnel restart` the tunnel, so its service takes the variable from your shell.

What to do about it:

| If | Then |
|---|---|
| A pool holds connections idle for an hour or more | Set the pool's idle lifetime under 60 minutes, or route through a GCP instance with `--via` |
| A burst opens many connections | Reuse them, or route through a GCP instance: each direct connection costs a handshake |
| A large copy | Do not do it over IAP; the page above says it is not for bulk transfer |

When gcloud reconnects, the log keeps the `4004` close and the `Reconnecting with URL` line,
and a tunnel that gave up logs `Unable to reconnect within`
([what the log says](troubleshooting.md#what-the-log-says-and-what-it-means)).

### Measured baseline

One run of `scripts/measure-tunnels.py` on 2026-12-02. Compare a later run only against the
same gtunnel and gcloud versions.

| Run | Value |
|---|---|
| Machine | macOS 27.2.1, Apple M5, 32 GiB |
| Versions | gtunnel 0.3.53, gcloud 594.0.1 on Python 3.14, without NumPy |
| Far end | sshd on port 22 of one bastion for direct tunnels; Redis behind the same kind of bastion for jump tunnels |

Processes and memory. gtunnel's own supervisor, about 9 MiB per tunnel, is not counted in any row.

| Shape | Tunnels | Processes | RSS total, MiB | RSS per tunnel, MiB | First byte p50 / p95, ms | Versions |
|---|---|---|---|---|---|---|
| Direct, port 22 | 1 | 1 | 80.9 | 80.9 | 166.5 / 219.3 | 0.3.53, 594.0.1 |
| Direct, port 22 | 5 | 5 | 402.6 | 80.5 | 158-171 / 181-239 | 0.3.53, 594.0.1 |
| Direct, port 22 | 10 | 10 | 808.5 | 80.8 | 155-193 / 186-298 | 0.3.53, 594.0.1 |
| Jump (`--via`) | 1 | 2 counted, 3 run | 81.9 counted | 81.9 counted | not measured | 0.3.53, 594.0.1 |
| Jump (`--via`) | 5 | 10 counted, 15 run | 411.2 counted | 82.2 counted | not measured | 0.3.53, 594.0.1 |
| SOCKS | 1 | 2 counted, 3 run | 82.2 counted | 82.2 counted | not measured | 0.3.53, 594.0.1 |
| Expose | - | not measured | - | - | - | - |

| Note | Detail |
|---|---|
| First byte with 5 and 10 tunnels | The range of the per-tunnel medians and 95th percentiles, 20 connects each |
| Jump and SOCKS memory | The run counted the listening `ssh` and the gcloud proxy below it, not the `gcloud compute ssh` above it; the script counts it now. One jump tunnel checked afterwards, with NumPy installed, ran 3 processes in 210.9 MiB |
| Jump first byte | Redis waits for the client to speak, so every connect would count as `silent` |
| Jump with 10 | Six jump tunnels were available, so the row stops at 5 |
| Expose | No exposed URL on the machine |

Time to a listening port, without NumPy:

| Measure | p50, s | Max, s | Runs | Versions |
|---|---|---|---|---|
| `gtunnel start` of a direct tunnel to listening | 1.38 | 1.50 | 5 | 0.3.53, 594.0.1 |
| `gtunnel start` of a jump tunnel to listening | 2.53 | 2.65 | 5 | 0.3.53, 594.0.1 |
| `gcloud --version`, wall time (min 0.32) | 0.33 | 0.41 | 5 | 594.0.1 |
| `start-iap-tunnel` to `Listening on port`, connection check on | 0.45 | 1.42 | 5 | 594.0.1 |
| The same with `--iap-tunnel-disable-connection-check` | 0.33 | 0.50 | 5 | 594.0.1 |
| The same to a port nothing listens on | failed 5 of 5 | - | 5 | 594.0.1 |

The closed port failed during the connection check, `4003: 'failed to connect to backend'`, before
any listener opened; how long the failure took was not recorded.

Not measured, and why:

| Measure | Why |
|---|---|
| Everything above with NumPy | A second run would send another burst of connection checks to the prod bastion |
| Throughput | IAP is not for bulk transfer, and measuring it needs a far-end server gtunnel does not ship |
| Visitor connections on one exposed URL | Unmeasured, as the paragraph on capacity above says |

Observed, cause unconfirmed. When the run restarted its jump tunnels for a second pass, every one
failed for about two minutes (13:07 to 13:09 local) with `not listening after 20s`, while gcloud
alone still connected to the same bastion; a plain `gtunnel start` worked again after that. It
followed a burst of 5 stop-and-starts and 10 connection checks, each of which opens an sshd
connection and drops it before logging in. sshd throttling unauthenticated connections from IAP's
shared source range would fit; it was not confirmed.

How the run was made, with placeholders:

```
S=scripts/measure-tunnels.py
python3 -I $S --first-byte --samples 20 2221 [2222 ...]  # direct tunnels to bastion:22: 1, 5, 10
python3 -I $S --samples 20 3380 [3381 ...]               # jump tunnels: 1, 5
python3 -I $S --samples 0 1081                           # SOCKS: processes and memory only
python3 -I $S --start db 3380 --repeat 5 [--account dev] # stop, start and time it, 5 times
python3 -I $S --time-listening -- gcloud compute start-iap-tunnel bastion 22 \
  --local-host-port=localhost:0 --zone=europe-west1-b --project=example-dev-1a2b \
  [--iap-tunnel-disable-connection-check]                 # 5 runs each, and against port 1
```

Without NumPy meant `pip uninstall numpy` in gcloud's virtualenv: gcloud's launcher activates an
enabled virtualenv under its config directory and loads its site-packages without
`CLOUDSDK_PYTHON_SITEPACKAGES`. Each JSON output carries a `versions` block that says which it was.

### When gcloud is the cost

The measures that would reopen a native IAP client in place of gcloud
([decision 24](decisions.md#24-tunnels-to-one-relay-or-bastion-may-share-one-ssh-session),
Alternatives). They are stated with NumPy installed and on what gcloud still does after any change
that removes some of its work. Native IAP is reconsidered when any one holds; otherwise it stays
rejected.

| Measure | Threshold | Why this line |
|---|---|---|
| gcloud resident memory per direct tunnel | 40 MiB or more, or 400 MiB or more across 10 tunnels | decision 24's own 41 MB proxy figure; at 10 tunnels it is a browser tab's worth |
| `gtunnel start` to listening, p50 | 3 s or more on a warm machine | a person waiting on `gtunnel start`; gcloud's startup alone was 0.32-0.41 s |
| First byte through a direct tunnel to port 22, p95 | 1 s or more, and 3 times the first byte over a jump tunnel's open session | separates the per-connection WebSocket and Python cost from the network |

Checked against the baseline: not measured. The thresholds are stated with NumPy, and the
baseline has none, because a second run would send another burst of connection checks to the prod
bastion. For reference only, without NumPy: 80.8 MiB per direct tunnel, 1.38 s and 2.53 s to
listening, and a direct first byte at a p95 of 181-298 ms.

A pass on these still needs a decision that accepts the cost decision 24 names: an unpublished
protocol gtunnel would own.

## MCP server

An agent drives gtunnel through the same binary a person uses: `gtunnel mcp` speaks JSON-RPC 2.0 on stdin and stdout, so there is no runtime to install and no daemon to keep. The tools are listed in [usage.md](usage.md#the-native-mcp-server); this section is how they are built.

![MCP server: an MCP client on the laptop talks JSON-RPC 2.0 over stdio to gtunnel mcp, whose tool table in src/mcp/tools.rs makes locked writes to tunnels.toml and config.toml, starts and stops the per-tunnel launchd or systemd service, and for run_tunnel spawns gtunnel run in its own process group with a TTL; gtunnel run writes the run record run/ACCT-NAME.json and the run log logs/run-ACCT-NAME.log and opens an IAP tunnel in GCP example-dev-1a2b, while the server waits up to 50s for the run record](images/architecture/gtunnel-mcp.png)

| Piece | Where | Decision |
|---|---|---|
| Stdio server | `src/mcp/server.rs` | One JSON-RPC message per line. Stdout carries frames and nothing else, so a login prompt there would corrupt the protocol and `mcp` skips the login check. A `notifications/...` message gets no reply |
| Tool table | `src/mcp/tools.rs`: `all_tools`, `all_resources` | The one source of names and schemas. `tools/list` serves it, and `gtunnel mcp --validate` (`src/mcp/validator.rs`) checks every definition against it |
| Stateless era | `modern_version`, `stamp_modern`, `stamp_cacheable` in `src/mcp/protocol.rs` | A request is modern when `params._meta` carries the protocol version key, never by method name, so legacy traffic is untouched. `2026-07-28` is the only modern version; an unknown one is `-32022` listing it. `server/discover` and every modern result carry `resultType` and the server identity in `_meta`. The four cacheable results add `cacheScope: "private"` and a `ttlMs` (one hour, or `0` for `resources/read`) |
| Handshake | `negotiate_version` in `src/mcp/protocol.rs` | Echoes the client's revision when it is one of `2025-11-25`, `2025-06-18`, `2024-11-05`, and offers `2025-11-25` otherwise, so a newer client stays on this handshake |
| Tool metadata | `ToolDefinition` | `title`, four always-present annotation hints and, for the six tools that answer in JSON, an `outputSchema` that admits the error envelope too, because a structured result must conform even when it is a failure |
| Dispatch | `execute_tool`, `read_resource` | A failed operation, including an unknown account or tunnel, is a result with `isError` and a `kind`, the same kinds the CLI's `--json` errors carry: a GCP 401 or 403 is `auth`, a 404 is `not_found`. Only parameters the server cannot act on are JSON-RPC errors |
| Accounts | `accounts_payload` | The `gtunnel_list_accounts` tool and the `gtunnel://accounts` resource call one function, so the two cannot describe the selection differently |
| Session | `src/mcp/session.rs` | The only writer to stdout: every response, notification and server request is a whole line on one channel that one task drains. Holds what `initialize` negotiated, routes a client's response to the request that asked by its `s-<n>` id, and runs the subscription watcher. End of input cancels every waiting request |
| Confirmation | `src/mcp/confirm.rs` | The public-expose question and its judgement. Only `accept` with `confirm: true` is a yes. The URL is computed with no side effect, so a refusal leaves nothing to undo |
| Progress | `src/mcp/progress.rs` | `notifications/progress` for a string or integer `progressToken`, climbing from 1 to the total and never past it, all sent before the result |
| Run launcher | `src/mcp/run.rs`: `launch` | Spawns `gtunnel run <name> <target> --ttl <n>m` in its own process group, so the tunnel outlives the server and the TTL is its only owner. Waits `LAUNCH_BUDGET` (50s) for the run record: longer than the 30 s a gcloud login check may take, shorter than the 60 s default request timeout of the MCP TypeScript SDK. On failure returns the log's tail as the tool error |
| Run lookup | `find_live_run`, `live_run_log` | `stop`, `status` and `logs` look for a saved tunnel first and a live run second, in the CLI and in the tools alike |

## Files

`tunnels.toml` also holds `[[reservations]]`: an `expose` that has claimed its name and relay port
and is still building its route. It is not a tunnel, so nothing lists it, and `doctor --fix`
removes one older than ten minutes.

Keys, defaults and the traps of editing `config.toml` and `tunnels.toml` are in
[configuration.md](configuration.md); this table is the inventory of the directory.

| Path | Contents |
|---|---|
| `<config>/config.toml` | Accounts, default account, relay and domains per account. `config_version = 2` marks a file written since notifications went off by default: loading an older one switches them off and saves it once, without waiting on `config.lock`. Only an interactive command says so on stderr; the watchdog, the supervisor and `mcp` never do |
| `<config>/tunnels.toml` | Persistent tunnels |
| `<config>/tunnels.lock`, `<config>/config.lock` | Empty files whose only job is to be locked. A command or the TUI's config page that changes `tunnels.toml` or `config.toml` holds the matching lock from its read to its write, so two gtunnels cannot drop each other's change. Safe to delete when no gtunnel is running |
| `<config>/tunnels.edit-<pid>.toml`, `<config>/config.edit-<pid>.toml` | The config page's private copy of the file being edited. Removed on save or `Esc`, and on the next page open once its gtunnel is gone |
| `<config>/run/<account>-<name>.json` | One record per live `gtunnel run`, naming its owner process. `list` and every watchdog pass stop a run whose owner has died or whose TTL has passed: its route, its gcloud group and this record. The TUI import waits for the owner to exit before taking the tunnel over |
| `<config>/run/<label>.ready` | Written by a tunnel's supervisor once its log reports the listener; what `start` waits for |
| `<config>/run/<label>.crash` | Written by a supervisor whose tunnel spent its restart budget: the last exit reason. `list` reads it, `watch` skips the job, `start` and `delete` remove it |
| `<config>/run/<label>.restarts` | The times of the recent fast failures, one unix second per line, kept because the service manager starts a new supervisor per attempt |
| `<config>/run/probes/` | One file per local port gtunnel is probing, so the supervisor leaves gtunnel's own health checks out of the `conn` lines |
| `<config>/run/watchdog.heartbeat` | Time of the watchdog's last pass. `watch status` reports its age; while it is under 90s old (three intervals when `watch.interval` is above 30s) the TUI leaves notifications to the watchdog |
| `<config>/lifecycle.json`, `<config>/lifecycle.lock` | The last state each tunnel was seen in, shared by the watchdog, the TUI and the CLI so that a change is notified once. The lock serialises its updates |
| `<config>/agents/<label>.plist` | macOS: the service definition gtunnel loads and unloads. Written atomically, like every file under `<config>`. Rewritten by the first command after an upgrade when it differs from what the new binary renders (`src/daemon/refresh.rs`), unless it carries the stamp of a newer gtunnel; a running tunnel is restarted, one with a client connected waits for `gtunnel restart`, a stopped one is not |
| `<config>/run/<label>.restart-pending` | Written by the refresh before it rewrites a definition it means to restart, removed once the job has started again; a later command finishes the restart if the first one failed |
| `<config>/run/definitions-newer` | The version of a newer gtunnel whose definitions this one left alone, so the notice prints once per version |
| `<config>/refresh.lock` | Held for the length of a refresh pass; a command that cannot take it skips the refresh |
| `~/Library/LaunchAgents/<label>.plist` | macOS: present only while auto-start is on |
| `<config>/breakers.toml`, `<config>/breakers.lock` | One row per tunnel: what the watchdog has seen of it, and how far up the restart ladder it is. Rewritten whole on every pass, by writing a sibling file and renaming it, and pruned to the tunnels that still exist. A pass holds the lock from its read to its write, so a second watchdog skips its round instead of overwriting the first one's decisions. A row carries a `restarting` entry only while the watchdog is between the stop and the start of a restart, see [A restart and a person](#a-restart-and-a-person) |
| `<config>/logs/watchdog.log` | What the watchdog did. A pass where nothing needed doing writes nothing |
| `<config>/logs/<account>-<name>.log` | Per-tunnel log, written by the service |
| `<config>/logs/run-<account>-<name>.log` | Output of a `gtunnel run` that `gtunnel_run_tunnel` started. A run started in a terminal prints there and has no file |
| `<config>/update-check.json` | Last version check |

Where `<config>` is, and how every file in it is written (atomically, mode 0600, under a
lock), is in [Where the files live](configuration.md#where-the-files-live).

### The account and config model

![The account and config model: tunnels.toml holds dev / kubernetes and prod / kubernetes, each identified by name plus account_name, and each derives its own artifacts: launchd plist com.gtunnel.dev.kubernetes, log logs/dev-kubernetes.log and localhost:8443 for dev, and com.gtunnel.prod.kubernetes, logs/prod-kubernetes.log and localhost:8444 for prod; config.toml holds accounts (gcloud configuration, project, zone) and default_account, and each account has its relay (instance, zone, load balancer) and its domains](images/architecture/gtunnel-config-model.png)

A tunnel is identified by its name **and** its account, never by name alone, which is what
lets `kubernetes` exist once per account. Every artifact derived from a tunnel carries the
account in its own name — the launchd label, the log file, the run record — so two accounts'
copies never collide on disk or in the service manager. What must differ between them is the
local port, because both run on one laptop.

The practical consequence is that a tunnel is named for what it connects to, never for its
account: [Naming a tunnel](commands.md#naming-a-tunnel).
