//! Unified Enscrive Studio launcher (`enscrive studio`).
//!
//! Forwards cleanly to `enscrive-canvas studio`, with a view only if the person
//! named one: else Studio chooses. That program handles native `enscrive-studio`
//! launch, local server probing/startup, and headless Pure-Rust WASM URL
//! fallback. When `enscrive-canvas` is not on `PATH` (or when `--url` targets a
//! remote/HTTPS Studio API), falls back directly to `enscrive-studio` and, if
//! neither binary is installed, prints the one-line
//! install command and exits non-zero cleanly.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Args, ValueEnum};

/// Default live Studio API URL (local `enscrive-canvas` workstation server).
pub const DEFAULT_STUDIO_URL: &str = "http://127.0.0.1:4173";

/// Default local Studio server port when `--url` matches loopback default.
const DEFAULT_STUDIO_PORT: u16 = 4173;

/// The installer, which brings Studio: shown when Studio binaries are absent.
/// Dev's address until the public one has this installer: that one still brings only `enscrive`.
pub const SUITE_INSTALL_COMMAND: &str =
    "curl -fsSL https://install.enscrive.io/dev/install.sh | sh";

/// Initial Studio workspace slice.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum StudioSlice {
    /// Enscrive Developer Workbench (API explorer, sieve, ledger, migrations)
    #[value(name = "developer", alias = "dev")]
    Developer,
    /// Enscrive Code Observatory (3D topology, flows, blast-radius, journeys)
    #[value(name = "code")]
    Code,
    /// Enscrive Assertion Canvas (infinite board, tiles, backlog, records)
    #[value(name = "canvas")]
    Canvas,
    /// Enscrive Docs Studio (organic sphere-scoped docs, search, voices)
    #[value(name = "docs", alias = "doc")]
    Docs,
}

impl StudioSlice {
    /// Canonical lowercase slice identifier accepted by `enscrive-canvas` and `enscrive-studio`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Developer => "developer",
            Self::Code => "code",
            Self::Canvas => "canvas",
            Self::Docs => "docs",
        }
    }
}

/// CLI arguments for `enscrive studio`.
#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct StudioArgs {
    /// Optional workspace or project directory path
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,

    /// Where Studio begins; without it Studio chooses
    #[arg(long = "slice", short = 's', value_enum)]
    pub slice: Option<StudioSlice>,

    /// Optional Studio lens (e.g. api, sieve, enclave, sql, voice, migrations, ledger)
    #[arg(long = "lens", short = 'l', value_name = "LENS")]
    pub lens: Option<String>,

    /// Live Studio API URL
    #[arg(long = "url", value_name = "URL", default_value = DEFAULT_STUDIO_URL)]
    pub url: String,

    /// Skip the Enscrive Studio splash screen on startup
    #[arg(long = "no-splash", default_value_t = false)]
    pub no_splash: bool,

    /// Nothing is opened: wait until this process and the terminal service have ended. Studio starts it for itself.
    #[arg(long = "waits-for", value_name = "PID", hide = true)]
    pub waits_for: Option<u32>,
}

/// Resolved launch plan decided purely from flags, environment, and installed binaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StudioLaunchPlan {
    /// Forward to `enscrive-canvas studio ...` (native GUI + server probe + headless WASM).
    CanvasWrapper { binary: PathBuf, args: Vec<String> },
    /// Invoke `enscrive-studio` directly (when `enscrive-canvas` is absent or `--url` is remote).
    DirectStudio {
        binary: PathBuf,
        args: Vec<String>,
        workdir: Option<PathBuf>,
    },
    /// Headless or studio-less remote URL fallback: surface the clickable Pure-Rust WASM URL.
    RemoteWasmUrl { web_url: String, reason: String },
    /// Neither `enscrive-canvas` nor `enscrive-studio` is installed.
    NotInstalled,
}

