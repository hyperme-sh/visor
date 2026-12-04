#[cfg(all(target_os = "linux", feature = "headless"))]
mod worker_status;
#[cfg(target_os = "linux")]
mod github_issue_cli;
#[cfg(target_os = "linux")]
mod managed_conductor;
#[cfg(unix)]
mod squad_publish;
mod squad_resume;
#[cfg(feature = "desktop")]
use hypermesh_visor::LinuxDesktop;
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hypermesh_visor::{
    current_euid, parse_listen, serve, AppState, Desktop, DoorConfig, FixtureDesktop,
    DEFAULT_CATALOG_ID, SHUTDOWN_DEADLINE,
};

#[derive(Debug)]
struct Options {
    crash_consent: Option<bool>,
    tcp: bool,
    listen: String,
    fixture_log: Option<std::path::PathBuf>,
    supervisor_url: Option<String>,
    supervisor_url_2: Option<String>,
    default_model: Option<String>,
    routes: Vec<(String, String)>,
    experts: Vec<String>,
    answers: Vec<(String, String)>,
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    #[cfg(target_os = "linux")]
    if args.peek().is_some_and(|arg| arg == "github-issue") {
        args.next();
        return github_issue_cli::run(args, io::stdout().lock());
    }
    #[cfg(all(target_os = "linux", feature = "headless"))]
    if args.peek().is_some_and(|arg| arg == "worker-status") {
        args.next();
        if args.next().is_some() {
            eprintln!("Usage: hypermesh-visor worker-status");
            return ExitCode::from(2);
        }
        return worker_status::run();
    }
    #[cfg(target_os = "linux")]
    if args.peek().is_some_and(|arg| arg == "workspace-task") {
        args.next();
        return match hypermesh_visor::cloud_workspace::cli(&args.collect::<Vec<_>>(), io::stdin().lock(), io::stdout().lock()) {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if args.peek().is_some_and(|arg| arg == "catalog") {
        args.next();
        return match hypermesh_visor::tool_catalog::run(args, io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("hypermesh-visor catalog: {error}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(unix)]
    if args.peek().is_some_and(|arg| arg == "squad-publish") {
        args.next();
        if current_euid() == 0 {
            eprintln!("hypermesh-visor: refusing to run as root");
            return ExitCode::from(1);
        }
        return squad_publish::run(args, io::stdin().lock(), io::stdout().lock());
    }
    if args.peek().is_some_and(|arg| arg == "squad-resume") {
        args.next();
        if current_euid() == 0 {
            eprintln!("hypermesh-visor: refusing to run as root");
            return ExitCode::from(1);
        }
        return squad_resume::run(args, io::stdin().lock(), io::stdout().lock());
    }
    let _reports = hypermesh_visor::telemetry::init(
        hypermesh_visor::telemetry::Component::Daemon,
        env!("CARGO_PKG_VERSION"),
    );
    let options = match parse_args_from(args) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("hypermesh-visor: {message}");
            return ExitCode::from(2);
        }
    };
    if current_euid() == 0 {
        eprintln!("hypermesh-visor: refusing to run as root");
        return ExitCode::from(1);
    }
    if let Some(enabled) = options.crash_consent {
        return match hypermesh_visor::crash_startup::set_crash_consent(enabled) {
            Ok(()) => {
                println!("{}", if enabled { "Local crash capture enabled for the next startup. Each sanitized upload still requires approval." } else { "Crash capture stopped and disabled." });
                ExitCode::SUCCESS
            }
            Err(_) => { eprintln!("Crash consent could not be changed"); ExitCode::from(1) }
        };
    }
    hypermesh_visor::crash_startup::startup();
    let tcp = if tcp_enabled(options.tcp, std::env::var("HYPERMESH_TCP").ok().as_deref()) {
        match parse_listen(&options.listen) {
            Ok(addr) => Some(addr),
            Err(err) => {
                eprintln!("hypermesh-visor: {err}");
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let desktop: Arc<dyn Desktop> = if let Some(path) = &options.fixture_log {
        match FixtureDesktop::open(path) {
            Ok(desktop) => Arc::new(desktop),
            Err(err) => {
                eprintln!("hypermesh-visor: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        #[cfg(all(target_os = "linux", feature = "desktop"))]
        let desktop = LinuxDesktop::from_process();
        #[cfg(all(target_os = "macos", feature = "desktop"))]
        let desktop = hypermesh_visor::MacDesktop::default();
        #[cfg(not(feature = "desktop"))]
        let desktop = hypermesh_visor::HeadlessDesktop;
        Arc::new(desktop)
    };
    let conductor_addr = std::env::var("HYPERMESH_CONDUCTOR_ADDR").ok();
    let lease = std::env::var_os("HYPERMESH_CONDUCTOR_LEASE_ID");
    let lease = match lease
        .map(|s| uuid::Uuid::parse_str(&s.to_string_lossy()))
        .transpose()
    {
        Ok(value) => value,
        Err(_) => {
            eprintln!("invalid HYPERMESH_CONDUCTOR_LEASE_ID");
            return ExitCode::from(2);
        }
    };
    let mut managed_socket = None;
    #[cfg(target_os = "linux")]
    let mut managed = None;
    if let Some(path) = std::env::var_os("HYPERMESH_CONDUCTOR_CONFIG") {
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!("bundled Conductor requires Linux");
            return ExitCode::from(2);
        }
        #[cfg(target_os = "linux")]
        {
            let Some(journal) = std::env::var_os("HYPERMESH_CONDUCTOR_JOURNAL") else {
                eprintln!("managed Conductor requires HYPERMESH_CONDUCTOR_JOURNAL");
                return ExitCode::from(2);
            };
            if conductor_addr.is_some() || std::env::var_os("HYPERMESH_CONDUCTOR_SOCKET").is_some() || lease.is_none() {
                eprintln!("managed Conductor requires a lease ID and allocates its own private socket");
                return ExitCode::from(2);
            }
            let child = match managed_conductor::ManagedConductor::start(&path, &journal) {
                Ok(child) => child,
                Err(e) => {
                    hypermesh_visor::telemetry::report(
                        hypermesh_visor::telemetry::Failure::Startup,
                    );
                    eprintln!("{e}");
                    return ExitCode::from(1);
                }
            };
            managed_socket = Some(child.socket_path().to_path_buf());
            managed = Some(Arc::new(child));
        }
    }
    #[cfg(target_os = "linux")]
    let workspace_socket = match cloud_workspace_socket(
        std::env::var_os("HYPERMESH_WORKSPACE_LEASE_FILE").is_some(),
        managed_socket.as_deref(),
    ) {
        Ok(socket) => socket,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let explicit_socket=std::env::var_os("HYPERMESH_CONDUCTOR_SOCKET").is_some();
    let default_socket = conductor_addr.is_none()
        && options.supervisor_url.is_none() && options.supervisor_url_2.is_none()
        && options.routes.is_empty() && options.experts.is_empty() && options.answers.is_empty()
        && std::env::var_os("HYPERMESH_SUPERVISOR_URL").is_none()
        && std::env::var_os("HYPERMESH_SUPERVISOR_URL_2").is_none();
    let conductor_socket=if managed_socket.is_some(){managed_socket} else if explicit_socket || default_socket {
        match hypermesh_visor::default_conductor_socket(|name|std::env::var_os(name)) {
            Ok(path)=>Some(path),
            Err(error)=>{eprintln!("{error}");return ExitCode::from(2);}
        }
    } else {None};
    if lease.is_some() && conductor_addr.is_none() && conductor_socket.is_none() {
        eprintln!("Conductor lease ID requires a Conductor route");
        return ExitCode::from(2);
    }
    let config = DoorConfig {
        conductor_socket,
        conductor_addr,
        conductor_lease: lease,
        default_model: resolve_default_model(
            options.default_model.as_deref(),
            std::env::var("HYPERMESH_DEFAULT_MODEL").ok().as_deref(),
        ),
        primary_url: resolve_supervisor_url(
            options.supervisor_url.as_deref(),
            std::env::var("HYPERMESH_SUPERVISOR_URL").ok().as_deref(),
        ),
        second_url: resolve_supervisor_url(
            options.supervisor_url_2.as_deref(),
            std::env::var("HYPERMESH_SUPERVISOR_URL_2").ok().as_deref(),
        ),
        routes: options.routes,
        experts: options.experts,
        answers: options.answers,
    };
    let state = match AppState::with_orchestrator(desktop, Duration::from_millis(250), config) {
        Ok(mut state) => {
            state.apply_companion_poll_env();
            state.apply_host_bridge_env();
            #[cfg(target_os = "linux")]
            if let Some(socket) = workspace_socket {
                state.enable_cloud_workspace(socket);
            }
            if let Err(message) = state.apply_managed_guest_env() {
                eprintln!("hypermesh-visor: {message}");
                return ExitCode::from(2);
            }
            state.recover_companions_at_startup();
            Arc::new(state)
        }
        Err(message) => {
            eprintln!("hypermesh-visor: {message}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            hypermesh_visor::telemetry::report(hypermesh_visor::telemetry::Failure::Startup);
            eprintln!("hypermesh-visor: {err}");
            return ExitCode::from(1);
        }
    };
    #[cfg(target_os = "linux")]
    let result = match managed.as_ref().map(Arc::clone) {
        Some(child) => runtime.block_on(hypermesh_visor::serve_until(tcp, state, async move {
            child.monitor().await
        })),
        None => runtime.block_on(serve(tcp, state)),
    };
    #[cfg(not(target_os = "linux"))]
    let result = runtime.block_on(serve(tcp, state));
    // Drop waits forever for a stuck spawn_blocking task. This bound is the
    // same deadline `serve` uses before it exits the process.
    runtime.shutdown_timeout(SHUTDOWN_DEADLINE);
    if let Err(err) = result {
        hypermesh_visor::telemetry::report(hypermesh_visor::telemetry::Failure::Serve);
        eprintln!("hypermesh-visor: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(target_os = "linux")]
fn cloud_workspace_socket(
    lease_file_set: bool,
    managed_socket: Option<&std::path::Path>,
) -> Result<Option<std::path::PathBuf>, &'static str> {
    if !lease_file_set {
        return Ok(None);
    }
    managed_socket
        .map(|socket| Some(socket.to_path_buf()))
        .ok_or("Cloud workspace lease requires bundled Conductor")
}

fn parse_args_from<I>(args: I) -> Result<Option<Options>, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    let mut crash_consent = None;
    let mut tcp = false;
    let mut listen = "127.0.0.1:9847".to_string();
    let mut fixture = false;
    let mut fixture_log = None;
    let mut supervisor_url = None;
    let mut supervisor_url_2 = None;
    let mut default_model = None;
    let mut routes = Vec::new();
    let mut experts = Vec::new();
    let mut answers = Vec::new();
    let mut flags = 0;
    while let Some(arg) = args.next() {
        flags += 1;
        match arg.as_str() {
            "--crash-consent" => {
                if crash_consent.is_some() { return Err("--crash-consent may appear only once".into()); }
                crash_consent = Some(match args.next().as_deref() {
                    Some("enable") => true,
                    Some("disable") => false,
                    _ => return Err("--crash-consent needs enable or disable".into()),
                });
            }
            "--tcp" => tcp = true,
            "--listen" => {
                listen = args
                    .next()
                    .ok_or_else(|| "--listen needs an address".to_string())?;
            }
            "--fixture" => fixture = true,
            "--fixture-log" => {
                let path = args
                    .next()
                    .ok_or_else(|| "--fixture-log needs a path".to_string())?;
                fixture_log = Some(std::path::PathBuf::from(path));
            }
            "--supervisor-url" => {
                supervisor_url = Some(required_value(&mut args, "--supervisor-url")?);
            }
            "--supervisor-url-2" => {
                supervisor_url_2 = Some(required_value(&mut args, "--supervisor-url-2")?);
            }
            "--default-model" => {
                default_model = Some(required_value(&mut args, "--default-model")?);
            }
            "--route" => {
                routes.push(split_pair(
                    &required_value(&mut args, "--route")?,
                    "--route",
                )?);
            }
            "--experts" => {
                experts.push(required_value(&mut args, "--experts")?);
            }
            "--expert-answer" => {
                answers.push(split_pair(
                    &required_value(&mut args, "--expert-answer")?,
                    "--expert-answer",
                )?);
            }
            "-h" | "--help" => {
                println!(
                    "hypermesh-visor [--crash-consent enable|disable] [--tcp] [--listen 127.0.0.1:9847] [--fixture --fixture-log PATH]\n\
                     [--supervisor-url URL] [--supervisor-url-2 URL] [--default-model {DEFAULT_CATALOG_ID}]\n\
                     [--route CATALOG=URL] [--experts CATALOG] [--expert-answer CATALOG=URL]\n\
                     hypermesh-visor catalog --help\n\
                     hypermesh-visor github-issue --help\n\
                     hypermesh-visor squad-resume HTTPS_ORIGIN FORUM PLANE_TASK_ID AGENT [CURSOR SQUAD_TASK_ID]\n\
                     hypermesh-visor squad-resume --local HTTPS_ORIGIN FORUM SQUAD_TASK_ID AGENT [CURSOR]\n\
                     Use --sources BRIEF_REVISION WORKBOOK_REVISION after cursor zero and the Squad task ID.\n\
                     Add --preview-base PREVIEW_REVISION to verify the current preview revision.\n\
                     On Unix, hypermesh-visor squad-publish PLANE_TASK_ID reads an unsigned artifact from stdin.\n\
                     hypermesh-visor squad-publish --local REPORTER_SOCKET reads a local draft from stdin.\n\
                     The control API listens on control.sock in the runtime directory.\n\
                     --tcp or HYPERMESH_TCP=1 also opens a loopback port. Every request on that\n\
                     port needs the bearer in api.token. --listen sets that port and must be loopback.\n\
                     --supervisor-url or HYPERMESH_SUPERVISOR_URL is the renter supervisor.\n\
                     --supervisor-url-2 or HYPERMESH_SUPERVISOR_URL_2 is a second host. A blank first URL stays unconfigured.\n\
                     --default-model or HYPERMESH_DEFAULT_MODEL is used when a prompt omits model.\n\
                     Two hosts need --route. --experts fans that catalog id across both hosts.\n\
                     The org API key stays on each request."
                );
                let _ = io::stdout().flush();
                return Ok(None);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if crash_consent.is_some() && flags != 1 {
        return Err("--crash-consent must be used alone".into());
    }
    if fixture && fixture_log.is_none() {
        return Err("--fixture needs --fixture-log".into());
    }
    if fixture_log.is_some() && !fixture {
        return Err("--fixture-log needs --fixture".into());
    }
    Ok(Some(Options {
        crash_consent,
        tcp,
        listen,
        fixture_log,
        supervisor_url,
        supervisor_url_2,
        default_model,
        routes,
        experts,
        answers,
    }))
}

fn required_value<I>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
    if value.trim().is_empty() {
        return Err(format!("{flag} needs a value"));
    }
    Ok(value)
}

fn split_pair(value: &str, flag: &str) -> Result<(String, String), String> {
    let Some((left, right)) = value.split_once('=') else {
        return Err(format!("{flag} needs CATALOG=URL"));
    };
    if left.trim().is_empty() || right.trim().is_empty() {
        return Err(format!("{flag} needs CATALOG=URL"));
    }
    Ok((left.trim().to_string(), right.trim().to_string()))
}

fn resolve_default_model(flag: Option<&str>, env: Option<&str>) -> String {
    let chosen = flag
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env.filter(|value| !value.trim().is_empty()));
    match chosen {
        Some(value) => value.trim().to_string(),
        None => DEFAULT_CATALOG_ID.to_string(),
    }
}

/// TCP is off unless `--tcp` is set or `HYPERMESH_TCP` is `1`, `true`, `yes`, or `on`.
fn tcp_enabled(flag: bool, env: Option<&str>) -> bool {
    if flag {
        return true;
    }
    matches!(
        env.map(str::trim)
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// Flag wins. A blank value is not an opt-in, so the daemon stays unconfigured.
fn resolve_supervisor_url(flag: Option<&str>, env: Option<&str>) -> Option<String> {
    let chosen = flag.filter(|value| !value.trim().is_empty()).or(env)?;
    let trimmed = chosen.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn cloud_workspace_requires_both_a_lease_setting_and_a_managed_conductor_socket() {
        let managed_socket = std::path::Path::new("/run/user/1000/visor/conductor.sock");
        assert_eq!(cloud_workspace_socket(false, None), Ok(None));
        assert_eq!(cloud_workspace_socket(false, Some(managed_socket)), Ok(None));
        assert_eq!(
            cloud_workspace_socket(true, Some(managed_socket)),
            Ok(Some(managed_socket.to_path_buf()))
        );
        assert_eq!(
            cloud_workspace_socket(true, None),
            Err("Cloud workspace lease requires bundled Conductor")
        );
    }

    #[test]
    fn crash_consent_requires_one_explicit_standalone_choice() {
        for (choice, expected) in [("enable", true), ("disable", false)] {
            let options = parse_args_from(["--crash-consent".into(), choice.into()]).unwrap().unwrap();
            assert_eq!(options.crash_consent, Some(expected));
        }
        assert!(parse_args_from(["--crash-consent".into(), "true".into()]).is_err());
        assert!(parse_args_from(["--crash-consent".into(), "enable".into(), "--tcp".into()]).is_err());
    }
    #[test]
    fn tcp_is_off_unless_the_flag_or_env_opts_in() {
        assert!(!tcp_enabled(false, None));
        assert!(!tcp_enabled(false, Some("")));
        assert!(!tcp_enabled(false, Some("0")));
        assert!(!tcp_enabled(false, Some("false")));
        assert!(!tcp_enabled(false, Some("no")));
        assert!(!tcp_enabled(false, Some("off")));
        assert!(tcp_enabled(true, None));
        assert!(tcp_enabled(false, Some("1")));
        assert!(tcp_enabled(false, Some(" true ")));
        assert!(tcp_enabled(false, Some("YES")));
        assert!(tcp_enabled(false, Some("on")));
        let options = parse_args_from([
            "--fixture".into(),
            "--fixture-log".into(),
            "events.jsonl".into(),
        ])
        .unwrap()
        .unwrap();
        assert!(!options.tcp);
        let options = parse_args_from(["--tcp".into()]).unwrap().unwrap();
        assert!(options.tcp);
        assert_eq!(options.listen, "127.0.0.1:9847");
    }

    #[test]
    fn supervisor_url_is_an_explicit_opt_in() {
        assert_eq!(resolve_supervisor_url(None, None), None);
        assert_eq!(resolve_supervisor_url(None, Some("  ")), None);
        assert_eq!(
            resolve_supervisor_url(None, Some(" http://127.0.0.1:9 ")).as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert_eq!(
            resolve_supervisor_url(Some("http://flag"), Some("http://env")).as_deref(),
            Some("http://flag")
        );
    }

    #[test]
    fn supervisor_url_flag_requires_a_url() {
        let err = parse_args_from(["--supervisor-url".to_string()]).unwrap_err();
        assert!(err.contains("--supervisor-url"));
        let options = parse_args_from([
            "--supervisor-url".to_string(),
            "http://127.0.0.1:9".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            options.supervisor_url.as_deref(),
            Some("http://127.0.0.1:9")
        );
    }

    #[test]
    fn default_model_flag_wins_and_a_blank_env_stays_the_catalog_id() {
        assert_eq!(resolve_default_model(None, None), DEFAULT_CATALOG_ID);
        assert_eq!(resolve_default_model(None, Some("  ")), DEFAULT_CATALOG_ID);
        assert_eq!(
            resolve_default_model(None, Some(" whisper-small ")),
            "whisper-small"
        );
        assert_eq!(
            resolve_default_model(Some("embed-minilm"), Some("whisper-small")),
            "embed-minilm"
        );
        let err = parse_args_from(["--default-model".to_string()]).unwrap_err();
        assert!(err.contains("--default-model"));
        let options = parse_args_from([
            "--default-model".to_string(),
            "whisper-small".to_string(),
            "--supervisor-url".to_string(),
            "http://127.0.0.1:9".to_string(),
            "--supervisor-url-2".to_string(),
            "http://127.0.0.1:8".to_string(),
            "--route".to_string(),
            "whisper-small=http://127.0.0.1:9".to_string(),
            "--experts".to_string(),
            "llama-3.1-8b-q4".to_string(),
            "--expert-answer".to_string(),
            "llama-3.1-8b-q4=http://127.0.0.1:8".to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(options.default_model.as_deref(), Some("whisper-small"));
        assert_eq!(
            options.supervisor_url_2.as_deref(),
            Some("http://127.0.0.1:8")
        );
        assert_eq!(
            options.routes,
            vec![("whisper-small".into(), "http://127.0.0.1:9".into())]
        );
        assert_eq!(options.experts, vec!["llama-3.1-8b-q4".to_string()]);
        assert_eq!(
            options.answers,
            vec![("llama-3.1-8b-q4".into(), "http://127.0.0.1:8".into())]
        );
    }
}
