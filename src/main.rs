mod t3_guide;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use cx::{
    auth, resets, routing, runtime,
    state::{self, Paths, Store},
    usage,
};
use std::ffi::OsString;

#[derive(Parser)]
#[command(
    name = "cx",
    version,
    about = "Route Codex sessions across accounts and switch selected conversations",
    after_help = "With no subcommand, launch Codex with live account switching.\nPass Codex arguments after --, e.g. cx -- resume --last.\nAgent guide: cx --llm\nt3 shim guide: cx --t3"
)]
struct Cli {
    /// Print concise agent instructions and supported bot interfaces
    #[arg(long)]
    llm: bool,
    /// Print a short guide to using cx as a t3 shim
    #[arg(long)]
    t3: bool,
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(last = true)]
    codex_args: Vec<OsString>,
}

#[derive(Subcommand)]
enum Commands {
    /// Pass exact arguments to Codex after account routing
    T3Codex {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Name the automatically routed account without launching
    Pick,
    /// Owner side of borrow: hand out one account's short-lived tokens as JSON
    Lend {
        /// Lend this alias instead of the automatically routed one
        #[arg(long, conflicts_with = "inventory")]
        alias: Option<String>,
        /// List usable aliases and quota without any tokens
        #[arg(long)]
        inventory: bool,
        /// Do not register a lease (used by `cx borrow refresh`)
        #[arg(long)]
        no_lease: bool,
    },
    /// Borrower side of borrow
    Borrow {
        #[command(subcommand)]
        command: BorrowCommands,
    },
    LendRelease {
        lease_id: String,
    },
    /// Launch Codex on an automatically selected account; put Codex arguments after --
    Run {
        /// Pin to an alias or unique email; never fall back
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        usage_file: Option<std::path::PathBuf>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Authenticate a new account and save it under an alias
    Add {
        alias: String,
        /// Save the already-logged-in account
        #[arg(long)]
        current: bool,
        /// Replace an existing alias
        #[arg(short, long)]
        force: bool,
        /// Use Codex device-code login
        #[arg(long, conflicts_with = "current")]
        device_auth: bool,
    },
    /// Change shared login and broadcast, or target --session / --from
    Switch {
        /// Move only this managed conversation or runtime ID
        #[arg(long, conflicts_with = "from")]
        session: Option<String>,
        /// Move all managed sessions currently on this account
        #[arg(long, conflicts_with = "session")]
        from: Option<String>,
        /// Interrupt active turns before moving; otherwise wait until idle
        #[arg(long)]
        interrupt: bool,
        #[arg(allow_hyphen_values = true)]
        alias: String,
        /// Accept unmanaged-session warnings (compatible with cs)
        #[arg(short, long)]
        yes: bool,
    },
    /// Forget an alias without logging out
    Del {
        alias: String,
    },
    /// List saved aliases (* = current, - = previous)
    List,
    /// Show the live login and managed sessions
    Whoami,
    /// List managed conversation IDs, accounts, labels, and pending moves
    Sessions,
    /// Capture updated credentials after a login outside cx
    Refresh,
    /// Show each account's cached usage windows
    Usage {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        json: bool,
    },
    /// List rate-limit reset credits, soonest expiry first
    Resets {
        alias: Option<String>,
    },
    /// Spend a reset credit (default: current account, soonest-expiring credit)
    Reset {
        alias: Option<String>,
        /// Credit number from `cx resets`
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        credit: Option<u32>,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum BorrowCommands {
    /// Cache short-lived tokens for every usable account on the owner
    Refresh {
        /// SSH host alias of the owner (e.g. mac)
        #[arg(long)]
        from: String,
        /// Reach the owner through this SSH host (default: CX_BORROW_JUMP)
        #[arg(long)]
        via: Option<String>,
    },
}

fn main() {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if std::path::Path::new(&args[0])
        .file_name()
        .is_some_and(|n| n == "cx-t3-codex")
    {
        args.insert(1, "t3-codex".into());
    }
    let explicit = args
        .iter()
        .any(|arg| arg == "--borrow" || arg.to_str().is_some_and(|s| s.starts_with("--borrow=")));
    let result = cx::borrow::extract(&mut args).and_then(|host| {
        let cli = Cli::parse_from(args);
        let Some(host) = host.filter(|_| !cli.llm && !cli.t3) else {
            return execute(cli);
        };
        let paths = Paths::discover()?;
        match cli.command {
            Some(Commands::T3Codex { args }) => cx::borrower::t3(paths, &host, args),
            Some(Commands::Pick) => cx::borrow::pick(&host),
            Some(Commands::Run { account, args, .. }) => {
                anyhow::ensure!(account.is_none(), "--borrow conflicts with --account");
                cx::borrow::run(paths, &host, args)
            }
            None => cx::borrow::run(paths, &host, cli.codex_args),
            // CX_BORROW in the environment must not break owner-side or unrelated commands.
            Some(
                Commands::Lend { .. } | Commands::LendRelease { .. } | Commands::Borrow { .. },
            ) => execute(cli),
            Some(_) if !explicit => execute(cli),
            Some(_) => anyhow::bail!("--borrow requires run or pick"),
        }
    });
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::exit(
                error
                    .downcast_ref::<routing::Failure>()
                    .map_or(1, |e| e.code),
            );
        }
    }
}

fn execute(cli: Cli) -> Result<i32> {
    if cli.llm {
        print!("{}", include_str!("llm.txt"));
        return Ok(0);
    }
    if cli.t3 {
        t3_guide::print();
        return Ok(0);
    }
    let paths = Paths::discover()?;
    let store = Store::new(paths.clone());
    let Some(command) = cli.command else {
        return runtime::run(paths, runtime::codex_binary(), cli.codex_args);
    };
    match command {
        Commands::Lend {
            alias,
            inventory,
            no_lease,
        } => {
            return cx::borrow::lend(
                &paths,
                cx::borrow::LendOptions {
                    alias,
                    inventory,
                    no_lease,
                },
            )
        }
        Commands::Borrow {
            command: BorrowCommands::Refresh { from, via },
        } => {
            let via = via.or_else(cx::borrow::jump_from_env);
            return cx::borrower::refresh(&paths, &from, via.as_deref());
        }
        Commands::LendRelease { lease_id } => {
            cx::borrow::release(&paths, &lease_id)?;
            return Ok(0);
        }
        Commands::T3Codex { args } => return cx::passthrough::run(paths, args),
        Commands::Pick => return cx::passthrough::pick(&paths),
        Commands::Run {
            account,
            label,
            usage_file,
            args,
        } => {
            return runtime::run_managed(
                paths,
                runtime::codex_binary(),
                args,
                routing::RunOptions {
                    account,
                    label,
                    usage_file,
                },
            );
        }
        Commands::Add {
            alias,
            current,
            force,
            device_auth,
        } => {
            state::validate_alias(&alias)?;
            if store.read()?.accounts.contains_key(&alias) && !force {
                bail!("alias '{alias}' already exists; use `cx refresh` or --force");
            }
            let account = if current {
                auth::import_current(&paths)?
            } else {
                println!("Launching Codex login for '{alias}'...");
                auth::login(&paths, &runtime::codex_binary(), device_auth)?
            };
            let email = account.email.clone();
            store.transaction(|s| {
                capture_newer_live(&paths, s);
                s.add(&alias, account.clone(), force)?;
                s.select(&alias)?;
                auth::activate(&paths, &account)
            })?;
            println!("Saved account '{alias}' ({email}) and set it active.");
            report_switch(&paths)?;
        }
        Commands::Switch {
            alias,
            yes,
            session,
            from,
            interrupt,
        } => {
            if session.is_some() || from.is_some() {
                let mut failed = false;
                for report in runtime::switch_targeted(
                    &paths,
                    &alias,
                    session.as_deref(),
                    from.as_deref(),
                    interrupt,
                )? {
                    runtime::print_status(&report);
                    failed |= report.error.is_some();
                }
                return Ok(i32::from(failed));
            }
            if interrupt {
                bail!("--interrupt requires --session or --from");
            }
            let target = if alias == "next" {
                let mut candidates = store.read()?;
                for (name, account) in &mut candidates.accounts {
                    account.usage = match usage::fetch(&store, name) {
                        Ok(observation) => Some(observation),
                        Err(error) => {
                            eprintln!("{name}: {error}");
                            None
                        }
                    };
                }
                usage::choose_next(&candidates)?
            } else if alias == "-" {
                store
                    .read()?
                    .previous
                    .context("no previous account to switch to")?
            } else {
                alias
            };
            // Import externally rotated credentials before attempting any refresh.
            store.transaction(|s| {
                capture_newer_live(&paths, s);
                Ok(())
            })?;
            auth::credentials(&store, &target, false)?;
            let email = store.transaction(|s| {
                capture_newer_live(&paths, s);
                s.select(&target)?;
                let account = s
                    .accounts
                    .get(&target)
                    .context("selected account disappeared")?;
                auth::activate(&paths, account)?;
                Ok(account.email.clone())
            })?;
            println!("Switched to '{target}' ({email}).");
            report_switch(&paths)?;
            if !yes {
                eprintln!("Live switching applies to sessions launched with cx. Other Codex sessions may keep their old account.");
            }
        }
        Commands::List => {
            let state = store.read()?;
            if state.accounts.is_empty() {
                println!("No saved accounts. Use `cx add <alias>` or `cx add <alias> --current`.");
            }
            for (alias, account) in &state.accounts {
                let mark = if state.current.as_ref() == Some(alias) {
                    '*'
                } else if state.previous.as_ref() == Some(alias) {
                    '-'
                } else {
                    ' '
                };
                if account.revoked() {
                    println!(
                        "{mark} {alias}  {}  [login revoked, run `{}`]",
                        account.email,
                        auth::reauth_command(alias)
                    );
                } else {
                    println!("{mark} {alias}  {}", account.email);
                }
            }
        }
        Commands::Del { alias } => {
            if cx::sessions::Registry::new(&paths).list()?.iter().any(|r| {
                r.account.alias == alias || r.pending.as_ref().is_some_and(|p| p.alias == alias)
            }) {
                bail!("'{alias}' is in use by a managed session");
            }
            if runtime::sessions(&paths)?
                .iter()
                .any(|s| s.account.as_ref() == Some(&alias) || s.pending.as_ref() == Some(&alias))
            {
                bail!("'{alias}' is in use by a managed session; switch that session or close it before deleting its credentials");
            }
            store.transaction(|s| s.delete(&alias))?;
            println!("Removed '{alias}'. Live Codex login was left intact.");
        }
        Commands::Sessions => {
            routing::import_legacy(&paths)?;
            let runs = cx::sessions::Registry::new(&paths).list()?;
            if runs.is_empty() {
                println!("No managed sessions.");
            }
            for r in runs {
                let ids = if r.threads.is_empty() {
                    r.id.clone()
                } else {
                    r.threads.join(",")
                };
                println!(
                    "{ids}  {}  pid={}  {:?}{}{}{}{}",
                    r.account.alias,
                    r.process.pid,
                    r.mode,
                    if r.pinned { " pinned" } else { "" },
                    r.label.map(|l| format!(" label={l}")).unwrap_or_default(),
                    r.pending
                        .map(|p| format!(" -> {} (pending until idle)", p.alias))
                        .unwrap_or_default(),
                    r.error.map(|e| format!(" error={e}")).unwrap_or_default()
                );
            }
        }
        Commands::Whoami => {
            let state = store.read()?;
            match auth::import_current(&paths) {
                Ok(live) => {
                    let alias = state
                        .accounts
                        .iter()
                        .find(|(_, a)| a.account_id == live.account_id && a.email == live.email)
                        .map(|(name, _)| name.as_str())
                        .unwrap_or("unsaved");
                    println!("{alias}  {}  ({})", live.email, live.account_id);
                    if state.current.as_deref() != Some(alias) {
                        println!(
                            "Selected for cx: {} (live Codex login differs)",
                            state.current.as_deref().unwrap_or("none")
                        );
                    }
                }
                Err(error) => {
                    println!("Live Codex login unavailable: {error}");
                    println!(
                        "Selected for cx: {}",
                        state.current.as_deref().unwrap_or("none")
                    );
                }
            }
            for report in runtime::sessions(&paths)? {
                runtime::print_status(&report);
            }
        }
        Commands::Refresh => {
            let alias = store.transaction(|s| {
                let live = auth::import_current(&paths)?;
                let alias = s
                    .accounts
                    .iter()
                    .find(|(_, a)| a.account_id == live.account_id && a.email == live.email)
                    .map(|(name, _)| name.clone())
                    .context("live account has no saved alias; use `cx add <alias> --current`")?;
                let saved = s.accounts.get_mut(&alias).unwrap();
                if refresh_timestamp(&live.data) < refresh_timestamp(&saved.data) {
                    bail!("live credentials are older than the saved account; run `cx switch {alias}` to restore the latest credentials");
                }
                saved.data = live.data;
                saved.login_revoked_at = None;
                s.select(&alias)?;
                Ok(alias)
            })?;
            println!("Refreshed '{alias}'.");
            report_switch(&paths)?;
        }
        Commands::Usage { live, json } => {
            if live {
                for alias in store.read()?.accounts.keys() {
                    match usage::fetch(&store, alias) {
                        // The usage line below already names the revoked login and its fix.
                        Err(error) if auth::is_revoked(&error) => {}
                        Err(error) => eprintln!("{alias}: {error}"),
                        Ok(_) => {}
                    }
                }
            }
            let state = store.read()?;
            routing::import_legacy(&paths)?;
            let runs = cx::sessions::Registry::new(&paths).list()?;
            let sessions = usage::count_sessions(runs.iter().map(|r| {
                (
                    r.account.alias.as_str(),
                    r.pending.as_ref().is_some_and(|p| p != &r.account),
                )
            }));
            if json {
                println!(
                    "{}",
                    usage::format_json(&state, chrono::Utc::now().timestamp(), &sessions)
                );
                return Ok(0);
            }
            for line in usage::format_lines_colored(
                &state,
                chrono::Utc::now().timestamp(),
                &sessions,
                usage::colors_enabled(),
            ) {
                println!("{line}");
            }
            if state.accounts.is_empty() {
                println!("No saved accounts.");
            }
        }
        Commands::Resets { alias } => {
            let state = store.read()?;
            let aliases: Vec<String> = match alias {
                Some(alias) if !state.accounts.contains_key(&alias) => {
                    bail!("unknown alias '{alias}'")
                }
                Some(alias) => vec![alias],
                None => state.accounts.keys().cloned().collect(),
            };
            if aliases.is_empty() {
                println!("No saved accounts.");
            }
            let width = aliases.iter().map(String::len).max().unwrap_or(0);
            let mut failed = false;
            for alias in &aliases {
                match resets::list(&store, alias) {
                    Ok(credits) => println!(
                        "{}",
                        resets::format_line(
                            alias,
                            width,
                            state.current.as_ref() == Some(alias),
                            &credits,
                            chrono::Utc::now().timestamp(),
                            usage::colors_enabled(),
                        )
                    ),
                    Err(error) => {
                        failed = true;
                        eprintln!("{alias}: {error:#}");
                    }
                }
            }
            if failed {
                return Ok(1);
            }
        }
        Commands::Reset { alias, credit, yes } => {
            let state = store.read()?;
            let alias = match alias {
                Some(alias) => alias,
                None => state
                    .current
                    .clone()
                    .context("no account selected; pass an alias")?,
            };
            if !state.accounts.contains_key(&alias) {
                bail!("unknown alias '{alias}'");
            }
            let credits = resets::list(&store, &alias)?;
            let index = credit.map_or(0, |n| n as usize - 1);
            let Some(chosen) = credits.get(index) else {
                bail!(
                    "'{alias}' has {} reset credit(s) available; see `cx resets {alias}`",
                    credits.len()
                );
            };
            let label = resets::format_credit(index, chosen);
            if !yes && !confirm(&format!("Use reset {label} on '{alias}'?"))? {
                println!("Cancelled.");
                return Ok(1);
            }
            let consumed = resets::consume(&store, &alias, &chosen.id)?;
            match consumed.code {
                resets::Outcome::Reset => {
                    println!(
                        "Reset '{alias}' with {label} ({} window(s) reset).",
                        consumed.windows_reset
                    );
                    match usage::fetch(&store, &alias) {
                        Ok(_) => {
                            let state = store.read()?;
                            let position = state.accounts.keys().position(|a| *a == alias);
                            let lines = usage::format_lines(&state, chrono::Utc::now().timestamp());
                            if let Some(line) = position.and_then(|p| lines.get(p)) {
                                println!("{line}");
                            }
                        }
                        Err(error) => eprintln!("{alias}: usage refresh failed: {error:#}"),
                    }
                }
                resets::Outcome::NothingToReset => {
                    bail!("'{alias}' has nothing to reset; the credit was not spent")
                }
                resets::Outcome::NoCredit => {
                    bail!("credit is no longer available on '{alias}'; see `cx resets {alias}`")
                }
                resets::Outcome::AlreadyRedeemed => {
                    bail!("credit was already redeemed; see `cx resets {alias}`")
                }
            }
        }
    }
    Ok(0)
}

fn confirm(question: &str) -> Result<bool> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        bail!("refusing to spend a reset credit without confirmation; pass --yes");
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

fn report_switch(paths: &Paths) -> Result<()> {
    let reports = runtime::notify(paths)?;
    let failed = reports.iter().any(|r| r.error.is_some());
    for report in &reports {
        runtime::print_status(report);
    }
    if failed {
        bail!("account selected, but some sessions did not apply it; see `cx whoami` and retry `cx switch <alias>`");
    }
    Ok(())
}

fn capture_newer_live(paths: &Paths, state: &mut state::State) {
    let Ok(live) = auth::import_current(paths) else {
        return;
    };
    if let Some(saved) = state
        .accounts
        .values_mut()
        .find(|a| a.account_id == live.account_id && a.email == live.email)
    {
        let timestamp = |v: &serde_json::Value| {
            v["last_refresh"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        };
        if timestamp(&live.data) > timestamp(&saved.data) {
            saved.data = live.data;
        }
    }
}

fn refresh_timestamp(value: &serde_json::Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    value["last_refresh"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
}