/// Normalize a Studio API URL (trimmed, no trailing slash, defaulting to [`DEFAULT_STUDIO_URL`]).
pub fn normalized_studio_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_STUDIO_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse a plain local HTTP URL (`http://<ip|localhost>[:<port>]`) into `(bind_ip, port)`
/// for forwarding to `enscrive-canvas studio --bind ... --port ...`.
///
/// Returns `None` for HTTPS URLs, remote hostnames, or URLs with non-root paths so
/// those bypass local bind flags and target `enscrive-studio --api <URL>` directly.
pub fn parse_local_http_bind_port(url: &str) -> Option<(IpAddr, u16)> {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        &trimmed[7..]
    } else {
        return None;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
    {
        return None;
    }

    if let Some(after_open) = rest.strip_prefix('[') {
        let (addr_str, tail) = after_open.split_once(']')?;
        let ip: IpAddr = addr_str.parse().ok()?;
        if !ip.is_ipv6() {
            return None;
        }
        let port = if tail.is_empty() {
            80
        } else {
            tail.strip_prefix(':')?.parse::<u16>().ok()?
        };
        return Some((ip, port));
    }

    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (rest, 80),
    };
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse::<IpAddr>().ok()?
    };
    Some((ip, port))
}

impl StudioArgs {
    /// The view that the person named. A lens belongs to Developer unless they named another.
    fn view(&self) -> Option<StudioSlice> {
        let lens = self.lens.as_deref().is_some_and(|l| !l.trim().is_empty());
        self.slice.or(lens.then_some(StudioSlice::Developer))
    }
}

/// Build the clickable Pure-Rust WASM URL for a given base URL, slice, and optional lens.
pub fn studio_web_url(api_url: &str, slice: Option<StudioSlice>, lens: Option<&str>) -> String {
    let base = normalized_studio_url(api_url);
    let route = match (slice, lens.map(|l| l.trim().to_ascii_lowercase())) {
        (Some(StudioSlice::Developer), Some(ref l))
            if matches!(l.as_str(), "api" | "api-explorer" | "explorer" | "openapi") =>
        {
            "/developer/api".to_string()
        }
        (slice, _) => format!("/{}", slice.map_or("", StudioSlice::as_str)),
    };
    format!("{base}{route}")
}

/// Build forwarded CLI arguments for `enscrive-canvas studio ...`.
pub fn build_canvas_studio_args(args: &StudioArgs) -> Vec<String> {
    let mut forwarded = vec!["studio".to_string()];
    if let Some(ref path) = args.path {
        forwarded.push(path.to_string_lossy().into_owned());
    }
    if let Some(view) = args.view() {
        forwarded.push("--slice".to_string());
        forwarded.push(view.as_str().to_string());
    }

    if let Some(lens) = args
        .lens
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        forwarded.push("--lens".to_string());
        forwarded.push(lens.to_string());
    }

    let url = normalized_studio_url(&args.url);
    if let Some((bind, port)) = parse_local_http_bind_port(&url).filter(|(bind, port)| {
        *bind != IpAddr::V4(Ipv4Addr::LOCALHOST) || *port != DEFAULT_STUDIO_PORT
    }) {
        forwarded.push("--bind".to_string());
        forwarded.push(bind.to_string());
        forwarded.push("--port".to_string());
        forwarded.push(port.to_string());
    }

    if args.no_splash {
        forwarded.push("--no-splash".to_string());
    }
    forwarded
}

/// Build direct CLI arguments for `enscrive-studio ...`.
pub fn build_direct_studio_args(args: &StudioArgs) -> Vec<String> {
    let api_url = normalized_studio_url(&args.url);
    let mut direct = vec![
        "--mode".to_string(),
        "server".to_string(),
        "--api".to_string(),
        api_url,
    ];
    if let Some(view) = args.view() {
        direct.push("--slice".to_string());
        direct.push(view.as_str().to_string());
    }
    if let Some(lens) = args
        .lens
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        direct.push("--lens".to_string());
        direct.push(lens.to_string());
    }
    if args.no_splash {
        direct.push("--no-splash".to_string());
    }
    direct
}

