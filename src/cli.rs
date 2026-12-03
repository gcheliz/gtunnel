use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "gtunnel")]
#[command(about = "TUI-first CLI for GCP IAP tunnels and public URLs", long_about = None)]
#[command(version)]
pub struct Cli {
    // Use a specific account (overrides the default selected account)
    #[arg(
        long,
        global = true,
        help = "Use a specific account (overrides the default)"
    )]
    pub account: Option<String>,

    // How much the tunnels and the gcloud calls say. Beats GTUNNEL_LOG_LEVEL
    // and the config file, so a one-off `--log-level debug` answers "why is
    // this tunnel silent" without editing a file and putting it back after.
    #[arg(
        long,
        global = true,
        value_name = "LEVEL",
        help = "How much to log: quiet, info or debug (default: info)"
    )]
    pub log_level: Option<crate::loglevel::LogLevel>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum Commands {
    // Set up a gtunnel account from a gcloud configuration
    #[command(about = "Set up a gtunnel account from a gcloud configuration")]
    Init,

    // Add a persistent Access tunnel (IAP TCP forward to localhost)
    //
    // Examples:
    //   gtunnel add db my-bastion:5432 -z europe-west1-b --start
    //   gtunnel add pg 10.0.0.5:5432 --dest-group prod --region europe-west1 --network default
    //   gtunnel add k8s 10.0.0.10:443 --via bastion --local-port 8443
    #[command(about = "Add a persistent Access tunnel (IAP TCP forward to localhost)")]
    Add {
        // Tunnel name
        #[arg(help = "Tunnel name: what it connects to, e.g. postgres")]
        name: String,

        // INSTANCE:PORT, HOST:PORT when --dest-group or --via is used, or the
        // bare INSTANCE with --socks
        #[arg(
            help = "INSTANCE:PORT (GCP instance name, port 22 open), HOST:PORT with --dest-group or --via, or INSTANCE with --socks, e.g. bastion:5432"
        )]
        target: String,

        // An instance that can reach the target, when IAP cannot reach it
        // directly: the forward is made by ssh on that instance
        #[arg(
            long,
            conflicts_with = "dest_group",
            help = "GCP instance name (port 22 open) to forward from, for a host only it can reach, e.g. bastion"
        )]
        via: Option<String>,

        // A SOCKS proxy through the instance: the client names each host, and
        // gtunnel's ssh holds the session whatever the client does
        #[arg(
            long,
            conflicts_with_all = ["via", "dest_group"],
            help = "Run a SOCKS5 proxy through the instance (TARGET is the instance); the client picks each destination, e.g. MongoDB Compass's Socks5 option"
        )]
        socks: bool,

        // Compute zone of the instance (looked up when omitted)
        #[arg(
            short,
            long,
            help = "Zone of the instance, e.g. europe-west1-b (default: looked up from the instance)"
        )]
        zone: Option<String>,

        // Local port to listen on (allocated automatically when omitted)
        #[arg(
            long,
            help = "Port on localhost you connect to, e.g. 15432 (allocated automatically when omitted)"
        )]
        local_port: Option<u16>,

        // IAP destination group, for targets that are not a compute instance
        #[arg(
            long,
            help = "IAP destination group, for targets that are not a compute instance, e.g. my-group"
        )]
        dest_group: Option<String>,

        // Region of the destination group
        #[arg(long, help = "Region of the destination group, e.g. europe-west1")]
        region: Option<String>,

        // Network of the destination group
        #[arg(long, help = "VPC network of the destination group, e.g. default")]
        network: Option<String>,

        // Start the tunnel immediately after adding
        #[arg(short, long, help = "Start the tunnel immediately after adding")]
        start: bool,
    },

    // Publish a local service at https://<name>.<domain> through the GCP relay
    #[command(about = "Publish a local service at https://<name>.<domain> via the relay")]
    Expose {
        // Tunnel name (the subdomain part)
        #[arg(help = "Tunnel name, the subdomain part: web in web.example.com")]
        name: String,

        // Local service to publish (e.g. 3000, localhost:3000)
        #[arg(help = "Local service to publish, e.g. 3000 or localhost:3000")]
        target: String,

        // Domain to publish under (overrides the account default)
        #[arg(
            short,
            long,
            help = "Domain registered with `gtunnel domains add`, e.g. example.com (default: the account's domain)"
        )]
        domain: Option<String>,

        // Require Google sign-in via IAP on the load balancer
        #[arg(long, help = "Require Google sign-in via IAP on the load balancer")]
        private: bool,

        // Start the tunnel immediately after adding
        #[arg(short, long, help = "Start the tunnel immediately after adding")]
        start: bool,
    },

    // Run an ephemeral tunnel in the foreground (stops on Ctrl+C)
    //
    // Examples:
    //   gtunnel run my-bastion:5432
    //   gtunnel run db my-bastion:5432 -z europe-west1-b
    //   gtunnel run --public api localhost:3000
    #[command(about = "Run an ephemeral tunnel in the foreground (stops on Ctrl+C)")]
    Run {
        // Target alone, or name and target
        #[arg(required = true, num_args = 1..=2, help = "Target alone, or name and target: INSTANCE:PORT (e.g. bastion:5432), or a local service with --public")]
        args: Vec<String>,

        // Compute zone of the instance (Access mode)
        #[arg(
            short,
            long,
            help = "Zone of the instance, e.g. europe-west1-b (default: looked up from the instance; Access mode)"
        )]
        zone: Option<String>,

        // Local port to listen on (Access mode)
        #[arg(
            long,
            help = "Port on localhost you connect to, e.g. 15432 (Access mode)"
        )]
        local_port: Option<u16>,

        // Publish a local service publicly instead of forwarding a remote port
        #[arg(
            long,
            help = "Publish a local service publicly instead of forwarding a remote port"
        )]
        public: bool,

        // Domain to publish under (Expose mode)
        #[arg(
            short,
            long,
            help = "Domain registered with `gtunnel domains add`, e.g. example.com (Expose mode)"
        )]
        domain: Option<String>,

        // Stop by itself after this long, exactly as Ctrl+C would
        #[arg(
            long,
            value_name = "DURATION",
            help = "Stop by itself after this long: 90s, 30m or 2h (a bare number is minutes, max 24h)"
        )]
        ttl: Option<String>,
    },

    // Start a stopped tunnel
    #[command(about = "Start a stopped tunnel")]
    Start {
        // Tunnel name
        #[arg(
            help = "Tunnel name",
            add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names),
            required_unless_present = "auth_expired",
            conflicts_with = "auth_expired"
        )]
        name: Option<String>,
        #[arg(
            long,
            help = "Start every tunnel stopped on an expired login, once the login works again (all accounts, or the one named by --account)"
        )]
        auth_expired: bool,
    },

    // Stop a running tunnel
    #[command(about = "Stop a running tunnel")]
    Stop {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,
    },

    // Start a tunnel at login, or stop doing so
    #[command(about = "Show or set whether a tunnel starts at login")]
    Autostart {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,
        #[arg(long, help = "Start this tunnel at login", conflicts_with = "off")]
        on: bool,
        #[arg(long, help = "Do not start this tunnel at login")]
        off: bool,
    },

    // Restart a tunnel (stop, rewrite the service, start)
    #[command(about = "Restart a tunnel (stop, rewrite the service, start)")]
    Restart {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,
    },

    // View logs for a tunnel
    #[command(about = "View logs for a tunnel")]
    Logs {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,

        // Follow log output (like tail -f)
        #[arg(short, long, help = "Follow log output (like tail -f)")]
        follow: bool,

        // Number of lines to show
        #[arg(short, long, default_value = "50", help = "Number of lines to show")]
        lines: usize,
    },

    // List all tunnels (for scripting)
    #[command(about = "List all tunnels")]
    List {
        #[arg(long, help = "Output in JSON format")]
        json: bool,
    },

    // Delete a tunnel
    #[command(about = "Delete a tunnel")]
    Delete {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,
    },

    // Rename a tunnel
    #[command(about = "Rename a tunnel and move its service and log with it")]
    Rename {
        // Current tunnel name
        #[arg(help = "Current tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        old: String,

        // New tunnel name
        #[arg(help = "New tunnel name")]
        new: String,
    },

    // Move an Access tunnel to another account
    #[command(
        about = "Move an Access tunnel to another account",
        long_about = "Move an Access tunnel to another account. The global --account names the \
source and --to the destination."
    )]
    Move {
        // Tunnel name
        #[arg(help = "Tunnel name", add = clap_complete::engine::ArgValueCompleter::new(crate::commands::completions::tunnel_names))]
        name: String,

        // Destination account
        #[arg(long, help = "Account to move the tunnel to")]
        to: String,

        // Name to land under when the destination holds the current one
        #[arg(long, help = "New name, when the destination already has this one")]
        rename: Option<String>,
    },

    // Manage compute zones
    #[command(about = "Manage compute zones")]
    Zones {
        #[command(subcommand)]
        command: Option<ZonesCommands>,
    },

    // Manage Expose domains
    #[command(about = "Manage Expose domains")]
    Domains {
        #[command(subcommand)]
        command: Option<DomainsCommands>,
    },

    // Manage the shared Expose relay for an account
    #[command(about = "Manage the shared Expose relay for an account")]
    Relay {
        #[command(subcommand)]
        command: RelayCommands,
    },

    // Manage gtunnel accounts
    #[command(about = "Manage gtunnel accounts")]
    Account {
        #[command(subcommand)]
        command: Option<AccountCommands>,
    },

    // Restart tunnels that are running but refusing connections
    #[command(about = "Restart tunnels that are running but refusing connections")]
    Watch {
        // Absent, `watch` is the loop itself; present, it manages the agent
        // that runs the loop
        #[command(subcommand)]
        command: Option<WatchCommands>,

        // One pass over every tunnel, then exit: what the watchdog agent runs
        #[arg(
            long,
            help = "One pass over every tunnel, then exit (what the agent runs)"
        )]
        once: bool,

        // Say what each pass saw, rather than only acting on it
        #[arg(
            short,
            long,
            help = "Say what each pass saw, rather than only acting on it"
        )]
        verbose: bool,
    },

    // Report leftovers and misconfiguration gtunnel can see
    #[command(about = "Report leftovers and misconfiguration gtunnel can see")]
    Doctor {
        // Remove what it finds instead of only reporting it
        #[arg(long, help = "Remove what it finds instead of only reporting it")]
        fix: bool,

        // Skip the confirmation prompt when using --fix
        #[arg(short, long, help = "Skip the confirmation prompt when using --fix")]
        yes: bool,

        // Check every configured account, not only the selected one
        #[arg(
            short,
            long,
            help = "Check every configured account, not only the selected one"
        )]
        all: bool,

        // Output in JSON format
        #[arg(long, help = "Output in JSON format")]
        json: bool,
    },

    // Remove all local gtunnel configuration
    #[command(about = "Remove all local gtunnel configuration")]
    Reset {
        // Skip confirmation prompt
        #[arg(short = 'y', long, help = "Skip confirmation prompt")]
        yes: bool,
    },

    // Launch the TUI with synthetic data (no config required)
    #[command(about = "Launch the TUI with synthetic data (no config required)")]
    Demo,

    // Check for and install updates
    #[command(about = "Check for and install updates")]
    Update {
        // Only check, don't install
        #[arg(long, help = "Only check, don't install")]
        check: bool,
        // Restore the binary the last update replaced
        #[arg(
            long,
            conflicts_with = "check",
            help = "Restore the version the last update replaced"
        )]
        rollback: bool,
    },

    // Run Model Context Protocol (MCP) stdio server
    #[command(about = "Run Model Context Protocol (MCP) stdio server")]
    Mcp {
        // Validate tool definitions and exit
        #[arg(long, help = "Validate tool definitions and exit")]
        validate: bool,
    },

    // Print the script that makes the shell complete gtunnel commands
    #[command(
        about = "Print a shell completion script",
        long_about = "Print a shell completion script for bash, zsh or fish. The script asks \
gtunnel on each TAB, so tunnel names complete as well as commands."
    )]
    Completions {
        #[arg(value_enum, help = "Shell to print the script for")]
        shell: crate::commands::completions::Shell,
    },

    // Internal command: supervise child process, filtering and timestamping output
    #[command(name = "__supervise", hide = true)]
    Supervise {
        // The tunnel's local port, so a gtunnel health probe of it can be
        // told from a client. Absent on a unit written by an older gtunnel,
        // which then simply logs no connection lines it cannot attribute.
        #[arg(long)]
        port: Option<u16>,
        // Written when the listener is up; removed when the supervisor
        // starts and when it exits.
        #[arg(long)]
        ready_file: Option<std::path::PathBuf>,
        // Which transport's connections are clients; see `logfilter::Backend`
        #[arg(long, value_enum)]
        conns: Option<crate::logfilter::Backend>,
        // Written when gcloud exits because its login expired, cleared when
        // the supervisor starts
        #[arg(long)]
        auth_marker: Option<std::path::PathBuf>,
        // Written when the tunnel spends its restart budget; the sibling
        // `.restarts` file holds the count between supervisors
        #[arg(long)]
        crash_marker: Option<std::path::PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        argv: Vec<String>,
    },
}

