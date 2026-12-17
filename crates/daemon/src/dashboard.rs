//! Dashboard: web UI + API v1 on 127.0.0.1.
//!
//! Security (§14.3): bound to 127.0.0.1 only; exact Host check (DNS
//! rebinding); a per-start random token exchanged for an HttpOnly SameSite=
//! Strict cookie; state-changing requests need a matching Origin and a JSON
//! content type; strict CSP and no framing. No shell or code execution.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use phpev_core::api::{self, *};
use phpev_core::config::Config;
use phpev_core::net::Http;
use phpev_core::{config, doctor, mariadb, ops, php, release_info, shim, sites, update, version};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::http_util::{full, internal, percent_decode, query_param, text, Body, ChannelBody};
use crate::i18n::tr;
use crate::jobs::Jobs;
use crate::log::log_warn;
use crate::logs;
use crate::Daemon;
use phpev_core::launch;

const COOKIE: &str = "phpev_session";
/// Largest JSON body the API accepts (a full php.ini is about 75 KB).
const MAX_BODY: usize = 256 * 1024;

pub struct Dashboard {
    daemon: Arc<Daemon>,
    port: u16,
    token: String,
    jobs: Jobs,
}

/// 256-bit random token, hex.
pub fn new_token() -> io::Result<String> {
    use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
    let mut buf = [0u8; 32];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(io::Error::other(format!("BCryptGenRandom failed (0x{status:08X})")));
    }
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Binds 127.0.0.1:`port` and serves the dashboard. Returns the login URL.
pub async fn listen(daemon: Arc<Daemon>, port: u16, token: String) -> io::Result<String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let url = format!("http://127.0.0.1:{port}/login?token={token}");
    let dashboard = Arc::new(Dashboard {
        daemon,
        port,
        token,
        jobs: Jobs::default(),
    });
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let dashboard = dashboard.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let dashboard = dashboard.clone();
                    async move { Ok::<_, Infallible>(secured(handle(&dashboard, req).await)) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(url)
}

/// Security headers on every response.
fn secured(mut res: Response<Body>) -> Response<Body> {
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    res
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Dashboard {
    fn host_ok(&self, req: &Request<Incoming>) -> bool {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        host == format!("127.0.0.1:{}", self.port) || host == format!("localhost:{}", self.port)
    }

    fn origin_ok(&self, req: &Request<Incoming>) -> bool {
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        origin == format!("http://127.0.0.1:{}", self.port) || origin == format!("http://localhost:{}", self.port)
    }

    fn authenticated(&self, req: &Request<Incoming>) -> bool {
        req.headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|c| c.trim().split_once('='))
            .any(|(k, v)| k == COOKIE && constant_eq(v, &self.token))
    }
}

async fn handle(d: &Dashboard, req: Request<Incoming>) -> Response<Body> {
    if !d.host_ok(&req) {
        return text(StatusCode::MISDIRECTED_REQUEST, "wrong Host");
    }
    let path = req.uri().path().to_owned();

    if path == "/login" && req.method() == Method::GET {
        let query = req.uri().query().unwrap_or("");
        let token = query.split('&').find_map(|kv| kv.strip_prefix("token="));
        // Optional landing page (`to=sites`), letters only: no open redirect.
        let to = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("to="))
            .filter(|p| !p.is_empty() && p.len() <= 32 && p.bytes().all(|b| b.is_ascii_lowercase()));
        let location = to.map_or_else(|| "/".to_owned(), |p| format!("/#/{p}"));
        if !token.is_some_and(|t| constant_eq(t, &d.token)) {
            return text(
                StatusCode::UNAUTHORIZED,
                "Invalid or expired link. Run `phpev dashboard` again.",
            );
        }
        // Exchange the token for a cookie and drop it from the address bar.
        return Response::builder()
            .status(StatusCode::SEE_OTHER)
            .header(header::LOCATION, location)
            .header(
                header::SET_COOKIE,
                format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", d.token),
            )
            .body(full(Bytes::new()))
            .unwrap_or_else(|_| internal());
    }
    if !d.authenticated(&req) {
        return text(
            StatusCode::UNAUTHORIZED,
            "Not signed in. Open the dashboard with `phpev dashboard`.",
        );
    }
    if req.method() != Method::GET {
        if !d.origin_ok(&req) {
            return text(StatusCode::FORBIDDEN, "cross-origin request refused");
        }
        let json = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        if !json {
            return text(StatusCode::UNSUPPORTED_MEDIA_TYPE, "application/json required");
        }
    }

    if let Some(api_path) = path.strip_prefix(api::PREFIX) {
        let api_path = api_path.to_owned();
        return match route(d, req, &api_path).await {
            Ok(res) => res,
            Err(e) => error_response(e),
        };
    }
    asset(&path)
}

// ---------------------------------------------------------------- assets

/// The table build.rs generates from `dashboard/`.
pub(crate) mod assets {
    include!(concat!(env!("OUT_DIR"), "/dashboard_assets.rs"));
}

/// Embedded UI files (no CDN, served from memory).
fn asset(path: &str) -> Response<Body> {
    let Some((body, mime)) = assets::lookup(path) else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(full(Bytes::from_static(body)))
        .unwrap_or_else(|_| internal())
}

// ---------------------------------------------------------------- API

struct ApiError(StatusCode, String);

impl From<io::Error> for ApiError {
    fn from(e: io::Error) -> Self {
        let status = match e.kind() {
            io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => StatusCode::BAD_REQUEST,
            io::ErrorKind::AlreadyExists | io::ErrorKind::AddrInUse => StatusCode::CONFLICT,
            io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError(status, e.to_string())
    }
}

fn error_response(e: ApiError) -> Response<Body> {
    json(e.0, &ErrorBody { error: e.1 })
}

fn json<T: Serialize>(status: StatusCode, value: &T) -> Response<Body> {
    match serde_json::to_vec(value) {
        Ok(bytes) => Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(full(bytes))
            .unwrap_or_else(|_| internal()),
        Err(_) => internal(),
    }
}

fn ok<T: Serialize>(value: &T) -> Result<Response<Body>, ApiError> {
    Ok(json(StatusCode::OK, value))
}

fn message(msg: impl Into<String>) -> Result<Response<Body>, ApiError> {
    ok(&Message { message: msg.into() })
}

async fn body<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, ApiError> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e.to_string()))?
        .to_bytes();
    if bytes.len() > MAX_BODY {
        return Err(ApiError(StatusCode::PAYLOAD_TOO_LARGE, "request body too large".into()));
    }
    serde_json::from_slice(&bytes).map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("bad JSON: {e}")))
}

/// Runs blocking work (file system, registry, UAC/trust dialogs) off the runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> io::Result<T> + Send + 'static) -> Result<T, ApiError> {
    Ok(tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??)
}

