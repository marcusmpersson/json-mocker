use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use actix_web::{
    http::{header, Method, StatusCode},
    web, App, HttpRequest, HttpResponse, HttpServer, Responder,
};
use clap::Parser;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "mock-api-from-json-actix",
    version,
    about = "Serve mock API routes from a JSON config (Actix-web) with hot reload"
)]
struct Args {
    #[arg(short, long, default_value = "127.0.0.1:3000")]
    addr: String,
    #[arg(short, long, default_value = "config/example.json")]
    config: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RouteSpec {
    route: String,
    method: String,
    response: ResponseSpec,
}

#[derive(Debug, Clone, Deserialize)]
struct ResponseSpec {
    #[serde(default = "default_status")]
    status: u16,
    #[serde(flatten)]
    body: JsonMap<String, JsonValue>,
}

fn default_status() -> u16 {
    200
}

#[derive(Debug, Clone, Default)]
struct RouteTables {
    routes: HashMap<(Method, String), ResponseSpec>,
    methods_for_route: HashMap<String, HashSet<Method>>,
}

type SharedTables = web::Data<RwLock<RouteTables>>;

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG")
                .unwrap_or_else(|_| "info,mock-api-from-json-actix=info,actix_web=warn".into()),
        )
        .init();

    let args = Args::parse();

    let config_path = PathBuf::from(&args.config);
    if !config_path.exists() {
        error!(
            "Config file not found: {} (working dir: {:?})",
            config_path.display(),
            std::env::current_dir().ok()
        );
        std::process::exit(1);
    }
    let config_path_canon = canonicalize_lossy(&config_path);
    let watch_dir = config_path_canon
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let initial_tables = match load_routes_from_file(&config_path_canon) {
        Ok(t) => t,
        Err(e) => {
            error!("Failed to load initial config: {}", e);
            std::process::exit(1);
        }
    };

    let tables = SharedTables::new(RwLock::new(initial_tables));
    info!(
        "Loaded routes from {}",
        config_path_canon.to_string_lossy()
    );

    start_watcher(watch_dir.clone(), config_path_canon.clone(), tables.clone())
        .unwrap_or_else(|e| warn!("File watcher disabled (error: {})", e));

    info!("Serving on http://{}", &args.addr);

    HttpServer::new(move || {
        App::new()
            .app_data(tables.clone())
            .route("/", web::get().to(|| async { HttpResponse::Ok().body("OK") }))
            .default_service(web::to(dynamic_handler))
    })
        .bind(&args.addr)?
        .run()
        .await
}

async fn dynamic_handler(tables: SharedTables, req: HttpRequest) -> impl Responder {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let guard = tables.read().await;

    if let Some(resp) = guard.routes.get(&(method.clone(), path.clone())) {
        let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK);
        let body = JsonValue::Object(resp.body.clone());
        return HttpResponse::build(status).json(body);
    }

    if let Some(methods) = guard.methods_for_route.get(&path) {
        if !methods.is_empty() {
            let allow = methods
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let body = json!({
                "error": "Method Not Allowed",
                "allowed": allow
            });
            return HttpResponse::build(StatusCode::METHOD_NOT_ALLOWED)
                .insert_header((header::ALLOW, allow))
                .json(body);
        }
    }

    HttpResponse::NotFound().json(json!({
        "error": "Not Found",
        "path": path
    }))
}

fn load_routes_from_file(path: &Path) -> Result<RouteTables, String> {
    let config_text = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;

    let raw_value: JsonValue = serde_json::from_str(&config_text)
        .map_err(|e| format!("Failed to parse JSON: {}", e))?;

    let arr = raw_value.as_array().ok_or_else(|| {
        format!(
            "Config root must be an array. Example: [ {{...}}, {{...}} ] (file: {})",
            path.display()
        )
    })?;

    let mut routes: HashMap<(Method, String), ResponseSpec> = HashMap::new();
    let mut methods_for_route: HashMap<String, HashSet<Method>> = HashMap::new();

    for (i, v) in arr.iter().enumerate() {
        let spec: RouteSpec = serde_json::from_value(v.clone())
            .map_err(|e| format!("Invalid route spec at index {}: {}", i, e))?;

        let method = spec.method.parse::<Method>().map_err(|_| {
            format!(
                "Invalid HTTP method '{}' at index {} for route '{}'",
                spec.method, i, spec.route
            )
        })?;

        let key = (method.clone(), spec.route.clone());

        if routes.contains_key(&key) {
            warn!(
                "Duplicate route for {} {}. Overwriting previous definition.",
                method, spec.route
            );
        }

        methods_for_route
            .entry(spec.route.clone())
            .or_default()
            .insert(method.clone());

        routes.insert(key, spec.response);
    }

    Ok(RouteTables {
        routes,
        methods_for_route,
    })
}

fn start_watcher(
    watch_dir: PathBuf,
    target_file: PathBuf,
    tables: SharedTables,
) -> Result<(), String> {
    info!(
        "Watching '{}' for changes (target file: '{}')",
        watch_dir.display(),
        target_file.display()
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<notify::Result<Event>>();

    actix_web::rt::spawn(async move {
        let mut watcher = match RecommendedWatcher::new(
            move |res| {
                let _ = tx.send(res);
            },
            notify::Config::default(),
        ) {
            Ok(w) => w,
            Err(e) => {
                warn!("Failed to start file watcher: {}", e);
                return;
            }
        };

        if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
            warn!(
                "Failed to watch '{}': {}. Hot reload disabled.",
                watch_dir.display(),
                e
            );
            return;
        }

        let debounce = std::time::Duration::from_millis(150);
        let mut pending = false;
        let mut last_tick = tokio::time::Instant::now();

        loop {
            tokio::select! {
                Some(res) = rx.recv() => {
                    match res {
                        Ok(event) => {
                            if event_affects_target(&event, &target_file) {
                                pending = true;
                                last_tick = tokio::time::Instant::now();
                            }
                        }
                        Err(e) => warn!("Watcher error: {}", e),
                    }
                }
                _ = tokio::time::sleep(debounce), if pending => {
                    if last_tick.elapsed() >= debounce {
                        pending = false;
                        match load_routes_from_file(&target_file) {
                            Ok(new_tables) => {
                                let route_count = new_tables.routes.len();
                                {
                                    let mut guard = tables.write().await;
                                    *guard = new_tables;
                                }
                                info!("Reloaded config from {} ({} route(s))", target_file.display(), route_count);
                            }
                            Err(e) => {
                                warn!("Failed to reload config: {}", e);
                            }
                        }
                    }
                }
            }
        }
    });

    Ok(())
}

fn event_affects_target(event: &Event, target_file: &Path) -> bool {
    let relevant = matches!(
        event.kind,
        EventKind::Modify(_)
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Any
    );

    if !relevant {
        return false;
    }

    for p in &event.paths {
        if same_file_path(p, target_file) {
            return true;
        }
    }
    false
}

fn same_file_path(a: &Path, b: &Path) -> bool {
    let ac = canonicalize_lossy(a);
    let bc = canonicalize_lossy(b);
    ac == bc
}

fn canonicalize_lossy(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}