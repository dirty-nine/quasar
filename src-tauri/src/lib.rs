//! Squeeze desktop shell: Tauri 2 commands and events over
//! [`squeeze_service::Service`].
//!
//! Every command is a thin wrapper: it runs the service method on a blocking
//! thread (scans, backups and restores take long) and returns its result or
//! a `ServiceError { code, message }`. Service events are forwarded to the
//! window with `app.emit(name, payload)`; see [`EVENTS`].
//!
//! Argument keys are snake_case, like every DTO field (all commands use
//! `rename_all = "snake_case"`), e.g.
//! `invoke("start_run", { path, settings, backup: { type: "create" }, discard_resumable: false })`.

// Without tauri's `custom-protocol` feature the app is a *dev* build: it
// loads the UI from `devUrl` (none is configured here) instead of the embedded
// ui/dist, so it would talk to whatever serves that port. `cargo tauri build`
// enables the feature; a plain optimised `cargo build --release` would not,
// and must not produce something that looks shippable.
#[cfg(all(dev, not(debug_assertions)))]
compile_error!(
    "release builds must embed the UI: use `cargo tauri build`, or `cargo build --release --features custom-protocol`"
);

use squeeze_service::{
    display_path, BackupChoice, Comparison, Estimate, ResumeInfo, RestoreReport, RunStarted, ScanReport, UndoInfo, Service, ServiceConfig,
    ServiceError, StateInfo, TechniqueInfo,
};
use squeeze_core::Settings;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tauri_plugin_dialog::DialogExt;

/// Every command the UI can `invoke`.
pub const COMMANDS: &[&str] = &[
    "pick_folder",
    "pick_files",
    "select_files",
    "get_state",
    "scan_folder",
    "get_settings",
    "save_settings",
    "list_presets",
    "save_preset",
    "load_preset",
    "delete_preset",
    "list_techniques",
    "run_estimate",
    "start_run",
    "pause_run",
    "resume_run",
    "cancel_run",
    "undo_run",
    "find_undoable",
    "find_resumable",
    "resume_interrupted",
    "delete_backup",
    "default_folder",
    "thumbnails",
    "compare",
    "close_run",
    "activity",
];

/// Every event the UI can `listen` to (payload types in `squeeze_service::dto`).
pub const EVENTS: &[&str] = squeeze_service::EVENT_NAMES;

type CmdResult<T> = Result<T, ServiceError>;

/// Runs `f` off the async runtime's worker threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> CmdResult<T> + Send + 'static) -> CmdResult<T> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| ServiceError::new(squeeze_service::error::INTERNAL, format!("command failed: {e}")))?
}

fn svc(s: &State<'_, Service>) -> Service {
    s.inner().clone()
}

/// Native folder picker. `None` when the user cancels.
#[tauri::command(rename_all = "snake_case")]
async fn pick_folder<R: Runtime>(app: AppHandle<R>) -> CmdResult<Option<String>> {
    blocking(move || {
        Ok(app
            .dialog()
            .file()
            .set_title("Choose a folder to compress")
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|p| display_path(&p)))
    })
    .await
}

/// Native file picker for one or many photos and videos. Empty on cancel.
#[tauri::command(rename_all = "snake_case")]
async fn pick_files<R: Runtime>(app: AppHandle<R>) -> CmdResult<Vec<String>> {
    blocking(move || {
        Ok(app
            .dialog()
            .file()
            .set_title("Choose photos and videos to compress")
            .add_filter("Photos and videos", &["jpg", "jpeg", "png", "webp", "heic", "heif", "tif", "tiff", "bmp", "mp4", "mov", "m4v", "mkv", "avi", "webm"])
            .add_filter("All files", &["*"])
            .blocking_pick_files()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.into_path().ok())
            .map(|p| display_path(&p))
            .collect())
    })
    .await
}