async fn route(d: &Dashboard, req: Request<Incoming>, path: &str) -> Result<Response<Body>, ApiError> {
    // Segments come percent-encoded (`database%3AMAIN`, a site name with a space).
    let segs: Vec<String> = path.trim_matches('/').split('/').map(percent_decode).collect();
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let method = req.method().clone();
    let layout = d.daemon.layout.clone();

    match (method, segs.as_slice()) {
        (Method::GET, ["overview"]) => {
            let status = d.daemon.status().await;
            let l = layout.clone();
            let checks = blocking(move || {
                let config = Config::load(&l.config_file())?;
                Ok(doctor::run(&l, &config).0)
            })
            .await?;
            ok(&Overview {
                version: env!("CARGO_PKG_VERSION").into(),
                status,
                checks,
            })
        }

        // ---- sites
        (Method::GET, ["sites"]) => {
            let activity = d.daemon.metrics.host_activity(600, 30);
            let with_databases = query_param(req.uri(), "databases").as_deref() == Some("1");
            let l = layout.clone();
            let mut list = blocking(move || site_list(&l, with_databases)).await?;
            for site in &mut list {
                // Metrics key requests by host, lower case and without the port.
                let host = site
                    .url
                    .split("://")
                    .nth(1)
                    .unwrap_or("")
                    .split([':', '/'])
                    .next()
                    .unwrap_or("");
                if let Some((total, trend)) = activity.get(&host.to_ascii_lowercase()) {
                    site.requests_10m = *total;
                    site.requests_trend = trend.clone();
                }
            }
            ok(&list)
        }
        (Method::POST, ["sites"]) => {
            let r: LinkRequest = body(req).await?;
            let l = layout.clone();
            let linked = blocking(move || {
                let dir = PathBuf::from(&r.path);
                ops::link_site(&l, &dir, r.name.as_deref(), r.php)
            })
            .await?;
            sync_hosts_if_needed(&layout).await;
            message(tr("msg.linked", &[("name", &linked.name)]))
        }
        (Method::POST, ["sites", "pick-folder"]) => {
            let path =
                blocking(|| crate::folderpick::pick_folder(&tr("pick.project", &[]), crate::appwindow::window()))
                    .await?;
            ok(&PickedFolder { path })
        }
        (Method::GET, ["sites", name]) => {
            let status = d.daemon.status().await;
            let (l, n) = (layout.clone(), name.to_string());
            ok(&blocking(move || {
                let site = site_info(&l, &ops::find_site(&l, &n)?)?;
                crate::site_page::detail(&l, site, &status.php_pools, status.mariadb.as_ref())
            })
            .await?)
        }
        (Method::GET, ["sites", name, "database"]) => {
            let connection = query_param(req.uri(), "name").unwrap_or_default();
            let db = d.daemon.status().await.mariadb;
            let (l, n) = (layout.clone(), name.to_string());
            ok(&blocking(move || {
                let site = ops::find_site(&l, &n)?;
                crate::site_page::database(&l, &site, &connection, db.as_ref())
            })
            .await?)
        }
        (Method::GET, ["sites", name, "databases", "available"]) => {
            let db = d.daemon.status().await.mariadb;
            let (l, n) = (layout.clone(), name.to_string());
            ok(&blocking(move || {
                let site = ops::find_site(&l, &n)?;
                crate::site_page::available_databases(&l, &site, db.as_ref())
            })
            .await?)
        }
        (Method::POST, ["sites", name, "databases"]) => {
            let r: AddSiteDatabaseRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let (l, n) = (layout.clone(), name.to_string());
            let added = blocking(move || {
                let site = ops::find_site(&l, &n)?;
                let wanted = r.database.trim().to_ascii_lowercase();
                if !mariadb::database_exists(&l, &server.version, server.port, &wanted)? {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("database `{wanted}` does not exist"),
                    ));
                }
                if crate::site_page::local_database(&l, &site, &wanted).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("`{wanted}` already belongs to this site"),
                    ));
                }
                ops::add_site_database(&l, &n, &wanted)
            })
            .await?;
            message(tr("msg.site_database_added", &[("name", &added)]))
        }
        (Method::DELETE, ["sites", name, "databases", db]) => {
            let (l, n, db) = (layout.clone(), name.to_string(), db.to_string());
            let wanted = db.clone();
            blocking(move || {
                let site = ops::find_site(&l, &n)?;
                // Only a database the site has can be taken off it.
                let kept = crate::site_page::local_database(&l, &site, &wanted)?;
                ops::remove_site_database(&l, &n, &kept)
            })
            .await?;
            message(tr("msg.site_database_removed", &[("name", &db)]))
        }
        (Method::POST, ["sites", _name, "database", "import", "pick"]) => pick_sql_file().await,
        (Method::POST, ["sites", name, "database", "import"]) => {
            let r: DbImportRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let (l, n, wanted) = (layout.clone(), name.to_string(), r.name.clone());
            start_import(d, &layout, server, r, move || {
                crate::site_page::local_database(&l, &ops::find_site(&l, &n)?, &wanted)
            })
            .await
        }
        (Method::POST, ["sites", name, "database", "export"]) => {
            let r: DbExportRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let (l, n) = (layout.clone(), name.to_string());
            start_export(d, &layout, server, move || {
                crate::site_page::local_database(&l, &ops::find_site(&l, &n)?, &r.name)
            })
            .await
        }
        (Method::DELETE, ["sites", name]) => {
            let (l, n) = (layout.clone(), name.to_string());
            match blocking(move || ops::unlink_site(&l, &n)).await? {
                Some(s) => {
                    sync_hosts_if_needed(&layout).await;
                    message(tr("msg.unlinked", &[("name", &s.name)]))
                }
                None => Err(ApiError(StatusCode::NOT_FOUND, format!("no site named `{name}`"))),
            }
        }
        (Method::PUT, ["sites", name, "secure"]) => {
            let r: SecureRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            // Turning HTTPS on may show the Windows "trust this CA" dialog.
            blocking(move || ops::set_site_secure(&l, &n, r.secure, &mut ops::Quiet)).await?;
            if r.secure {
                d.daemon.start_https().await?;
            }
            sync_hosts_if_needed(&layout).await;
            let key = if r.secure { "msg.https_on" } else { "msg.https_off" };
            message(tr(key, &[("name", &name)]))
        }
        (Method::PUT, ["sites", name, "name"]) => {
            let r: RenameSiteRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            let kept = blocking(move || ops::rename_site(&l, &n, &r.name)).await?;
            // Another TLD needs the new name in the hosts file; HTTPS gets its certificate on the first request.
            sync_hosts_if_needed(&layout).await;
            ok(&SiteRenamed {
                message: tr("msg.site_renamed", &[("name", &kept)]),
                name: kept,
            })
        }
        (Method::PUT, ["sites", name, "docroot"]) => {
            let r: DocrootRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || ops::set_site_docroot(&l, &n, r.docroot.as_deref())).await?;
            message(tr("msg.site_docroot", &[("name", &name)]))
        }
        (Method::PUT, ["sites", name, "php"]) => {
            let r: PhpPinRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || ops::set_site_php(&l, &n, r.version)).await?;
            message(tr("msg.site_php", &[("name", &name)]))
        }
        (Method::PUT, ["sites", name, "composer"]) => {
            let r: ComposerPinRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            let wanted = r.version.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
            let installed = phpev_core::composer::installed(&layout.composer_dir());
            let missing = wanted
                .as_deref()
                .filter(|w| version::best_match(w, installed.iter().map(String::as_str)).is_none());
            let Some(w) = missing.map(str::to_owned) else {
                blocking(move || ops::set_site_composer(&l, &n, wanted)).await?;
                return ok(&FixResult {
                    message: Some(tr("msg.site_composer", &[("name", &name)])),
                    job: None,
                });
            };
            // Not installed yet: download it, then pick it.
            let (l2, n2, w2) = (layout.clone(), name.to_string(), w.clone());
            blocking(move || ops::check_site_composer(&l2, &n2, &w2)).await?;
            let job = d.jobs.start(format!("Install Composer {w} for {name}"), move |rep| {
                let v = ops::install_composer(&Http::new()?, &l, Some(&w), rep)?;
                ops::set_site_composer(&l, &n, Some(w))?;
                Ok(format!("{n} now runs Composer {v}"))
            });
            ok(&FixResult {
                message: None,
                job: Some(job),
            })
        }
        (Method::GET, ["composer", "available"]) => {
            let l = layout.clone();
            ok(&blocking(move || {
                let installed = phpev_core::composer::installed(&l.composer_dir());
                Ok(
                    phpev_core::composer::lines(&phpev_core::composer::released(&Http::new()?)?)
                        .into_iter()
                        .map(|v| AvailableComposer {
                            line: phpev_core::composer::line_of(&v),
                            min_php: phpev_core::composer::min_php(&v).to_owned(),
                            installed: installed.contains(&v),
                            version: v,
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .await?)
        }
        (Method::GET, ["composer"]) => {
            let l = layout.clone();
            ok(&blocking(move || composer_info(&l)).await?)
        }
        (Method::POST, ["composer", "install"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let job = d.jobs.start(format!("Install Composer {}", r.version), move |rep| {
                let v = ops::install_composer(&Http::new()?, &l, Some(&r.version), rep)?;
                Ok(format!("Composer {v} installed"))
            });
            ok(&JobStarted { job })
        }
        (Method::PUT, ["composer", "default"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let found = blocking(move || ops::set_default_composer(&l, &r.version)).await?;
            message(tr("msg.composer_default", &[("version", &found)]))
        }
        (Method::DELETE, ["composer", v]) => {
            let (l, v2) = (layout.clone(), v.to_string());
            blocking(move || ops::remove_composer(&l, &v2)).await?;
            message(tr("msg.composer_removed", &[("version", v)]))
        }
        (Method::GET, ["editors"]) => {
            let l = layout.clone();
            ok(&blocking(move || {
                let chosen = Config::load(&l.config_file())?.ui.editor;
                let found = phpev_core::editors::installed();
                Ok(EditorsInfo {
                    chosen: chosen.filter(|c| found.iter().any(|e| &e.id == c)),
                    editors: found
                        .into_iter()
                        .map(|e| EditorChoice { id: e.id, name: e.name })
                        .collect(),
                    supported: phpev_core::editors::supported().into_iter().map(String::from).collect(),
                })
            })
            .await?)
        }
        (Method::POST, ["sites", name, "fix", check]) => fix_check(d, &layout, name, check).await,
        (Method::POST, ["sites", name, "open"]) => {
            let r: OpenRequest = body(req).await?;
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || {
                let site = ops::find_site(&l, &n)?;
                let before = crate::foreground::windows();
                match r.target {
                    OpenTarget::Browser => return launch::open_url(&site_url(&l, &site)?),
                    OpenTarget::Folder => launch::open_folder(&site.path)?,
                    OpenTarget::Terminal => launch::open_terminal(&site.path)?,
                    OpenTarget::Editor => {
                        let wanted = match r.editor.clone() {
                            Some(id) => Some(id),
                            None => Config::load(&l.config_file())?.ui.editor,
                        };
                        let editor = phpev_core::editors::installed()
                            .into_iter()
                            .find(|e| Some(&e.id) == wanted.as_ref())
                            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "choose an editor"))?;
                        if r.editor.is_some() {
                            config::update(&l.config_file(), |c| c.ui.editor = Some(editor.id.clone()))?;
                        }
                        phpev_core::editors::open(&editor, &site.path)?;
                    }
                }
                // Explorer reuses a window already showing the folder (titled with its name).
                let folder = site.path.file_name().map(|n| n.to_string_lossy().into_owned());
                crate::foreground::raise_new_window(before, folder.filter(|_| r.target == OpenTarget::Folder));
                Ok(())
            })
            .await?;
            message("opened")
        }

        // ---- PHP
        (Method::GET, ["php"]) => {
            let pools = d.daemon.pools.status().await;
            let l = layout.clone();
            ok(&blocking(move || {
                let config = Config::load(&l.config_file())?;
                let installed = php::installed(&l);
                let default_version = config
                    .php
                    .as_deref()
                    .and_then(|w| version::best_match(w, installed.iter().map(String::as_str)))
                    .map(str::to_owned);
                Ok(PhpInfo {
                    default: config.php.clone(),
                    installed: installed
                        .iter()
                        .map(|v| {
                            let pool = pools.iter().find(|p| &p.version == v);
                            Ok(PhpVersionInfo {
                                version: v.clone(),
                                default: default_version.as_deref() == Some(v.as_str()),
                                workers: pool.map_or(0, |p| p.workers.len()),
                                workers_memory_kb: pool
                                    .map_or(0, |p| p.workers.iter().filter_map(|w| w.memory_kb).sum()),
                                pinned_by: ops::sites_pinned_to(&l, v)?,
                            })
                        })
                        .collect::<io::Result<_>>()?,
                })
            })
            .await?)
        }
        (Method::GET, ["php", "available"]) => {
            let l = layout.clone();
            ok(&blocking(move || {
                let installed = php::installed(&l);
                Ok(php::available(&Http::new()?)?
                    .into_iter()
                    .map(|r| AvailablePhp {
                        installed: installed.contains(&r.version),
                        archived: r.archived,
                        line: r.line,
                        version: r.version,
                    })
                    .collect::<Vec<_>>())
            })
            .await?)
        }
        (Method::POST, ["php", "install"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let job = d.jobs.start(format!("Install PHP {}", r.version), move |rep| {
                let v = ops::install_php(&Http::new()?, &l, &r.version, rep)?;
                Ok(format!("PHP {v} installed"))
            });
            ok(&JobStarted { job })
        }
        (Method::POST, ["php", "add"]) => {
            let r: PathRequest = body(req).await?;
            let l = layout.clone();
            let job = d.jobs.start("Add PHP from a folder".to_owned(), move |rep| {
                let v = ops::add_php(&Http::new()?, &l, Path::new(r.path.trim()), rep)?;
                Ok(format!("PHP {v} added"))
            });
            ok(&JobStarted { job })
        }
        (Method::POST, ["php", "pick-folder"]) => {
            let path =
                blocking(|| crate::folderpick::pick_folder(&tr("pick.php", &[]), crate::appwindow::window())).await?;
            ok(&PickedFolder { path })
        }
        (Method::PUT, ["php", "default"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let found = blocking(move || ops::set_default_php(&l, &r.version)).await?;
            message(tr("msg.default_php", &[("version", &found)]))
        }
        (Method::GET, ["php", v, "extensions"]) => {
            let (l, v) = (layout.clone(), v.to_string());
            ok(&blocking(move || ops::extensions(&l, &v)).await?)
        }
        (Method::PUT, ["php", v, "extensions", ext]) => {
            let r: ExtensionRequest = body(req).await?;
            let (l, v2, e) = (layout.clone(), v.to_string(), ext.to_string());
            blocking(move || ops::set_extension(&l, &v2, &e, r.enabled)).await?;
            // Workers loaded the old php.ini; the pool restarts on the next request.
            d.daemon.pools.stop_version(v).await;
            let key = if r.enabled { "msg.ext_on" } else { "msg.ext_off" };
            message(tr(key, &[("ext", &ext), ("version", &v)]))
        }
        (Method::GET, ["php", v, "ini"]) => {
            let (l, v) = (layout.clone(), v.to_string());
            let (text, stamp) = blocking(move || ops::read_php_ini(&l, &v)).await?;
            ok(&IniFile { text, stamp })
        }
        (Method::PUT, ["php", v, "ini"]) => {
            let r: IniFile = body(req).await?;
            let (l, v2) = (layout.clone(), v.to_string());
            blocking(move || ops::save_php_ini(&l, &v2, &r.text, &r.stamp)).await?;
            // Workers loaded the old php.ini; the pool restarts on the next request.
            d.daemon.pools.stop_version(v).await;
            message(tr("msg.php_ini_saved", &[("version", v)]))
        }
        (Method::DELETE, ["php", v]) => {
            let (l, v2) = (layout.clone(), v.to_string());
            blocking(move || ops::check_remove_php(&l, &v2)).await?;
            // Running php-cgi workers keep the files in use.
            d.daemon.pools.stop_version(v).await;
            let (l, v2) = (layout.clone(), v.to_string());
            blocking(move || ops::remove_php(&l, &v2, &mut ops::Quiet)).await?;
            message(tr("msg.php_removed", &[("version", &v)]))
        }
        (Method::POST, ["php", v, "restart"]) => {
            let n = d.daemon.pools.stop_version(v).await;
            message(tr("msg.workers_stopped", &[("count", &n), ("version", v)]))
        }

        // ---- MariaDB
        (Method::GET, ["mariadb"]) => {
            let running = d.daemon.status().await.mariadb;
            let l = layout.clone();
            ok(&blocking(move || {
                let config = Config::load(&l.config_file())?;
                let installed = mariadb::installed(&l);
                Ok(MariaDbInfo {
                    releases: installed
                        .iter()
                        .filter_map(|v| release_info::load(&mariadb::version_dir(&l, v)))
                        .collect(),
                    installed,
                    data_dir: config
                        .mariadb
                        .as_deref()
                        .map(|m| mariadb::data_dir(&l, m).display().to_string()),
                    active: config.mariadb,
                    port: config.ports.mariadb,
                    running,
                })
            })
            .await?)
        }
        (Method::GET, ["mariadb", "available"]) => {
            let l = layout.clone();
            ok(&blocking(move || {
                let installed = mariadb::installed(&l);
                let today = phpev_core::clock::today();
                Ok(mariadb::majors(&Http::new()?)?
                    .into_iter()
                    .map(|m| AvailableMariaDb {
                        installed: installed.iter().any(|v| mariadb::major_of(v) == m.release_id),
                        lts: m.is_lts(),
                        eol_passed: m.is_eol(&today),
                        eol: m.release_eol_date.clone(),
                        major: m.release_id,
                    })
                    .collect::<Vec<_>>())
            })
            .await?)
        }
        (Method::POST, ["mariadb", "install"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let job = d.jobs.start(format!("Install MariaDB {}", r.version), move |rep| {
                let v = ops::install_mariadb(&Http::new()?, &l, &r.version, rep)?;
                Ok(format!("MariaDB {v} installed"))
            });
            ok(&JobStarted { job })
        }
        (Method::DELETE, ["mariadb", v]) => {
            let r: RemoveMariaDbRequest = body(req).await?;
            let (l, v2) = (layout.clone(), v.to_string());
            let removed = blocking(move || ops::remove_mariadb(&l, &v2, r.delete_data, &mut ops::Quiet)).await?;
            message(tr("msg.mariadb_removed", &[("version", &removed)]))
        }
        (Method::GET, ["mariadb", major, "ini"]) => {
            let (l, m) = (layout.clone(), major.to_string());
            let (text, stamp) = blocking(move || ops::read_my_ini(&l, &m)).await?;
            ok(&IniFile { text, stamp })
        }
        (Method::PUT, ["mariadb", major, "ini"]) => {
            let r: IniFile = body(req).await?;
            let (l, m) = (layout.clone(), major.to_string());
            let existed = blocking(move || ops::save_my_ini(&l, &m, &r.text, &r.stamp)).await?;
            let running = d.daemon.status().await.mariadb;
            if !running.is_some_and(|s| mariadb::major_of(&s.version) == *major) {
                return message(tr("msg.my_ini_saved", &[("major", major)]));
            }
            // The server reads my.ini only at start. One that does not start with
            // the new file gets the previous one back.
            d.daemon.db_stop().await?;
            if let Err(e) = d.daemon.db_start().await {
                let (l, m) = (layout.clone(), major.to_string());
                blocking(move || ops::restore_my_ini(&l, &m, existed)).await?;
                let restarted = d.daemon.db_start().await;
                let errors = mariadb_errors(&layout, major);
                let mut text = tr("msg.my_ini_rejected", &[("major", major)]);
                text.push_str(&format!("\n{}", if errors.is_empty() { e.to_string() } else { errors }));
                if let Err(e) = restarted {
                    text.push_str(&format!("\n{e}"));
                }
                return Err(ApiError(StatusCode::BAD_REQUEST, text));
            }
            message(tr("msg.my_ini_restarted", &[("major", major)]))
        }
        (Method::GET, ["mariadb", major, "databases"]) => {
            let running = d.daemon.status().await.mariadb;
            let (l, m) = (layout.clone(), major.to_string());
            ok(&blocking(move || {
                if !mariadb::installed(&l).iter().any(|v| mariadb::major_of(v) == m) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("MariaDB {m} is not installed"),
                    ));
                }
                // Only the running server can be asked; the others are read from their folders.
                let server = running.filter(|s| mariadb::major_of(&s.version) == m);
                let (found, users) = match &server {
                    Some(s) => (mariadb::databases(&l, &s.version, s.port)?, ops::database_users(&l)?),
                    None => (mariadb::databases_on_disk(&l, &m), Default::default()),
                };
                Ok(DatabaseList {
                    running: server.is_some(),
                    databases: found
                        .into_iter()
                        .map(|db| DatabaseEntry {
                            used_by: users.get(&db.name.to_ascii_lowercase()).cloned().unwrap_or_default(),
                            name: db.name,
                            tables: db.tables,
                            bytes: db.bytes,
                        })
                        .collect(),
                })
            })
            .await?)
        }
        (Method::POST, ["mariadb", "databases", "import", "pick"]) => pick_sql_file().await,
        (Method::POST, ["mariadb", "databases", "import"]) => {
            let r: DbImportRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let (l, s, wanted) = (layout.clone(), server.clone(), r.name.clone());
            start_import(d, &layout, server, r, move || {
                mariadb::user_database(&l, &s.version, s.port, &wanted)
            })
            .await
        }
        (Method::POST, ["mariadb", "databases", "export"]) => {
            let r: DbExportRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let (l, s) = (layout.clone(), server.clone());
            start_export(d, &layout, server, move || {
                mariadb::user_database(&l, &s.version, s.port, &r.name)
            })
            .await
        }
        (Method::POST, ["mariadb", "databases"]) => {
            let r: CreateDatabaseRequest = body(req).await?;
            let server = running_mariadb(d).await?;
            let l = layout.clone();
            let name = blocking(move || mariadb::create_database(&l, &server.version, server.port, &r.name)).await?;
            message(tr("msg.database_created", &[("name", &name)]))
        }
        (Method::POST, ["mariadb", "databases", name, "terminal"]) => {
            let server = running_mariadb(d).await?;
            if !mariadb::is_safe_db_name(name) {
                return Err(ApiError(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported database name `{name}`"),
                ));
            }
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || {
                let exe = mariadb::version_dir(&l, &server.version).join(r"bin\mariadb.exe");
                let port = format!("--port={}", server.port);
                let before = crate::foreground::windows();
                launch::open_console(
                    &format!("MariaDB {n}"),
                    &exe,
                    &[
                        "--no-defaults",
                        "--user=root",
                        "--host=127.0.0.1",
                        &port,
                        "--default-character-set=utf8mb4",
                        &n,
                    ],
                )?;
                crate::foreground::raise_new_window(before, None);
                Ok(())
            })
            .await?;
            message("opened")
        }
        (Method::POST, ["mariadb", "databases", name, "empty"]) => {
            let server = running_mariadb(d).await?;
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || mariadb::empty_database(&l, &server.version, server.port, &n)).await?;
            message(tr("msg.database_emptied", &[("name", &name)]))
        }
        (Method::DELETE, ["mariadb", "databases", name]) => {
            let server = running_mariadb(d).await?;
            let (l, n) = (layout.clone(), name.to_string());
            blocking(move || mariadb::drop_database(&l, &server.version, server.port, &n)).await?;
            message(tr("msg.database_dropped", &[("name", &name)]))
        }
        (Method::POST, ["mariadb", "start"]) => {
            let msg = d.daemon.db_start().await?;
            d.daemon.remember_db(true);
            message(msg)
        }
        (Method::POST, ["mariadb", "restart"]) => {
            let Some(server) = d.daemon.status().await.mariadb else {
                return Err(ApiError(StatusCode::CONFLICT, tr("msg.mariadb_not_running", &[])));
            };
            d.daemon.db_stop().await?;
            d.daemon.db_start().await?;
            d.daemon.remember_db(true);
            message(tr("msg.mariadb_restarted", &[("version", &server.version)]))
        }
        (Method::POST, ["mariadb", "stop"]) => {
            let msg = d.daemon.db_stop().await?;
            d.daemon.remember_db(false);
            message(msg)
        }
        (Method::PUT, ["mariadb", "active"]) => {
            let r: VersionRequest = body(req).await?;
            let l = layout.clone();
            let wanted = r.version.clone();
            let (_, _previous) = blocking(move || ops::set_active_mariadb(&l, &wanted)).await?;
            message(d.daemon.db_use(&mariadb::major_of(&r.version)).await?)
        }

        // The window has its own Edge profile: links open in the user's browser instead.
        (Method::POST, ["open-url"]) => {
            let r: UrlRequest = body(req).await?;
            launch::open_url(&r.url)?;
            message("opened")
        }
        (Method::GET, ["ui"]) => {
            let config = Config::load(&layout.config_file())?;
            ok(&UiInfo {
                theme: config.ui.theme.unwrap_or_else(|| "system".into()),
                language: crate::i18n::current().into(),
            })
        }

        // ---- update check
        (Method::GET, ["update"]) => {
            let l = layout.clone();
            ok(&blocking(move || Ok(update_info(&l))).await?)
        }
        (Method::POST, ["update", "skip"]) => {
            let l = layout.clone();
            blocking(move || update::modify(&l, |u| u.skipped = u.latest.clone())).await?;
            message(tr("msg.update_skipped", &[]))
        }
        // "Check now" in Settings: asks GitHub at once, whatever the time of the last check.
        (Method::POST, ["update", "check"]) => {
            let l = layout.clone();
            let state = blocking(move || update::check(&l)).await?;
            match state.latest.filter(|v| update::is_newer(v, update::CURRENT)) {
                Some(v) => message(tr("msg.update_available", &[("version", &v)])),
                None => message(tr("msg.update_latest", &[("version", &update::CURRENT)])),
            }
        }

        // ---- settings
        (Method::GET, ["settings"]) => {
            let l = layout.clone();
            ok(&blocking(move || crate::settings::info(&l)).await?)
        }
        (Method::GET, ["settings", "storage"]) => {
            let l = layout.clone();
            ok(&blocking(move || Ok(crate::settings::storage(&l))).await?)
        }
        (Method::POST, ["settings", "storage", id, "clean"]) => {
            let (l, id) = (layout.clone(), id.to_string());
            let freed = blocking(move || crate::settings::clean(&l, &id)).await?;
            message(tr(
                "msg.freed",
                &[("size", &format!("{:.1} MB", freed as f64 / 1_048_576.0))],
            ))
        }
        (Method::PUT, ["settings", "general"]) => {
            let r: GeneralSettings = body(req).await?;
            let check = r.check_updates == Some(true);
            let l = layout.clone();
            blocking(move || crate::settings::set_general(&l, &r)).await?;
            if check {
                crate::updates::check_soon(&layout);
            }
            message(tr("msg.saved", &[]))
        }
        (Method::PUT, ["settings", "ports"]) => {
            let wanted: config::Ports = body(req).await?;
            let l = layout.clone();
            let changed = blocking(move || {
                let current = Config::load(&l.config_file())?.ports;
                crate::settings::check_ports(&current, &wanted)?;
                if current == wanted {
                    return Ok(false);
                }
                config::update(&l.config_file(), |c| c.ports = wanted)?;
                Ok(true)
            })
            .await?;
            if !changed {
                return ok(&SettingsApplied {
                    message: tr("msg.nothing_changed", &[]),
                    restarting: false,
                });
            }
            d.daemon.restart()?;
            ok(&SettingsApplied {
                message: tr("msg.ports_saved", &[]),
                restarting: true,
            })
        }
        (Method::PUT, ["settings", "tld"]) => {
            let r: TldRequest = body(req).await?;
            let l = layout.clone();
            // May show the UAC prompt (hosts file) and the CA trust dialog.
            let change = blocking(move || ops::set_tld(&l, &r.tld, &mut ops::Quiet)).await?;
            let mut text = tr("msg.tld_set", &[("tld", &change.new)]);
            if let Some(e) = &change.hosts_error {
                text = tr("msg.tld_hosts_failed", &[("tld", &change.new), ("error", e)]);
            }
            if change.old != change.new && change.https_in_use {
                // HTTPS certificates are issued for the old names.
                d.daemon.restart()?;
                return ok(&SettingsApplied {
                    message: format!("{text} {}", tr("msg.tld_restart", &[])),
                    restarting: true,
                });
            }
            d.daemon.router.lock().unwrap_or_else(|e| e.into_inner()).tld = change.new;
            ok(&SettingsApplied {
                message: text,
                restarting: false,
            })
        }
        (Method::PUT, ["settings", "php-workers"]) => {
            let r: PhpWorkersRequest = body(req).await?;
            let l = layout.clone();
            let n = blocking(move || crate::settings::set_php_workers(&l, r.workers)).await?;
            // From the next request on; busy workers finish, extra idle ones stop later.
            d.daemon.pools.set_max(n.into());
            message(tr("msg.saved", &[]))
        }
        (Method::POST, ["settings", "hosts"]) => {
            let l = layout.clone();
            let n = blocking(move || {
                let config = Config::load(&l.config_file())?;
                ops::write_hosts(&config, ops::needs_hosts(&config))
            })
            .await?;
            message(tr("msg.hosts_updated", &[("count", &n)]))
        }
        (Method::POST, ["settings", "defender"]) => {
            let l = layout.clone();
            blocking(move || crate::settings::defender_exclude_home(&l)).await?;
            message(tr("msg.defender_done", &[]))
        }
        (Method::POST, ["settings", "open-home"]) => {
            let l = layout.clone();
            blocking(move || {
                let before = crate::foreground::windows();
                launch::open_folder(l.root())?;
                let name = l.root().file_name().map(|n| n.to_string_lossy().into_owned());
                crate::foreground::raise_new_window(before, name);
                Ok(())
            })
            .await?;
            message("opened")
        }

        // ---- performance (M9)
        // Held open by every dashboard page: when it drops, PHPev has stopped
        // and the page closes its window (tray "Exit", `phpev stop`).
        (Method::GET, ["events"]) => Ok(events_stream()),
        // The sidebar's power menu (the page asks first). Restart opens the dashboard again.
        (Method::POST, ["daemon", "restart"]) => {
            d.daemon.restart()?;
            message(tr("msg.restarting", &[]))
        }
        (Method::POST, ["daemon", "stop"]) => {
            d.daemon.stop_soon();
            message(tr("msg.stopping", &[]))
        }

        (Method::GET, ["metrics", "requests"]) => {
            let uri = req.uri();
            let window = query_param(uri, "window")
                .and_then(|w| w.parse().ok())
                .unwrap_or(60u32)
                .clamp(10, 600);
            let host = query_param(uri, "host").filter(|h| !h.is_empty());
            let include_static = query_param(uri, "static").as_deref() == Some("1");
            ok(&d.daemon.metrics.stats(window, host.as_deref(), include_static))
        }
        (Method::GET, ["metrics", "recent"]) => {
            let uri = req.uri();
            let limit = query_param(uri, "limit")
                .and_then(|n| n.parse().ok())
                .unwrap_or(200usize)
                .clamp(1, crate::metrics::CAPACITY);
            let host = query_param(uri, "host").filter(|h| !h.is_empty());
            let include_static = query_param(uri, "static").as_deref() == Some("1");
            ok(&d.daemon.metrics.recent(host.as_deref(), include_static, limit))
        }
        (Method::GET, ["metrics", "stream"]) => {
            let host = query_param(req.uri(), "host").filter(|h| !h.is_empty());
            let include_static = query_param(req.uri(), "static").as_deref() == Some("1");
            let window = query_param(req.uri(), "window")
                .and_then(|w| w.parse().ok())
                .unwrap_or(60u32)
                .clamp(10, 600);
            Ok(metrics_stream(d.daemon.clone(), host, include_static, window))
        }

        // ---- logs (M9)
        (Method::GET, ["logs"]) => {
            let l = layout.clone();
            ok(&blocking(move || logs::sources(&l)).await?)
        }
        (Method::GET, ["logs", "stream"]) => {
            let source = query_param(req.uri(), "source").unwrap_or_default();
            let lines = query_param(req.uri(), "lines")
                .and_then(|n| n.parse().ok())
                .unwrap_or(200usize)
                .min(2000);
            let l = layout.clone();
            let path = blocking(move || logs::resolve(&l, &source)).await?;
            Ok(log_stream(path, lines))
        }

        // ---- jobs
        (Method::POST, ["jobs", id, "cancel"]) => {
            let job = find_job(d, id)?;
            if d.jobs.cancel(job.snapshot().id) {
                message(tr("msg.cancelling", &[]))
            } else {
                Err(ApiError(
                    StatusCode::CONFLICT,
                    "this job cannot be cancelled now".into(),
                ))
            }
        }
        (Method::GET, ["jobs", id]) => {
            let job = find_job(d, id)?;
            ok(&job.snapshot())
        }
        (Method::GET, ["jobs", id, "stream"]) => job_stream(find_job(d, id)?),

        _ => Err(ApiError(StatusCode::NOT_FOUND, format!("no API route {path}"))),
    }
}

