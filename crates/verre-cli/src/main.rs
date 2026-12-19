use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use verre_core::{home::Home, registry::Registry, server::Server, Core};
use verre_proto::rpc::{AuthenticateParams, SearchParams, ThreadsListParams};

#[cfg(target_os = "linux")]
mod control;
mod probe;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        open: bool,
        /// Allow device pairing through this HTTPS reverse proxy origin.
        #[arg(long, value_name = "HTTPS_ORIGIN", requires = "port")]
        remote_url: Option<String>,
        /// Allow the same Linux user to request one-time desktop SSH login tickets.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        ssh_login: bool,
        /// Enable the same-user local control socket for read-only session status.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        local_control: bool,
        /// Also let same-user local control clients read a selected result's answer text.
        #[cfg(target_os = "linux")]
        #[arg(long, requires = "local_control")]
        control_results: bool,
    },
    #[cfg(target_os = "linux")]
    Control {
        #[command(subcommand)]
        command: control::Command,
        #[arg(long, global = true, default_value_t = 47600, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    SshTicket {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
    Agents,
    Probe(probe::Args),
    Threads {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        children_of: Option<String>,
        /// Also list automated and internal background sessions.
        #[arg(long)]
        include_internal: bool,
    },
    Links,
    Show {
        thread_id: String,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long, value_name = "METHOD", num_args = 0..=1)]
        auth: Option<Option<String>>,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();
    let result = match cli.command {
        #[cfg(target_os = "linux")]
        Command::Control { command, port } => control::run(command, port).await,
        _ => run(cli).await.map(|_| ExitCode::SUCCESS),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("verre: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    #[cfg(target_os = "linux")]
    if let Command::SshTicket { port } = cli.command {
        use std::io::{IsTerminal, Write};
        let stdout = std::io::stdout();
        if stdout.is_terminal() {
            return Err("SSH login tickets are only returned to non-interactive clients".into());
        }
        let ticket = verre_core::server::read_ssh_ticket(port).await?;
        stdout.lock().write_all(ticket.as_bytes())?;
        return Ok(());
    }
    let home = Home::discover()?;
    let registry = Registry::from_settings(&home.settings())?;
    let core = Core::new(home, registry);
    let result = match cli.command {
        Command::Serve {
            port,
            open,
            remote_url,
            #[cfg(target_os = "linux")]
            ssh_login,
            #[cfg(target_os = "linux")]
            local_control,
            #[cfg(target_os = "linux")]
            control_results,
        } => {
            let mut server = Server::bind(core, port).await?;
            #[cfg(target_os = "linux")]
            if ssh_login {
                if let Err(error) = server.enable_ssh_login() {
                    eprintln!("Verre SSH automatic sign-in unavailable: {error}. Manual sign-in remains available.");
                }
            }
            #[cfg(target_os = "linux")]
            if local_control {
                let control = if control_results {
                    server.enable_local_control_with_results()
                } else {
                    server.enable_local_control()
                };
                if let Err(error) = control {
                    eprintln!("Verre local control unavailable: {error}. Continuing without local control.");
                }
            }
            if let Some(origin) = remote_url {
                server.enable_remote_proxy(&origin)?;
            }
            let url = server.local_url();
            println!("{url}");
            if open {
                if let Err(error) = open::that_detached(&url) {
                    eprintln!("Could not open browser: {error}");
                }
            }
            server.serve(shutdown()).await?;
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        Command::SshTicket { .. } | Command::Control { .. } => {
            unreachable!("handled before opening Verre storage")
        }
        Command::Agents => {
            println!("{:<16} {:<12} {:<12} PATH", "AGENT", "STATUS", "VERSION");
            for agent in core.agents(false).await {
                println!(
                    "{:<16} {:<12} {:<12} {}",
                    agent.id,
                    if agent.installed {
                        "installed"
                    } else {
                        "unavailable"
                    },
                    agent.version.as_deref().unwrap_or("-"),
                    agent.path.as_deref().unwrap_or("-")
                );
                if let Some(error) = agent.error {
                    println!("  {error}");
                }
            }
            Ok(())
        }
        Command::Probe(args) => probe::run(&core, args).await,
        Command::Threads {
            agent,
            search,
            children_of,
            include_internal,
        } => list_threads(&core, agent, search, children_of, include_internal).await,
        Command::Links => links(&core).await,
        Command::Show {
            thread_id,
            limit,
            auth,
        } => show_thread(&core, &thread_id, limit, auth).await,
    };
    core.shutdown().await;
    result
}

async fn show_thread(
    core: &std::sync::Arc<Core>,
    id: &str,
    limit: Option<u32>,
    auth: Option<Option<String>>,
) -> Result<()> {
    if auth.is_some() {
        let (agent, _) = id
            .split_once(':')
            .ok_or("Expected a thread id of the form agent:native-id")?;
        let method = match auth.flatten() {
            Some(method) => method,
            None => core
                .agents(false)
                .await
                .into_iter()
                .find(|info| info.id == agent)
                .and_then(|info| info.auth.methods.into_iter().next())
                .map(|method| method.id)
                .ok_or("No authentication methods available")?,
        };
        probe::show_auth(
            core.authenticate(AuthenticateParams {
                agent_id: agent.into(),
                method_id: method,
            })
            .await?,
        );
    }
    core.refresh_history().await;
    let thread = core.open_thread(id, limit).await?;
    println!("{}", serde_json::to_string_pretty(&thread)?);
    Ok(())
}

async fn list_threads(
    core: &std::sync::Arc<Core>,
    agent: Option<String>,
    search: Option<String>,
    children_of: Option<String>,
    include_internal: bool,
) -> Result<()> {
    if let Some(agent) = agent.as_deref() {
        core.registry().get(agent)?;
    }
    core.refresh_history().await;
    if let Some(query) = search {
        for hit in core
            .search_threads(
                SearchParams {
                    query,
                    limit: Some(500),
                    include_hidden: None,
                    include_internal: Some(include_internal),
                },
                agent.as_deref(),
                children_of.as_deref(),
            )?
            .hits
        {
            println!(
                "{}\t{}\t{}",
                hit.thread.id,
                field(&hit.thread.title),
                field(&hit.snippet)
            );
        }
        return Ok(());
    }
    let mut params = ThreadsListParams {
        agent_ids: agent.map(|id| vec![id]),
        parent_id: children_of,
        include_internal: Some(include_internal),
        include_archived: Some(true),
        ..Default::default()
    };
    loop {
        let page = core.threads(params.clone())?;
        for thread in page.threads {
            println!(
                "{}\t{}\t{}\t{}",
                thread.id,
                field(&thread.title),
                thread.cwd.unwrap_or_default(),
                serde_json::to_string(&thread.source)?.trim_matches('"'),
            );
        }
        let Some(cursor) = page.next_cursor else {
            return Ok(());
        };
        params.cursor = Some(cursor);
    }
}

async fn links(core: &std::sync::Arc<Core>) -> Result<()> {
    core.refresh_history().await;
    for (child, parent) in core.links()? {
        let child_title = core
            .indexed_thread(&child)?
            .map(|thread| thread.title)
            .unwrap_or_default();
        let parent_title = core
            .indexed_thread(&parent.thread_id)?
            .map(|thread| thread.title)
            .unwrap_or_default();
        println!(
            "{}\t{}\t{}\t{}\t{}",
            serde_json::to_string(&parent.confidence)?.trim_matches('"'),
            parent.thread_id,
            field(&parent_title),
            child,
            field(&child_title)
        );
    }
    Ok(())
}

fn field(value: &str) -> String {
    value.replace(['\t', '\n', '\r'], " ")
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn cwd(path: Option<PathBuf>) -> std::io::Result<PathBuf> {
    match path {
        Some(path) => std::path::absolute(path),
        None => std::env::current_dir(),
    }
}

fn init_tracing() {
    let directive = std::env::var("VERRE_LOG")
        .ok()
        .or_else(|| std::env::var("RUST_LOG").ok())
        .filter(|value| !value.trim().is_empty());
    let Some(directive) = directive else {
        return;
    };
    let filter = tracing_subscriber::EnvFilter::try_new(directive)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("verre=info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(true)
        .try_init();
}