/// Pure launch decision for `enscrive studio`.
pub fn resolve_launch_plan(
    args: &StudioArgs,
    canvas_bin: Option<PathBuf>,
    studio_bin: Option<PathBuf>,
    has_gui: bool,
) -> StudioLaunchPlan {
    let api_url = normalized_studio_url(&args.url);
    let is_local_bind = parse_local_http_bind_port(&api_url).is_some();
    let workdir = args
        .path
        .as_deref()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf);

    if is_local_bind {
        if let Some(binary) = canvas_bin {
            return StudioLaunchPlan::CanvasWrapper {
                binary,
                args: build_canvas_studio_args(args),
            };
        }
        if let Some(binary) = studio_bin {
            return StudioLaunchPlan::DirectStudio {
                binary,
                args: build_direct_studio_args(args),
                workdir,
            };
        }
        return StudioLaunchPlan::NotInstalled;
    }

    if let Some(binary) = studio_bin {
        if has_gui {
            return StudioLaunchPlan::DirectStudio {
                binary,
                args: build_direct_studio_args(args),
                workdir,
            };
        }
        return StudioLaunchPlan::RemoteWasmUrl {
            web_url: studio_web_url(&api_url, args.view(), args.lens.as_deref()),
            reason: "no GUI display detected (WAYLAND_DISPLAY/DISPLAY unset)".to_string(),
        };
    }

    if canvas_bin.is_some() {
        return StudioLaunchPlan::RemoteWasmUrl {
            web_url: studio_web_url(&api_url, args.view(), args.lens.as_deref()),
            reason: "enscrive-studio native binary not found on PATH".to_string(),
        };
    }

    StudioLaunchPlan::NotInstalled
}

/// Pure check whether a GUI display environment (`WAYLAND_DISPLAY` or `DISPLAY`) is present.
pub fn has_gui_display_in(wayland_display: Option<&str>, x11_display: Option<&str>) -> bool {
    wayland_display.is_some_and(|v| !v.trim().is_empty())
        || x11_display.is_some_and(|v| !v.trim().is_empty())
}