/// `POST /sites/<name>/fix/<check>`: what the site page's Fix buttons do.
async fn fix_check(
    d: &Dashboard,
    layout: &phpev_core::layout::Layout,
    name: &str,
    check: &str,
) -> Result<Response<Body>, ApiError> {
    let (l, n) = (layout.clone(), name.to_string());
    let (dir, resolved) = blocking(move || crate::site_fix::site(&l, &n)).await?;
    let done = |message: String| {
        ok(&FixResult {
            message: Some(message),
            job: None,
        })
    };
    match check {
        "dependencies" | "env" | "app_key" => {
            let l = layout.clone();
            let check = check.to_owned();
            let title = match check.as_str() {
                "dependencies" => format!("composer install in {name}"),
                _ => format!("Application key for {name}"),
            };
            let job = d
                .jobs
                .start_cancellable(title, move |rep, cancel| match check.as_str() {
                    "dependencies" => crate::site_fix::composer_install(&l, &dir, &resolved, rep, cancel),
                    other => crate::site_fix::app_key(&dir, &resolved, other == "env", rep, cancel),
                });
            ok(&FixResult {
                message: None,
                job: Some(job),
            })
        }
        "extensions" => {
            let (l, version) = (layout.clone(), resolved.version.clone());
            let (enabled, unavailable) =
                blocking(move || crate::site_fix::enable_extensions(&l, &dir, &version)).await?;
            if !enabled.is_empty() {
                // Workers loaded the old php.ini; the pool restarts on the next request.
                d.daemon.pools.stop_version(&resolved.version).await;
            }
            match (enabled.is_empty(), unavailable.is_empty()) {
                (false, true) => done(format!("Turned on {}", enabled.join(", "))),
                (false, false) => done(format!(
                    "Turned on {}; not part of this PHP build: {}",
                    enabled.join(", "),
                    unavailable.join(", ")
                )),
                (true, false) => Err(ApiError(
                    StatusCode::CONFLICT,
                    format!("Not part of this PHP build (PECL): {}", unavailable.join(", ")),
                )),
                (true, true) => done("Every required extension is already on".into()),
            }
        }
        "mariadb" => {
            let msg = d.daemon.db_start().await?;
            d.daemon.remember_db(true);
            done(msg)
        }
        "defender" => {
            let l = layout.clone();
            blocking(move || crate::site_fix::defender(&l, &dir)).await?;
            done("Excluded from Defender scans".into())
        }
        db if db == "database" || db.starts_with("database:") => {
            let connection = db.strip_prefix("database:").unwrap_or("").to_owned();
            let server = running_mariadb(d).await?;
            let l = layout.clone();
            let created = blocking(move || {
                let name = crate::site_page::connection_database(&l, &dir, &connection)?;
                phpev_core::mariadb::exec_sql(
                    &l,
                    &server.version,
                    server.port,
                    &format!("CREATE DATABASE IF NOT EXISTS `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"),
                )?;
                Ok(name)
            })
            .await?;
            done(format!("Created database {created}"))
        }
        other => Err(ApiError(StatusCode::NOT_FOUND, format!("nothing to fix for `{other}`"))),
    }
}

