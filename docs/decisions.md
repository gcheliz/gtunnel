# Decisions

Why gtunnel is shaped the way it is. One section per decision, oldest first, each
recording what was true when the choice was made and what it costs.

A decision belongs here when reversing it would change the program's shape, its security
posture, or what a user has to type. A choice that only one function can see belongs in a
comment next to that function.

| | |
|---|---|
| Format | heading, status line, the constraint, the decision, the cost |
| Status | `Accepted` or `Superseded by N` — nothing is deleted, only superseded |
| Numbering | append only; a number is never reused |
| When to add one | in the pull request that makes the choice, not afterwards |

---

## 1. gtunnel stores no credential

**Status:** Accepted, 0.1.0

IAP needs a Google identity on every connection, and a tool that keeps one becomes a
target worth stealing.

Every token comes from `gcloud auth print-access-token` at connect time
(`src/gcp/gcloud.rs`). gtunnel holds no refresh token, no service-account key and no
password, and writes none to disk.

A credential file is referenced by path in `config.toml` and passed to gcloud per call; gtunnel never copies, stores or logs it, and `doctor` reads it only to check its type and mode.

The cost is a hard dependency on a working `gcloud` on `PATH` and a shell-out per
connection. In exchange, a stolen `tunnels.toml` is worth nothing, and revoking access is
something the user does in Google, not in gtunnel.

## 2. An Access tunnel creates nothing in GCP

**Status:** Accepted, 0.1.0

The common case is reaching one GCP instance port from a laptop. Anything gtunnel creates to do that
is a resource someone has to remember to delete.

An Access tunnel is a local process plus an IAP connection. No public IP, no port open to the
internet, no agent on the instance, no resource with a lifetime. The only ingress is a rule for
IAP's range, which `gtunnel doctor` prints the command for.

Expose mode cannot make the same promise — a URL needs a relay instance, a load balancer and a
certificate — so the two modes are documented with their costs side by side, and `relay
down` removes all of it. The asymmetry is deliberate, not an oversight.

## 3. Tunnels run as user services, not as a gtunnel daemon

**Status:** Accepted, 0.1.0

A tunnel has to outlive the terminal that started it, and something has to restart it when
ssh dies.

launchd on macOS and systemd `--user` on Linux supervise each tunnel, one job per tunnel,
with restart on failure and optional start at login. gtunnel writes the job definition and
then gets out of the way.

Writing a supervisor would have meant a daemon of our own to install, keep running, and
debug when it is the thing that broke. The cost is two platform back ends instead of one,
and the label `com.gtunnel.<account>.<name>` becoming part of the interface: rename a
tunnel and the job must follow, which is why `rename` is a command and not an edit to
`tunnels.toml`.

## 4. A local port is derived from the tunnel's name

**Status:** Accepted, 0.1.0

A port the user has to choose is a port they have to remember, and a port assigned in
sequence changes when an unrelated tunnel is deleted.

`name_hash` in `src/state.rs` maps the name into 15000-15999 for Access and 30000-30998 for
relay ports, then walks forward from there if the port is taken. The same name lands on the
same port on every machine.

The cost is that a collision makes one of the two tunnels land somewhere unexpected, and
that the ranges are now part of the contract: changing a base moves every port that was
not explicitly set.

## 5. A tunnel is named for what it reaches, never for the account

**Status:** Accepted, 0.1.0

Names are already scoped per account — `src/state.rs` rejects a duplicate only within an
account, and the service label carries the account — so an account segment in the name is
redundant everywhere it appears.