#[tauri::command(rename_all = "snake_case")]
async fn select_files(service: State<'_, Service>, paths: Vec<String>) -> CmdResult<Option<String>> {
    let s = svc(&service);
    blocking(move || s.select(&paths)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn get_state(service: State<'_, Service>) -> CmdResult<StateInfo> {
    Ok(service.get_state())
}

#[tauri::command(rename_all = "snake_case")]
async fn scan_folder(service: State<'_, Service>, path: String, recursive: bool) -> CmdResult<ScanReport> {
    let s = svc(&service);
    blocking(move || s.scan_folder(&path, recursive)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn get_settings(service: State<'_, Service>) -> CmdResult<Settings> {
    Ok(service.get_settings())
}

#[tauri::command(rename_all = "snake_case")]
async fn save_settings(service: State<'_, Service>, settings: Settings) -> CmdResult<()> {
    let s = svc(&service);
    blocking(move || s.save_settings(&settings)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn list_presets(service: State<'_, Service>) -> CmdResult<Vec<String>> {
    Ok(service.list_presets())
}

#[tauri::command(rename_all = "snake_case")]
async fn save_preset(service: State<'_, Service>, name: String, settings: Settings) -> CmdResult<()> {
    let s = svc(&service);
    blocking(move || s.save_preset(&name, &settings)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn load_preset(service: State<'_, Service>, name: String) -> CmdResult<Settings> {
    let s = svc(&service);
    blocking(move || s.load_preset(&name)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn delete_preset(service: State<'_, Service>, name: String) -> CmdResult<()> {
    let s = svc(&service);
    blocking(move || s.delete_preset(&name)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn list_techniques(service: State<'_, Service>) -> CmdResult<Vec<TechniqueInfo>> {
    Ok(service.list_techniques())
}

#[tauri::command(rename_all = "snake_case")]
async fn run_estimate(service: State<'_, Service>, path: String, settings: Settings) -> CmdResult<Estimate> {
    let s = svc(&service);
    blocking(move || s.run_estimate(&path, &settings)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn start_run(
    service: State<'_, Service>,
    path: String,
    settings: Settings,
    backup: BackupChoice,
    discard_resumable: Option<bool>,
) -> CmdResult<RunStarted> {
    let s = svc(&service);
    blocking(move || s.start_run(&path, &settings, backup, discard_resumable.unwrap_or(false))).await
}

#[tauri::command(rename_all = "snake_case")]
async fn pause_run(service: State<'_, Service>) -> CmdResult<()> {
    service.pause_run()
}

#[tauri::command(rename_all = "snake_case")]
async fn resume_run(service: State<'_, Service>) -> CmdResult<()> {
    service.resume_run()
}

#[tauri::command(rename_all = "snake_case")]
async fn cancel_run(service: State<'_, Service>) -> CmdResult<()> {
    service.cancel_run()
}

#[tauri::command(rename_all = "snake_case")]
async fn undo_run(service: State<'_, Service>, path: Option<String>) -> CmdResult<RestoreReport> {
    let s = svc(&service);
    blocking(move || s.undo_run(path.as_deref())).await
}

#[tauri::command(rename_all = "snake_case")]
async fn find_undoable(service: State<'_, Service>, path: String) -> CmdResult<Option<UndoInfo>> {
    let s = svc(&service);
    blocking(move || s.find_undoable(&path)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn find_resumable(service: State<'_, Service>, path: String) -> CmdResult<Option<ResumeInfo>> {
    let s = svc(&service);
    blocking(move || s.find_resumable(&path)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn resume_interrupted(service: State<'_, Service>, path: String) -> CmdResult<RunStarted> {
    let s = svc(&service);
    blocking(move || s.resume_interrupted(&path)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn delete_backup(service: State<'_, Service>, path: Option<String>) -> CmdResult<()> {
    let s = svc(&service);
    blocking(move || s.delete_backup(path.as_deref())).await
}

/// The folder quasar offers first: the user's Pictures folder, else Documents, else home.
#[tauri::command(rename_all = "snake_case")]
async fn default_folder<R: Runtime>(app: AppHandle<R>) -> CmdResult<Option<String>> {
    let p = app.path();
    Ok(p.picture_dir().or_else(|_| p.document_dir()).or_else(|_| p.home_dir()).ok().map(|d| display_path(&d)))
}

#[tauri::command(rename_all = "snake_case")]
async fn thumbnails(service: State<'_, Service>, path: String, recursive: bool) -> CmdResult<Vec<String>> {
    let s = svc(&service);
    blocking(move || s.thumbnails(&path, recursive)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn compare(service: State<'_, Service>, path: String, n: u64, zoom: bool) -> CmdResult<Option<Comparison>> {
    let s = svc(&service);
    blocking(move || s.compare(&path, n, zoom)).await
}

#[tauri::command(rename_all = "snake_case")]
async fn close_run(service: State<'_, Service>, path: String) -> CmdResult<()> {
    let s = svc(&service);
    blocking(move || s.close_run(&path)).await
}

#[tauri::command]
fn activity(service: State<'_, Service>) -> Option<(&'static str, Option<u8>)> {
    service.activity()
}

/// The PC must not doze off in the middle of a run; a long video run is
/// easily left overnight. The screen may still turn off.
#[cfg(windows)]
fn stay_awake_while_working(service: Service) {
    use squeeze_service::Phase;
    use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
    // One thread of its own: Windows ties the request to the calling thread.
    std::thread::spawn(move || loop {
        let phase = service.get_state().phase;
        let busy = !phase.is_quiet() && phase != Phase::Paused;
        unsafe { SetThreadExecutionState(if busy { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
        std::thread::sleep(std::time::Duration::from_secs(5));
    });
}

/// The invoke handler with every command of [`COMMANDS`].
pub fn handler<R: Runtime>() -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        pick_folder,
        pick_files,
        select_files,
        get_state,
        scan_folder,
        get_settings,
        save_settings,
        list_presets,
        save_preset,
        load_preset,
        delete_preset,
        list_techniques,
        run_estimate,
        start_run,
        pause_run,
        resume_run,
        cancel_run,
        undo_run,
        find_undoable,
        find_resumable,
        resume_interrupted,
        delete_backup,
        default_folder,
        thumbnails,
        compare,
        close_run,
        activity,
    ]
}

/// A service whose events go to every window of `app`.
pub fn service_for<R: Runtime>(app: &AppHandle<R>, cfg: ServiceConfig) -> Service {
    let h = app.clone();
    Service::new(
        cfg,
        Arc::new(move |e| {
            let _ = h.emit(e.name(), &e);
        }),
    )
}

/// App data / config dirs from the OS; sidecars next to the executable,
/// where Tauri installs `externalBin` binaries.
fn config_for<R: Runtime>(app: &AppHandle<R>) -> Result<ServiceConfig, Box<dyn std::error::Error>> {
    let data = app.path().app_data_dir()?;
    let config = app.path().app_config_dir()?;
    std::fs::create_dir_all(&data)?;
    std::fs::create_dir_all(&config)?;
    let sidecars: Option<PathBuf> = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from));
    Ok(ServiceConfig::new(data, config, sidecars))
}

/// Starts the desktop app.
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let cfg = config_for(app.handle())?;
            let service = service_for(app.handle(), cfg);
            #[cfg(windows)]
            stay_awake_while_working(service.clone());
            app.manage(service);
            Ok(())
        })
        .invoke_handler(handler())
        // Closing mid-run saves the place by itself: the window goes at once,
        // the engine stops cleanly behind it, then the app exits.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let service = window.state::<Service>().inner().clone();
                if !service.get_state().phase.is_quiet() {
                    api.prevent_close();
                    let _ = window.hide();
                    let window = window.clone();
                    std::thread::spawn(move || {
                        service.wind_down();
                        let _ = window.destroy();
                    });
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running quasar");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::webview::InvokeRequest;

    type Window = tauri::WebviewWindow<MockRuntime>;

    fn app(dir: &std::path::Path) -> (tauri::App<MockRuntime>, Window) {
        let app = mock_builder().invoke_handler(handler()).build(mock_context(noop_assets())).unwrap();
        let svc = service_for(app.handle(), ServiceConfig::new(dir.join("data"), dir.join("config"), None));
        app.manage(svc);
        let w = tauri::WebviewWindowBuilder::new(&app, "main", Default::default()).build().unwrap();
        (app, w)
    }

    fn invoke(w: &Window, cmd: &str, body: serde_json::Value) -> Result<serde_json::Value, serde_json::Value> {
        let r = get_ipc_response(
            w,
            InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: if cfg!(windows) { "http://tauri.localhost" } else { "tauri://localhost" }.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        );
        r.map(|b| b.deserialize::<serde_json::Value>().unwrap())
    }

    fn tool_available(name: &str) -> bool {
        std::process::Command::new(name)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    /// A folder with one small real JPEG (made by ffmpeg); `None` (test
    /// skipped) when the tools the pipeline needs are missing.
    fn photo_folder(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        for t in ["ffmpeg", "exiftool"] {
            if !tool_available(t) {
                eprintln!("SKIPPED: required tool `{t}` not found on PATH");
                return None;
            }
        }
        let folder = dir.join("Photos");
        std::fs::create_dir_all(&folder).unwrap();
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=160x120", "-frames:v", "1", "-q:v", "2"])
            .arg(folder.join("a.jpg"))
            .status()
            .unwrap()
            .success();
        assert!(ok);
        Some(folder)
    }

    fn wait_phase(w: &Window, phase: &str) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while invoke(w, "get_state", serde_json::json!({})).unwrap()["phase"] != phase {
            assert!(std::time::Instant::now() < end, "phase {phase} not reached");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Through IPC: `confirmed:false` is refused and nothing starts; a
    /// confirmed opt-out starts without a zip.
    #[test]
    fn start_run_refuses_without_verified_backup_unless_opted_out() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(folder) = photo_folder(tmp.path()) else { return };
        let original = std::fs::read(folder.join("a.jpg")).unwrap();
        let (_app, w) = app(tmp.path());
        let settings = serde_json::to_value(Settings::default()).unwrap();
        let err = invoke(
            &w,
            "start_run",
            serde_json::json!({"path": folder, "settings": settings, "backup": {"type": "opt_out", "confirmed": false}}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "no_backup", "{err}");
        assert_eq!(invoke(&w, "get_state", serde_json::json!({})).unwrap()["phase"], "idle");
        assert_eq!(std::fs::read(folder.join("a.jpg")).unwrap(), original);

        let started = invoke(
            &w,
            "start_run",
            serde_json::json!({"path": folder, "settings": settings, "backup": {"type": "opt_out", "confirmed": true}, "discard_resumable": false}),
        )
        .unwrap();
        assert_eq!(started["backup_zip"], serde_json::Value::Null);
        assert_eq!(started["backup_opted_out"], true);
        wait_phase(&w, "finished");
    }

    /// Through IPC: a real opted-out run finishes, then undo is unavailable.
    #[test]
    fn undo_disabled_when_backup_opted_out() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(folder) = photo_folder(tmp.path()) else { return };
        let (_app, w) = app(tmp.path());
        let settings = serde_json::to_value(Settings::default()).unwrap();
        invoke(
            &w,
            "start_run",
            serde_json::json!({"path": folder, "settings": settings, "backup": {"type": "opt_out", "confirmed": true}}),
        )
        .unwrap();
        wait_phase(&w, "finished");
        let st = invoke(&w, "get_state", serde_json::json!({})).unwrap();
        assert_eq!(st["undo_available"], false);
        assert_eq!(st["last_run"]["undo_available"], false);
        let err = invoke(&w, "undo_run", serde_json::json!({})).unwrap_err();
        assert_eq!(err["code"], "undo_unavailable", "{err}");
        assert!(err["message"].as_str().unwrap().contains("without a backup"), "{err}");
    }

    #[test]
    fn bundled_sidecars_match_the_tools_core_runs() {
        let text = include_str!("../tauri.sidecars.conf.json");
        let v: serde_json::Value = serde_json::from_str(text).unwrap();
        let mut bundled: Vec<String> = v["bundle"]["externalBin"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b.as_str().unwrap().strip_prefix("binaries/").expect("binaries/ prefix").to_string())
            .collect();
        bundled.sort();
        // pngquant and gifsicle are only published as unverifiable downloads, so they are not bundled:
        // without them lossy PNG falls back to lossless oxipng and GIFs are left as they are.
        const NOT_BUNDLED: &[&str] = &["pngquant", "gifsicle"];
        let mut wanted: Vec<String> =
            squeeze_core::tool::ALL_TOOLS.iter().filter(|t| !NOT_BUNDLED.contains(t)).map(|s| s.to_string()).collect();
        wanted.sort();
        assert_eq!(bundled, wanted, "tauri.sidecars.conf.json must list squeeze_core::tool::ALL_TOOLS minus NOT_BUNDLED");
        let readme = include_str!("../binaries/README.md");
        for t in squeeze_core::tool::ALL_TOOLS.iter().filter(|t| !NOT_BUNDLED.contains(t)) {
            assert!(readme.contains(&format!("\n{t}-x86_64-pc-windows-msvc.exe")), "README misses {t}");
        }
        assert!(!readme.contains("dwebp"));
    }

    #[test]
    fn command_and_event_lists_are_stable() {
        assert_eq!(COMMANDS.len(), 27);
        assert_eq!(
            EVENTS,
            &["estimate_progress", "backup_progress", "progress", "file_done", "run_state", "run_finished", "undo_progress"]
        );
    }

    // ------------------------------------------------------------ packaging

    fn json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    /// The installer packages the real (non-mock) UI from ui/dist, and the
    /// config opens no network surface.
    #[test]
    fn packaging_config_builds_the_real_ui_without_network_surface() {
        let conf = json(include_str!("../tauri.conf.json"));
        let build = &conf["build"];
        assert_eq!(build["beforeBuildCommand"], "node ui/build.js");
        assert_eq!(build["frontendDist"], "../ui/dist");
        assert!(build.get("devUrl").is_none(), "no dev server: the app always loads ui/dist");
        let sec = &conf["app"]["security"];
        // CSP: only the app itself and Tauri's IPC.
        let csp = sec["csp"].as_str().unwrap();
        assert_eq!(csp_violations(csp, None), Vec::<String>::new(), "csp: {csp}");
        assert_eq!(conf["plugins"], serde_json::json!({}), "no plugin is configured");
        let bundle = &conf["bundle"];
        assert_eq!(bundle["createUpdaterArtifacts"], false);
        assert_eq!(bundle["targets"], serde_json::json!(["nsis"]));
        assert_eq!(bundle["windows"]["nsis"]["installMode"], "currentUser");

        let cap = json(include_str!("../capabilities/main.json"));
        assert_eq!(
            cap["permissions"],
            serde_json::json!([
                "core:default",
                "core:window:allow-start-dragging",
                "core:window:allow-internal-toggle-maximize",
                "core:window:allow-minimize",
                "core:window:allow-toggle-maximize",
                "core:window:allow-is-maximized",
                "core:window:allow-close"
            ]),
            "capability stays minimal: core plus the app's own window buttons"
        );
        let side = json(include_str!("../tauri.sidecars.conf.json"));
        assert!(side.get("app").is_none() && side.get("plugins").is_none());
    }

    /// The sources a CSP may name, per directive, and nothing else: no
    /// scheme wildcard (`https:`, `http:`, `ws:` ...), no bare or wildcard
    /// host, no `*`, no `'unsafe-eval'`. `dev_port`: the devCsp may also
    /// name the local Vite dev server on that port. Same rules as
    /// scripts/verify-no-network.sh.
    fn csp_violations(csp: &str, dev_port: Option<&str>) -> Vec<String> {
        let mut bad = Vec::new();
        for directive in csp.split(';').map(str::trim).filter(|d| !d.is_empty()) {
            let mut words = directive.split_whitespace();
            let name = words.next().unwrap();
            for src in words {
                let ok = match src {
                    "'self'" => true,
                    "'unsafe-inline'" => name == "style-src",
                    "data:" => name == "img-src",
                    "ipc:" | "http://ipc.localhost" => name == "connect-src",
                    s => match dev_port {
                        Some(p) if s == format!("http://localhost:{p}") => true,
                        Some(p) if s == format!("ws://localhost:{p}") => name == "connect-src",
                        _ => false,
                    },
                };
                if !ok {
                    bad.push(format!("{name} {src}"));
                }
            }
        }
        bad
    }

    #[test]
    fn csp_check_rejects_anything_beyond_self_and_ipc() {
        let good = "default-src 'self'; connect-src ipc: http://ipc.localhost; img-src 'self' data:; style-src 'self' 'unsafe-inline'";
        assert!(csp_violations(good, None).is_empty());
        for (csp, why) in [
            ("default-src 'self' https:", "scheme wildcard"),
            ("connect-src http:", "scheme wildcard"),
            ("connect-src wss:", "scheme wildcard"),
            ("img-src *", "star"),
            ("img-src example.com", "bare host"),
            ("img-src *.example.com", "wildcard host"),
            ("connect-src https://example.com", "remote URL"),
            ("connect-src http://localhost:5173", "dev server in production"),
            ("script-src 'self' 'unsafe-inline'", "inline script"),
            ("script-src 'self' 'unsafe-eval'", "eval"),
            ("connect-src data:", "data: outside img-src"),
            ("img-src blob:", "blob:"),
            ("default-src ipc:", "ipc: outside connect-src"),
        ] {
            assert!(!csp_violations(csp, None).is_empty(), "{why} must be rejected: {csp}");
        }
        let dev = "default-src 'self' http://localhost:5173; connect-src ipc: http://ipc.localhost ws://localhost:5173 http://localhost:5173";
        assert!(csp_violations(dev, Some("5173")).is_empty());
        assert!(!csp_violations(dev, Some("1420")).is_empty(), "other port");
        assert!(!csp_violations("img-src ws://localhost:5173", Some("5173")).is_empty());
        assert!(!csp_violations("default-src http://localhost:5174", Some("5173")).is_empty());
    }

    /// scripts/sidecars.lock.json provides exactly the bundled tools, and a
    /// package is either pinned (64 hex digits) or clearly marked unverified.
    #[test]
    fn sidecar_lock_covers_every_tool_and_marks_unverified_hashes() {
        let lock = json(include_str!("../../scripts/sidecars.lock.json"));
        assert_eq!(lock["target"], "x86_64-pc-windows-msvc");
        let mut provided: Vec<String> = Vec::new();
        for p in lock["packages"].as_array().unwrap() {
            provided.extend(p["provides"].as_object().unwrap().keys().cloned());
            let id = &p["id"];
            let status = p["status"].as_str().unwrap();
            let how = p["verification"].as_str().unwrap_or_else(|| panic!("{id}: no 'verification'"));
            assert!(p["verified_how"].as_str().is_some_and(|s| !s.is_empty()), "{id}: no 'verified_how'");
            let on = p["verified_on"].as_str();
            match p["sha256"].as_str() {
                Some(h) => {
                    assert!(h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()), "{id}: bad sha256");
                    assert!(status.starts_with("VERIFIED"), "{id}: {status}");
                    // A hash is pinned only from bytes actually downloaded.
                    assert_eq!(how, "downloaded", "{id}: a pinned hash needs verification=downloaded");
                    let on = on.unwrap_or_else(|| panic!("{id}: pinned without verified_on"));
                    assert!(
                        on.len() == 10 && on.as_bytes()[4] == b'-' && on.as_bytes()[7] == b'-',
                        "{id}: verified_on {on} is not YYYY-MM-DD"
                    );
                    assert!(p["url"].as_str().is_some_and(|u| u.starts_with("https://")), "{id}: url");
                }
                None if p["url"].is_null() => {
                    assert!(status.starts_with("LOCAL-BUILD"), "{id}: {status}");
                    assert_eq!(how, "local-build", "{id}");
                }
                None => {
                    assert!(status.starts_with("UNVERIFIED"), "{id}: {status}");
                    assert_eq!(how, "url-not-verifiable", "{id}: unpinned download must say so");
                    assert!(on.is_none(), "{id}: verified_on without a pinned hash");
                }
            }
        }
        provided.sort();
        let mut wanted: Vec<String> = squeeze_core::tool::ALL_TOOLS.iter().map(|s| s.to_string()).collect();
        wanted.sort();
        assert_eq!(provided, wanted);
        let ps1 = include_str!("../../scripts/fetch-sidecars.ps1");
        for t in squeeze_core::tool::ALL_TOOLS {
            assert!(ps1.contains(&format!("'{t}'")), "fetch-sidecars.ps1 $AllTools misses {t}");
        }
    }

    /// The app's own dependency tree for Windows (and this host) contains no
    /// HTTP/WebSocket/TLS client and no update plugin; tokio has no "net".
    /// reqwest/hyper are in Cargo.lock only for tauri's Android/iOS targets.
    /// (scripts/verify-no-network.sh runs the same check plus CSP and UI.)
    #[test]
    fn desktop_dependency_tree_has_no_network_client() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let denied = [
            "reqwest", "hyper", "hyper-util", "h2", "h3", "quinn", "ureq", "curl", "curl-sys", "isahc", "surf", "attohttpc",
            "tungstenite", "tokio-tungstenite", "rustls", "native-tls", "openssl", "openssl-sys", "tauri-plugin-http",
            "tauri-plugin-updater", "tauri-plugin-upload", "tauri-plugin-websocket", "tauri-plugin-shell", "tauri-plugin-opener",
        ];
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        for target in ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"] {
            let out = std::process::Command::new(&cargo)
                .args(["tree", "-q", "--offline", "--manifest-path", manifest, "-p", "squeeze-app", "--target", target])
                .args(["-e", "normal,build", "--prefix", "none"])
                .output();
            let Ok(out) = out else {
                eprintln!("SKIPPED: cargo not runnable");
                return;
            };
            assert!(out.status.success(), "cargo tree failed: {}", String::from_utf8_lossy(&out.stderr));
            let tree = String::from_utf8_lossy(&out.stdout);
            let names: std::collections::BTreeSet<&str> = tree.lines().filter_map(|l| l.split(" v").next()).collect();
            assert!(names.contains("tauri") && names.contains("squeeze-core"), "unexpected tree output");
            let hits: Vec<&&str> = denied.iter().filter(|d| names.contains(**d)).collect();
            assert!(hits.is_empty(), "network-capable crates in the {target} build: {hits:?}");
        }
        let feats = std::process::Command::new(&cargo)
            .args(["tree", "-q", "--offline", "--manifest-path", manifest, "-p", "squeeze-app"])
            .args(["--target", "x86_64-pc-windows-msvc", "-e", "features", "-i", "tokio"])
            .output()
            .unwrap();
        assert!(feats.status.success());
        assert!(!String::from_utf8_lossy(&feats.stdout).contains("tokio feature \"net\""), "tokio built with net");
    }
}