/// Asks for the `.sql` file to import (a native dialog); an empty path means it was cancelled.
async fn pick_sql_file() -> Result<Response<Body>, ApiError> {
    let path = blocking(|| {
        crate::folderpick::pick_file(
            "Choose the .sql file to import",
            crate::appwindow::window(),
            "SQL dump (*.sql)",
            "*.sql",
        )
    })
    .await?;
    ok(&PickedFolder { path })
}

/// Starts the job that runs the `.sql` file of `r` into the database `resolve` names
/// (it also decides which databases may be imported into).
async fn start_import(
    d: &Dashboard,
    layout: &phpev_core::layout::Layout,
    server: phpev_core::ipc::Service,
    r: DbImportRequest,
    resolve: impl FnOnce() -> io::Result<String> + Send + 'static,
) -> Result<Response<Body>, ApiError> {
    let file = PathBuf::from(&r.path);
    let db = blocking(move || {
        if !file.is_file() || file.extension().is_none_or(|e| !e.eq_ignore_ascii_case("sql")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "choose a .sql file"));
        }
        resolve()
    })
    .await?;
    let l = layout.clone();
    let label = PathBuf::from(&r.path)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let job = d
        .jobs
        .start_cancellable(format!("Import into {db}"), move |rep, cancel| {
            rep.info(&format!("{} into `{db}`", r.path));
            if r.empty_first {
                rep.info(&format!("emptying `{db}` first"));
            }
            phpev_core::dbdump::import(
                &l,
                &server.version,
                server.port,
                &db,
                Path::new(&r.path),
                r.empty_first,
                &mut |done, total| rep.progress(&label, done, total),
                cancel,
            )?;
            Ok(format!("Imported {label} into {db}"))
        });
    ok(&JobStarted { job })
}