impl Cli {
    // No subcommand is the TUI, which talks to GCP from its first refresh
    pub fn needs_gcp_auth(&self) -> bool {
        self.command.as_ref().is_none_or(Commands::needs_gcp_auth)
    }

    // Whether a failure should leave as a JSON error object on stdout.
    // Exhaustive over the commands that carry `--json`, so a new flag is
    // decided here rather than silently printing prose to a script.
    pub fn wants_json(&self) -> bool {
        match &self.command {
            Some(Commands::List { json }) | Some(Commands::Doctor { json, .. }) => *json,
            Some(Commands::Account {
                command: Some(AccountCommands::List { json }),
            }) => *json,
            _ => false,
        }
    }
}

impl Commands {
    // Whether the command reaches GCP and so wants credentials up front.
    // Exhaustive on purpose: a new variant must be decided here, not default.
    // `doctor` is off the list because it reports missing auth as a finding,
    // and a login prompt would swallow that; `init` has no account yet.
    pub fn needs_gcp_auth(&self) -> bool {
        match self {
            // It asks gcloud for a token itself and says what it found; a
            // login prompt in front would answer the question for it
            Commands::Start {
                auth_expired: true, ..
            } => false,
            Commands::Init
            | Commands::Account { .. }
            | Commands::Reset { .. }
            | Commands::Demo
            | Commands::Update { .. }
            | Commands::Doctor { .. }
            | Commands::Mcp { .. }
            // Prints text and reads no account: it must work before `init`
            | Commands::Completions { .. }
            | Commands::Supervise { .. }
            // Runs from an agent with no terminal: a login prompt here would
            // hang the watchdog forever rather than fail
            | Commands::Watch { .. } => false,
            | Commands::Delete { .. }
            | Commands::Rename { .. }
            | Commands::Autostart { .. }
            | Commands::Logs { .. }
            // Only asks the service manager to end a job, so an expired login
            // must not leave a tunnel that cannot be stopped
            | Commands::Stop { .. }
            // Reads service status and local processes only, so a stale login
            // must not stand between a person and their own list
            | Commands::List { .. } => false,
            // Only the zone lookup needs a session: given `--zone`, or a
            // destination group with no instance, a failed instance check is a
            // warning and an add without `-s` stays usable logged out
            Commands::Add {
                start,
                zone,
                dest_group,
                ..
            } => *start || (zone.is_none() && dest_group.is_none()),
            Commands::Zones { command } => match command {
                Some(ZonesCommands::Default { .. }) => false,
                None => true,
            },
            Commands::Domains { command } => match command {
                Some(DomainsCommands::Default { .. } | DomainsCommands::Add { .. }) => false,
                None => true,
            },
            Commands::Expose { .. }
            | Commands::Run { .. }
            | Commands::Start { .. }
            | Commands::Restart { .. }
            | Commands::Move { .. }
            | Commands::Relay { .. } => true,
        }
    }
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum WatchCommands {
    // Install the watchdog agent so the loop runs without a terminal
    #[command(about = "Install the watchdog agent so the loop runs without a terminal")]
    Install,

    // Remove the watchdog agent
    #[command(about = "Remove the watchdog agent")]
    Uninstall,

    // Say whether the watchdog agent is installed, and where its log is
    #[command(about = "Say whether the watchdog agent is installed, and where its log is")]
    Status,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum ZonesCommands {
    // Set the default compute zone
    #[command(about = "Set the default compute zone")]
    Default {
        // Zone name, e.g. europe-west1-b
        #[arg(help = "Zone name, e.g. europe-west1-b")]
        zone: String,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum DomainsCommands {
    // Set the default domain for Expose tunnels
    #[command(about = "Set the default domain for Expose tunnels")]
    Default {
        // Domain name, e.g. example.com
        #[arg(help = "Domain name, e.g. example.com")]
        domain: String,
    },

    // Register a Cloud DNS managed zone with the relay
    #[command(about = "Register a Cloud DNS managed zone with the relay")]
    Add {
        // Cloud DNS managed zone name
        #[arg(help = "Cloud DNS managed zone name")]
        managed_zone: String,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum RelayCommands {
    // Create the relay instance, load balancer, certificate and DNS plumbing
    #[command(about = "Create the relay instance, load balancer, certificate and DNS plumbing")]
    Up {
        // Compute zone for the relay instance (overrides the account default)
        #[arg(
            short,
            long,
            help = "Zone for the relay instance, e.g. europe-west1-b (default: the account's zone)"
        )]
        zone: Option<String>,

        // VPC network for the relay instance
        #[arg(
            long,
            default_value = "default",
            help = "VPC network for the relay instance"
        )]
        network: String,

        // Cloud DNS managed zone to serve tunnel hostnames from
        #[arg(
            long,
            help = "Cloud DNS managed zone that serves tunnel hostnames, e.g. my-zone; list them with `gcloud dns managed-zones list`"
        )]
        managed_zone: Option<String>,

        // Rebuild the relay VM from the current image family
        #[arg(
            long,
            help = "Delete and rebuild the relay VM from the current image family; exposed URLs are down while it runs"
        )]
        recreate: bool,

        // Skip the confirmation prompt
        #[arg(short, long, help = "Skip the confirmation prompt")]
        yes: bool,
    },

    // Delete the relay and everything that belongs to it
    #[command(about = "Delete the relay and everything that belongs to it")]
    Down {
        // Delete Expose tunnels that still use the relay
        #[arg(long, help = "Delete Expose tunnels that still use the relay")]
        force: bool,

        // Skip the confirmation prompt
        #[arg(short, long, help = "Skip the confirmation prompt")]
        yes: bool,
    },

    // Show relay instance, address and certificate state
    #[command(about = "Show relay instance, address and certificate state")]
    Status,
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum AccountCommands {
    // List all configured accounts
    #[command(about = "List all configured accounts")]
    List {
        #[arg(long, help = "Output in JSON format")]
        json: bool,
    },

    // Set the default account
    #[command(about = "Set the default account")]
    Select {
        // Account name
        #[arg(help = "Account name")]
        name: String,
    },

    // Alias for select
    #[command(about = "Alias for select")]
    Default {
        // Account name
        name: String,
    },

    // Add an account from an existing gcloud configuration
    #[command(about = "Add an account from an existing gcloud configuration")]
    Add {
        // Account name
        #[arg(help = "Account name: what you pass to --account, e.g. dev")]
        name: String,

        // Still required with --project: it names the gcloud profile the account
        // runs under, but it stops supplying project and zone
        #[arg(
            long,
            help = "gcloud configuration every call runs under, e.g. default; list them with `gcloud config configurations list`. Supplies project and zone unless --project is given, and then need not exist"
        )]
        configuration: String,

        // Skip the configuration lookup: needs no existing gcloud configuration
        #[arg(
            long,
            help = "GCP project id, e.g. example-dev-1a2b; list them with `gcloud projects list`. Reads nothing from the configuration, which need not exist yet"
        )]
        project: Option<String>,

        // Default zone
        #[arg(long, help = "Default zone, e.g. europe-west1-b")]
        zone: Option<String>,

        // Service-account key or workload identity federation file
        #[arg(
            long,
            value_name = "PATH",
            help = "Absolute path of a service-account key or workload identity federation file gcloud reads per call, e.g. /home/you/key.json"
        )]
        credential_file: Option<std::path::PathBuf>,
    },

    // Change an account's project or default zone
    #[command(about = "Change an account's project or default zone")]
    Edit {
        // Account name
        #[arg(help = "Account name")]
        name: String,

        // New project
        #[arg(long, help = "New GCP project id, e.g. example-dev-1a2b")]
        project: Option<String>,

        // New default zone
        #[arg(long, help = "New default zone, e.g. europe-west1-b")]
        zone: Option<String>,

        // Credential file; an empty value clears it
        #[arg(
            long,
            value_name = "PATH",
            help = "Absolute path of a credential file, e.g. /home/you/key.json; an empty value clears it"
        )]
        credential_file: Option<String>,
    },

    // Remove an account
    #[command(about = "Remove an account that holds no tunnels")]
    Remove {
        // Account name
        #[arg(help = "Account name")]
        name: String,

        // Skip confirmation prompt
        #[arg(short = 'y', long, help = "Skip confirmation prompt")]
        yes: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("should parse")
    }

    #[test]
    fn only_the_commands_with_a_json_flag_want_a_json_failure() {
        assert!(parse(&["gtunnel", "list", "--json"]).wants_json());
        assert!(!parse(&["gtunnel", "list"]).wants_json());
        assert!(parse(&["gtunnel", "doctor", "--json"]).wants_json());
        assert!(parse(&["gtunnel", "account", "list", "--json"]).wants_json());
        assert!(!parse(&["gtunnel", "account", "list"]).wants_json());
        assert!(!parse(&["gtunnel", "start", "db"]).wants_json());
    }

    #[test]
    fn start_takes_a_name_or_auth_expired_and_never_both_or_neither() {
        assert!(Cli::try_parse_from(["gtunnel", "start", "db"]).is_ok());
        assert!(Cli::try_parse_from(["gtunnel", "start", "--auth-expired"]).is_ok());
        assert!(
            Cli::try_parse_from(["gtunnel", "--account", "dev", "start", "--auth-expired"]).is_ok()
        );
        assert!(Cli::try_parse_from(["gtunnel", "start", "db", "--auth-expired"]).is_err());
        assert!(Cli::try_parse_from(["gtunnel", "start"]).is_err());
    }

    #[test]
    fn resuming_after_a_login_does_not_demand_a_login_first() {
        let resume = parse(&["gtunnel", "start", "--auth-expired"]);
        let command = resume.command.expect("a command");
        assert!(
            !command.needs_gcp_auth(),
            "its whole job is to find out whether the login works"
        );
        let plain = parse(&["gtunnel", "start", "db"]);
        assert!(plain.command.expect("a command").needs_gcp_auth());
    }

    // A unit written before the port and ready-file flags existed must still
    // parse, or an upgrade would leave every installed tunnel unable to start
    #[test]
    fn the_supervisor_parses_with_and_without_its_newer_flags() {
        let old = parse(&["gtunnel", "__supervise", "--", "gcloud", "compute", "ssh"]);
        match old.command.expect("command") {
            Commands::Supervise {
                port,
                ready_file,
                conns,
                argv,
                ..
            } => {
                assert_eq!((port, ready_file, conns), (None, None, None));
                assert_eq!(argv, ["gcloud", "compute", "ssh"]);
            }
            other => panic!("expected Supervise, got {other:?}"),
        }
        let new = parse(&[
            "gtunnel",
            "__supervise",
            "--log-level",
            "debug",
            "--port",
            "8443",
            "--ready-file",
            "/tmp/x.ready",
            "--conns",
            "ssh",
            "--",
            "gcloud",
            "--verbosity=debug",
        ]);
        assert_eq!(new.log_level, Some(crate::loglevel::LogLevel::Debug));
        match new.command.expect("command") {
            Commands::Supervise {
                port,
                ready_file,
                conns,
                argv,
                ..
            } => {
                assert_eq!(conns, Some(crate::logfilter::Backend::Ssh));
                assert_eq!(port, Some(8443));
                assert_eq!(ready_file, Some("/tmp/x.ready".into()));
                assert_eq!(argv, ["gcloud", "--verbosity=debug"]);
            }
            other => panic!("expected Supervise, got {other:?}"),
        }
    }

    // `watch` is two things under one word: the loop a person runs in a
    // terminal, and the agent that runs the loop for them. The subcommand is
    // optional so the bare word keeps meaning the loop
    #[test]
    fn watch_takes_an_optional_subcommand_and_still_runs_bare() {
        match parse(&["gtunnel", "watch", "install"])
            .command
            .expect("command")
        {
            Commands::Watch { command, .. } => {
                assert_eq!(command, Some(WatchCommands::Install))
            }
            other => panic!("parsed as {other:?}"),
        }
        match parse(&["gtunnel", "watch", "--once"])
            .command
            .expect("command")
        {
            Commands::Watch {
                command,
                once,
                verbose,
            } => {
                assert_eq!(command, None);
                assert!(once);
                assert!(!verbose);
            }
            other => panic!("parsed as {other:?}"),
        }
        for word in ["uninstall", "status"] {
            assert!(
                Cli::try_parse_from(["gtunnel", "watch", word]).is_ok(),
                "watch {word} should parse"
            );
        }
    }

    #[test]
    fn rename_takes_the_old_and_the_new_name_and_an_account() {
        let cli = parse(&["gtunnel", "rename", "db", "pg", "--account", "dev"]);
        assert_eq!(cli.account.as_deref(), Some("dev"));
        match cli.command.expect("command") {
            Commands::Rename { old, new } => assert_eq!((old.as_str(), new.as_str()), ("db", "pg")),
            other => panic!("parsed as {other:?}"),
        }
    }

    #[test]
    fn move_takes_a_name_a_destination_and_an_optional_rename() {
        let cli = parse(&[
            "gtunnel",
            "move",
            "db",
            "--to",
            "prod",
            "--rename",
            "pg",
            "--account",
            "dev",
        ]);
        assert_eq!(cli.account.as_deref(), Some("dev"));
        match cli.command.expect("command") {
            Commands::Move { name, to, rename } => {
                assert_eq!((name.as_str(), to.as_str()), ("db", "prod"));
                assert_eq!(rename.as_deref(), Some("pg"));
            }
            other => panic!("parsed as {other:?}"),
        }
        assert!(Cli::try_parse_from(["gtunnel", "move", "db"]).is_err());
        let help = Cli::try_parse_from(["gtunnel", "move", "--help"])
            .err()
            .expect("help exits")
            .to_string();
        assert!(help.contains("--account names the source"), "{help}");
    }

    #[test]
    fn add_parses_local_port_and_start() {
        let cli = parse(&[
            "gtunnel",
            "add",
            "db",
            "my-bastion:5432",
            "-z",
            "europe-west1-b",
            "--local-port",
            "15432",
            "--start",
        ]);
        match cli.command.expect("command") {
            Commands::Add {
                name,
                target,
                zone,
                local_port,
                start,
                ..
            } => {
                assert_eq!(name, "db");
                assert_eq!(target, "my-bastion:5432");
                assert_eq!(zone.as_deref(), Some("europe-west1-b"));
                assert_eq!(local_port, Some(15432));
                assert!(start);
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }

    // A SOCKS tunnel names only the instance; the client picks the rest
    #[test]
    fn add_parses_a_socks_tunnel() {
        let cli = parse(&[
            "gtunnel",
            "add",
            "db",
            "bastion",
            "--socks",
            "--local-port",
            "1080",
        ]);
        match cli.command.expect("command") {
            Commands::Add {
                target, socks, via, ..
            } => {
                assert_eq!(target, "bastion");
                assert!(socks);
                assert_eq!(via, None);
            }
            other => panic!("expected Add, got {other:?}"),
        }
        assert!(
            Cli::try_parse_from(["gtunnel", "add", "db", "bastion", "--socks", "--via", "x"])
                .is_err(),
            "--socks and --via name the instance twice"
        );
    }

    // The k9s shape: a private endpoint the bastion can reach, forwarded from
    // the bastion rather than dialled through IAP directly
    #[test]
    fn add_parses_a_jump_host() {
        let cli = parse(&[
            "gtunnel",
            "add",
            "k8s",
            "10.0.0.10:443",
            "--via",
            "bastion",
            "--zone",
            "europe-west1-b",
            "--local-port",
            "8443",
        ]);
        match cli.command.expect("command") {
            Commands::Add {
                target,
                via,
                zone,
                local_port,
                ..
            } => {
                assert_eq!(target, "10.0.0.10:443");
                assert_eq!(via.as_deref(), Some("bastion"));
                assert_eq!(zone.as_deref(), Some("europe-west1-b"));
                assert_eq!(local_port, Some(8443));
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }

    #[test]
    fn add_parses_dest_group() {
        let cli = parse(&[
            "gtunnel",
            "add",
            "pg",
            "10.0.0.5:5432",
            "--dest-group",
            "prod",
            "--region",
            "europe-west1",
            "--network",
            "default",
        ]);
        match cli.command.expect("command") {
            Commands::Add {
                dest_group,
                region,
                network,
                start,
                ..
            } => {
                assert_eq!(dest_group.as_deref(), Some("prod"));
                assert_eq!(region.as_deref(), Some("europe-west1"));
                assert_eq!(network.as_deref(), Some("default"));
                assert!(!start);
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }

    #[test]
    fn run_public_takes_name_and_target() {
        let cli = parse(&["gtunnel", "run", "--public", "api", "localhost:3000"]);
        match cli.command.expect("command") {
            Commands::Run { args, public, .. } => {
                assert!(public);
                assert_eq!(args, vec!["api".to_string(), "localhost:3000".to_string()]);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn run_accepts_target_only() {
        let cli = parse(&["gtunnel", "run", "my-bastion:5432"]);
        match cli.command.expect("command") {
            Commands::Run { args, public, .. } => {
                assert!(!public);
                assert_eq!(args, vec!["my-bastion:5432".to_string()]);
            }
            other => panic!("expected Run, got {other:?}"),
        }
    }

    #[test]
    fn run_rejects_three_positionals() {
        assert!(Cli::try_parse_from(["gtunnel", "run", "a", "b", "c"]).is_err());
    }

    #[test]
    fn relay_up_parses_recreate_and_defaults_it_off() {
        for (args, expected) in [
            (vec!["gtunnel", "relay", "up", "--recreate", "-y"], true),
            (vec!["gtunnel", "relay", "up"], false),
        ] {
            match parse(&args).command.expect("command") {
                Commands::Relay {
                    command: RelayCommands::Up { recreate, .. },
                } => assert_eq!(recreate, expected),
                other => panic!("not relay up: {other:?}"),
            }
        }
    }

    #[test]
    fn relay_down_parses_force() {
        let cli = parse(&["gtunnel", "relay", "down", "--force"]);
        match cli.command.expect("command") {
            Commands::Relay { command } => {
                assert_eq!(
                    command,
                    RelayCommands::Down {
                        force: true,
                        yes: false
                    }
                );
            }
            other => panic!("expected Relay, got {other:?}"),
        }
    }

    #[test]
    fn expose_parses_private_and_domain() {
        let cli = parse(&[
            "gtunnel",
            "expose",
            "api",
            "3000",
            "-d",
            "example.com",
            "--private",
            "--start",
        ]);
        match cli.command.expect("command") {
            Commands::Expose {
                name,
                target,
                domain,
                private,
                start,
            } => {
                assert_eq!(name, "api");
                assert_eq!(target, "3000");
                assert_eq!(domain.as_deref(), Some("example.com"));
                assert!(private);
                assert!(start);
            }
            other => panic!("expected Expose, got {other:?}"),
        }
    }

    #[test]
    fn logs_defaults_to_fifty_lines() {
        let cli = parse(&["gtunnel", "logs", "db"]);
        match cli.command.expect("command") {
            Commands::Logs { lines, follow, .. } => {
                assert_eq!(lines, 50);
                assert!(!follow);
            }
            other => panic!("expected Logs, got {other:?}"),
        }
    }

    #[test]
    fn account_flag_is_global() {
        let cli = parse(&["gtunnel", "--account", "prod", "list"]);
        assert_eq!(cli.account.as_deref(), Some("prod"));
        assert_eq!(cli.command, Some(Commands::List { json: false }));
    }

    #[test]
    fn no_subcommand_is_none() {
        let cli = parse(&["gtunnel"]);
        assert!(cli.command.is_none());
    }

    // Every variant is listed on purpose: a new command must be sorted into
    // one side or the other here, not inherit a default
    #[test]
    fn only_commands_that_touch_gcp_need_a_login() {
        let skip = ["init", "account", "reset", "demo", "update", "doctor"];
        for name in skip {
            let cli = parse(&["gtunnel", name]);
            assert!(
                !cli.command.expect("command").needs_gcp_auth(),
                "{name} must not need a login"
            );
        }
        let skip_with_args: [&[&str]; 7] = [
            &["gtunnel", "completions", "zsh"],
            &["gtunnel", "delete", "db"],
            &["gtunnel", "rename", "old", "new"],
            &["gtunnel", "autostart", "db"],
            &["gtunnel", "logs", "db"],
            &["gtunnel", "stop", "db"],
            &["gtunnel", "list"],
        ];
        for args in skip_with_args {
            let cli = parse(args);
            assert!(
                !cli.command.expect("command").needs_gcp_auth(),
                "{:?} must not need a login",
                args
            );
        }
        // The zone lookup reaches compute, so a plain add checks the login
        assert!(parse(&["gtunnel", "add", "db", "bastion:5432"])
            .command
            .expect("command")
            .needs_gcp_auth());
        assert!(!parse(&[
            "gtunnel",
            "add",
            "db",
            "bastion:5432",
            "--zone",
            "europe-west1-b"
        ])
        .command
        .expect("command")
        .needs_gcp_auth());
        assert!(!parse(&[
            "gtunnel",
            "add",
            "db",
            "10.0.0.10:5432",
            "--dest-group",
            "grp",
            "--region",
            "europe-west1"
        ])
        .command
        .expect("command")
        .needs_gcp_auth());
        assert!(parse(&["gtunnel", "add", "db", "bastion:5432", "-s"])
            .command
            .expect("command")
            .needs_gcp_auth());
        assert!(!parse(&["gtunnel", "zones", "default", "europe-west1-b"])
            .command
            .expect("command")
            .needs_gcp_auth());
        assert!(!parse(&["gtunnel", "domains", "default", "example.com"])
            .command
            .expect("command")
            .needs_gcp_auth());
        assert!(!parse(&["gtunnel", "domains", "add", "my-zone"])
            .command
            .expect("command")
            .needs_gcp_auth());
        let check: [&[&str]; 6] = [
            &["gtunnel", "expose", "api", "3000"],
            &["gtunnel", "run", "bastion:5432"],
            &["gtunnel", "start", "db"],
            &["gtunnel", "restart", "db"],
            &["gtunnel", "zones"],
            &["gtunnel", "relay", "status"],
        ];
        for argv in check {
            let cli = parse(argv);
            assert!(
                cli.command.expect("command").needs_gcp_auth(),
                "{argv:?} must need a login"
            );
        }
        assert!(parse(&["gtunnel", "domains"])
            .command
            .expect("command")
            .needs_gcp_auth());
    }

    #[test]
    fn the_tui_needs_a_login() {
        assert!(parse(&["gtunnel"]).needs_gcp_auth());
    }

    // `--help` is the only place a person meets a flag before reading docs, so
    // each value flag says its shape and shows a placeholder to copy. Wrapped
    // lines are joined first: clap wraps at the terminal width, and an example
    // split across two lines would otherwise fail a check it satisfies.
    fn help_of(argv: &[&str]) -> String {
        let text = Cli::try_parse_from(argv)
            .err()
            .expect("help exits")
            .to_string();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn flag_help_has_an_example_for_each_value_flag() {
        let expectations: [(&[&str], &[&str]); 5] = [
            (
                &["gtunnel", "add", "--help"],
                &[
                    "GCP instance name (port 22 open)",
                    "e.g. bastion",
                    "INSTANCE:PORT",
                    "e.g. europe-west1-b",
                    "e.g. 15432",
                    "e.g. my-group",
                ],
            ),
            (
                &["gtunnel", "account", "add", "--help"],
                &[
                    "gcloud config configurations list",
                    "e.g. example-dev-1a2b",
                    "e.g. europe-west1-b",
                    "e.g. /home/you/key.json",
                ],
            ),
            (
                &["gtunnel", "expose", "--help"],
                &["e.g. 3000 or localhost:3000", "e.g. example.com"],
            ),
            (
                &["gtunnel", "run", "--help"],
                &["e.g. europe-west1-b", "e.g. 15432", "e.g. example.com"],
            ),
            (
                &["gtunnel", "relay", "up", "--help"],
                &["e.g. europe-west1-b", "e.g. my-zone"],
            ),
        ];
        for (argv, wanted) in expectations {
            let help = help_of(argv);
            for want in wanted {
                assert!(help.contains(want), "{argv:?} lacks {want:?}:\n{help}");
            }
        }
    }
}