A name says what the tunnel reaches and carries no account segment; the rule itself is
[Naming a tunnel](commands.md#naming-a-tunnel).

The payoff is that the same command works in both accounts. The cost is that two accounts
can only be told apart by their local ports, which is why those differ.

## 6. One tunnel per target, not per destination behind it

**Status:** Accepted, 0.1.0

A tunnel forwards to one host, and some clients can pick their own destination once they
have a way in.

Where the client can choose — MongoDB Compass over an SSH tunnel, a SOCKS proxy — the
tunnel points at the bastion and the client holds the destination.

One tunnel per database would pin a shard hostname that is not guaranteed to be the
primary, which defeats replica-set failover. The cost is that the user has to know the
destination URI, which gtunnel does not store for them. How to set it up:
[Naming a tunnel](commands.md#naming-a-tunnel). A client that speaks SOCKS5 is best given a
`socks` tunnel, where gtunnel's ssh holds the session instead of the client:
[A SOCKS proxy](commands.md#a-socks-proxy-for-clients-that-pick-their-own-host).

## 7. Documentation uses placeholders, never real configuration

**Status:** Accepted, 0.1.0

This repository is public. A set of individually harmless identifiers is an inventory of
someone's network.

Every project id, account, instance name, private address and internal hostname in
committed text is a placeholder: `example-dev-1a2b`, `you@example.com`, `bastion`,
`10.0.0.10`, `db.internal`. Zones and regions stay real, because a reader needs a valid one
to copy.

Real output for a doc is captured against a throwaway config through `GTUNNEL_CONFIG_DIR`,
and only the value under discussion is substituted — a transcript edited further is no
longer evidence. The cost is that examples read slightly abstract, and that a sweep is
required before every commit.

## 8. The relay's firewall belongs to the operator

**Status:** Accepted, 0.1.0

A public tunnel forwards with `ssh -R 0.0.0.0:<relay-port>:<target>`, so the port listens on
every interface of the relay instance. It has to: the load balancer reaches it from another host,
and a loopback bind would leave the URL unreachable.

gtunnel allocates the port. It never opens or closes a firewall rule for one.

A broader VPC rule would let anyone who knows the relay address and a port reach the
forwarded service directly, skipping the load balancer and, with `--private`, the IAP sign-in
in front of it. gtunnel does not answer that by managing VPC rules, which would mean a tool
that silently widens or narrows a VPC. The relay's startup script installs a
table on the VM that drops the tunnel ports from every source but the load balancer, so
the guard travels with the VM and the VPC stays the operator's. The current rule is in
[Expose mode](architecture.md#expose-mode).

## 9. Linux releases are static musl binaries

**Status:** Accepted, 0.1.0

A glibc-linked binary built on one distribution fails on an older one, and the error names
a symbol version rather than the real problem.

Both Linux targets build against musl and link statically. The macOS targets are ordinary
dynamic builds, because macOS has one libc.

The cost is a cross-compilation step in the release workflow and a larger binary.

## 10. The CI gate is six checks, and each one exists for a reason

**Status:** Accepted, 0.1.0

These binaries are what `gtunnel update` installs, so the gate protects users as well as the
branch.

| Check | Why it is separate |
|---|---|
| `cargo fmt --check` | a formatting-only diff must never ride along with a logic change |
| `cargo clippy --all-targets -- -D warnings` | carries the lint policy declared in `Cargo.toml` |
| `cargo nextest run --profile ci` and `cargo test --doc` | on ubuntu and macos, because the service back ends differ; only the ubuntu run is required to merge |
| `cargo deny --locked check` and `cargo shear` | a vulnerable or unlicensed crate reaches users as a binary they trust, or a dependency declared in `Cargo.toml` that nothing uses |
| `cargo check --locked` on 1.89 | a declared `rust-version` that nothing checks rots on the next bump |
| `zizmor --offline` | the workflows hold a release token, so an injection there is the most expensive mistake available |

Every action is pinned to a commit SHA with `persist-credentials: false`, the workflow
token is read-only, and only the release job is granted `contents: write`. The release
build uses no cache, so a pull request run cannot decide what a release is built from.

The macOS run gates a release, not a merge. GitHub often has no free macOS runner and cancels
the job after 15 minutes, which blocked pull requests that had passed everything else. It still
runs on every pull request and every push to `main`, so a macOS-only break shows there.
`macos-rerun.yml` reruns a CI run that failed only for lack of a runner, up to eight attempts in
all, while its commit is still the head of an open pull request or of `main`. Intel runners are no
way out: they are cancelled for the same reason, take longer, and do not test arm64.

Coverage is reported but not required. The `coverage` job lives in its own workflow, not in
`ci.yml`, because `release.yml` calls `ci.yml` as its gate and a coverage dip must not hold a
release. Its floor guards against a drop; it is not a target.

## 11. Release assets are named for the machine, not the target triple

**Status:** Accepted, 0.1.0 (2026-10-24)

`gtunnel-aarch64-unknown-linux-musl.tar.gz` is exact and tells a visitor nothing: `unknown`
is the vendor slot of a Rust target triple, and `x86_64` is what LLVM calls amd64. A reader
has to know both conventions before they can pick their own file.

The four assets are `gtunnel-macos-arm64-v<version>.tar.gz`, `gtunnel-macos-intel-v<version>.tar.gz`,
`gtunnel-linux-amd64-v<version>.tar.gz` and `gtunnel-linux-arm64-v<version>.tar.gz`. Including the version at
the end prevents collisions on repeated browser downloads while preserving plain-language platform names.

The slug list now exists twice — as `slug` in the release matrix and as `platform_slug()`
in `src/update.rs` — and the updater fetches by it, so the two must change together. Both
sides carry a comment saying so. Renaming also broke `gtunnel update` for v0.1.0, which
shipped with triple names and no users.

## 12. Changes land through a pull request, squashed

**Status:** Accepted, 0.1.0 (2026-10-24), amended 2026-11-28 (a branch need not be up to date)

The published history is what a reader of a public repository sees, and a branch's working
commits are not that.

The `main` ruleset requires a pull request, allows squash as the only merge method, and
requires five checks: `test` on Ubuntu, `audit`,
`msrv`, `zizmor` (the gate of [decision 10](#10-the-ci-gate-is-six-checks-and-each-one-exists-for-a-reason))
and `pr-title`. A squash takes the pull request title as its commit message and the release train reads that
message, so the title is checked too. Deletion and non-fast-forward pushes are blocked.

A branch does not have to be up to date with `main` to merge. Requiring it threw away a
green run each time another pull request merged, so open pull requests landed one CI run
at a time. The tree on `main` is still tested as merged: every push to `main` runs CI, and
the release train runs it again before it tags, so a combination that breaks only together
cannot be released.

The cost is that a one-line fix still needs a branch and a wait for CI, and that two pull
requests green alone can break `main` together, which the push run reports. The benefit is
that every commit on `main` is one reviewed idea with a message that explains it.

## 13. Documentation is a deliverable, not cleanup

**Status:** Accepted, 0.1.0

A feature whose behaviour is only discoverable by reading the source is not finished, and
documentation written later is written from memory.

`docs/` holds one file per category — usage, commands, configuration, gcp, architecture,
troubleshooting, design, decisions — and a change that alters behaviour updates the relevant one in the same pull
request. Command output in the docs is captured from a real run, not written by hand.

The cost is that a code-only pull request is rare. The alternative is a README that
describes a program that no longer exists.

## 14. Releases are computed and published automatically

**Status:** Accepted, 0.1.1 (2026-10-24), amended 0.1.14 (2026-10-26), amended 2026-10-27, amended 2026-10-28 (docs no longer release), amended 2026-11-28 (one train a day)

Deciding a version by hand means deciding it from memory, and a changelog written at
release time is written from the diff rather than from the intent.

One day of merges to `main` is one release. `release.yml` runs a train every day at 08:00
UTC on the tip of `main`, and on a manual dispatch when a release cannot wait. A train per
merge pushed a bump commit after every merge, which moved `main` under every open pull
request and restarted its CI a second time; three pull requests took six CI runs to land.
A push to `main` runs `ci.yml` on its own, so a merge that breaks `main` shows the same day.
The train:

| Job | What it does |
|---|---|
| plan | `release-plz update` in `git_only` mode computes the next version from the conventional-commit subjects and rewrites `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md`; nothing to release ends the run |
| ci | calls `ci.yml`, so the exact tree it tags is tested |
| draft | opens a draft release with the changelog section as notes |
| tag | commits the bump as `chore(release): vX.Y.Z` and pushes it with the annotated tag in one atomic push |
| verify | runs on the tag: it must point at a commit on `main` and name the version that commit declares |
| build, publish | four targets, a `.sha256` each, an attestation each, then the draft is published as latest |

A run that fails only because GitHub had no macOS runner is rerun by `macos-rerun.yml`, up to
eight attempts in all. A macOS test that fails is not rerun, and still stops the release.

A train whose commits include one that changes the binary, `feat`, `fix`, `perf` or
`refactor`, cuts a release (`release_commits` in `release-plz.toml`). A `docs` merge writes a changelog line but ships
identical binaries, so it cuts none: its line ships in the notes of the next release. A
merge of tests, CI or chores alone writes no line and changes no version. A merge that
changes only `Cargo.lock` is invisible to that filter, because release-plz drops
lockfile-only commits from the history it reads; it releases instead through the commit
release-plz adds when the binary's locked dependencies differ from the last tag, which the
filter names. A later merge on top of an unreleased lockfile change hides it again, so the
update then waits for the next release.

The bump is pushed with `RELEASE_TOKEN`, a fine-grained token with Contents: write on
this repository only. A push made with the workflow's own token starts no workflows, so
the tag would never build, and a pull request opened with it waits for a manual approval
of its CI. That approval and the second merge it led to are what the release pull request
cost, and why it is gone.

The Homebrew tap is another repository, `gcheliz/homebrew-tap`, so its formula is bumped by
a last `tap` job that runs once the release is public. It reads the four `.sha256` files the
build jobs wrote, rewrites the url and hash pairs in `Formula/gtunnel.rb` and pushes with
`HOMEBREW_TAP_TOKEN`, a second fine-grained token with Contents: write on the tap only, so
neither token reaches the other repository. A failed bump leaves the release as published and
the formula on the previous version, which `brew upgrade` reads as no update; re-running the
job retries it.

A tag is a request to sign and publish, so two checks stand in front of it. The
`release-tags` ruleset lets only an admin create, move or delete a `v*` tag, and the tag
run publishes only a tag that points at a commit on `main`, names the version that commit
declares, and has the draft the train opened. A tag pushed any other way builds nothing
that reaches users.

The costs: the commit prefix is load-bearing, so a `feat` typed as a `chore` ships nothing;
and a standing secret must be rotated before it expires, or the train fails at the tag job
with an error naming it.

## 15. A command is a core that returns a result and a printer that prints it

**Status:** Accepted, 2026-10-27

`start`, `stop`, `restart`, `add` and `delete` were functions that printed their outcome and
returned `Ok`. The MCP server called them, so their `println!` landed on the JSON-RPC stdout
and broke the client's parser, and a start that failed printed "failed to start" and returned
`Ok`, so the CLI exited 0, MCP reported success and the TUI said "starting".

Each now has a core in `commands/access.rs` that returns a typed result or an error, and a
`cmd_*` that prints it. The CLI, the MCP server and the TUI call the core, so the three
surfaces cannot disagree about what happened. A start that did not come up is the error
`StartFailed`, whose text is the same everywhere. `add` with a start saves the record first and
returns that error afterwards, so the record stays, as it did on the CLI.

The costs: a start now takes the three-second settle in the TUI too, and the CLI keeps the
failure lines on stdout but now exits 1, so a script that ignored the status starts seeing
failures it used to miss.

## 16. State files are written atomically under an advisory lock

**Status:** Accepted, 2026-10-27

`tunnels.toml` and `config.toml` were written with truncate-then-write and changed by
load, edit, save. A crash mid-write left an empty file that reads as "nothing configured", and
two gtunnels (the TUI and a CLI command, or the watchdog) that each loaded, edited and saved
dropped one another's change. Only some files were owner-only.

Every write goes through `fsutil::write_atomic`: a sibling temp file with mode 0600, then a
rename. Every change goes through `TunnelState::update` or `config::update_config`, which take
an exclusive `File::try_lock` on `tunnels.lock` or `config.lock`, load, run the closure and
save. The lock is polled for 5 seconds and then fails naming the lock file, so a wedged holder
is an error a person can act on and not a frozen TUI. The lock is a file of its own because
the rename replaces the data file's inode, and a lock on the old one would guard nothing.

The closure never awaits. A command that talks to gcloud or a service manager does that first
and changes the record afterwards: `delete` stops and uninstalls, then removes the record; `add`
verifies the instance, then saves. The cost of that order is a window in which the world has
changed and the record has not, which every one of those commands already had.

The minimum Rust version is 1.89 because `File::lock`, `try_lock` and `unlock` are stable from
there; the alternative was a dependency for one syscall. The costs: a package that builds with
an older compiler must update, and the lock is advisory, so an editor writing `tunnels.toml`
directly is not stopped by it. What a user sees of it: [Where the files live](configuration.md#where-the-files-live).

## 17. The release binary is built for size

**Status:** Accepted, 2026-10-27

The release binary was 11.5 MB, and the release tarballs and `gtunnel update` download it
whole. Four profile keys and one TLS backend choice cut it to 4.2 MB, all under
`[profile.release]` and `Cargo.toml`, so `cargo install` builds the same binary.

| Step | Size, macOS arm64 |
|---|---|
| Before | 11.54 MB |
| `strip = "symbols"` | 9.42 MB |
| `lto = "fat"`, `codegen-units = 1` | 6.72 MB |
| `panic = "abort"` | 5.64 MB |
| rustls on `ring`, not `aws-lc-rs` | 4.20 MB |

TLS uses `ring`: reqwest is built with `rustls-no-provider` and `src/http.rs` installs the
provider, once, for every client. `ring` is 1.4 MB smaller than `aws-lc-rs`. The cost is no
post-quantum key exchange, which `aws-lc-rs` offers; gtunnel talks to Google and GitHub
endpoints that negotiate classical key exchange today.

`panic = "abort"` is safe here: nothing in the release build calls `catch_unwind` or inspects
a panic. The one guard that does, the `JoinError` fallback in `spawn_round` (`src/tui/mod.rs`),
runs only in test and debug builds, which unwind; in the release profile a panic ends the
process before it can fire. The panic hook that `ratatui::init` installs restores the
terminal before the process ends, and launchd and systemd restart a daemon that dies. A panic is now a crash, not an unwind.

`opt-level` stays 3. `"s"` would shrink the binary further, but the relay and probe paths are
not benchmarked, so the speed given up is unknown.

The costs: a clean release build takes about 166 s where it took 57 s (fat LTO and one
codegen unit), and a client built without `crate::http::client_builder` panics, which under
abort ends the process. `clippy.toml` forbids `reqwest::Client::new`, `Client::builder` and
`ClientBuilder::new`, so CI rejects that door.

`cargo build --profile release-fast` gives a local build back most of that time: it inherits
`release` and swaps in thin LTO over 16 codegen units, at under half the build time and a
larger binary (see CONTRIBUTING.md). It is never shipped; the tarballs and CI build `release`.

## 18. A run is stopped like a service and known by its start time

**Status:** Accepted, 2026-10-27

The run record named gcloud by pid alone, `run` ended it with a lone SIGKILL that could orphan
ssh and the IAP proxy, and its TTL slept on the monotonic clock, which stops while the machine
is suspended. After a reboot a recycled pid read as a live run and could be sent a signal
(#114). `run` also accepted a name or local port already in use (#115).

| Change | Why |
|---|---|
| The supervisor's group stop is shared as `crate::proc::stop_group`, and it also sweeps a group that outlives its leader | One way to end gcloud for the daemon and for `run`: SIGTERM to the group, a 2 s grace, then SIGKILL; an ssh that ignores TERM after gcloud exits is still killed |
| The TTL compares the wall clock with `expires_at` every second | Time asleep counts, so a laptop that wakes past the stop time ends the run within a second |
| The record carries a start token read from the kernel; a pid whose token differs is dead and is never signalled | A pid alone is a number the kernel hands out again. macOS reads the fork time with `proc_pidinfo`, Linux reads `/proc/<pid>/stat` field 22 with the boot id, neither from the wall clock |
| Name, ports, spawn and record are claimed under `tunnels.lock` | Two launches cannot pick one port or one name. A public run therefore creates its route after gcloud starts |

The costs: gcloud's reverse forward is up for a few seconds before the hostname resolves,
which serves nothing; a record written by 0.1.42 or older has no token and is judged by its
pid alone until it ends; and the TTL lives in the run process, so a run process killed by
SIGKILL still leaves gcloud with nothing to end it.

## 19. A joined account-and-name string belongs to one tunnel

**Status:** Accepted, 2026-10-27

Log files, run records and the systemd unit are named `<account>-<name>`. Account `prod` with
tunnel `eu-api` and account `prod-eu` with tunnel `api` both join to `prod-eu-api`, so two
different tunnels would write one file (#132).

| Choice | Reason |
|---|---|
| Refuse the second name, for declared tunnels and for runs | The refusal costs one rename and changes no existing file |
| Keep `-` as the separator | A new separator renames every log and systemd unit on upgrade |
| Build every such name through `state::label_of` and `ephemeral::record_path` | One join, so the check and the writer cannot disagree |

The launchd label joins with `.` and is unaffected. A dead run does not block the name,
because it holds nothing.

## 20. Restarts belong to launchd and systemd, and readiness is a file

**Status:** Accepted, 2026-10-28, amended 2026-10-28 (the supervisor stops a job that spends its restart budget, #229), amended 2026-10-30 (a network outage is waited out, never counted, #370), amended 2026-12-01 (a network change ends the wait, #528)

A tunnel's supervisor runs gcloud once and exits with gcloud's status, or 1 when gcloud exits 0
without being asked to stop (#428). Restarting it is the service manager's job, with fixed settings, and gtunnel does not speak `sd_notify` (#209).

| Platform | Settings | What they do |
|---|---|---|
| macOS | `KeepAlive {SuccessfulExit false}`, `ThrottleInterval 10` | Restarts every non-zero exit, 10 s apart |
| Linux | `Type=simple`, `Restart=on-failure`, `RestartSec=5`, `RestartPreventExitStatus=78` | Restarts every failure, 5 s apart, except exit 78 |

| Question | Answer |
|---|---|
| A failure that restarting cannot fix | Expired credentials exit with the one status each manager leaves alone ([Service lifecycle](architecture.md#service-lifecycle)) and write `run/<label>.auth` (#193) |
| A transient failure, such as a dropped network or VPN | A network or timeout exit is retried until the network returns, with a growing wait and no limit (the network amendment below). Any other fast failure is retried within the restart budget of the amendment below; 5 s never reaches systemd's default start limit of 5 starts in 10 s |
| When the tunnel is ready | `run/<label>.ready`, written once gcloud logs that it is listening; `start` waits for it and `list` reads it on both platforms |
| How a restart of a tunnel that was listening starts gcloud | Without gcloud's connection check when nobody asked for it ([decision 25](#25-a-restart-of-a-tunnel-that-was-listening-skips-gclouds-connection-check)) |

`Type=notify` was not adopted. It would show readiness only to someone reading raw
`systemctl --user status`, it does nothing on macOS, and it adds a failure: a gcloud that
never logs its listener is killed at `TimeoutStartSec` instead of staying up. It is worth
reopening when a client reads systemd readiness rather than the ready file.

The cost: a failure that is permanent but not about credentials, such as a wrong instance
name, is retried after the manager's 5 or 10 s plus a wait drawn from zero up to a doubling
ceiling (#411), until the restart budget stops it (amendment below).

### Amendment: the supervisor stops a job that spends its restart budget

Restarting is still the service manager's job, but a tunnel whose gcloud keeps failing for a
reason gtunnel does not recognise no longer loops forever. The supervisor counts fast
failures and, over budget, stops the job the way an expired credential does: it writes
`run/<label>.crash` with the last exit reason and exits with the same status ([Service lifecycle](architecture.md#service-lifecycle)). The
tunnel then stays stopped until `gtunnel start`, which clears the marker and the count.
The supervisor never retries by itself after it stops, and `gtunnel watch` skips a job that
carries the marker. Credential expiry still wins: its marker and exit are unchanged. The five
settings under `[restart]`, their defaults and ranges are in
[The restart budget](configuration.md#the-restart-budget).

| Question | Answer |
|---|---|
| Why not systemd `StartLimitBurst` | The supervisor owns the budget on both platforms. systemd's default (5 starts in 10 s) cannot trip at `RestartSec=5`, and macOS has no equivalent |
| Are wake restarts excluded | No. A wake restart follows a run longer than `min_uptime`, which clears the count, so they never accumulate (#230) |
| Is a user stop counted | No. SIGTERM is never counted and never writes the marker |

The cost: a tunnel that needs longer than `min_uptime` to come up and keeps failing is
judged fast-failing, so `min_uptime` must stay above gcloud's normal startup.

### Amendment: a network outage is waited out, never counted

With the laptop awake and the network gone for about six minutes, every tunnel used to end
up stopped for good: gcloud died fast on each start and spent the restart budget, and in
parallel the watchdog's probes all failed on one pass and every breaker climbed its ladder to
a stop. Both stops are permanent, and nothing restarted the jobs when the network came back.
An outage says nothing about a tunnel, so neither the supervisor nor the watchdog counts it.

| Question | Answer |
|---|---|
| A supervisor exit whose newest classified line is `Network` or `Timeout` | Spends none of the restart budget and never writes `run/<label>.crash`. It waits a random time below a doubling ceiling (the `[restart]` backoff settings; the current numbers are in [What a network outage does](troubleshooting.md#what-a-network-outage-does)), then exits with gcloud's status so the service manager starts it again |
| Where the count lives | `run/<label>.netfails`, beside the restart history. A run that lived `min_uptime` starts it over; `start` and `delete` remove it |
| A login or key failure printed in the same run | The stop-class line wins: the marker, the exit and the single failure that parks are unchanged (#193) |
| What the watchdog does first | One bounded connect to `tunnel.cloudproxy.app:443` per pass. If it fails, every tunnel is `Unknown` for that pass: no breaker moves and no lifecycle event is emitted |
| A service manager that errors or times out | `Unknown`, not `Stopped`. A manager that answers "not loaded" is still `Stopped` |
| A tunnel that was just started | Running, no ready file yet, and the supervisor spawned gcloud less than `start_deadline` ago is `Unknown`, not wedged |
| A failure stored before the laptop slept | The breaker keeps the time of its last failure; one older than two watch intervals is forgotten before the next is counted. Older breaker files load with no time |
| A network change during the wait | The supervisor watches the routing socket while it waits (`PF_ROUTE` on macOS, `NETLINK_ROUTE` on Linux, opened for the wait only), settles 2 s, asks the same gate, and retries after a draw from 0-5 s, never past the wait's end. Nothing is counted differently; a captive portal still passes the gate. An early end leaves `run/<label>.netearly`; if the run after it dies before `min_uptime`, the next wait ignores changes and runs in full, so a captive portal or a noisy routing socket cannot hold the retries at a few seconds. A run that lives `min_uptime` removes the file. `restart.network_change = false` turns it off (#528) |

The cost: a captive portal accepts the connection to IAP and fails later, so the gate reads
it as reachable and the tunnels are judged as usual. A permanent fault that prints a network
line, such as a wrong hostname behind a DNS error, is retried at the longest wait instead of
being parked. A captive portal can now end a wait early, and then every other wait at most, while the waits keep growing.

## 21. An instance's zone is looked up, not asked for

`add` and `run` name an instance, and the project already knows where it is: one
`aggregated/instances` list filtered by name answers it. So the zone is read from the
project when `--zone` is absent, and the account's default zone shrinks to the relay's zone
and a fallback.

| Question | Answer |
|---|---|
| Why not keep asking at `account add` | A default zone is wrong for every instance outside it, and the failure read as "instance not found" |
| Two instances with the name | Names are unique per zone, so several zones is a usage error (exit 2) listing them |
| The lookup cannot run | Someone at a terminal or in the TUI is asked, the default zone prefilled; a script gets the default with a warning, or an error asking for `--zone`. The MCP server never asks |

The cost: one extra compute call per `add` or `run` without `--zone`, which is why that
form now checks the gcloud login first.

## 22. A newer file is read, never written

**Status:** Accepted, 2026-10-30

An older gtunnel can still be running after a newer one has written the state: a TUI or MCP
server left open for days, a downgrade, a second install on `PATH`. Each file was lenient or
strict by accident. `config.toml` accepted a newer file and the next save dropped every key
and comment the older struct did not know. `tunnels.toml` failed whole on a tunnel of a kind
the older binary had never heard of, so every command and every watchdog pass failed with it.
A run record the older binary could not parse was skipped, so the run was unlisted, never
reaped, and its port could be handed out again.

One rule covers all three: **a binary reads any file at or below the version it knows, reads
a newer file as far as it can, and refuses to write over a file that says it is newer.** The
refusal is `<file> was written by a newer gtunnel (vN); upgrade this one`, where `N` is the
file's own `config_version` or `schema_version`, not a release number.

| File | Version key | Read | Write |
|---|---|---|---|
| `config.toml` | `config_version`, `2` today | Any version; a newer file loads | Refused above `2`. At or below, the struct is merged into the text on disk with `toml_edit`, so an unknown key and a comment survive. A key is deleted only when the struct left it out on purpose (an unset optional account key, a removed account) |
| `tunnels.toml` | `schema_version`, `1` today; absent reads as `0` | A tunnel whose `mode` or `target.kind` is unknown is set aside, listed as `unsupported by this version`, and the rest load | Refused above `1`. Otherwise the file is rewritten from the struct and each set-aside entry is appended back as the exact text it had |
| `run/*.json` | none | A record that does not parse is reported by `list` and `doctor` | Never rewritten; the port it names is counted as taken |

The version does not rise for every addition. A new key in `config.toml` or a new kind of
tunnel needs no bump, because the older binary either ignores the key or sets the entry aside.
The number rises only for a change an older binary would misread without knowing it.

Alternatives. Refusing to read a newer file stops `gtunnel stop` from working on a laptop
whose newer install wrote the file an hour ago; reading is harmless and writing is not. An
unknown tunnel kind could be dropped with a warning, but a save would then delete a tunnel a
person defined; keeping its text is cheaper than a typed catch-all for a shape nobody has yet.

The costs. An older binary cannot change a newer file at all, so the fix for the message is
always to upgrade, and `account add` on the older one fails until then. A set-aside tunnel
cannot be started, stopped, edited or deleted by this version, and the config page refuses to
save a `tunnels.toml` that holds one, because it would parse the whole text. A record that
cannot be parsed holds its ports until someone deletes the file, which `doctor` says to do only
after stopping its process. What a user sees of it: [Newer files](troubleshooting.md#a-file-written-by-a-newer-gtunnel).

## 23. osascript is the last notifier, and can be switched off

**Status:** Accepted, 2026-11-25

On macOS gtunnel has no bundle, so it cannot use the notification centre itself. It asks
`terminal-notifier` when that is installed and otherwise runs `osascript -e 'display
notification ...'`, a script interpreter started with an inline script by an unsigned program,
often from a launchd job. That is also the shape of the macOS credential and information
stealers that endpoint security products are tuned for: they watch for `osascript` run with
`-e` by a parent nobody recognises. A product in protect mode can end the process, and
gtunnel cannot tell a blocked `osascript` from a broken one.

Three rules follow.

| Rule | Why |
|---|---|
| `osascript` stays the last notifier tried, after `terminal-notifier` | The default is unchanged: nobody who has notifications today loses them on upgrade |
| `notifications.osascript = false` (`GTUNNEL_NOTIFICATION_OSASCRIPT`) removes it | A person whose security team objects can decide, instead of waiting for a release. The cost is that a Mac with no `terminal-notifier` then shows nothing, and `doctor` says so |
| A notifier ended by a signal is reported as probably blocked, and `doctor` does not start `osascript` when it is switched off | The failure line names the likeliest cause; a diagnostic that ran the blocked program would be the blocked program |

Alternatives. A signed helper app using the user notification API would give gtunnel its own
icon and an identity an administrator can allow by team id, and it is the right end state; it
needs an Apple Developer ID the project does not have, so it is not built. The in-process
crates that wrap the older notification API borrow another application's bundle id, which
attributes a gtunnel alert to someone else's app and is no quieter to a security product.
Escape sequences that a terminal turns into a notification spawn nothing, but need a terminal
that is still open and one that understands them, so they cannot be the watchdog's route.

The costs. The default is still the quietest-sounding shape for an EDR to dislike, and nothing
here changes that for anyone who does not read this page. The switch trades a possible block
for a possible silence. What a user sees of it: [Notifications do not
appear](troubleshooting.md#notifications-do-not-appear).

## 24. Tunnels to one relay or bastion may share one SSH session

**Status:** Proposed, 2026-11-25; amended 2026-12-02 (baseline measured, #533). Not built: the
saving it would bring is still unmeasured.

Every tunnel that goes through an instance by SSH, an exposed URL's reverse forward and a jump
tunnel's local forward, is a `gcloud compute ssh` of its own. On one machine that was three
processes and about 80 MB for one tunnel: `gcloud compute ssh` (32 MB of Python), the `ssh` it runs
(6 MB) and the second gcloud that `ssh` uses as its proxy to IAP (41 MB), so ten tunnels to the same
relay are thirty processes and an IAP WebSocket and a login each. OpenSSH can carry many forwards
over one connection: a master session with a control socket, and `ssh -O forward`, `-O cancel` and
`-O check` to add, remove and test a forward on it.

The proposal, if the numbers say so. One supervised master per account and relay, started with
`-M -S <socket> -N`, as a service like a tunnel is. `expose`, `start` and `stop` add and cancel a
forward on it and no longer start a process of their own; health is `-O check` on the master and the
existing probe on each forward. It is off by default, behind `expose.shared_session`, so nobody's
tunnels change until they choose.

What was checked, and what was not.

| Question | Answer |
|---|---|
| Does a control socket path fit? | Not always. This macOS refuses a Unix socket path over 103 bytes, and the configuration directory here is already 56, before `run/` and a label that carries the account and the tunnel's name. The socket has to live in a short directory of its own, such as `/tmp/gtunnel-<uid>/` with a hashed name, mode 0700 |
| Does it use less? | Today's cost is measured: a jump tunnel runs 3 processes, about 82 MiB below its listening `ssh` plus about 121 MiB in the `gcloud compute ssh` above it, read once with NumPy installed ([Measured baseline](architecture.md#measured-baseline)). The saving is not measured |
| Is it faster or slower per connection? | Not measured, and it cannot be known without a relay: forwards on one session share one IAP WebSocket |
| What does one failure cost? | By construction every forward on a master. A network change that drops the session drops all of them at once, where today each tunnel fails and recovers alone, and the supervisor, breaker and watchdog assume that each does |

The gate. It is built only if a run of `scripts/measure-tunnels.py` on 1, 5 and 10 tunnels to one
relay shows a saving that justifies shared fate: at least halving the processes and the resident
memory, with connect latency no worse. The run goes into `architecture.md` beside the figures it
replaces. If it does not, this record is closed as rejected and the numbers stay.

Alternatives. Replacing `gcloud` with a native IAP client removes the Python and the second process
for every tunnel, direct ones included, and is the larger change: the protocol is unpublished
(frames, acknowledgements and the reconnect call are known only from other clients' source), and
gtunnel would own keeping up with it. It is worth considering only if the same run shows gcloud
itself, not the number of sessions, is the cost. A user-level `~/.ssh/config` with `ControlMaster
auto` gives the sharing for a hand-run `ssh` already and needs nothing from gtunnel, but not for the
`gcloud compute ssh` gtunnel runs, which builds its own command line.

The costs, if it is built. The one shared fate above; a service per relay where there was one per
tunnel, so `list`, `doctor`, `delete` and the lifecycle ledger all learn that a tunnel can be a
forward and not a process; and a socket that can outlive its master and must be swept.

### Amendment: the baseline is measured

The "before" half of the gate is in [Measured baseline](architecture.md#measured-baseline), with
gtunnel 0.3.53 and gcloud 594.0.1, without NumPy.

| Shape | Tunnels | Processes | Resident memory, MiB |
|---|---|---|---|
| Jump, counted below the listening `ssh` | 1 | 2 | 81.9 |
| Jump, counted below the listening `ssh` | 5 | 10 | 411.2 |
| Jump, with the `gcloud compute ssh` above it, NumPy installed, one tunnel checked | 1 | 3 | 210.9 |
| Direct, for comparison | 1 / 5 / 10 | 1 / 5 / 10 | 80.9 / 402.6 / 808.5 |

Ten jump and expose tunnels were not measured: six jump tunnels and no exposed URL were available.
The "after" half needs the shared session built, so the gate stays open. The native-IAP
alternative now has its own measures, in [When gcloud is the cost](architecture.md#when-gcloud-is-the-cost).

## 25. A restart of a tunnel that was listening skips gcloud's connection check

**Status:** Accepted, 2026-12-01

In local-port mode gcloud opens and closes one IAP WebSocket before it binds the port, so a
closed port or an expired login makes it exit at start, where the supervisor can park the
tunnel. `--iap-tunnel-disable-connection-check` leaves that handshake out. Without it gcloud
does not exit on a refused connection: it logs the traceback for that client and keeps
listening, so the supervisor's exit-time classification never runs. `--listen-on-stdin`, which
jump, SOCKS and expose tunnels use, has no check at all.

| Rule | Why |
|---|---|
| A start the service manager makes on its own, of a direct tunnel whose last run reached `Listening on port` and exited unasked at most 10 minutes earlier, adds the flag | The check repeats what the last run just proved. The marker, `run/<label>.listened`, is single use but a run without the check always listens, so the skip lasts until the first asked start, or until 10 minutes pass with no restart |
| `start`, `restart` and the watchdog's restarts keep the check | They write `run/<label>.asked`. The watchdog's restart of a refusing tunnel is the path that turns a closed port or an expired login back into an exit the supervisor classifies |
| A run that skipped the check parks on a credential failure a client meets | It is the same exit and `run/<label>.auth` a failed check produces, so an expired login still ends in `auth expired`, not a listener that refuses everyone |
| `restart.skip_connection_check = false` turns it off | Default on: a person who wants every start checked can say so |

The deviation from the research proposal is on purpose: it said "supervisor and watchdog
restarts", and the watchdog's restart is the one that must check.

The costs. The saving is about one WebSocket handshake per restart, and how often it fires is
unknown until it is counted (`grep -a -c "skipping gcloud's connection check"` over the logs).
A closed port or a revoked IAM binding found on that one restart surfaces on the first client
connection instead of at start: the watchdog's probe catches it and its asked restart checks
again; without the watchdog it stays a refusing listener until a person restarts it.

## 26. MCP push is split by protocol era

**Status:** Accepted, 2026-12-02.

The MCP server can now push to a client that asks: a tunnel's health when it changes, progress
during `gtunnel_run_tunnel` and `gtunnel_expose_tunnel`, and a question before a public expose.
The handshake revisions and the stateless one define these differently, so each era gets the
mechanism its own schema has, and a client that declares none of them sees the old server.

| Feature | `2024-11-05` to `2025-11-25` | `2026-07-28` |
|---|---|---|
| Health changes | `resources/subscribe` and `notifications/resources/updated` | Not served. `subscriptions/listen` replaces `resources/subscribe` there, and `subscribe` stays `false` until it is built |
| Progress | `notifications/progress` for a string or integer `progressToken` | The same |
| Public-expose question | `elicitation/create`, from `2025-06-18`, without `mode` (unknown in `2025-06-18`) | An `input_required` result; the client retries the same call with `inputResponses.confirm_public` |

The stateless retry carries no `requestState`, signed or not. The retry sends the whole
arguments again, so there is no server state to protect. A client that puts an accepting
`inputResponses.confirm_public` on its first call skips the question, and that is accepted: the
answer comes from the same client that would have relayed the person's answer, so a signature
proves nothing that client could not already say.

The cost. One process now has three tasks and a writer that alone owns stdout, where it had one
loop. A subscribed running tunnel costs one probe connection to its local port every 5 seconds.