/// Asks where to save, then starts the job that exports the database `resolve` names.
/// No job when the dialog was cancelled.
async fn start_export(
    d: &Dashboard,
    layout: &phpev_core::layout::Layout,
    server: phpev_core::ipc::Service,
    resolve: impl FnOnce() -> io::Result<String> + Send + 'static,
) -> Result<Response<Body>, ApiError> {
    let picked = blocking(move || {
        let db = resolve()?;
        let proposed = format!("{db}-{}.sql", phpev_core::clock::today());
        let path = crate::folderpick::save_file(
            "Export the database to",
            crate::appwindow::window(),
            "SQL dump (*.sql)",
            "*.sql",
            &proposed,
        )?;
        Ok(path.map(|p| (db, p)))
    })
    .await?;
    let Some((db, path)) = picked else {
        return ok(&MaybeJob { job: None });
    };
    let l = layout.clone();
    let job = d.jobs.start_cancellable(format!("Export {db}"), move |rep, cancel| {
        rep.info(&format!("`{db}` to {path}"));
        let size = phpev_core::dbdump::export(
            &l,
            &server.version,
            server.port,
            &db,
            Path::new(&path),
            &mut |done, _| rep.progress(&db, done, None),
            cancel,
        )?;
        Ok(format!("Exported {db} ({:.1} MB) to {path}", size as f64 / 1_048_576.0))
    });
    ok(&MaybeJob { job: Some(job) })
}