fn has_gui_display() -> bool {
    #[cfg(target_os = "linux")]
    {
        let wayland = std::env::var("WAYLAND_DISPLAY").ok();
        let x11 = std::env::var("DISPLAY").ok();
        has_gui_display_in(wayland.as_deref(), x11.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate a companion binary beside the current executable or on `PATH`.
pub fn find_companion_binary(name: &str) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        let sibling = dir.join(&bin_name);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    if let Some(dir) = std::env::args_os()
        .next()
        .and_then(|arg0| Path::new(&arg0).parent().map(Path::to_path_buf))
        .filter(|d| !d.as_os_str().is_empty())
    {
        let sibling = dir.join(&bin_name);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

/// Format the actionable error printed when neither `enscrive-canvas` nor `enscrive-studio` is installed.
pub fn format_missing_studio_error() -> String {
    format!(
        concat!(
            "Enscrive Studio is not installed on this computer. This line brings it:\n\n",
            "  {install}\n",
        ),
        install = SUITE_INSTALL_COMMAND,
    )
}

/// Execute `enscrive studio` and return the process exit status code.
pub fn run(args: &StudioArgs) -> i32 {
    #[cfg(target_os = "linux")]
    if let Some(studio) = args.waits_for {
        super::outlive::wait_for_all(studio);
        return 0;
    }
    let plan = resolve_launch_plan(
        args,
        find_companion_binary("enscrive-canvas"),
        find_companion_binary("enscrive-studio"),
        has_gui_display(),
    );

    match plan {
        StudioLaunchPlan::CanvasWrapper { binary, args } => exec_child(&binary, &args, None, false),
        StudioLaunchPlan::DirectStudio {
            binary,
            args,
            workdir,
        } => exec_child(&binary, &args, workdir.as_deref(), true),
        StudioLaunchPlan::RemoteWasmUrl { web_url, reason } => {
            println!(
                "Enscrive Studio (Headless WASM Fallback — {reason})\nOpen Pure-Rust Studio in your browser:\n\n  {web_url}\n"
            );
            0
        }
        StudioLaunchPlan::NotInstalled => {
            eprint!("{}", format_missing_studio_error());
            1
        }
    }
}

/// Studio passes this code on when its window could not open, if it is told with [`STARTS_AGAIN`] that it is started once
/// more then. An older Studio knows nothing of that and goes on by itself, as it always did.
#[cfg(target_os = "linux")]
const NO_WINDOW: i32 = 69;
/// Holds the number of this program: it counts only for what is started right from here.
#[cfg(target_os = "linux")]
const STARTS_AGAIN: &str = "ENSCRIVE_STUDIO_STARTS_AGAIN";

/// In a Linux inside Windows (WSL) the browser is one of Windows, which Studio cannot see. It shows a number, and the person
/// types that into the terminal in which Studio runs. So Studio has to run there when no window opens.
#[cfg(target_os = "linux")]
fn is_inside_windows() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some_and(|name| !name.is_empty())
}

#[cfg(target_os = "linux")]
fn start_without_a_window(binary: &Path, args: &[String]) -> std::io::Result<i32> {
    eprintln!();
    let mut cmd = Command::new(binary);
    cmd.args(args).env_remove(STARTS_AGAIN);
    for screen in ["WAYLAND_DISPLAY", "DISPLAY"] {
        cmd.env_remove(screen);
    }
    cmd.status().map(|status| status.code().unwrap_or(1))
}

fn exec_child(binary: &Path, args: &[String], workdir: Option<&Path>, is_window: bool) -> i32 {
    let mut cmd = Command::new(binary);
    cmd.args(args);
    if let Some(dir) = workdir {
        cmd.current_dir(dir);
    }
    // Without a screen there is no window: then it runs here, until Ctrl+C, as it says itself.
    #[cfg(target_os = "linux")]
    let ended = {
        let starts_again = !is_window && is_inside_windows();
        if starts_again {
            cmd.env(STARTS_AGAIN, std::process::id().to_string());
        }
        let ended = has_gui_display()
            .then(|| super::outlive::start(&mut cmd, is_window))
            .flatten();
        match ended {
            Some(Ok(NO_WINDOW)) if starts_again => Some(start_without_a_window(binary, args)),
            // It runs here then, and nobody starts it again.
            None => {
                cmd.env_remove(STARTS_AGAIN);
                None
            }
            ended => ended,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let ended = {
        let _ = is_window;
        None
    };
    match ended.unwrap_or_else(|| cmd.status().map(|status| status.code().unwrap_or(1))) {
        Ok(code) => code,
        Err(err) => {
            eprintln!(
                "enscrive studio: failed to launch {}: {err}",
                binary.display()
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        studio: StudioArgs,
    }

    #[test]
    fn without_a_view_none_is_passed_on_and_default_url_is_local() {
        let parsed = Wrapper::try_parse_from(["studio"]).expect("parse default studio args");
        assert_eq!(parsed.studio.path, None);
        assert_eq!(parsed.studio.slice, None);
        assert_eq!(parsed.studio.lens, None);
        assert_eq!(parsed.studio.url, DEFAULT_STUDIO_URL);
        assert!(!parsed.studio.no_splash);

        let forwarded = build_canvas_studio_args(&parsed.studio);
        assert_eq!(forwarded, ["studio"]);
        assert_eq!(
            build_direct_studio_args(&parsed.studio),
            ["--mode", "server", "--api", DEFAULT_STUDIO_URL]
        );
        assert_eq!(
            studio_web_url(DEFAULT_STUDIO_URL, None, None),
            "http://127.0.0.1:4173/"
        );
    }

    #[test]
    fn parses_all_flags_and_slice_aliases() {
        let parsed = Wrapper::try_parse_from([
            "studio",
            "/tmp/workspace",
            "--slice",
            "code",
            "--lens",
            "api",
            "--url",
            "http://127.0.0.1:4199",
            "--no-splash",
        ])
        .expect("parse full studio args");
        assert_eq!(parsed.studio.path, Some(PathBuf::from("/tmp/workspace")));
        assert_eq!(parsed.studio.slice, Some(StudioSlice::Code));
        assert_eq!(parsed.studio.lens.as_deref(), Some("api"));
        assert_eq!(parsed.studio.url, "http://127.0.0.1:4199");
        assert!(parsed.studio.no_splash);

        let forwarded = build_canvas_studio_args(&parsed.studio);
        assert_eq!(
            forwarded,
            vec![
                "studio",
                "/tmp/workspace",
                "--slice",
                "code",
                "--lens",
                "api",
                "--bind",
                "127.0.0.1",
                "--port",
                "4199",
                "--no-splash",
            ]
        );

        let dev_alias =
            Wrapper::try_parse_from(["studio", "--slice", "dev"]).expect("parse dev alias");
        assert_eq!(dev_alias.studio.slice, Some(StudioSlice::Developer));

        let doc_alias = Wrapper::try_parse_from(["studio", "-s", "doc"]).expect("parse doc alias");
        assert_eq!(doc_alias.studio.slice, Some(StudioSlice::Docs));

        let canvas =
            Wrapper::try_parse_from(["studio", "--slice", "canvas"]).expect("parse canvas slice");
        assert_eq!(canvas.studio.slice, Some(StudioSlice::Canvas));

        assert!(Wrapper::try_parse_from(["studio", "--slice", "invalid"]).is_err());
    }

    #[test]
    fn launch_plan_prefers_canvas_wrapper_then_direct_studio_then_install_hint() {
        let args = Wrapper::try_parse_from(["studio", "--lens", "sql", "--no-splash"])
            .expect("parse")
            .studio;

        let canvas_plan = resolve_launch_plan(
            &args,
            Some(PathBuf::from("/usr/local/bin/enscrive-canvas")),
            Some(PathBuf::from("/usr/local/bin/enscrive-studio")),
            true,
        );
        assert_eq!(
            canvas_plan,
            StudioLaunchPlan::CanvasWrapper {
                binary: PathBuf::from("/usr/local/bin/enscrive-canvas"),
                args: vec![
                    "studio".into(),
                    "--slice".into(),
                    "developer".into(),
                    "--lens".into(),
                    "sql".into(),
                    "--no-splash".into(),
                ],
            }
        );

        let direct_plan = resolve_launch_plan(
            &args,
            None,
            Some(PathBuf::from("/usr/local/bin/enscrive-studio")),
            true,
        );
        assert_eq!(
            direct_plan,
            StudioLaunchPlan::DirectStudio {
                binary: PathBuf::from("/usr/local/bin/enscrive-studio"),
                args: vec![
                    "--mode".into(),
                    "server".into(),
                    "--api".into(),
                    DEFAULT_STUDIO_URL.into(),
                    "--slice".into(),
                    "developer".into(),
                    "--lens".into(),
                    "sql".into(),
                    "--no-splash".into(),
                ],
                workdir: None,
            }
        );

        let missing_plan = resolve_launch_plan(&args, None, None, true);
        assert_eq!(missing_plan, StudioLaunchPlan::NotInstalled);
        assert!(format_missing_studio_error().contains(SUITE_INSTALL_COMMAND));
    }

    #[test]
    fn remote_url_uses_direct_studio_or_headless_wasm_url() {
        let args = Wrapper::try_parse_from([
            "studio",
            "--url",
            "https://studio.enscrive.io/",
            "--lens",
            "api",
        ])
        .expect("parse remote url")
        .studio;

        assert_eq!(parse_local_http_bind_port(&args.url), None);
        assert_eq!(
            parse_local_http_bind_port("http://localhost:4173"),
            Some((IpAddr::V4(Ipv4Addr::LOCALHOST), 4173))
        );
        assert_eq!(
            parse_local_http_bind_port("http://[::1]:4180"),
            Some(("::1".parse().unwrap(), 4180))
        );

        let direct = resolve_launch_plan(
            &args,
            Some(PathBuf::from("/bin/enscrive-canvas")),
            Some(PathBuf::from("/bin/enscrive-studio")),
            true,
        );
        assert_eq!(
            direct,
            StudioLaunchPlan::DirectStudio {
                binary: PathBuf::from("/bin/enscrive-studio"),
                args: vec![
                    "--mode".into(),
                    "server".into(),
                    "--api".into(),
                    "https://studio.enscrive.io".into(),
                    "--slice".into(),
                    "developer".into(),
                    "--lens".into(),
                    "api".into(),
                ],
                workdir: None,
            }
        );

        let headless = resolve_launch_plan(
            &args,
            Some(PathBuf::from("/bin/enscrive-canvas")),
            Some(PathBuf::from("/bin/enscrive-studio")),
            false,
        );
        assert_eq!(
            headless,
            StudioLaunchPlan::RemoteWasmUrl {
                web_url: "https://studio.enscrive.io/developer/api".into(),
                reason: "no GUI display detected (WAYLAND_DISPLAY/DISPLAY unset)".into(),
            }
        );
    }

    #[test]
    fn gui_display_detection_handles_wayland_x11_and_empty() {
        assert!(!has_gui_display_in(None, None));
        assert!(!has_gui_display_in(Some("  "), Some("")));
        assert!(has_gui_display_in(Some("wayland-0"), None));
        assert!(has_gui_display_in(None, Some(":0")));
    }
}
