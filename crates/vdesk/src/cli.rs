use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use tokio::time::{Instant, sleep};
use uuid::Uuid;
use vdesk_protocol::{
    AccessibilityNode, AccessibilityScope, AccessibilitySnapshot, Action, ActionBatchRequest,
    BatchStatus, Geometry, MouseButton, ObserveMode,
};

use crate::client::{DesktopClient, write_atomic};
use crate::engine::{ContainerInspection, Engine};
use crate::state::{
    EngineKind, LocalRuntimeStore, Secret, SessionDescriptor, StateStore, load_client_descriptor,
    validate_session_name,
};
use crate::viewer::{self, RfbTarget, ViewerConfig};
use crate::{pipe_input, supervisor};

#[derive(Debug, Parser)]
#[command(name = "vdesk", version, about = "Agent-friendly graphical Linux desktops")]
pub struct Cli {
    /// Emit stable JSON rather than human-oriented text.
    #[arg(long, global = true)]
    pub json: bool,

    /// Session name to operate on.
    #[arg(long, global = true, default_value = "default", env = "VDESK_SESSION")]
    pub session: String,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Check local dependencies and state.
    Doctor,
    /// Report capabilities of a running session.
    Capabilities,
    /// Capture a bounded AT-SPI accessibility snapshot.
    A11y(A11yArgs),
    /// Build or inspect the desktop image.
    Image(ImageArgs),
    /// Create or reconnect to a desktop session.
    Open(OpenArgs),
    /// Inspect a session.
    Status,
    /// List known sessions.
    Sessions,
    /// Capture an exact desktop observation.
    See(SeeArgs),
    /// Report the current pointer position.
    Cursor,
    /// Click at framebuffer coordinates.
    Click(ClickArgs),
    /// Move the pointer.
    Move(MoveArgs),
    /// Drag between framebuffer coordinates.
    Drag(DragArgs),
    /// Scroll on either axis (dx > 0 right, dy > 0 down).
    Scroll(ScrollArgs),
    /// Type text directly or from stdin.
    Type(TypeArgs),
    /// Press a key or chord such as CTRL+S.
    Key(KeyArgs),
    /// Wait without injecting input.
    Wait(WaitArgs),
    /// Execute an ordered JSON action batch.
    Batch(BatchArgs),
    /// List or focus windows.
    Windows(WindowsArgs),
    /// Read or write the desktop text clipboard.
    Clipboard(ClipboardArgs),
    /// Launch an application with structured argv.
    Launch(LaunchArgs),
    /// Start and inspect bounded managed processes inside the desktop.
    Process(ProcessArgs),
    /// Import a local file into the scoped desktop filesystem.
    Import(TransferArgs),
    /// Export a scoped desktop file locally.
    Export(TransferArgs),
    /// Open or print the interactive noVNC viewer URL.
    View(ViewArgs),
    /// Stop a session without discarding it.
    Stop,
    /// Recreate the desktop runtime while retaining its workspace attachment.
    Reset,
    /// Delete a session and its owned runtime state.
    Delete,
    /// Launch an agent container beside its desktop.
    Run(RunArgs),
    /// Run the desktop runtime in the foreground.
    Serve(ServeArgs),
    #[command(hide = true)]
    RfbStdio,
    #[command(hide = true)]
    PipeInput(PipeInputArgs),
}

#[derive(Debug, Args)]
pub struct A11yArgs {
    /// Inspect only the active application instead of all desktop applications.
    #[arg(long)]
    pub active: bool,
}

#[derive(Debug, Args)]
pub struct ImageArgs {
    #[command(subcommand)]
    pub command: ImageCommand,
}

#[derive(Debug, Subcommand)]
pub enum ImageCommand {
    Build(ImageBuildArgs),
}

#[derive(Debug, Args)]
pub struct ImageBuildArgs {
    #[arg(long, value_enum)]
    pub engine: Option<EngineArg>,
    #[arg(long, default_value = "localhost/vdesk:dev")]
    pub tag: String,
    #[arg(long, value_enum, default_value = "default")]
    pub profile: ImageProfileArg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ImageProfileArg {
    Default,
    Minimal,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EngineArg {
    Podman,
    Docker,
}

impl From<EngineArg> for EngineKind {
    fn from(value: EngineArg) -> Self {
        match value {
            EngineArg::Podman => Self::Podman,
            EngineArg::Docker => Self::Docker,
        }
    }
}

#[derive(Debug, Args)]
pub struct OpenArgs {
    /// Container engine to use (Podman is preferred when omitted).
    #[arg(long, value_enum)]
    pub engine: Option<EngineArg>,
    /// Desktop image to create the session from.
    #[arg(long, default_value = "localhost/vdesk:dev", env = "VDESK_IMAGE")]
    pub image: String,
    /// Desktop framebuffer size as WIDTHxHEIGHT.
    #[arg(long, default_value = "1280x800", value_parser = parse_size)]
    pub size: (u32, u32),
    /// Delegate one non-NVIDIA host render node and require DRI3.
    #[arg(long)]
    pub gpu: bool,
    /// Host directory to mount at /workspace (defaults to the current directory).
    #[arg(long)]
    pub workspace: Option<PathBuf>,
    /// Create the desktop without a host workspace mount.
    #[arg(long, conflicts_with = "workspace")]
    pub no_workspace: bool,
    /// Explicitly allow ordinary outbound network access (the default).
    #[arg(long, conflicts_with = "offline")]
    pub online: bool,
    /// Create an internal session network without external connectivity.
    #[arg(long, conflicts_with = "online")]
    pub offline: bool,
}

#[derive(Debug, Args)]
pub struct SeeArgs {
    #[arg(long, default_value = "screenshot.png")]
    pub output: PathBuf,
    #[arg(long)]
    pub include_cursor: bool,
    /// Capture a cropped desktop region as X,Y,W,H.
    #[arg(long, value_name = "X,Y,W,H", value_parser = parse_region, conflicts_with = "window")]
    pub region: Option<vdesk_protocol::Rect>,
    /// Capture the visible crop of a window ID from `vdesk windows`.
    #[arg(long, value_name = "WINDOW_ID", conflicts_with = "region")]
    pub window: Option<String>,
}

#[derive(Debug, Args)]
pub struct ActionOutputArgs {
    /// Capture a post-action screenshot and save it to PATH.
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// Refuse execution if the desktop input generation differs from N.
    #[arg(long, value_name = "N")]
    pub expected_input_generation: Option<u64>,
}

#[derive(Debug, Args)]
pub struct ClickArgs {
    pub x: i32,
    pub y: i32,
    #[arg(long, value_enum, default_value = "left")]
    pub button: ButtonArg,
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=3))]
    pub count: u8,
    /// Modifier key to hold during the click (repeatable, e.g. --mod CTRL).
    #[arg(long = "mod", value_name = "KEY")]
    pub modifiers: Vec<String>,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ButtonArg {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Args)]
pub struct MoveArgs {
    pub x: i32,
    pub y: i32,
    #[arg(long, default_value_t = 0)]
    pub duration_ms: u64,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Args)]
pub struct DragArgs {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    #[arg(long, value_enum, default_value = "left")]
    pub button: ButtonArg,
    #[arg(long, default_value_t = 500)]
    pub duration_ms: u64,
    /// Modifier key to hold during the drag (repeatable, e.g. --mod ALT).
    #[arg(long = "mod", value_name = "KEY")]
    pub modifiers: Vec<String>,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Args)]