/// The MariaDB server the daemon runs, or a clear error when it is stopped.
async fn running_mariadb(d: &Dashboard) -> Result<phpev_core::ipc::Service, ApiError> {
    d.daemon.status().await.mariadb.ok_or_else(|| {
        ApiError(
            StatusCode::CONFLICT,
            "MariaDB is not running; start it on the Services page".into(),
        )
    })
}

fn find_job(d: &Dashboard, id: &str) -> Result<Arc<crate::jobs::Job>, ApiError> {
    id.parse()
        .ok()
        .and_then(|id| d.jobs.get(id))
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such job".into()))
}

/// Server-sent events: the job's state on every change until it finishes.
fn job_stream(job: Arc<crate::jobs::Job>) -> Result<Response<Body>, ApiError> {
    let (tx, rx) = mpsc::channel::<Bytes>(16);
    let mut changes = job.subscribe();
    tokio::spawn(async move {
        loop {
            let info = job.snapshot();
            let done = info.status != JobStatus::Running;
            let Ok(data) = serde_json::to_string(&info) else { return };
            if tx.send(Bytes::from(format!("data: {data}\n\n"))).await.is_err() || done {
                return;
            }
            // Wake on a change, or every 15 s to keep the connection alive.
            match tokio::time::timeout(Duration::from_secs(15), changes.changed()).await {
                Ok(Ok(())) | Err(_) => {}
                Ok(Err(_)) => return,
            }
        }
    });
    Ok(sse(rx))
}

