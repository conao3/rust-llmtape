use crate::{matcher::Provider, tape::Tape};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Serve a tape offline
    Serve {
        #[command(flatten)]
        bind: Bind,
        #[arg(long)]
        tape: PathBuf,
        #[arg(long, value_enum, default_value = "replay")]
        mode: Mode,
    },
    /// Forward requests and append interactions to a tape
    Record {
        #[command(flatten)]
        bind: Bind,
        #[arg(long)]
        tape: PathBuf,
        #[command(flatten)]
        upstreams: Upstreams,
    },
    /// Check syntax, matchers and faults
    Validate { tape: PathBuf },
    /// Summarize interactions without printing request bodies
    Inspect { tape: PathBuf },
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
pub enum Mode {
    Replay,
    StrictReplay,
    Scripted,
}

#[derive(Args)]
pub struct Bind {
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    #[arg(long, default_value_t = 4100)]
    pub port: u16,
}
#[derive(Args)]
pub struct Upstreams {
    #[arg(long)]
    pub upstream_openai: Option<String>,
    #[arg(long)]
    pub upstream_anthropic: Option<String>,
    #[arg(long)]
    pub upstream_gemini: Option<String>,
}
impl Upstreams {
    pub fn get(&self, p: Provider) -> Option<&str> {
        match p {
            Provider::Openai => &self.upstream_openai,
            Provider::Anthropic => &self.upstream_anthropic,
            Provider::Gemini => &self.upstream_gemini,
        }
        .as_deref()
    }
}

pub async fn run(cli: Cli) -> Result<(), String> {
    let (bind, app) = match cli.command {
        Command::Serve { bind, tape, mode } => (bind, crate::serve(Tape::load(&tape)?, mode)?),
        Command::Record {
            bind,
            tape,
            upstreams,
        } => (bind, crate::record(tape, upstreams)?),
        Command::Validate { tape } => {
            println!(
                "Valid: {} interactions",
                Tape::load(&tape)?.interactions.len()
            );
            return Ok(());
        }
        Command::Inspect { tape } => {
            let t = Tape::load(&tape)?;
            println!("{} interactions", t.interactions.len());
            for (i, turn) in t.interactions.iter().enumerate() {
                let m = &turn.r#match;
                println!(
                    "{}  {}  {}  {}",
                    i + 1,
                    serde_json::to_value(m.provider)
                        .unwrap()
                        .as_str()
                        .unwrap_or("*"),
                    m.model
                        .as_deref()
                        .or_else(|| m.body.as_ref()?["model"].as_str())
                        .unwrap_or("*"),
                    m.path.as_deref().unwrap_or("*")
                );
                if let Some(rec) = &turn.recorded {
                    println!("   HTTP {} {}", rec.status, rec.content_type);
                    for (key, value) in &rec.headers {
                        println!("   {key}: {}", crate::proxy::safe_header(key, value))
                    }
                } else if let Some(status) = turn.fault.status {
                    println!("   HTTP {status}")
                } else if let Some(r) = &turn.respond {
                    println!("   {:?}, {} tool calls", r.text, r.tool_calls.len())
                }
            }
            return Ok(());
        }
    };
    let listener = tokio::net::TcpListener::bind((bind.host.as_str(), bind.port))
        .await
        .map_err(|e| e.to_string())?;
    eprintln!("Listening on http://{}", listener.local_addr().unwrap());
    axum::serve(listener, app).await.map_err(|e| e.to_string())
}