pub struct ScrollArgs {
    /// Horizontal wheel steps (positive scrolls right, negative scrolls left).
    #[arg(allow_hyphen_values = true)]
    pub dx: i32,
    /// Vertical wheel steps (positive scrolls down, negative scrolls up).
    #[arg(allow_hyphen_values = true)]
    pub dy: i32,
    /// Move the pointer to framebuffer X,Y before scrolling.
    #[arg(long, value_name = "X,Y", value_parser = parse_point)]
    pub at: Option<vdesk_protocol::Point>,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Args)]
pub struct TypeArgs {
    pub text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    pub stdin: bool,
    #[arg(long, default_value_t = 0)]
    pub delay_ms: u64,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Args)]
pub struct KeyArgs {
    pub chord: String,
    #[arg(long, default_value_t = 1)]
    pub repeat: u16,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    pub duration: String,
    #[command(flatten)]
    pub options: ActionOutputArgs,
}

const BATCH_AFTER_HELP: &str = "\
Input is a JSON object:

  {
    \"actions\": [
      {\"type\": \"click\", \"x\": 640, \"y\": 400},
      {\"type\": \"type_text\", \"text\": \"hello\"},
      {\"type\": \"wait\", \"duration_ms\": 300},
      {\"type\": \"key_press\", \"keys\": [\"Enter\"]}
    ]
  }

Action types: move, click, mouse_down, mouse_up, drag, scroll,
type_text, key_press, key_down, key_up, hold, wait.
Optional fields: request_id (for idempotent retries), expected_input_generation,
stop_on_error (true), observe (\"none\"|\"final\"|\"each\"; --output implies \"final\").";

#[derive(Debug, Args)]
#[command(after_help = BATCH_AFTER_HELP)]
pub struct BatchArgs {
    /// JSON batch file path, or '-' to read from stdin.
    pub input: PathBuf,
    /// Save the batch's post-action screenshot to PATH.
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct LaunchArgs {
    pub application: String,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ProcessArgs {
    #[command(subcommand)]
    pub command: ProcessCommand,
}

#[derive(Debug, Subcommand)]
pub enum ProcessCommand {
    Start(ProcessStartArgs),
    Status(ProcessIdArgs),
    Output(ProcessIdArgs),
    Wait(ProcessWaitArgs),
    Kill(ProcessIdArgs),
}

#[derive(Debug, Args)]
pub struct ProcessStartArgs {
    #[arg(long, value_enum)]
    pub cwd: Option<ScopeArg>,
    #[arg(last = true, required = true)]
    pub argv: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ProcessIdArgs {
    pub process_id: String,
}

#[derive(Debug, Args)]
pub struct ProcessWaitArgs {
    pub process_id: String,
    #[arg(long, default_value = "30s")]
    pub timeout: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    Workspace,
    Downloads,
}

impl From<ScopeArg> for vdesk_protocol::FileScope {
    fn from(value: ScopeArg) -> Self {
        match value {
            ScopeArg::Workspace => Self::Workspace,
            ScopeArg::Downloads => Self::Downloads,
        }
    }
}

#[derive(Debug, Args)]
pub struct WindowsArgs {
    /// Focus this window ID before returning the list.
    #[arg(long)]
    pub focus: Option<String>,
}

#[derive(Debug, Args)]
pub struct ClipboardArgs {
    #[command(subcommand)]
    pub command: ClipboardCommand,
}

#[derive(Debug, Subcommand)]
pub enum ClipboardCommand {
    Get,
    Set(ClipboardSetArgs),
}

#[derive(Debug, Args)]
pub struct ClipboardSetArgs {
    pub text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct TransferArgs {
    pub source: PathBuf,
    pub destination: PathBuf,
}

#[derive(Debug, Args)]
pub struct ViewArgs {
    /// Print the URL without opening a browser.
    #[arg(long)]
    pub print_url: bool,
    /// Explicit argv used to reach an embedded runtime's `vdesk rfb-stdio`.
    #[arg(last = true)]
    pub transport: Vec<String>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[arg(long)]
    pub agent_image: String,
    #[arg(last = true, required = true)]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Publish a private descriptor for clients in this Linux environment.
    #[arg(long)]
    pub local: bool,
    /// Service listen address. Defaults to loopback/ephemeral locally.
    #[arg(long)]
    pub bind: Option<String>,
    /// Desktop framebuffer size as WIDTHxHEIGHT.
    #[arg(long, env = "VDESK_SIZE", default_value = "1280x800", value_parser = parse_size)]
    pub size: (u32, u32),
    /// Safe workspace root for optional file and process operations.
    #[arg(long, requires = "local")]
    pub workspace_root: Option<PathBuf>,
    /// Safe downloads root for optional file and process operations.
    #[arg(long, requires = "local")]
    pub downloads_root: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct PipeInputArgs {
    #[arg(long)]
    pub socket: PathBuf,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    version: &'static str,
    state_dir: String,
    podman: CommandStatus,
    docker: CommandStatus,
}

#[derive(Debug, Serialize)]
struct CommandStatus {
    found: bool,
    path: Option<String>,
}

pub async fn run(cli: Cli) -> Result<()> {
    let Cli { json, session, command } = cli;
    match command {
        Commands::Doctor => doctor(json),
        Commands::Capabilities => capabilities(&session, json).await,
        Commands::A11y(args) => a11y(&session, args, json).await,
        Commands::Image(args) => image(args).await,
        Commands::Open(args) => open(&session, args, json).await,
        Commands::Status => status(&session, json).await,
        Commands::Sessions => sessions(json).await,
        Commands::See(args) => see(&session, args, json).await,
        Commands::Cursor => cursor(&session, json).await,
        Commands::Click(args) => {
            action(
                &session,
                vec![Action::Click {
                    x: args.x,
                    y: args.y,
                    button: args.button.into(),
                    count: args.count,
                    modifiers: args.modifiers,
                }],
                args.options,
                json,
            )
            .await
        }
        Commands::Move(args) => {
            action(
                &session,
                vec![Action::Move { x: args.x, y: args.y, duration_ms: args.duration_ms }],
                args.options,
                json,
            )
            .await
        }
        Commands::Drag(args) => {
            action(
                &session,
                vec![Action::Drag {
                    from: vdesk_protocol::Point { x: args.x1, y: args.y1 },
                    to: vdesk_protocol::Point { x: args.x2, y: args.y2 },
                    button: args.button.into(),
                    duration_ms: args.duration_ms,
                    modifiers: args.modifiers,
                }],
                args.options,
                json,
            )
            .await
        }
        Commands::Scroll(args) => {
            action(
                &session,
                vec![Action::Scroll { dx: args.dx, dy: args.dy, at: args.at }],
                args.options,
                json,
            )
            .await
        }
        Commands::Type(args) => type_text(&session, args, json).await,
        Commands::Key(args) => {
            action(
                &session,
                vec![Action::KeyPress { keys: parse_chord(&args.chord)?, repeat: args.repeat }],
                args.options,
                json,
            )
            .await
        }
        Commands::Wait(args) => {
            action(
                &session,
                vec![Action::Wait { duration_ms: parse_duration_ms(&args.duration)? }],
                args.options,
                json,
            )
            .await
        }
        Commands::Batch(args) => batch(&session, args, json).await,
        Commands::Windows(args) => windows(&session, args, json).await,
        Commands::Clipboard(args) => clipboard(&session, args, json).await,
        Commands::Launch(args) => launch(&session, args, json).await,
        Commands::Process(args) => process(&session, args, json).await,
        Commands::Import(args) => import_file(&session, args, json).await,
        Commands::Export(args) => export_file(&session, args, json).await,
        Commands::View(args) => view(&session, args, json).await,
        Commands::Stop => stop(&session, json).await,
        Commands::Reset => reset(&session, json).await,
        Commands::Delete => delete(&session, json).await,
        Commands::Run(args) => run_agent(&session, args).await,
        Commands::Serve(args) => supervisor::run(args, &session).await,
        Commands::RfbStdio => supervisor::rfb_stdio().await,
        Commands::PipeInput(args) => pipe_input::run(&args.socket),
    }
}

impl From<ButtonArg> for MouseButton {
    fn from(value: ButtonArg) -> Self {
        match value {
            ButtonArg::Left => Self::Left,
            ButtonArg::Middle => Self::Middle,
            ButtonArg::Right => Self::Right,
        }
    }
}

#[derive(Debug, Serialize)]
struct OpenReport<'a> {
    session: crate::state::PublicSessionDescriptor<'a>,
    state: &'static str,
    viewer_url: String,
}

#[derive(Debug, Serialize)]
struct StatusReport<'a> {
    session: crate::state::PublicSessionDescriptor<'a>,
    container: ContainerInspection,
    service_ready: bool,
}

async fn image(args: ImageArgs) -> Result<()> {
    let ImageCommand::Build(args) = args.command;
    let engine = Engine::discover(args.engine.map(Into::into))?;
    let repository = repository_root()?;
    let target = match args.profile {
        ImageProfileArg::Default => "default",
        ImageProfileArg::Minimal => "minimal",
    };
    engine.build(&args.tag, &repository, target).await?;
    println!("built {} with {}", args.tag, engine.kind());
    Ok(())
}

async fn open(name: &str, args: OpenArgs, json_output: bool) -> Result<()> {
    validate_session_name(name)?;
    let store = StateStore::discover()?;
    store.ensure()?;
    if let Some(mut descriptor) = store.load_optional(name)? {
        if args.gpu && !descriptor.gpu {
            bail!(
                "vdesk '{name}' was created without GPU access; delete it and run `vdesk --session {name} open --gpu`"
            );
        }
        let engine = Engine::discover(Some(descriptor.engine))?;
        let inspection = engine.inspect_session(&descriptor).await?;
        if inspection.exists {
            if !inspection.running {
                engine.start(&descriptor).await?;
            }
            let inspection = wait_for_endpoint(&engine, &descriptor).await?;
            descriptor.host_endpoint = usable_host_endpoint(&inspection, descriptor.offline)?;
            if let Some(address) = inspection.container_ip.clone() {
                descriptor.container_endpoint = format!("http://{address}:7777");
            }
            store.save(&descriptor)?;
            wait_for_service(&descriptor, &engine).await?;
            print_open(&descriptor, "ready", json_output)?;
            return Ok(());
        }
        descriptor.rotate_runtime()?;
        store.remove_client_descriptor(name)?;
        store.save(&descriptor)?;
        if let Err(error) = launch_container(&store, &engine, &mut descriptor).await {
            let logs = engine.logs(&descriptor.container_name, 80).await.unwrap_or_default();
            let _ = engine.remove_container(&descriptor, true).await;
            bail!("desktop recovery failed: {error:#}\n{}", tail_for_error(&logs));
        }
        print_open(&descriptor, "recreated", json_output)?;
        return Ok(());
    }

    let engine = Engine::discover(args.engine.map(Into::into))?;
    let workspace = workspace_from_args(&args)?;
    let id = Uuid::new_v4();
    let suffix = &id.simple().to_string()[..10];
    let stem: String = name.chars().take(36).collect();
    let container_name = format!("vdesk-{stem}-{suffix}");
    let network_name = format!("{container_name}-net");
    let geometry = Geometry { width: args.size.0, height: args.size.1, dpi: 96, scale: 1 };
    let mut descriptor = SessionDescriptor::new(
        name.to_owned(),
        engine.kind(),
        container_name,
        network_name,
        args.image,
        "pending".into(),
        "pending".into(),
        geometry,
        now_ms(),
    )?;
    descriptor.workspace = workspace;
    descriptor.gpu = args.gpu;
    descriptor.offline = args.offline;
    descriptor.container_endpoint = format!("http://{}:7777", descriptor.container_name);
    store.save(&descriptor)?;

    let create_result = launch_container(&store, &engine, &mut descriptor).await;

    if let Err(error) = create_result {
        let logs = engine.logs(&descriptor.container_name, 80).await.unwrap_or_default();
        let _ = engine.remove_container(&descriptor, true).await;
        let _ = engine.remove_network(&descriptor).await;
        let _ = store.remove(name);
        bail!("desktop failed to become ready: {error:#}\n{}", tail_for_error(&logs));
    }
    print_open(&descriptor, "created", json_output)
}

async fn launch_container(
    store: &StateStore,
    engine: &Engine,
    descriptor: &mut SessionDescriptor,
) -> Result<()> {
    engine.create_container(descriptor).await?;
    let inspection = wait_for_endpoint(engine, descriptor).await?;
    descriptor.host_endpoint = usable_host_endpoint(&inspection, descriptor.offline)?;
    descriptor.container_endpoint = format!(
        "http://{}:7777",
        inspection.container_ip.context("desktop does not have a private network address")?
    );
    store.save(descriptor)?;
    wait_for_service(descriptor, engine).await
}

fn workspace_from_args(args: &OpenArgs) -> Result<Option<PathBuf>> {
    if args.no_workspace {
        return Ok(None);
    }
    let path = match &args.workspace {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("get current directory")?,
    };
    let path =
        fs::canonicalize(&path).with_context(|| format!("resolve workspace {}", path.display()))?;
    if !path.is_dir() {
        bail!("workspace is not a directory: {}", path.display());
    }
    Ok(Some(path))
}

async fn wait_for_endpoint(
    engine: &Engine,
    descriptor: &SessionDescriptor,
) -> Result<ContainerInspection> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let inspection = engine.inspect_session(descriptor).await?;
        if !inspection.exists {
            bail!("desktop container disappeared during startup");
        }
        if !inspection.running {
            bail!(
                "desktop container exited during startup with status {} and code {:?}",
                inspection.status,
                inspection.exit_code
            );
        }
        if inspection.host_endpoint.is_some() || inspection.container_ip.is_some() {
            return Ok(inspection);
        }
        if Instant::now() >= deadline {
            bail!("container engine did not assign a desktop endpoint within 10 seconds");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn usable_host_endpoint(inspection: &ContainerInspection, offline: bool) -> Result<String> {
    if let Some(endpoint) = &inspection.host_endpoint {
        return Ok(endpoint.clone());
    }
    if offline && let Some(address) = &inspection.container_ip {
        return Ok(format!("http://{address}:7777"));
    }
    bail!("desktop does not expose a host-reachable data endpoint")
}

async fn wait_for_service(descriptor: &SessionDescriptor, engine: &Engine) -> Result<()> {
    let client = DesktopClient::for_host(descriptor)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match client.health().await {
            Ok(health)
                if health.ready
                    && health.session_id == descriptor.session_id.to_string()
                    && health.runtime_generation == descriptor.runtime_generation =>
            {
                if descriptor.gpu {
                    let capabilities = client.capabilities().await?;
                    if !capabilities.hardware_acceleration {
                        bail!(
                            "GPU access was requested but the desktop did not expose hardware acceleration"
                        );
                    }
                }
                return Ok(());
            }
            _ => {}
        }
        let inspection = engine.inspect_session(descriptor).await?;
        if !inspection.running {
            bail!("desktop container exited before its service became ready");
        }
        if Instant::now() >= deadline {
            bail!("desktop service did not become ready within 30 seconds");
        }
        sleep(Duration::from_millis(200)).await;
    }
}

fn print_open(
    descriptor: &SessionDescriptor,
    state: &'static str,
    json_output: bool,
) -> Result<()> {
    let report =
        OpenReport { session: descriptor.public(), state, viewer_url: viewer_url(descriptor) };
    if json_output {
        print_json(&report)
    } else {
        println!("vdesk '{}' is ready at {}", descriptor.name, descriptor.host_endpoint);
        println!("view: vdesk --session {} view", descriptor.name);
        Ok(())
    }
}

async fn status(name: &str, json_output: bool) -> Result<()> {
    let store = StateStore::discover()?;
    let descriptor = store.load(name)?;
    let engine = Engine::discover(Some(descriptor.engine))?;
    let container = engine.inspect_session(&descriptor).await?;
    let service_ready = if container.running {
        DesktopClient::for_host(&descriptor)?.health().await.is_ok_and(|health| {
            health.ready
                && health.session_id == descriptor.session_id.to_string()
                && health.runtime_generation == descriptor.runtime_generation
        })
    } else {
        false
    };
    let report = StatusReport { session: descriptor.public(), container, service_ready };
    if json_output {
        print_json(&report)
    } else {
        println!(
            "{}: {}{}",
            descriptor.name,
            report.container.status,
            if service_ready { " (ready)" } else { "" }
        );
        println!("engine: {}  image: {}", descriptor.engine, descriptor.image);
        println!("endpoint: {}", descriptor.host_endpoint);
        Ok(())
    }
}

async fn sessions(json_output: bool) -> Result<()> {
    let store = StateStore::discover()?;
    let mut reports = Vec::new();
    for name in store.list()? {
        let descriptor = store.load(&name)?;
        let engine = Engine::discover(Some(descriptor.engine))?;
        let container = engine.inspect_session(&descriptor).await?;
        reports.push(json!({ "session": descriptor.public(), "container": container }));
    }
    if json_output {
        print_json(&reports)
    } else if reports.is_empty() {
        println!("no vdesk sessions");
        Ok(())
    } else {
        for report in reports {
            println!(
                "{}\t{}\t{}",
                report["session"]["name"].as_str().unwrap_or("?"),
                report["container"]["status"].as_str().unwrap_or("unknown"),
                report["session"]["engine"].as_str().unwrap_or("unknown")
            );
        }
        Ok(())
    }
}

async fn capabilities(name: &str, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let value = client.capabilities().await?;
    if json_output {
        print_json(&value)
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
        Ok(())
    }
}

async fn a11y(name: &str, args: A11yArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let scope = if args.active { AccessibilityScope::Active } else { AccessibilityScope::All };
    let snapshot = client.accessibility(scope).await?;
    if json_output {
        print_json(&snapshot)
    } else {
        print!("{}", format_a11y_snapshot(&snapshot));
        Ok(())
    }
}

fn format_a11y_snapshot(snapshot: &AccessibilitySnapshot) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} accessibility nodes{} (snapshot {})",
        snapshot.nodes.len(),
        if snapshot.truncated { ", truncated" } else { "" },
        snapshot.snapshot_id
    );
    let mut depths: HashMap<&str, usize> = HashMap::with_capacity(snapshot.nodes.len());
    let mut focused: Option<&AccessibilityNode> = None;

    for node in &snapshot.nodes {
        let depth = node
            .parent_id
            .as_deref()
            .and_then(|parent| depths.get(parent))
            .map_or(0, |parent_depth| parent_depth + 1);
        depths.insert(&node.id, depth);
        if focused.is_none() && node.states.iter().any(|state| state == "focused") {
            focused = Some(node);
        }
        for _ in 0..depth {
            out.push_str("  ");
        }
        let _ = writeln!(out, "{}", format_a11y_node(node));
    }

    if let Some(node) = focused {
        let _ = writeln!(out, "focused: {}", format_a11y_node(node));
    }
    out
}

fn format_a11y_node(node: &AccessibilityNode) -> String {
    let mut line = format!("[{}] {}", node.id, node.role);
    if !node.name.is_empty() {
        line.push(' ');
        line.push_str(&quote_compact(&node.name, 120));
    }
    if !node.text.is_empty() && node.text != node.name {
        line.push_str(" = ");
        line.push_str(&quote_compact(&node.text, 120));
    }
    if !node.description.is_empty()
        && !node.description.eq_ignore_ascii_case(&node.name)
        && !node.description.eq_ignore_ascii_case(&node.text)
    {
        line.push_str(" desc=");
        line.push_str(&quote_compact(&node.description, 120));
    }
    if let Some(bounds) = node.bounds {
        let cx = bounds.x + (bounds.width as i32) / 2;
        let cy = bounds.y + (bounds.height as i32) / 2;
        line.push_str(&format!(" @({cx},{cy} {}x{})", bounds.width, bounds.height));
    }
    let notable: Vec<&str> = node
        .states
        .iter()
        .map(String::as_str)
        .filter(|state| {
            matches!(
                *state,
                "active"
                    | "checked"
                    | "editable"
                    | "expanded"
                    | "focused"
                    | "indeterminate"
                    | "invalid entry"
                    | "modal"
                    | "pressed"
                    | "read only"
                    | "required"
                    | "selected"
            )
        })
        .collect();
    if !notable.is_empty() {
        line.push_str(" [");
        line.push_str(&notable.join(", "));
        line.push(']');
    }
    line
}

fn quote_compact(value: &str, max_chars: usize) -> String {
    let cleaned = value.replace(['\r', '\n', '\t'], " ");
    let mut chars = cleaned.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    let text = if chars.next().is_some() { format!("{preview}…") } else { preview };
    serde_json::to_string(&text).unwrap_or_else(|_| format!("\"{text}\""))
}

async fn see(name: &str, args: SeeArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let region = match (args.region, args.window) {
        (Some(region), None) => Some(region),
        (None, Some(window_id)) => {
            let capabilities = client.capabilities().await?;
            let list = client.windows().await?;
            let window = list
                .windows
                .into_iter()
                .find(|entry| entry.id.eq_ignore_ascii_case(&window_id))
                .with_context(|| format!("window '{window_id}' not found"))?;
            let clamped = window
                .bounds
                .clamp_to(capabilities.geometry)
                .with_context(|| format!("window '{window_id}' has no visible pixels"))?;
            Some(clamped)
        }
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!("clap enforces the conflict"),
    };
    let observation = client.observe(args.include_cursor, region).await?;
    let bytes = client.image(&observation).await?;
    write_atomic(&args.output, &bytes)?;
    if json_output {
        print_json(&json!({ "observation": observation, "output": args.output }))
    } else {
        print_observation_written(&args.output, &observation, bytes.len());
        Ok(())
    }
}

fn print_observation_written(
    path: &Path,
    observation: &vdesk_protocol::Observation,
    byte_len: usize,
) {
    println!(
        "wrote {} ({}x{}, {} bytes, sha256 {})",
        path.display(),
        observation.image.width,
        observation.image.height,
        byte_len,
        observation.image.sha256
    );
    if let Some(region) = observation.image.region {
        println!(
            "region: {},{} {}x{} (add {},{} for desktop coordinates)",
            region.x, region.y, region.width, region.height, region.x, region.y
        );
    }
    if let Some(window) = &observation.active_window {
        println!(
            "active window: {}\t{}x{}+{}+{}\t{}",
            window.id,
            window.bounds.width,
            window.bounds.height,
            window.bounds.x,
            window.bounds.y,
            window.title
        );
    }
}

async fn cursor(name: &str, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let observation = client.observe(false, None).await?;
    let output = json!({
        "cursor": observation.cursor,
        "input_generation": observation.input_generation,
        "observation_id": observation.observation_id,
        "geometry": observation.geometry,
    });
    if json_output {
        print_json(&output)
    } else if let Some(cursor) = observation.cursor {
        println!("{},{}", cursor.x, cursor.y);
        Ok(())
    } else {
        println!("cursor unavailable");
        Ok(())
    }
}

async fn action(
    name: &str,
    actions: Vec<Action>,
    options: ActionOutputArgs,
    json_output: bool,
) -> Result<()> {
    let client = load_client(name).await?;
    let observe = if options.output.is_some() { ObserveMode::Final } else { ObserveMode::None };
    let result = client.actions(actions, options.expected_input_generation, observe).await?;
    finish_batch_output(&client, &result, options.output.as_deref(), json_output).await
}

async fn type_text(name: &str, args: TypeArgs, json_output: bool) -> Result<()> {
    let text = read_bounded_text(args.text, args.stdin)?;
    action(
        name,
        vec![Action::TypeText { text, delay_ms: args.delay_ms }],
        args.options,
        json_output,
    )
    .await
}

async fn batch(name: &str, args: BatchArgs, json_output: bool) -> Result<()> {
    let bytes = read_batch_bytes(&args.input)?;
    let mut request: ActionBatchRequest =
        serde_json::from_slice(&bytes).context("parse action batch JSON")?;
    if args.output.is_some() && request.observe == ObserveMode::None {
        request.observe = ObserveMode::Final;
    }
    let client = load_client(name).await?;
    let result = client.action_batch(&request).await?;
    finish_batch_output(&client, &result, args.output.as_deref(), json_output).await
}

const MAX_BATCH_INPUT_BYTES: usize = 1024 * 1024;

fn read_batch_bytes(input: &Path) -> Result<Vec<u8>> {
    if input == Path::new("-") {
        let mut bytes = Vec::new();
        io::stdin()
            .take((MAX_BATCH_INPUT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .context("read action batch from stdin")?;
        if bytes.len() > MAX_BATCH_INPUT_BYTES {
            bail!("batch stdin input exceeds 1 MiB");
        }
        return Ok(bytes);
    }
    let metadata = fs::metadata(input)
        .with_context(|| format!("read batch metadata from {}", input.display()))?;
    if !metadata.is_file() || metadata.len() > MAX_BATCH_INPUT_BYTES as u64 {
        bail!("batch input must be a regular file no larger than 1 MiB");
    }
    fs::read(input).context("read action batch")
}

async fn finish_batch_output(
    client: &DesktopClient,
    result: &vdesk_protocol::ActionBatchResult,
    output: Option<&Path>,
    json_output: bool,
) -> Result<()> {
    let saved = if let Some(path) = output {
        let observation = result
            .final_observation
            .as_ref()
            .or_else(|| result.actions.iter().rev().find_map(|item| item.observation.as_ref()))
            .context("action batch completed without a post-action observation image")?;
        let bytes = client.image(observation).await?;
        write_atomic(path, &bytes)?;
        Some((path, observation, bytes.len()))
    } else {
        None
    };

    if json_output {
        print_json(result)
    } else {
        let succeeded = result.executed.saturating_sub(result.failed);
        let failure_note =
            if result.failed > 0 { format!(" ({} failed)", result.failed) } else { String::new() };
        let interference_note =
            if result.interference_detected { "; interference detected" } else { "" };
        println!(
            "{}: {}/{} actions{}; input generation {}{}",
            batch_status(result.status),
            succeeded,
            result.requested,
            failure_note,
            result.input_generation_after,
            interference_note
        );
        for item in &result.actions {
            if let Some(error) = &item.error {
                println!("action {} ({}): {}", item.index, item.action, error.message);
            }
        }
        if let Some((path, observation, byte_len)) = saved {
            print_observation_written(path, observation, byte_len);
        }
        Ok(())
    }
}

async fn windows(name: &str, args: WindowsArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let list = match args.focus {
        Some(window_id) => client.focus_window(window_id).await?,
        None => client.windows().await?,
    };
    if json_output {
        print_json(&list)
    } else if list.windows.is_empty() {
        println!("no application windows");
        Ok(())
    } else {
        for window in list.windows {
            println!(
                "{}{}\t{}x{}+{}+{}\t{}",
                if window.active { "*" } else { " " },
                window.id,
                window.bounds.width,
                window.bounds.height,
                window.bounds.x,
                window.bounds.y,
                window.title
            );
        }
        Ok(())
    }
}

async fn clipboard(name: &str, args: ClipboardArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    match args.command {
        ClipboardCommand::Get => {
            let content = client.read_clipboard().await?;
            if json_output {
                print_json(&content)
            } else {
                print!("{}", content.text);
                Ok(())
            }
        }
        ClipboardCommand::Set(args) => {
            let text = read_bounded_text(args.text, args.stdin)?;
            let content = client.write_clipboard(text).await?;
            if json_output {
                print_json(&json!({ "written_bytes": content.text.len() }))
            } else {
                println!("wrote {} UTF-8 bytes to the desktop clipboard", content.text.len());
                Ok(())
            }
        }
    }
}

async fn launch(name: &str, args: LaunchArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    let mut argv = vec![args.application];
    argv.extend(args.args);
    let result = client.launch(argv).await?;
    if json_output {
        print_json(&result)
    } else {
        println!("launched application as PID {}", result.pid);
        Ok(())
    }
}

async fn process(name: &str, args: ProcessArgs, json_output: bool) -> Result<()> {
    let client = load_client(name).await?;
    match args.command {
        ProcessCommand::Start(args) => {
            let info = client.spawn_process(args.argv, args.cwd.map(Into::into)).await?;
            if json_output {
                print_json(&info)
            } else {
                println!("{} (PID {})", info.process_id, info.pid);
                Ok(())
            }
        }
        ProcessCommand::Status(args) => {
            let info = client.process_status(&args.process_id).await?;
            if json_output {
                print_json(&info)
            } else {
                println!(
                    "{}: {}{}",
                    info.process_id,
                    process_state(info.state),
                    info.exit_code.map_or_else(String::new, |code| format!(" ({code})"))
                );
                Ok(())
            }
        }
        ProcessCommand::Output(args) => {
            let output = client.process_output(&args.process_id).await?;
            if json_output {
                print_json(&output)
            } else {
                print!("{}", output.output);
                Ok(())
            }
        }
        ProcessCommand::Wait(args) => {
            let timeout_ms = parse_duration_ms(&args.timeout)?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                let info = client.process_status(&args.process_id).await?;
                if info.state == vdesk_protocol::ProcessState::Exited {
                    if json_output {
                        return print_json(&info);
                    }
                    println!(
                        "{} exited{}",
                        info.process_id,
                        info.exit_code.map_or_else(String::new, |code| format!(" with {code}"))
                    );
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    bail!("process did not exit within {} ms", timeout_ms);
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
        ProcessCommand::Kill(args) => {
            let info = client.kill_process(&args.process_id).await?;
            if json_output {
                print_json(&info)
            } else {
                println!("{} stopped", info.process_id);
                Ok(())
            }
        }
    }
}

fn process_state(state: vdesk_protocol::ProcessState) -> &'static str {
    match state {
        vdesk_protocol::ProcessState::Running => "running",
        vdesk_protocol::ProcessState::Exited => "exited",
    }
}

async fn import_file(name: &str, args: TransferArgs, json_output: bool) -> Result<()> {
    let metadata =
        fs::metadata(&args.source).with_context(|| format!("inspect {}", args.source.display()))?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
        bail!("import source must be a regular file no larger than 64 MiB");
    }
    let bytes = fs::read(&args.source).context("read import source")?;
    let (scope, path) = parse_remote_path(&args.destination)?;
    let client = load_client(name).await?;
    let result = client.import_file(scope, &path, bytes).await?;
    if json_output {
        print_json(&result)
    } else {
        println!(
            "imported {} bytes to {}/{} (sha256 {})",
            result.byte_length,
            scope_name(result.scope),
            result.path,
            result.sha256
        );
        Ok(())
    }
}

async fn export_file(name: &str, args: TransferArgs, json_output: bool) -> Result<()> {
    let (scope, path) = parse_remote_path(&args.source)?;
    let client = load_client(name).await?;
    let bytes = client.export_file(scope, &path).await?;
    write_atomic(&args.destination, &bytes)?;
    if json_output {
        print_json(&json!({
            "source": format!("{}/{}", scope_name(scope), path),
            "output": args.destination,
            "byte_length": bytes.len(),
        }))
    } else {
        println!("exported {} bytes to {}", bytes.len(), args.destination.display());
        Ok(())
    }
}

async fn view(name: &str, args: ViewArgs, json_output: bool) -> Result<()> {
    if !args.transport.is_empty() {
        return view_over_command(args, json_output).await;
    }
    let store = StateStore::discover()?;
    let descriptor = store.load(name)?;
    let url = viewer_url(&descriptor);
    if args.print_url || json_output {
        if json_output {
            print_json(&json!({ "session": name, "url": url }))?;
        } else {
            println!("{url}");
        }
        return Ok(());
    }
    open_browser(&url)
}

async fn view_over_command(args: ViewArgs, json_output: bool) -> Result<()> {
    let listener =
        tokio::net::TcpListener::bind("127.0.0.1:0").await.context("bind embedded viewer")?;
    let address = listener.local_addr().context("read embedded viewer address")?;
    let token = Secret::generate()?;
    let url = viewer_url_parts(&format!("http://{address}"), token.expose());
    if json_output {
        print_json(&json!({ "mode": "embedded", "url": url }))?;
    } else if args.print_url {
        println!("{url}");
    } else if let Err(error) = open_browser(&url) {
        eprintln!("{error:#}");
    }
    let app = viewer::router(ViewerConfig {
        token,
        target: RfbTarget::Command(Arc::from(args.transport)),
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serve embedded viewer")
}

fn open_browser(url: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    match Command::new(opener).arg(url).spawn() {
        Ok(_) => Ok(()),
        Err(error) => {
            println!("{url}");
            bail!("could not open a browser with {opener}: {error}")
        }
    }
}

async fn stop(name: &str, json_output: bool) -> Result<()> {
    let store = StateStore::discover()?;
    let descriptor = store.load(name)?;
    let engine = Engine::discover(Some(descriptor.engine))?;
    engine.stop(&descriptor).await?;
    if json_output {
        print_json(&json!({ "session": name, "state": "stopped" }))
    } else {
        println!("stopped vdesk '{name}'; its container state is preserved");
        Ok(())
    }
}

async fn reset(name: &str, json_output: bool) -> Result<()> {
    let store = StateStore::discover()?;
    let mut descriptor = store.load(name)?;
    let engine = Engine::discover(Some(descriptor.engine))?;
    engine.remove_container(&descriptor, true).await?;
    descriptor.rotate_runtime()?;
    store.remove_client_descriptor(name)?;
    store.save(&descriptor)?;
    let reset_result = launch_container(&store, &engine, &mut descriptor).await;
    if let Err(error) = reset_result {
        let logs = engine.logs(&descriptor.container_name, 80).await.unwrap_or_default();
        let _ = engine.remove_container(&descriptor, true).await;
        bail!("desktop reset failed: {error:#}\n{}", tail_for_error(&logs));
    }
    if json_output {
        print_json(&json!({
            "session": descriptor.public(),
            "state": "reset",
            "viewer_url": viewer_url(&descriptor),
        }))
    } else {
        println!("reset vdesk '{name}' to runtime generation {}", descriptor.runtime_generation);
        Ok(())
    }
}

async fn delete(name: &str, json_output: bool) -> Result<()> {
    let store = StateStore::discover()?;
    let descriptor = store.load(name)?;
    let engine = Engine::discover(Some(descriptor.engine))?;
    engine.remove_container(&descriptor, true).await?;
    engine.remove_network(&descriptor).await?;
    store.remove_client_descriptor(name)?;
    store.remove(name)?;
    if json_output {
        print_json(&json!({ "session": name, "state": "deleted" }))
    } else {
        println!("deleted vdesk '{name}' and its session container");
        Ok(())
    }
}

async fn run_agent(name: &str, args: RunArgs) -> Result<()> {
    let store = StateStore::discover()?;
    let descriptor = store.load(name)?;
    let engine = Engine::discover(Some(descriptor.engine))?;
    let inspection = engine.inspect_session(&descriptor).await?;
    if !inspection.running {
        bail!("vdesk '{name}' is not running; run `vdesk --session {name} open` first");
    }
    let client_descriptor = descriptor.client_descriptor(true);
    let client_descriptor_path = store.save_client_descriptor(&client_descriptor)?;
    let binary = store.root().join("clients").join(format!("{name}-vdesk"));
    engine.copy_from_container(&descriptor.container_name, "/usr/local/bin/vdesk", &binary).await?;
    let exit = engine
        .run_agent(&descriptor, &args.agent_image, &binary, &client_descriptor_path, &args.command)
        .await?;
    if exit != 0 {
        bail!("agent container exited with status {exit}; desktop '{name}' remains running");
    }
    Ok(())
}

async fn load_client(name: &str) -> Result<DesktopClient> {
    if let Some(path) = std::env::var_os("VDESK_DESCRIPTOR") {
        let descriptor = load_client_descriptor(Path::new(&path))?;
        return DesktopClient::from_client_descriptor(&descriptor);
    }
    let local_store = LocalRuntimeStore::discover()?;
    if let Some(descriptor) = local_store.load()?
        && descriptor.name == name
    {
        let client = DesktopClient::from_client_descriptor(&descriptor)?;
        match client.health().await {
            Ok(health)
                if health.ready
                    && health.session_id == descriptor.session_id.to_string()
                    && health.runtime_generation == descriptor.runtime_generation =>
            {
                return Ok(client);
            }
            Ok(_) => local_store.remove(descriptor.session_id)?,
            Err(_) => {}
        }
    }
    let descriptor = StateStore::discover()?.load(name)?;
    DesktopClient::for_host(&descriptor)
}

fn read_bounded_text(text: Option<String>, stdin: bool) -> Result<String> {
    match (text, stdin) {
        (Some(text), false) => Ok(text),
        (None, true) => {
            let mut bytes = Vec::new();
            io::stdin()
                .take((vdesk_protocol::MAX_TEXT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .context("read text from stdin")?;
            if bytes.len() > vdesk_protocol::MAX_TEXT_BYTES {
                bail!("stdin text exceeds the protocol limit");
            }
            String::from_utf8(bytes).context("stdin is not valid UTF-8")
        }
        (None, false) => bail!("provide text or pass --stdin"),
        (Some(_), true) => unreachable!("clap enforces the conflict"),
    }
}

fn parse_remote_path(path: &Path) -> Result<(vdesk_protocol::FileScope, String)> {
    let text = path.to_str().context("desktop path is not valid UTF-8")?;
    let Some((scope, relative)) = text.split_once('/') else {
        bail!("desktop path must begin with workspace/ or downloads/");
    };
    let scope = match scope {
        "workspace" => vdesk_protocol::FileScope::Workspace,
        "downloads" => vdesk_protocol::FileScope::Downloads,
        _ => bail!("desktop path must begin with workspace/ or downloads/"),
    };
    if !is_safe_relative(Path::new(relative)) || relative.is_empty() {
        bail!("desktop path must be normalized and remain inside its scope");
    }
    Ok((scope, relative.to_owned()))
}

fn scope_name(scope: vdesk_protocol::FileScope) -> &'static str {
    match scope {
        vdesk_protocol::FileScope::Workspace => "workspace",
        vdesk_protocol::FileScope::Downloads => "downloads",
    }
}

fn viewer_url(descriptor: &SessionDescriptor) -> String {
    viewer_url_parts(&descriptor.host_endpoint, descriptor.viewer_token.expose())
}

fn viewer_url_parts(endpoint: &str, token: &str) -> String {
    format!(
        "{}/novnc/vnc.html?path=viewer%2Fws%3Ftoken%3D{}",
        endpoint.trim_end_matches('/'),
        token
    )
}

fn repository_root() -> Result<PathBuf> {
    let current = std::env::current_dir().context("get current directory")?;
    if current.join("container/Containerfile").is_file() {
        return Ok(current);
    }
    let compiled = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("resolve repository from build path")?;
    if compiled.join("container/Containerfile").is_file() {
        return Ok(compiled.to_owned());
    }
    bail!("run this command from a vdesk source checkout containing container/Containerfile")
}

fn parse_chord(chord: &str) -> Result<Vec<String>> {
    let trimmed = chord.trim();
    if trimmed.is_empty() {
        bail!("key chord contains an empty key");
    }
    if trimmed == "+" {
        return Ok(vec!["plus".into()]);
    }
    let (prefix, trailing_plus) = match trimmed.strip_suffix("++") {
        Some(prefix) => (prefix, true),
        None => (trimmed, false),
    };
    let mut keys: Vec<String> = prefix.split('+').map(str::trim).map(str::to_owned).collect();
    if trailing_plus {
        keys.push("plus".into());
    }
    if keys.iter().any(String::is_empty) {
        bail!("key chord contains an empty key");
    }
    Ok(keys)
}

fn parse_duration_ms(value: &str) -> Result<u64> {
    let (number, factor) = if let Some(value) = value.strip_suffix("ms") {
        (value, 1)
    } else if let Some(value) = value.strip_suffix('s') {
        (value, 1_000)
    } else {
        (value, 1)
    };
    let number: u64 = number.parse().context("duration must be an integer followed by ms or s")?;
    number.checked_mul(factor).context("duration is too large")
}

fn batch_status(status: BatchStatus) -> &'static str {
    match status {
        BatchStatus::Completed => "completed",
        BatchStatus::Partial => "partial",
        BatchStatus::Failed => "failed",
        BatchStatus::Cancelled => "cancelled",
    }
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn tail_for_error(logs: &str) -> String {
    logs.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn doctor(json: bool) -> Result<()> {
    let state = StateStore::discover()?;
    state.ensure()?;
    let report = DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        state_dir: state.root().display().to_string(),
        podman: command_status("podman"),
        docker: command_status("docker"),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("vdesk {}", report.version);
        println!("state: {}", report.state_dir);
        print_command_status("podman", &report.podman);
        print_command_status("docker", &report.docker);
    }
    Ok(())
}

fn print_command_status(name: &str, status: &CommandStatus) {
    match &status.path {
        Some(path) => println!("{name}: found at {path}"),
        None => println!("{name}: not found"),
    }
}

fn command_status(command: &str) -> CommandStatus {
    let path = crate::find_in_path(command).map(|path| path.display().to_string());
    CommandStatus { found: path.is_some(), path }
}

fn parse_region(value: &str) -> Result<vdesk_protocol::Rect, String> {
    let parts: Vec<&str> = value.split(',').collect();
    if parts.len() != 4 {
        return Err("region must be X,Y,W,H".into());
    }
    let x: i32 = parts[0].parse().map_err(|_| "region x must be an integer")?;
    let y: i32 = parts[1].parse().map_err(|_| "region y must be an integer")?;
    let width: u32 = parts[2].parse().map_err(|_| "region width must be a positive integer")?;
    let height: u32 = parts[3].parse().map_err(|_| "region height must be a positive integer")?;
    if width == 0 || height == 0 {
        return Err("region width and height must be positive".into());
    }
    Ok(vdesk_protocol::Rect { x, y, width, height })
}

fn parse_point(value: &str) -> Result<vdesk_protocol::Point, String> {
    let Some((x, y)) = value.split_once(',') else {
        return Err("point must be X,Y".into());
    };
    let x: i32 = x.parse().map_err(|_| "x coordinate must be an integer")?;
    let y: i32 = y.parse().map_err(|_| "y coordinate must be an integer")?;
    Ok(vdesk_protocol::Point { x, y })
}

fn parse_size(value: &str) -> Result<(u32, u32), String> {
    let Some((width, height)) = value.split_once('x') else {
        return Err("size must be WIDTHxHEIGHT".into());
    };
    let width: u32 = width.parse().map_err(|_| "width must be an integer")?;
    let height: u32 = height.parse().map_err(|_| "height must be an integer")?;
    if !(320..=8192).contains(&width) || !(240..=8192).contains(&height) {
        return Err("size must be between 320x240 and 8192x8192".into());
    }
    Ok((width, height))
}

fn is_safe_relative(path: &Path) -> bool {
    !path.is_absolute()
        && path.components().all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn zero_coordinates_are_preserved() {
        let cli = Cli::try_parse_from(["vdesk", "click", "0", "0"]).unwrap();
        let Commands::Click(click) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!((click.x, click.y, click.count), (0, 0, 1));
    }

    #[test]
    fn open_and_serve_size_are_strict() {
        assert!(Cli::try_parse_from(["vdesk", "open", "--size", "1280x800"]).is_ok());
        assert!(Cli::try_parse_from(["vdesk", "open", "--size", "1280X800"]).is_err());
        assert!(Cli::try_parse_from(["vdesk", "open", "--size", "0x800"]).is_err());

        let cli = Cli::try_parse_from(["vdesk", "serve", "--local", "--size", "1440x900"]).unwrap();
        let Commands::Serve(serve) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(serve.size, (1440, 900));
        assert!(Cli::try_parse_from(["vdesk", "serve", "--size", "8193x800"]).is_err());
    }

    #[test]
    fn gpu_is_an_explicit_open_option() {
        let cli = Cli::try_parse_from(["vdesk", "open", "--gpu"]).unwrap();
        let Commands::Open(open) = cli.command else {
            panic!("wrong command");
        };
        assert!(open.gpu);
    }

    #[test]
    fn type_requires_text_or_explicit_stdin_at_execution_time() {
        let cli = Cli::try_parse_from(["vdesk", "type", "--stdin"]).unwrap();
        let Commands::Type(input) = cli.command else {
            panic!("wrong command");
        };
        assert!(input.stdin);
        assert!(input.text.is_none());
    }

    #[test]
    fn agent_command_is_not_reparsed() {
        let cli = Cli::try_parse_from([
            "vdesk",
            "run",
            "--agent-image",
            "example/agent",
            "--",
            "agent",
            "--flag",
            "value with spaces",
        ])
        .unwrap();
        let Commands::Run(run) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(run.command, ["agent", "--flag", "value with spaces"]);
    }

    #[test]
    fn embedded_view_transport_is_not_reparsed() {
        let cli = Cli::try_parse_from([
            "vdesk",
            "view",
            "--",
            "mim",
            "exec",
            "-i",
            "work",
            "--",
            "vdesk",
            "rfb-stdio",
        ])
        .unwrap();
        let Commands::View(view) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(view.transport, ["mim", "exec", "-i", "work", "--", "vdesk", "rfb-stdio"]);
    }

    #[test]
    fn relative_scope_rejects_parent_and_absolute_paths() {
        assert!(is_safe_relative(Path::new("downloads/file.txt")));
        assert!(!is_safe_relative(Path::new("./file.txt")));
        assert!(!is_safe_relative(Path::new("../secret")));
        assert!(!is_safe_relative(Path::new("/etc/passwd")));
    }

    #[test]
    fn key_chord_parser_handles_plus_key_and_rejects_empty_segments() {
        assert_eq!(parse_chord("Ctrl+S").unwrap(), ["Ctrl", "S"]);
        assert_eq!(parse_chord("+").unwrap(), ["plus"]);
        assert_eq!(parse_chord("Ctrl++").unwrap(), ["Ctrl", "plus"]);
        assert_eq!(parse_chord("Ctrl+Shift++").unwrap(), ["Ctrl", "Shift", "plus"]);
        assert!(parse_chord("").is_err());
        assert!(parse_chord("Ctrl+").is_err());
        assert!(parse_chord("+A").is_err());
        assert!(parse_chord("Ctrl+++A").is_err());
    }

    #[test]
    fn scroll_accepts_negative_deltas_and_target_point() {
        let cli = Cli::try_parse_from(["vdesk", "scroll", "-2", "-5", "--at", "640,400"]).unwrap();
        let Commands::Scroll(scroll) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!((scroll.dx, scroll.dy), (-2, -5));
        assert_eq!(scroll.at, Some(vdesk_protocol::Point { x: 640, y: 400 }));
        assert!(Cli::try_parse_from(["vdesk", "scroll", "0", "5", "--at", "640x400"]).is_err());
    }

    #[test]
    fn click_and_drag_accept_repeatable_modifiers() {
        let cli =
            Cli::try_parse_from(["vdesk", "click", "10", "20", "--mod", "CTRL", "--mod", "SHIFT"])
                .unwrap();
        let Commands::Click(click) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(click.modifiers, ["CTRL", "SHIFT"]);

        let cli =
            Cli::try_parse_from(["vdesk", "drag", "1", "2", "3", "4", "--mod", "ALT"]).unwrap();
        let Commands::Drag(drag) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(drag.modifiers, ["ALT"]);
    }

    #[test]
    fn action_and_batch_accept_output_and_generation_flags() {
        let cli = Cli::try_parse_from([
            "vdesk",
            "click",
            "10",
            "20",
            "--output",
            "/tmp/after.png",
            "--expected-input-generation",
            "7",
        ])
        .unwrap();
        let Commands::Click(click) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(click.options.output.as_deref(), Some(Path::new("/tmp/after.png")));
        assert_eq!(click.options.expected_input_generation, Some(7));

        let cli = Cli::try_parse_from(["vdesk", "batch", "-", "--output", "/tmp/b.png"]).unwrap();
        let Commands::Batch(batch) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(batch.input, Path::new("-"));
        assert_eq!(batch.output.as_deref(), Some(Path::new("/tmp/b.png")));
    }

    #[test]
    fn a11y_formatting_renders_indented_tree_centers_and_focus() {
        let cli = Cli::try_parse_from(["vdesk", "a11y", "--active"]).unwrap();
        let Commands::A11y(args) = cli.command else {
            panic!("wrong command");
        };
        assert!(args.active);

        let snapshot = AccessibilitySnapshot {
            snapshot_id: "a11y-1".into(),
            truncated: false,
            nodes: vec![
                AccessibilityNode {
                    id: "n1".into(),
                    parent_id: None,
                    role: "application".into(),
                    name: "Chromium".into(),
                    description: String::new(),
                    text: String::new(),
                    bounds: None,
                    states: Vec::new(),
                    actions: Vec::new(),
                },
                AccessibilityNode {
                    id: "n2".into(),
                    parent_id: Some("n1".into()),
                    role: "button".into(),
                    name: "Click Me".into(),
                    description: "Submits the form".into(),
                    text: "Click Me".into(),
                    bounds: Some(vdesk_protocol::Rect { x: 34, y: 269, width: 68, height: 22 }),
                    states: vec!["enabled".into(), "showing".into()],
                    actions: vec!["click".into()],
                },
                AccessibilityNode {
                    id: "n3".into(),
                    parent_id: Some("n1".into()),
                    role: "entry".into(),
                    name: "Search".into(),
                    description: String::new(),
                    text: "hello".into(),
                    bounds: Some(vdesk_protocol::Rect { x: 34, y: 290, width: 185, height: 22 }),
                    states: vec!["editable".into(), "focused".into(), "showing".into()],
                    actions: Vec::new(),
                },
            ],
        };
        let rendered = format_a11y_snapshot(&snapshot);
        assert!(rendered.contains("[n1] application \"Chromium\"\n"));
        assert!(
            rendered
                .contains("  [n2] button \"Click Me\" desc=\"Submits the form\" @(68,280 68x22)\n")
        );
        assert!(rendered.contains(
            "  [n3] entry \"Search\" = \"hello\" @(126,301 185x22) [editable, focused]\n"
        ));
        assert!(rendered.contains(
            "focused: [n3] entry \"Search\" = \"hello\" @(126,301 185x22) [editable, focused]\n"
        ));
    }

    #[test]
    fn launch_forwards_hyphenated_application_flags() {
        let cli = Cli::try_parse_from([
            "vdesk",
            "launch",
            "chromium",
            "--incognito",
            "https://example.com",
        ])
        .unwrap();
        let Commands::Launch(launch) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(launch.application, "chromium");
        assert_eq!(launch.args, ["--incognito", "https://example.com"]);
    }

    #[test]
    fn see_accepts_region_or_window_mutually_exclusively() {
        let cli = Cli::try_parse_from(["vdesk", "see", "--region", "10,20,300,200"]).unwrap();
        let Commands::See(see) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(
            see.region,
            Some(vdesk_protocol::Rect { x: 10, y: 20, width: 300, height: 200 })
        );
        assert!(see.window.is_none());

        let cli = Cli::try_parse_from(["vdesk", "see", "--window", "0x1e00003"]).unwrap();
        let Commands::See(see) = cli.command else {
            panic!("wrong command");
        };
        assert_eq!(see.window.as_deref(), Some("0x1e00003"));
        assert!(see.region.is_none());

        assert!(Cli::try_parse_from(["vdesk", "see", "--region", "10,20,0,200"]).is_err());
        assert!(
            Cli::try_parse_from([
                "vdesk",
                "see",
                "--region",
                "10,20,100,100",
                "--window",
                "0x1e00003"
            ])
            .is_err()
        );
    }
}