/// Sends nothing but a keep-alive comment every 15 s; its end is the event.
fn events_stream() -> Response<Body> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        // The first comment makes the browser report the stream as open.
        while tx.send(Bytes::from_static(b": ok\n\n")).await.is_ok() {
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
    });
    sse(rx)
}

fn sse(rx: mpsc::Receiver<Bytes>) -> Response<Body> {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(ChannelBody(rx).boxed())
        .unwrap_or_else(|_| internal())
}

fn event<T: Serialize>(value: &T) -> Option<Bytes> {
    serde_json::to_string(value)
        .ok()
        .map(|json| Bytes::from(format!("data: {json}\n\n")))
}

/// Live performance: request stats and per-process CPU/RAM every second, only
/// while a client is connected (§14.4).
fn metrics_stream(daemon: Arc<Daemon>, host: Option<String>, include_static: bool, window: u32) -> Response<Body> {
    let (tx, rx) = mpsc::channel::<Bytes>(4);
    tokio::spawn(async move {
        let mut cpu = CpuSampler::default();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let requests = daemon.metrics.stats(window, host.as_deref(), include_static);
            let processes = cpu.sample(&daemon).await;
            let Some(ev) = event(&LiveMetrics { requests, processes }) else {
                return;
            };
            if tx.send(ev).await.is_err() {
                return; // client went away
            }
        }
    });
    sse(rx)
}

/// CPU share per process from the change in its CPU time between samples.
#[derive(Default)]
struct CpuSampler {
    previous: HashMap<u32, (u64, Instant)>,
}

