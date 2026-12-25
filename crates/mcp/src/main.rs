//! MCP server on stdin and stdout for a private, headless Wayland desktop.

mod apps;
mod namespaces;
mod process;
mod screen;
mod server;
mod session;
mod wait;
mod widgets;

use std::{
    env,
    sync::{Arc, Mutex},
};

use agent_desktop_compositor::{Compositor, Config};
use anyhow::{Context, Result, bail};
use rmcp::{ServiceExt, transport::stdio};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use server::{Desktop, Server};
use session::{Options, Session};

const USAGE: &str = "usage: agent-desktop-mcp [OPTIONS]

Serves the Model Context Protocol on stdin and stdout.

  --size WIDTHxHEIGHT  size of the virtual screen (default 1280x800)
  --temp-settings      give apps temporary config, data, state and cache
                       directories that start with a copy of the theme settings
  --sandbox            run apps in bwrap with read-only files and no network;
                       includes --temp-settings
  --allow-write DIR    let sandboxed apps write to DIR; can be repeated
  --allow-network      let sandboxed apps use the network
  --allow-gpu          let sandboxed apps use the GPU
  --no-gpu             turn off support for the GPU
  --ocr-language LANG  language of text on the screen, as a Tesseract code
                       (default eng)
  --help               show this text
  --version            show the version";

#[tokio::main]
async fn main() -> Result<()> {
    let mut config = Config { x11: true, ..Default::default() };
    let mut options = Options::default();
    let mut gpu = true;
    let mut ocr_language = "eng".to_owned();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--size" => config = parse_size(&args.next().context("--size needs a value")?)?,
            "--temp-settings" => options.temp_settings = true,
            "--sandbox" => options.sandbox = true,
            "--allow-write" => {
                options
                    .allow_write
                    .push(args.next().context("--allow-write needs a value")?.into());
            }
            "--ocr-language" => {
                ocr_language = args.next().context("--ocr-language needs a value")?;
            }
            "--allow-network" => options.allow_network = true,
            "--allow-gpu" => options.allow_gpu = true,
            "--no-gpu" => gpu = false,
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--version" => {
                println!("agent-desktop-mcp {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => bail!("unknown argument {arg:?}\n\n{USAGE}"),
        }
    }

    // stdout carries the protocol, so logs go to stderr.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        // Smithay warns that it does not control the monitors, which is always so here.
        EnvFilter::new("warn,smithay::backend::drm=error")
    });
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();

    config.gpu = gpu && (options.allow_gpu || !options.sandbox);
    // The session is dropped, and so cleaned up, if a later step fails.
    let mut session = Session::create(options)?;
    let compositor = Compositor::start_at(config, &session.wayland_socket())?;
    session.start_bus(compositor.x11_display())?;
    let desktop =
        Desktop { apps: Default::default(), session, compositor, marks: Vec::new(), ocr_language };
    let desktop = Arc::new(Mutex::new(desktop));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut hangup = signal(SignalKind::hangup())?;

    let service = async {
        Server::new(desktop.clone()).serve(stdio()).await?.waiting().await?;
        anyhow::Ok(())
    };
    let result = tokio::select! {
        result = service => result,
        _ = terminate.recv() => Ok(()),
        _ = interrupt.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
    };

    // Clean up here: a pending read of stdin can keep other owners alive.
    desktop.lock().unwrap_or_else(|error| error.into_inner()).shut_down();
    if let Err(error) = &result {
        eprintln!("error: {error:#}");
    }
    std::process::exit(result.is_err().into());
}

fn parse_size(size: &str) -> Result<Config> {
    let (width, height) = size.split_once('x').context("--size must look like 1280x800")?;
    Ok(Config {
        width: width.parse().context("invalid width")?,
        height: height.parse().context("invalid height")?,
        x11: true,
        gpu: false,
    })
}
