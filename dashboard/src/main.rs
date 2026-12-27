mod actions;
mod fleet;
mod machines;

use axum::{
    Json,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use laravel::{
    Application,
    config::{Env, session::Driver},
    crypt::{Cipher, Encrypter},
    inertia::{self, Page, props},
};
use std::{
    io::{self, Read},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::net::TcpListener;

struct Inertia;
impl inertia::Middleware for Inertia {
    fn root_view(&self, page: &inertia::RootPage<'_>) -> laravel::Result<laravel::view::Html> {
        page.view("dashboard::app").render()
    }
}

async fn dashboard() -> Page {
    // Cookies are shared between ports on loopback. Load all private data via the API.
    inertia::render(
        "Dashboard",
        props! {
            "fleet" => serde_json::json!({"jobs":[],"outcomes":[],"left_out":0}),
            "error" => serde_json::Value::Null,
            "project" => "",
            "writable" => false
        },
    )
}

struct Gate {
    host: String,
    entry: String,
    used: AtomicBool,
    cookie: String,
    api_token: String,
}

fn key() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl Gate {
    fn new(port: u16) -> io::Result<Self> {
        Ok(Self {
            host: format!("127.0.0.1:{port}"),
            entry: key()?,
            api_token: key()?,
            used: AtomicBool::new(false),
            cookie: format!("fabric_{port}={}", key()?),
        })
    }

    fn permits(&self, headers: &HeaderMap, path: &str) -> bool {
        if headers.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(&self.host) {
            return false;
        }
        if headers
            .get(header::ORIGIN)
            .is_some_and(|v| v != format!("http://{}", self.host).as_str())
        {
            return false;
        }
        if path == "/open" || path == "/open.js" {
            return true;
        }
        if headers
            .get("sec-fetch-site")
            .is_some_and(|v| v != "same-origin" && v != "none")
        {
            return false;
        }
        if path == "/session" {
            return headers.contains_key(header::ORIGIN);
        }
        if path.starts_with("/api/")
            && headers.get("x-fabric-token").and_then(|v| v.to_str().ok())
                != Some(self.api_token.as_str())
        {
            return false;
        }
        headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').any(|value| value.trim() == self.cookie))
    }

    fn allows_write(&self, headers: &HeaderMap, path: &str) -> bool {
        matches!(
            path,
            "/api/run"
                | "/api/plan"
                | "/api/accept"
                | "/api/preview"
                | "/api/verify"
                | "/api/invite"
                | "/api/remove"
                | "/api/cancel"
        ) && self.permits(headers, path)
            && headers.contains_key(header::ORIGIN)
            && headers.get("x-fabric-action").is_some_and(|v| v == "1")
            && headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    }

    fn accept(&self, token: &str) -> bool {
        token == self.entry && !self.used.swap(true, Ordering::AcqRel)
    }
}

async fn guard(State(gate): State<Arc<Gate>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let mut response = if !gate.permits(req.headers(), path) {
        (
            StatusCode::FORBIDDEN,
            "Open the private dashboard link printed in your terminal.",
        )
            .into_response()
    } else if req.method() == Method::POST
        && path != "/session"
        && !gate.allows_write(req.headers(), path)
    {
        StatusCode::FORBIDDEN.into_response()
    } else if req.method() != Method::GET && req.method() != Method::POST {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    } else {
        next.run(req).await
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(concat!(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; ",
            "object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        )),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}

fn asset(name: &str) -> Response {
    let (mime, content): (&str, &'static [u8]) = match name {
        "app.js" => ("text/javascript", include_bytes!("../public/app.js")),
        "app.css" => ("text/css", include_bytes!("../public/app.css")),
        "sans.woff2" => ("font/woff2", include_bytes!("../public/assets/sans.woff2")),
        "mono.woff2" => ("font/woff2", include_bytes!("../public/assets/mono.woff2")),
        "medium.woff2" => (
            "font/woff2",
            include_bytes!("../public/assets/medium.woff2"),
        ),
        "serif.woff2" => ("font/woff2", include_bytes!("../public/assets/serif.woff2")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, mime)], content).into_response()
}

#[derive(Clone)]
struct Project {
    root: PathBuf,
    binary: PathBuf,
}

impl Project {
    fn configured() -> io::Result<Option<Self>> {
        let Some(root) = std::env::var_os("FABRIC_PROJECT").map(PathBuf::from) else {
            return Ok(None);
        };
        let binary = std::env::var_os("FABRIC_BIN")
            .map(PathBuf::from)
            .unwrap_or_default();
        if !root.is_absolute() || !root.is_dir() || !binary.is_absolute() || !binary.is_file() {
            return Err(io::Error::other(
                "Set FABRIC_PROJECT and FABRIC_BIN to absolute directory and executable paths.",
            ));
        }
        Ok(Some(Self {
            root: root.canonicalize()?,
            binary: binary.canonicalize()?,
        }))
    }
}

async fn signin(State(session): State<Arc<Gate>>, token: String) -> Response {
    if !session.accept(&token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    (
        [(
            header::SET_COOKIE,
            format!("{}; HttpOnly; SameSite=Strict; Path=/", session.cookie),
        )],
        Json(serde_json::json!({"token":session.api_token})),
    )
        .into_response()
}

async fn batch_diff(Path(batch): Path<String>) -> Response {
    match fleet::diff(&batch).await {
        Some(doc) => Json(doc).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(
                serde_json::json!({"error":"Cannot verify this batch. Check fabric diff locally."}),
            ),
        )
            .into_response(),
    }
}

async fn write_action(
    State(project): State<Arc<Option<Project>>>,
    Path(action): Path<String>,
    body: Bytes,
) -> Response {
    let Some(project) = project.as_ref() else {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"This dashboard is read only."})),
        )
            .into_response();
    };
    let (status, result) = match machines::parse(&action, &body) {
        Some(control) => machines::execute(project, control).await,
        None => actions::execute(&action, &project.root, &project.binary, &body).await,
    };
    (status, Json(result)).into_response()
}

async fn open_page() -> Html<&'static str> {
    Html(
        "<!doctype html><meta charset=utf-8><title>Fabric</title><script type=module src=/open.js></script>",
    )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port = std::env::var("FABRIC_DASHBOARD_PORT")
        .unwrap_or_else(|_| "0".into())
        .parse::<u16>()?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let gate = Arc::new(Gate::new(listener.local_addr()?.port())?);
    let project = Arc::new(Project::configured()?);
    let app = Application::configure()
        .replace_env(Env::from_iter([("APP_BASE_PATH", "/__fabric_dashboard__")]))
        .with_env("APP_URL", format!("http://{}", gate.host))
        .with_config(|config, _| {
            config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
            config.session.driver = Driver::Memory;
        })
        .with_views(|views, _| {
            views.namespace("dashboard", laravel::embed!("resources/views"));
        })
        .with_routing(|routes, _| {
            routes.web(|route| {
                route.get("/", dashboard);
            });
        })
        .with_middleware(|middleware, _| {
            middleware.trust_hosts(["127.0.0.1"]);
            middleware.web(|web| {
                web.append(inertia::middleware(Inertia));
            });
        })
        .create();
    app.boot()
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let router = app
        .into_router()
        .route("/open", get(open_page))
        .route(
            "/open.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("open.js"),
                )
            }),
        )
        .route("/session", post(signin).with_state(gate.clone()))
        .route("/app.js", get(|| async { asset("app.js") }))
        .route("/app.css", get(|| async { asset("app.css") }))
        .route(
            "/assets/{name}",
            get(|Path(name): Path<String>| async move { asset(&name) }),
        )
        .route("/api/fleet", get(fleet::snapshot))
        .route("/api/machines", get(machines::list))
        .route("/api/machines/{node}", get(machines::detail))
        .route("/api/batches/{batch}/diff", get(batch_diff))
        .route("/api/{action}", post(write_action).with_state(project))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(middleware::from_fn_with_state(gate.clone(), guard));
    println!("http://{}/open#{}", gate.host, gate.entry);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_local_browser_can_exchange_once() {
        let gate = Gate::new(7300).unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7300"));
        assert!(gate.permits(&h, "/open"));
        assert!(!gate.permits(&h, "/api/fleet"));
        assert!(!gate.permits(&h, "/session"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:7300"),
        );
        assert!(gate.permits(&h, "/session"));
        assert!(!gate.accept("bad"));
        assert!(gate.accept(&gate.entry));
        assert!(!gate.accept(&gate.entry));
        h.insert(header::COOKIE, gate.cookie.parse().unwrap());
        assert!(!gate.permits(&h, "/api/fleet"));
        h.insert("x-fabric-token", gate.api_token.parse().unwrap());
        assert!(gate.permits(&h, "/api/fleet"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://other.example"),
        );
        assert!(!gate.permits(&h, "/api/fleet"));
        h.remove(header::ORIGIN);
        h.insert(header::HOST, HeaderValue::from_static("other.example"));
        assert!(!gate.permits(&h, "/"));
    }
}