impl CpuSampler {
    async fn sample(&mut self, daemon: &Daemon) -> Vec<ProcessSample> {
        let status = daemon.status().await;
        let mut procs: Vec<(String, u32)> = vec![("daemon".into(), status.pid)];
        if let Some(pid) = status.mariadb.as_ref().and_then(|m| m.pid) {
            procs.push(("mariadb".into(), pid));
        }
        for pool in &status.php_pools {
            for w in &pool.workers {
                procs.push((format!("php-cgi {}", pool.version), w.pid));
            }
        }
        let now = Instant::now();
        let mut seen = HashMap::new();
        let out = procs
            .into_iter()
            .map(|(name, pid)| {
                let ticks = phpev_core::procinfo::cpu_time(pid);
                let cpu_percent = match (ticks, self.previous.get(&pid)) {
                    (Some(t), Some((pt, pi))) => {
                        // CPU time is in 100 ns units; 100% = one full core.
                        let wall = now.duration_since(*pi).as_nanos() as f64 / 100.0;
                        if wall > 0.0 {
                            (t.saturating_sub(*pt) as f64 / wall * 100.0).max(0.0)
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                if let Some(t) = ticks {
                    seen.insert(pid, (t, now));
                }
                ProcessSample {
                    name,
                    pid,
                    cpu_percent,
                    memory_kb: phpev_core::procinfo::memory_kb(pid),
                }
            })
            .collect();
        self.previous = seen;
        out
    }
}

/// Tails a log: the last `lines`, then new lines every 500 ms.
fn log_stream(path: PathBuf, lines: usize) -> Response<Body> {
    let (tx, rx) = mpsc::channel::<Bytes>(8);
    tokio::spawn(async move {
        let p = path.clone();
        let Ok(Ok((first, mut offset))) = tokio::task::spawn_blocking(move || logs::tail(&p, lines)).await else {
            return;
        };
        let Some(ev) = event(&LogChunk {
            lines: first,
            reset: false,
        }) else {
            return;
        };
        if tx.send(ev).await.is_err() {
            return;
        }
        let mut idle = 0u32;
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let p = path.clone();
            let Ok(Ok((new, next, reset))) = tokio::task::spawn_blocking(move || logs::read_new(&p, offset)).await
            else {
                return;
            };
            offset = next;
            if new.is_empty() && !reset {
                // A comment every ~15 s detects closed connections.
                idle += 1;
                if idle.is_multiple_of(30) && tx.send(Bytes::from_static(b": keep-alive\n\n")).await.is_err() {
                    return;
                }
                continue;
            }
            idle = 0;
            let Some(ev) = event(&LogChunk { lines: new, reset }) else {
                return;
            };
            if tx.send(ev).await.is_err() {
                return;
            }
        }
    });
    sse(rx)
}

pub(crate) fn site_url(layout: &phpev_core::layout::Layout, site: &sites::Site) -> io::Result<String> {
    let config = Config::load(&layout.config_file())?;
    let (scheme, port) = if site.secure {
        (
            "https",
            if config.ports.https == 443 {
                String::new()
            } else {
                format!(":{}", config.ports.https)
            },
        )
    } else {
        (
            "http",
            if config.ports.http == 80 {
                String::new()
            } else {
                format!(":{}", config.ports.http)
            },
        )
    };
    Ok(format!("{scheme}://{}{port}", site.host(&config.tld)))
}

fn update_info(layout: &phpev_core::layout::Layout) -> UpdateInfo {
    let state = update::load(layout);
    let on = Config::load(&layout.config_file()).is_ok_and(|c| c.ui.check_updates());
    UpdateInfo {
        current: update::CURRENT.into(),
        available: state.available().filter(|_| on).map(str::to_owned),
        latest: state.latest,
        url: state.url,
        checked_at: state.checked_at,
    }
}

/// The last `[ERROR]` lines of a major's server log: why it did not start.
fn mariadb_errors(layout: &phpev_core::layout::Layout, major: &str) -> String {
    let log = layout.logs_dir().join(format!("mariadb-{major}.err"));
    let text = std::fs::read(&log)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let errors: Vec<&str> = text
        .lines()
        .rev()
        .take(40)
        .filter(|l| l.contains("[ERROR]"))
        .take(3)
        .collect();
    errors.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn composer_info(layout: &phpev_core::layout::Layout) -> io::Result<ComposerInfo> {
    use phpev_core::composer;
    let config = Config::load(&layout.config_file())?;
    let installed = composer::installed(&layout.composer_dir());
    let default = ops::default_composer(layout)?;
    Ok(ComposerInfo {
        installed: installed
            .iter()
            .map(|v| {
                Ok(InstalledComposer {
                    version: v.clone(),
                    min_php: composer::min_php(v).to_owned(),
                    default: default.as_deref() == Some(v.as_str()),
                    used_by: config
                        .sites
                        .iter()
                        .filter(|s| {
                            s.composer.as_deref().is_some_and(|w| {
                                version::best_match(w, installed.iter().map(String::as_str)) == Some(v.as_str())
                            })
                        })
                        .map(|s| s.name.clone())
                        .collect(),
                    needed_by: ops::sites_using_composer(layout, v)?,
                })
            })
            .collect::<io::Result<_>>()?,
        default,
    })
}

fn site_list(layout: &phpev_core::layout::Layout, with_databases: bool) -> io::Result<Vec<SiteInfo>> {
    let config = Config::load(&layout.config_file())?;
    sites::all(&config)
        .iter()
        .map(|s| {
            let mut info = site_info(layout, s)?;
            if with_databases {
                info.databases = crate::site_page::database_names(&config, s);
            }
            Ok(info)
        })
        .collect()
}

fn site_info(layout: &phpev_core::layout::Layout, s: &sites::Site) -> io::Result<SiteInfo> {
    Ok(SiteInfo {
        url: site_url(layout, s)?,
        name: s.name.clone(),
        path: s.path.display().to_string(),
        php_pinned: s.php.clone(),
        php: shim::resolve(layout.root(), &s.path)
            .map(|r| r.version)
            .map_err(|e| e.to_string()),
        composer_pinned: s.composer.clone(),
        secure: s.secure,
        framework: phpev_core::project::detect(&s.path),
        requests_10m: 0,
        requests_trend: Vec::new(),
        databases: Vec::new(),
    })
}

/// With a TLD other than localhost, keep the hosts file in sync (UAC). A
/// declined prompt only logs: the site change itself already happened.
async fn sync_hosts_if_needed(layout: &phpev_core::layout::Layout) {
    let l = layout.clone();
    let result = tokio::task::spawn_blocking(move || {
        let config = Config::load(&l.config_file())?;
        if ops::needs_hosts(&config) {
            ops::write_hosts(&config, true)?;
        }
        Ok::<_, io::Error>(())
    })
    .await;
    if let Ok(Err(e)) = result {
        log_warn!("hosts file not updated: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::assets::lookup;

    #[test]
    fn index_and_entry_files_are_embedded() {
        for path in [
            "/",
            "/index.html",
            "/app.js",
            "/styles/tokens.css",
            "/styles/app.css",
            "/i18n/en.json",
            "/favicon.ico",
            "/mark.svg",
        ] {
            assert!(lookup(path).is_some(), "{path} is not embedded");
        }
        assert_eq!(lookup("/app.js").unwrap().1, "text/javascript; charset=utf-8");
        assert_eq!(lookup("/vendor/inter/inter-latin.woff2").unwrap().1, "font/woff2");
        assert!(lookup("/nope.js").is_none());
    }

    /// Every `from '…'` in the dashboard's modules points at an embedded file,
    /// so a renamed or moved module fails here instead of in the window.
    #[test]
    fn module_imports_resolve() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("dashboard");
        let mut stack = vec![root.clone()];
        let mut checked = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if !path.ends_with("vendor") {
                        stack.push(path);
                    }
                    continue;
                }
                if path.extension().is_none_or(|e| e != "js") {
                    continue;
                }
                let url_dir = format!(
                    "/{}",
                    path.parent()
                        .unwrap()
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                );
                let text = std::fs::read_to_string(&path).unwrap();
                for spec in text.split(" from '").skip(1).filter_map(|s| s.split('\'').next()) {
                    let url = resolve(&url_dir, spec);
                    assert!(
                        lookup(&url).is_some(),
                        "{}: import '{spec}' ({url}) is not embedded",
                        path.display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 10, "only {checked} imports found");
    }

    fn resolve(dir: &str, spec: &str) -> String {
        if spec.starts_with('/') {
            return spec.to_owned();
        }
        let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
        for part in spec.split('/') {
            match part {
                "." => {}
                ".." => {
                    parts.pop();
                }
                p => parts.push(p),
            }
        }
        format!("/{}", parts.join("/"))
    }
}
